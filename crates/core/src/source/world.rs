use crate::adpcm::AdpcmLayer;
use crate::buffer_pool::BufferKey;
use crate::bus::{MAX_SENDS, SendDestKind, SendId, SendPosition, SendTable};
use crate::core::sparse_set::SparseSet;
use crate::effect::{EffectId, MAX_EFFECTS_PER_SOURCE};
use crate::entity::EntityId;
use crate::ramp::VoiceGains;

use super::{MAX_SENDS_PER_SOURCE, VoiceLod};

/// Source 生成時の初期パラメータ。
pub struct SourceComponent {
    pub vol: f32,
    pub pitch: f32,
    pub sample_offset: f32,
    /// 再生する AudioBuffer のインデックス。
    pub(crate) audio_buffer: BufferKey,
    /// 出力先バスの密配列インデックス。0 = マスターバス。
    pub output_bus: u32,
    /// ループ再生フラグ。`true` の場合、バッファ末尾到達時に先頭へ巻き戻す。
    pub looping: bool,
    /// Voice Virtualization 用優先度。Wwise / CRI ADX2 互換 (0..255、**高いほど高優先**)。
    /// 既定値 128 (中央値)。Wwise は 0..100、ADX2 は 0..255 だが、いずれも「高い値ほど重要」が共通。
    pub priority: u8,
    /// 音が小さくても使う ADPCM の層 (Audio LOD の下限)。
    pub min_layer: AdpcmLayer,
    /// Phase 3-4: 予約再生開始時刻 (絶対 DSP frame)。
    /// `0` は「未指定 = 即時再生」のセンチネル。それ以外は engine の DSP clock
    /// (`SoundEngine::dsp_time_samples`) 基準で発音開始する frame。
    pub start_dsp_frame: u64,
    /// ボイスを生んだ Playing のスロット (Event 層)。Playing に属さなければ `PLAYING_NONE`。
    pub playing: u32,
    /// 再生したサウンドオブジェクトのスロット (Container なら Container 自身)。
    /// Event の `Stop` / `Pause` などで「このサウンド」を対象にするときに使う。
    pub sound: u32,
    /// 順序柵の再生番号 (再生を呼んだ時点の停止番号、`direct.rs`)。これより後の停止だけが効く。
    pub fence: u32,
    /// Sequence の再生に属するボイスの印 ([`SequenceTag`])。属さなければ `SequenceTag::NONE`。
    pub(crate) sequence: SequenceTag,
}

/// 開始しない予約 (Sequence の、次の出番を待っている行)。
pub(crate) const START_PARKED: u64 = u64::MAX;

/// Sequence の再生に属するボイスの印 (`SequenceWorld` のスロット番号 + 状態のビット)。
///
/// Sequence は 1 回の再生でボイスの行を 2 つ使う。「今の子」以外の行 (次の出番を待っている、
/// またはフェードアウト中) は `HIDDEN` で、再生位置の問い合わせやプロファイラに出さない。
/// 子の間の無音を待っている行は `GAP` で、物理ボイスを使わない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SequenceTag(u16);

impl SequenceTag {
    pub(crate) const NONE: Self = Self(0);
    /// 使えるスロット番号の上限 (この値を含まない)。
    pub(crate) const MAX_SLOTS: usize = 0x3FFF;
    const HIDDEN: u16 = 1 << 15;
    const GAP: u16 = 1 << 14;

    pub(crate) fn current(slot: u16) -> Self {
        Self(slot + 1)
    }
    pub(crate) fn hidden(slot: u16) -> Self {
        Self((slot + 1) | Self::HIDDEN)
    }
    pub(crate) fn gap(slot: u16) -> Self {
        Self((slot + 1) | Self::GAP)
    }
    #[inline]
    pub(crate) fn is_none(self) -> bool {
        self.0 == 0
    }
    #[inline]
    pub(crate) fn is_hidden(self) -> bool {
        self.0 & Self::HIDDEN != 0
    }
    #[inline]
    pub(crate) fn is_gap(self) -> bool {
        self.0 & Self::GAP != 0
    }
    /// `SequenceWorld` のスロット番号。
    #[inline]
    pub(crate) fn slot(self) -> Option<u16> {
        (self.0 & (Self::GAP - 1)).checked_sub(1)
    }
}

/// ボイスが Playing に属さないことを表す値。
pub(crate) const PLAYING_NONE: u32 = u32::MAX;

impl Default for SourceComponent {
    fn default() -> Self {
        Self {
            vol: 1.0,
            pitch: 1.0,
            sample_offset: 0.0,
            audio_buffer: BufferKey::default(),
            output_bus: 0,
            looping: false,
            priority: 128,
            min_layer: AdpcmLayer::Base,
            start_dsp_frame: 0,
            playing: PLAYING_NONE,
            sound: u32::MAX,
            fence: 0,
            sequence: SequenceTag::NONE,
        }
    }
}

/// Source の再生状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceState {
    /// 再生中。
    Playing,
    /// 一時停止中。再開可能。
    Pausing,
    /// 停止済み。次の update で despawn される。
    Stopped,
    /// Phase 3-4: 発音待機中 (PlayScheduled)。
    /// `start_dsp_frame > clock_at_callback_start` の間は mixing をスキップし、
    /// virtualizer のスコアリング対象外 (Playing でないため自然に除外される)。
    /// callback 冒頭で `start_dsp_frame <= clock_at_callback_start + frames_in_callback`
    /// になった時点で `Playing` へ遷移し、必要なら sub-callback offset を伴って発音する。
    Scheduled,
    /// Sequence が最後まで鳴り終わった。次の lifecycle で「自然終了」として消える。
    Finished,
}

/// Source ワールド。
///
/// スパースセット方式の SoA（Structure of Arrays）レイアウトで
/// Source ごとのコンポーネントを管理する。
/// 各コンポーネント（vol, pitch, sample_offset）は独立した密配列に格納され、
/// キャッシュ効率の高い一括処理が可能。
pub struct SourceWorld {
    // ── エンティティ管理 ──
    entities: SparseSet,

    // ── 密配列（dense arrays / コンポーネント） ──
    /// 音量（0.0〜1.0）。
    pub(super) vol: Vec<f32>,
    /// ピッチ倍率（1.0 = 原音、2.0 = 1オクターブ上）。
    pub(super) pitch: Vec<f32>,
    /// サンプルオフセット（再生位置）。`f32` では、長いバッファの後ろのほうで 1 フレーム未満の
    /// 位置を表せず、進む速さが変わる (2^24 フレームで止まる)。
    pub(super) sample_offset: Vec<f64>,
    /// ストリーミングの再生位置の端数。リングはフレーム単位でしか進められないので、ここに残す。
    pub(super) stream_phase: Vec<f32>,
    /// 再生する AudioBuffer のインデックス。
    pub(super) audio_buffer: Vec<BufferKey>,
    /// 再生状態。
    pub(super) state: Vec<SourceState>,
    /// 出力先バスの密配列インデックス。
    pub(super) output_bus: Vec<u32>,
    /// ループ再生フラグ。
    pub(super) looping: Vec<bool>,
    /// Voice Virtualization 用優先度 (0..255, **高いほど高優先**, Wwise / ADX2 互換)。
    pub(super) priority: Vec<u8>,
    /// Voice Virtualization タグ。`true` のソースはミキシング段でスキップされ、
    /// `sample_offset` だけ前進する (時間同期維持)。
    /// 毎フレーム冒頭の rebalance で再評価される。
    pub(super) is_virtual: Vec<bool>,
    /// Audio LOD の状態。
    pub(super) lod: Vec<VoiceLod>,

    // ── DSP Pre-Spatial エフェクトチェーン (Phase 2-3) ──
    /// Pre-Spatial エフェクトチェーン (resampler 後、Spatial 適用前のモノラル信号に作用)。
    pub(super) pre_chain: Vec<[EffectId; MAX_EFFECTS_PER_SOURCE]>,
    pub(super) pre_count: Vec<u8>,

    // ── 予約再生 (Phase 3-4) ──
    /// 予約再生開始時刻 (絶対 DSP frame)。`0` で即時再生。
    /// `state == Scheduled` のソースは `start_dsp_frame > clock_at_callback_start` の間
    /// 発音されず待機する。
    pub(super) start_dsp_frame: Vec<u64>,

    // ── Event 層の停止 (サンプル単位) ──
    /// 停止を始める絶対 DSP frame。`0` で停止予定なし。ミックスがこの frame で止め、
    /// `fade_frames` があればそこからフェードアウトする。
    pub(super) stop_frame: Vec<u64>,
    /// 停止のフェードアウト長 (frame)。`0` で即停止。
    pub(super) fade_frames: Vec<u32>,
    /// ボイスを生んだ Playing のスロット (`PLAYING_NONE` で無し)。
    pub(super) playing: Vec<u32>,
    /// 再生したサウンドオブジェクトのスロット。
    pub(super) sound: Vec<u32>,
    /// 順序柵の再生番号。
    pub(super) fence: Vec<u32>,
    /// Sequence の再生に属するボイスの印。
    pub(super) sequence: Vec<SequenceTag>,

    // ── Source 起点 Send (User-Defined Aux Send) ──
    /// Wwise / FMOD 互換の per-event aux send。各ソースから他バス / Compressor sidechain
    /// への副ルートを最大 `MAX_SENDS_PER_SOURCE` 本まで張れる。`BusWorld::sends` と同形
    /// (`SendTable<CAP>`)。SendId プールは Bus / Source で共有なので、audio thread の
    /// dispatcher は両方を引いて dispatch する。
    pub(super) sends: SendTable<MAX_SENDS_PER_SOURCE>,

    /// 前のコールバックで混ぜたボイスの音量。
    pub(crate) gains: VoiceGains,
}

impl Default for SourceWorld {
    fn default() -> Self {
        Self::with_capacity(super::DEFAULT_MAX_SOURCES)
    }
}

#[allow(dead_code)]
impl SourceWorld {
    /// デフォルトキャパシティ (`DEFAULT_MAX_SOURCES`) で生成する。
    pub fn new() -> Self {
        Self::with_capacity(super::DEFAULT_MAX_SOURCES)
    }

    /// 指定キャパシティで生成する。`EngineConfig::max_sources` を渡す経路。
    pub fn with_capacity(max_sources: usize) -> Self {
        Self {
            entities: SparseSet::new(max_sources),
            vol: Vec::with_capacity(max_sources),
            pitch: Vec::with_capacity(max_sources),
            sample_offset: Vec::with_capacity(max_sources),
            stream_phase: Vec::with_capacity(max_sources),
            audio_buffer: Vec::with_capacity(max_sources),
            state: Vec::with_capacity(max_sources),
            output_bus: Vec::with_capacity(max_sources),
            looping: Vec::with_capacity(max_sources),
            priority: Vec::with_capacity(max_sources),
            is_virtual: Vec::with_capacity(max_sources),
            lod: Vec::with_capacity(max_sources),
            pre_chain: Vec::with_capacity(max_sources),
            pre_count: Vec::with_capacity(max_sources),
            start_dsp_frame: Vec::with_capacity(max_sources),
            stop_frame: Vec::with_capacity(max_sources),
            fade_frames: Vec::with_capacity(max_sources),
            playing: Vec::with_capacity(max_sources),
            sound: Vec::with_capacity(max_sources),
            fence: Vec::with_capacity(max_sources),
            sequence: Vec::with_capacity(max_sources),
            sends: SendTable::new(max_sources, MAX_SENDS),
            gains: VoiceGains::new(super::DEFAULT_MAX_PHYSICAL_VOICES.min(max_sources)),
        }
    }

    /// 同時に混ぜるボイスの数の上限を指定する (音量をつなぐために覚えておく数)。
    pub(crate) fn with_max_mixed(mut self, max_mixed: usize) -> Self {
        self.gains = VoiceGains::new(max_mixed);
        self
    }

    /// 内部用: spawn 時に non-Send 系の dense 配列に初期値を push する。
    fn push_components(&mut self, params: &SourceComponent) {
        self.vol.push(params.vol);
        self.pitch.push(params.pitch);
        self.sample_offset.push(params.sample_offset.into());
        self.stream_phase.push(0.0);
        self.audio_buffer.push(params.audio_buffer);
        // Phase 3-4: start_dsp_frame == 0 は即時再生のセンチネル。それ以外は
        // Scheduled としてミキシングを待機させ、audio thread の `activate_scheduled`
        // で実 DSP clock と比較して Playing 化する (過去指定もそこで吸収する)。
        let initial_state = if params.start_dsp_frame == 0 {
            SourceState::Playing
        } else {
            SourceState::Scheduled
        };
        self.state.push(initial_state);
        self.output_bus.push(params.output_bus);
        self.looping.push(params.looping);
        self.priority.push(params.priority);
        // 仮想化判定は次のフレーム冒頭で行う。spawn 時点では物理として登録。
        self.is_virtual.push(false);
        self.lod.push(VoiceLod::new(params.min_layer));
        self.pre_chain.push(
            [EffectId {
                index: 0,
                generation: 0,
            }; MAX_EFFECTS_PER_SOURCE],
        );
        self.pre_count.push(0);
        self.start_dsp_frame.push(params.start_dsp_frame);
        self.stop_frame.push(0);
        self.fade_frames.push(0);
        self.playing.push(params.playing);
        self.sound.push(params.sound);
        self.fence.push(params.fence);
        self.sequence.push(params.sequence);
        self.sends.push_empty_row();
    }

    /// Source を追加し、EntityId を返す（fire-and-forget 用）。
    ///
    /// `MAX_SOURCES` に達している場合は `None` を返す。
    pub fn spawn(&mut self, params: SourceComponent) -> Option<EntityId> {
        let (id, _dense) = self.entities.alloc()?;
        self.push_components(&params);
        Some(id)
    }

    /// 事前割り当てされた EntityId を使って Source をスポーンする（3D ソース用）。
    ///
    /// 同じ index が既に使用中の場合は `false` を返す。
    /// メインスレッドが EntityId を事前発行し、`PlaySound` コマンドで渡す想定。
    pub fn spawn_with_id(&mut self, id: EntityId, params: SourceComponent) -> bool {
        let Some(_dense) = self.entities.alloc_with_id(id) else {
            return false;
        };
        self.push_components(&params);
        true
    }

    /// EntityId を検証し、有効なら密配列インデックスを返す。
    pub fn resolve(&self, id: EntityId) -> Option<usize> {
        self.entities.resolve(id)
    }

    /// Source を削除する（swap-remove）。
    pub fn despawn(&mut self, id: EntityId) -> bool {
        let Some(dense_index) = self.entities.dealloc(id) else {
            return false;
        };
        self.swap_remove_dense(dense_index);
        true
    }

    /// 内部用: dense_index の SoA 全フィールドを swap_remove する。
    fn swap_remove_dense(&mut self, dense_index: usize) {
        self.vol.swap_remove(dense_index);
        self.pitch.swap_remove(dense_index);
        self.sample_offset.swap_remove(dense_index);
        self.stream_phase.swap_remove(dense_index);
        self.audio_buffer.swap_remove(dense_index);
        self.state.swap_remove(dense_index);
        self.output_bus.swap_remove(dense_index);
        self.looping.swap_remove(dense_index);
        self.priority.swap_remove(dense_index);
        self.is_virtual.swap_remove(dense_index);
        self.lod.swap_remove(dense_index);
        self.pre_chain.swap_remove(dense_index);
        self.pre_count.swap_remove(dense_index);
        self.start_dsp_frame.swap_remove(dense_index);
        self.stop_frame.swap_remove(dense_index);
        self.fade_frames.swap_remove(dense_index);
        self.playing.swap_remove(dense_index);
        self.sound.swap_remove(dense_index);
        self.fence.swap_remove(dense_index);
        self.sequence.swap_remove(dense_index);
        // Send 部分は SendTable に委譲 (lookup 整合も内部で維持)。
        self.sends.swap_remove_row(dense_index);
    }

    /// EntityId が有効か確認する。
    pub fn contains(&self, id: EntityId) -> bool {
        self.entities.contains(id)
    }

    /// 現在の Source 数。
    pub fn len(&self) -> usize {
        self.entities.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entities.is_empty()
    }

    /// SoA 全フィールドが確保しているヒープ実バイト数 (`memory_stats` walker 用)。
    pub(crate) fn memory_bytes(&self) -> usize {
        use crate::memory::vec_cap_bytes;
        self.entities.memory_bytes()
            + vec_cap_bytes(&self.vol)
            + vec_cap_bytes(&self.pitch)
            + vec_cap_bytes(&self.sample_offset)
            + vec_cap_bytes(&self.stream_phase)
            + vec_cap_bytes(&self.audio_buffer)
            + vec_cap_bytes(&self.state)
            + vec_cap_bytes(&self.output_bus)
            + vec_cap_bytes(&self.looping)
            + vec_cap_bytes(&self.priority)
            + vec_cap_bytes(&self.is_virtual)
            + vec_cap_bytes(&self.lod)
            + vec_cap_bytes(&self.pre_chain)
            + vec_cap_bytes(&self.pre_count)
            + vec_cap_bytes(&self.start_dsp_frame)
            + vec_cap_bytes(&self.stop_frame)
            + vec_cap_bytes(&self.fade_frames)
            + vec_cap_bytes(&self.playing)
            + vec_cap_bytes(&self.sound)
            + vec_cap_bytes(&self.fence)
            + vec_cap_bytes(&self.sequence)
            + self.sends.memory_bytes()
            + self.gains.memory_bytes()
    }

    /// バスの despawn (swap_remove) に合わせ、出力先と Send の宛先を更新する。
    /// 消えたバスのボイスはマスターへ流し、消えたバスへの Send は外す。
    /// 末尾から `removed` へ移ったバスを使っていたものは付け替える。
    pub(crate) fn bus_despawned(&mut self, removed: u32, last_was: u32) {
        for bus in &mut self.output_bus {
            if *bus == removed {
                *bus = 0;
            } else if *bus == last_was {
                *bus = removed;
            }
        }
        self.sends
            .destination_despawned(SendDestKind::Bus, removed, last_was);
    }

    /// Compressor の despawn に合わせて sidechain Send の宛先を更新する。
    pub(crate) fn compressor_despawned(&mut self, removed: u32, last_was: u32) {
        self.sends.compressor_despawned(removed, last_was);
    }

    // ── 個別アクセス ──

    pub fn vol(&self, id: EntityId) -> Option<f32> {
        self.resolve(id).map(|i| self.vol[i])
    }

    pub fn pitch(&self, id: EntityId) -> Option<f32> {
        self.resolve(id).map(|i| self.pitch[i])
    }

    /// dense 配列の再生位置スライス (プロファイラ publish で使用)。
    #[inline]
    #[must_use]
    pub fn sample_offsets(&self) -> &[f64] {
        &self.sample_offset
    }

    /// dense 配列の音源の番号のスライス (プロファイラ publish で使用)。
    #[inline]
    #[must_use]
    pub(crate) fn audio_buffers(&self) -> &[BufferKey] {
        &self.audio_buffer
    }

    pub fn sample_offset(&self, id: EntityId) -> Option<f64> {
        self.resolve(id).map(|i| self.sample_offset[i])
    }

    pub fn set_vol(&mut self, id: EntityId, value: f32) -> bool {
        if let Some(i) = self.resolve(id) {
            self.vol[i] = value;
            true
        } else {
            false
        }
    }

    pub fn set_pitch(&mut self, id: EntityId, value: f32) -> bool {
        if let Some(i) = self.resolve(id) {
            self.pitch[i] = value;
            true
        } else {
            false
        }
    }

    pub fn set_sample_offset(&mut self, id: EntityId, value: f64) -> bool {
        if let Some(i) = self.resolve(id) {
            self.sample_offset[i] = value;
            self.stream_phase[i] = 0.0;
            self.lod[i].restart();
            true
        } else {
            false
        }
    }

    pub fn looping(&self, id: EntityId) -> Option<bool> {
        self.resolve(id).map(|i| self.looping[i])
    }

    pub fn set_looping(&mut self, id: EntityId, value: bool) -> bool {
        if let Some(i) = self.resolve(id) {
            self.looping[i] = value;
            true
        } else {
            false
        }
    }

    pub fn state(&self, id: EntityId) -> Option<SourceState> {
        self.resolve(id).map(|i| self.state[i])
    }

    pub fn set_state(&mut self, id: EntityId, value: SourceState) -> bool {
        if let Some(i) = self.resolve(id) {
            self.state[i] = value;
            true
        } else {
            false
        }
    }

    // ── 一括アクセス（密配列スライス） ──

    pub fn vols(&self) -> &[f32] {
        &self.vol
    }

    pub fn vols_mut(&mut self) -> &mut [f32] {
        &mut self.vol
    }

    /// 密配列の (entity, sample_offset) を順に走査するイテレータ (Sequence は今の子の行だけ)。
    pub fn snapshots(&self) -> impl Iterator<Item = (EntityId, f32)> + '_ {
        let len = self.sample_offset.len();
        (0..len).filter_map(move |dense| {
            if self.sequence[dense].is_hidden() {
                return None;
            }
            let id = self.entities.entity_at_dense(dense)?;
            Some((id, self.sample_offset[dense] as f32))
        })
    }

    /// dense index に対応する EntityId を取得する。
    pub fn entity_at_dense(&self, dense_index: usize) -> Option<EntityId> {
        self.entities.entity_at_dense(dense_index)
    }

    /// volume / pitch の dense 配列に直接書き込む。
    ///
    /// `apply_live_params` 等で SoA 一括反映する際に使う。
    pub fn write_vol(&mut self, dense_index: usize, value: f32) {
        if dense_index < self.vol.len() {
            self.vol[dense_index] = value;
        }
    }

    pub fn write_pitch(&mut self, dense_index: usize, value: f32) {
        if dense_index < self.pitch.len() {
            self.pitch[dense_index] = value;
        }
    }

    /// 密配列インデックスを指定して Source を削除する（swap-remove）。
    ///
    /// `SourceMixingSystem::update()` が再生終了した Source を直接削除するために使用する。
    /// 逆順で呼び出すこと（swap-remove のため後ろから消さないとインデックスがずれる）。
    pub(crate) fn despawn_by_dense_index(&mut self, dense_index: usize) {
        if !self.entities.dealloc_by_dense_index(dense_index) {
            return;
        }
        self.swap_remove_dense(dense_index);
    }

    // ── Voice Virtualization アクセサ ────────────────────────────────

    pub fn priority(&self, id: EntityId) -> Option<u8> {
        self.resolve(id).map(|i| self.priority[i])
    }

    pub fn set_priority(&mut self, id: EntityId, value: u8) -> bool {
        if let Some(i) = self.resolve(id) {
            self.priority[i] = value;
            true
        } else {
            false
        }
    }

    pub fn is_virtual(&self, id: EntityId) -> Option<bool> {
        self.resolve(id).map(|i| self.is_virtual[i])
    }

    /// SoA 一括アクセス (`SourceMixingSystem` / rebalance 用)。
    pub fn priorities(&self) -> &[u8] {
        &self.priority
    }
    pub fn is_virtuals(&self) -> &[bool] {
        &self.is_virtual
    }
    pub fn is_virtuals_mut(&mut self) -> &mut [bool] {
        &mut self.is_virtual
    }
    pub fn states(&self) -> &[SourceState] {
        &self.state
    }
    /// SoA 一括書き換え用 (audio thread の `activate_scheduled` で `Scheduled → Playing` 遷移に使う)。
    pub fn states_mut(&mut self) -> &mut [SourceState] {
        &mut self.state
    }
    /// 予約再生開始時刻 (絶対 DSP frame) の dense 配列。
    pub fn start_dsp_frames(&self) -> &[u64] {
        &self.start_dsp_frame
    }
    /// dense のボイスの再生状態を書き換える (Event の `Pause` / `Resume`)。
    pub(crate) fn set_state_at(&mut self, dense: usize, value: SourceState) {
        if let Some(s) = self.state.get_mut(dense) {
            *s = value;
        }
    }

    /// dense のボイスの再生位置 (バッファのフレーム) を書き換える (Event の `Seek`)。
    pub(crate) fn write_sample_offset(&mut self, dense: usize, value: f64) {
        if let Some(s) = self.sample_offset.get_mut(dense) {
            *s = value;
            self.stream_phase[dense] = 0.0;
            self.lod[dense].restart();
        }
    }

    /// Audio LOD の状態の dense 配列。
    pub(crate) fn lods(&self) -> &[VoiceLod] {
        &self.lod
    }

    pub(crate) fn looping_at(&self, dense: usize) -> bool {
        self.looping[dense]
    }

    /// dense のボイスが参照するバッファのスロット。
    pub(crate) fn audio_buffer_at(&self, dense: usize) -> BufferKey {
        self.audio_buffer[dense]
    }

    /// ボイスを生んだ Playing のスロットの dense 配列。
    pub(crate) fn playings(&self) -> &[u32] {
        &self.playing
    }
    /// 再生したサウンドオブジェクトのスロットの dense 配列。
    pub(crate) fn sounds(&self) -> &[u32] {
        &self.sound
    }
    /// 順序柵の再生番号の dense 配列。
    pub(crate) fn fences(&self) -> &[u32] {
        &self.fence
    }

    /// dense のボイスの Sequence の印。
    #[inline]
    pub(crate) fn sequence_at(&self, dense: usize) -> SequenceTag {
        self.sequence
            .get(dense)
            .copied()
            .unwrap_or(SequenceTag::NONE)
    }
    pub(crate) fn set_sequence_tag(&mut self, dense: usize, tag: SequenceTag) {
        if let Some(t) = self.sequence.get_mut(dense) {
            *t = tag;
        }
    }

    /// Sequence の行を、次の出番まで待たせる (鳴らさず、終わりもしない)。
    pub(crate) fn park(&mut self, dense: usize) {
        self.state[dense] = SourceState::Scheduled;
        self.start_dsp_frame[dense] = START_PARKED;
    }

    /// Sequence の行に次の子を読み込む。停止の予定・Playing・順序柵は引き継ぐ。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn load_child(
        &mut self,
        dense: usize,
        vol: f32,
        pitch: f32,
        audio_buffer: BufferKey,
        output_bus: u32,
        looping: bool,
        priority: u8,
        min_layer: AdpcmLayer,
    ) {
        self.vol[dense] = vol;
        self.pitch[dense] = pitch;
        self.sample_offset[dense] = 0.0;
        self.stream_phase[dense] = 0.0;
        self.audio_buffer[dense] = audio_buffer;
        self.output_bus[dense] = output_bus;
        self.looping[dense] = looping;
        self.priority[dense] = priority;
        self.lod[dense] = VoiceLod::new(min_layer);
    }

    /// dense のボイスを `stop_frame` から `fade_frames` かけて止める (Event の `Stop`)。
    /// 発音前 (予約中で開始が停止より後) と一時停止中のボイスは無音なので即座に止める。
    /// Sequence の待っている行は、フェードアウト中に出番が来ることがあるので予定だけ書く。
    /// すでに停止予定があれば、早いほうを残す。
    pub(crate) fn schedule_stop(&mut self, dense: usize, stop_frame: u64, fade_frames: u32) {
        let Some(state) = self.state.get(dense).copied() else {
            return;
        };
        let silent = match state {
            SourceState::Pausing => true,
            SourceState::Scheduled => {
                let start = self.start_dsp_frame[dense];
                start >= stop_frame && start != START_PARKED
            }
            SourceState::Playing => false,
            SourceState::Stopped | SourceState::Finished => return,
        };
        if silent {
            self.state[dense] = SourceState::Stopped;
            return;
        }
        let cur = self.stop_frame[dense];
        if cur == 0 || stop_frame < cur {
            self.stop_frame[dense] = stop_frame.max(1);
            self.fade_frames[dense] = fade_frames;
        }
    }

    pub fn pitches(&self) -> &[f32] {
        &self.pitch
    }
    pub fn output_buses(&self) -> &[u32] {
        &self.output_bus
    }

    // ── DSP Pre-Spatial エフェクトチェーン操作 (Phase 2-3) ──

    /// ソースの Pre-Spatial チェーン末尾に EffectId を追加する。
    /// 戻り値: 挿入された slot index。チェーン満杯時は `None`。
    pub fn push_pre_effect(&mut self, source_dense: usize, eff: EffectId) -> Option<u8> {
        if source_dense >= self.pre_count.len() {
            return None;
        }
        let idx = self.pre_count[source_dense] as usize;
        if idx >= MAX_EFFECTS_PER_SOURCE {
            return None;
        }
        self.pre_chain[source_dense][idx] = eff;
        self.pre_count[source_dense] += 1;
        Some(idx as u8)
    }

    /// `eff` をチェーンから削除し後続を詰める。見つかれば `true`。
    pub fn remove_pre_effect(&mut self, source_dense: usize, eff: EffectId) -> bool {
        if source_dense >= self.pre_count.len() {
            return false;
        }
        let n = self.pre_count[source_dense] as usize;
        let chain = &mut self.pre_chain[source_dense];
        for i in 0..n {
            if chain[i] == eff {
                for j in i..n - 1 {
                    chain[j] = chain[j + 1];
                }
                self.pre_count[source_dense] -= 1;
                return true;
            }
        }
        false
    }

    /// `keep` が偽のエフェクトをチェーンから外して詰める (エフェクト自体の解放は呼び出し側)。
    pub(crate) fn retain_pre_effects(
        &mut self,
        source_dense: usize,
        keep: impl Fn(EffectId) -> bool,
    ) {
        let n = self.pre_count[source_dense] as usize;
        let chain = &mut self.pre_chain[source_dense];
        let mut len = 0;
        for i in 0..n {
            if keep(chain[i]) {
                chain[len] = chain[i];
                len += 1;
            }
        }
        self.pre_count[source_dense] = len as u8;
    }

    pub fn pre_chain_slice(&self, source_dense: usize) -> &[EffectId] {
        let n = self.pre_count[source_dense] as usize;
        &self.pre_chain[source_dense][..n]
    }

    // ── Source 起点 Send (User-Defined Aux Send) ──

    /// 指定ソースに send を追加する。chain 満杯または `source_dense` 範囲外で `false`。
    /// メインスレッドで `id` を事前発行済みの前提。
    pub fn add_send(
        &mut self,
        source_dense: usize,
        id: SendId,
        dest_dense: u32,
        dest_kind: SendDestKind,
        gain: f32,
        position: SendPosition,
    ) -> bool {
        self.sends.add_send(
            source_dense,
            id,
            dest_dense,
            dest_kind as u8,
            gain,
            position as u8,
        )
    }

    /// Clip の雛形から作る Send を追加する。ID を持たない (ゲーム側から操作しない) ので
    /// 逆引きには載らず、ボイスの終了時に行ごと消える。満杯なら `false`。
    pub(crate) fn add_template_send(
        &mut self,
        source_dense: usize,
        dest_dense: u32,
        dest_kind: SendDestKind,
        gain: f32,
        position: SendPosition,
    ) -> bool {
        self.sends.add_anonymous(
            source_dense,
            dest_dense,
            dest_kind as u8,
            gain,
            position as u8,
        )
    }

    /// ID の無い Send (Clip の雛形から作ったもの) を行から取り除く。
    pub(crate) fn clear_template_sends(&mut self, source_dense: usize) {
        self.sends.remove_anonymous(source_dense);
    }

    /// ID のある Send (ゲーム側が付けたもの) を別の行へ移す。
    pub(crate) fn move_identified_sends(&mut self, from: usize, to: usize) {
        self.sends.move_identified(from, to);
    }

    /// SendId で send を削除する。stale (generation 不一致) または未存在で `false`。
    pub fn remove_send(&mut self, id: SendId) -> bool {
        self.sends.remove_by_id(id)
    }

    /// SendId の現在位置 `(source_dense, slot)` を返す。stale なら `None`。
    pub fn resolve_send(&self, id: SendId) -> Option<(usize, usize)> {
        self.sends.resolve(id)
    }

    /// SendId の gain を設定する。
    pub fn set_send_gain(&mut self, id: SendId, gain: f32) -> bool {
        self.sends.set_gain(id, gain)
    }

    /// SendId のタップ位置を変更する。
    pub fn set_send_position(&mut self, id: SendId, position: SendPosition) -> bool {
        self.sends.set_position(id, position as u8)
    }

    /// dense index 指定で send_gain を直接書き込む (Snapshot 補間で使用)。
    #[inline]
    pub fn write_send_gain_by_dense(&mut self, source_dense: usize, slot: usize, gain: f32) {
        self.sends.write_gain_by_dense(source_dense, slot, gain);
    }

    /// dense index 指定で send_gain を読み出す (Snapshot apply 時の現在値キャプチャ用)。
    #[inline]
    #[must_use]
    pub fn send_gain_at(&self, source_dense: usize, slot: usize) -> Option<f32> {
        self.sends.gain_at(source_dense, slot)
    }

    /// ソース `source_dense` の send 数。
    #[inline]
    pub fn send_count_at(&self, source_dense: usize) -> usize {
        self.sends.count_at(source_dense)
    }

    /// ソース `source_dense` の slot `slot` にある send 情報 `(dest_dense, gain, position, dest_kind)`。
    #[inline]
    pub fn send_at(&self, source_dense: usize, slot: usize) -> (u32, f32, u8, u8) {
        self.sends.send_at(source_dense, slot)
    }
}
