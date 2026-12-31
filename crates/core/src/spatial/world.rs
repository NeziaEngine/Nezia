use super::cone::{ConeDef, FilteredVoiceWorld, VoiceLpf};
use crate::param::{ParamCommand, ParamLinks, ParamSink, param_channel};

/// 距離減衰モデル。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum AttenuationModel {
    /// 減衰なし（音量変化しない）。
    None = 0,
    /// 線形減衰: `gain = 1 - rolloff * (dist - min) / (max - min)`
    Linear = 1,
    /// 逆距離減衰（OpenAL AL_INVERSE_DISTANCE_CLAMPED 相当）:
    /// `gain = min / (min + rolloff * (dist - min))`
    InverseDistance = 2,
    /// 指数減衰: `gain = (dist / min) ^ (-rolloff)`
    Exponential = 3,
    /// Custom Attenuation Curve (Phase 3-1)。
    /// `SpatialWorld.curve_indices[i]` の curve registry slot を参照し、
    /// `t = (dist - min) / (max - min)` で正規化距離をカーブから線形補間サンプリングしてゲインを得る。
    /// `rolloff` は使用しない (Custom 専用に定義された curve が形状を完全に決める)。
    Custom = 4,
}

/// リスナーの状態。
///
/// `right` は `up` と `forward` から派生する（左手系 Y-up）。
/// `update()` を呼ぶと同時に再計算される。
///
/// SP-06: フォーカスポイント補間係数を持つ。距離減衰用とパンニング用で
/// 独立した補間係数を取り、空間演算では仮想リスナー位置
/// `lerp(position, focus_point, *_focus_level)` を使用する。
#[derive(Clone, Copy)]
pub struct ListenerState {
    pub position: [f32; 3],
    /// 正規化済み前方ベクトル。
    pub forward: [f32; 3],
    /// 正規化済み上方ベクトル。
    pub up: [f32; 3],
    /// 派生値: `normalize(cross(up, forward))`（左手系）。`update()` 時に自動更新。
    pub right: [f32; 3],

    /// SP-06: フォーカスポイント（ワールド空間）。
    /// `*_focus_level` が 0 の場合は使用されない。
    pub focus_point: [f32; 3],
    /// SP-06: 距離減衰計算用の補間係数 `[0.0, 1.0]`。
    /// 0.0 でリスナー位置のみ使用、1.0 でフォーカス点完全採用。
    pub distance_focus_level: f32,
    /// SP-06: パンニング計算用の補間係数 `[0.0, 1.0]`。
    pub direction_focus_level: f32,

    /// SP-10: リスナーの速度ベクトル（m/s）。Doppler 計算に使用。
    /// 既定値 [0,0,0] では Doppler 効果は発生しない。
    pub velocity: [f32; 3],
}

impl Default for ListenerState {
    fn default() -> Self {
        Self {
            position: [0.0, 0.0, 0.0],
            forward: [0.0, 0.0, 1.0],
            up: [0.0, 1.0, 0.0],
            right: [1.0, 0.0, 0.0],
            focus_point: [0.0, 0.0, 0.0],
            distance_focus_level: 0.0,
            direction_focus_level: 0.0,
            velocity: [0.0, 0.0, 0.0],
        }
    }
}

impl ListenerState {
    /// リスナーの位置・向きを更新する。`right` は自動計算される。
    /// フォーカスポイント関連フィールドは変更しない。
    pub fn update(&mut self, position: [f32; 3], forward: [f32; 3], up: [f32; 3]) {
        self.position = position;
        self.forward = vec3_normalize(forward);
        self.up = vec3_normalize(up);
        self.right = vec3_normalize(vec3_cross(self.up, self.forward));
    }

    /// SP-06: フォーカスポイントと補間係数を設定する。
    /// 補間係数は `[0.0, 1.0]` にクランプされる。
    pub fn set_focus(
        &mut self,
        focus_point: [f32; 3],
        distance_focus_level: f32,
        direction_focus_level: f32,
    ) {
        self.focus_point = focus_point;
        self.distance_focus_level = distance_focus_level.clamp(0.0, 1.0);
        self.direction_focus_level = direction_focus_level.clamp(0.0, 1.0);
    }

    /// SP-06: 距離減衰計算に使う仮想リスナー位置を返す。
    #[inline]
    pub fn virtual_position_for_distance(&self) -> [f32; 3] {
        lerp3(self.position, self.focus_point, self.distance_focus_level)
    }

    /// SP-06: パンニング計算に使う仮想リスナー位置を返す。
    #[inline]
    pub fn virtual_position_for_direction(&self) -> [f32; 3] {
        lerp3(self.position, self.focus_point, self.direction_focus_level)
    }
}

#[inline]
fn lerp3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

pub(super) fn vec3_cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

pub(super) fn vec3_normalize(v: [f32; 3]) -> [f32; 3] {
    let len_sq = v[0] * v[0] + v[1] * v[1] + v[2] * v[2];
    if len_sq < 1e-12 {
        return v;
    }
    let inv_len = 1.0 / len_sq.sqrt();
    [v[0] * inv_len, v[1] * inv_len, v[2] * inv_len]
}

/// 3D 空間コンポーネントのワールド。
///
/// `SourceWorld` と常に同じ長さの密配列を保持する（同じ dense_index で対応する）。
/// `SourceWorld` がスポーン/デスポーンするたびに `push_defaults()` / `swap_remove()` を
/// 同時に呼び出すことで同期を保つ。
///
/// `SpatialSystem::compute_gains()` が事前計算した `left_gains` / `right_gains` を
/// `SourceMixingSystem` が参照してミキシングする。
pub struct SpatialWorld {
    // ── 密配列: 空間コンポーネント ──
    /// ボイスが属するエミッターのスロット。位置・速度・向きはエミッターが持ち
    /// (`emitter.md`)、pass 1 の結果を `results[emitter_slot]` で引く。
    pub(super) emitter_slots: Vec<u32>,
    pub(super) attenuation_models: Vec<AttenuationModel>,
    pub(super) min_distances: Vec<f32>,
    pub(super) max_distances: Vec<f32>,
    pub(super) rolloff_factors: Vec<f32>,
    /// Phase 3-1: `AttenuationModel::Custom` のときに参照する curve registry の slot index。
    /// `CURVE_INDEX_NONE` (= u32::MAX) のとき未指定 (Custom 指定時はゲイン 0 にフォールバック)。
    /// 他のモデルでは無視される。
    pub(super) curve_indices: Vec<u32>,
    pub(super) spatial_enabled: Vec<bool>,

    /// SP-10: ソースごとの Doppler 効果係数 `[0.0, 1.0]`（Unity `AudioSource.dopplerLevel` 互換）。
    /// 0.0 で Doppler 無効、1.0 で完全適用。中間値は速度成分を線形スケール。
    pub(super) doppler_levels: Vec<f32>,

    /// 事前計算済み L チャンネルゲイン（`SpatialSystem::compute_gains()` が書き込む）。
    pub left_gains: Vec<f32>,
    /// 事前計算済み R チャンネルゲイン（`SpatialSystem::compute_gains()` が書き込む）。
    pub right_gains: Vec<f32>,
    /// 事前計算済みピッチ倍率 = Doppler × エミッターの pitch（`SpatialSystem::compute_gains()` が書き込む）。
    /// `SourceMixingSystem` 側で `pitch * doppler_pitches[i]` を再生レートに反映する。
    /// `spatial_enabled = false` または `doppler_level = 0.0` の場合は Doppler 分が `1.0`。
    pub doppler_pitches: Vec<f32>,

    /// コーン / 内蔵 LPF を使うボイスだけの列。
    pub(super) filtered: FilteredVoiceWorld,
    /// ゲームパラメータのつなぎを持つボイスだけの列 (最初の値を登録するまで無い)。
    pub(super) params: ParamSink,

    /// リスナー（シングルトン）。
    pub listener: ListenerState,

    /// SP-10: 媒質中の音速（m/s）。既定値 343.0（Unity 互換）。
    pub sound_speed: f32,
}

/// 既定音速（m/s, 空気中・常温）。Unity `AudioSettings.speedOfSound` のデフォルトと一致。
pub const DEFAULT_SOUND_SPEED: f32 = 343.0;

impl Default for SpatialWorld {
    fn default() -> Self {
        Self::with_capacity(crate::source::DEFAULT_MAX_SOURCES)
    }
}

impl SpatialWorld {
    #[cfg(test)]
    pub fn new() -> Self {
        Self::with_capacity(crate::source::DEFAULT_MAX_SOURCES)
    }

    pub fn with_capacity(max_sources: usize) -> Self {
        Self::with_filtered(
            max_sources,
            crate::config::DEFAULT_MAX_FILTERED_VOICES,
            48_000.0,
        )
    }

    /// コーン / 内蔵 LPF を使えるボイスの数と、LPF の係数に使うデバイスのレートも指定する。
    pub(crate) fn with_filtered(max_sources: usize, max_filtered: usize, sample_rate: f32) -> Self {
        Self {
            emitter_slots: Vec::with_capacity(max_sources),
            attenuation_models: Vec::with_capacity(max_sources),
            min_distances: Vec::with_capacity(max_sources),
            max_distances: Vec::with_capacity(max_sources),
            rolloff_factors: Vec::with_capacity(max_sources),
            curve_indices: Vec::with_capacity(max_sources),
            spatial_enabled: Vec::with_capacity(max_sources),
            doppler_levels: Vec::with_capacity(max_sources),
            left_gains: Vec::with_capacity(max_sources),
            right_gains: Vec::with_capacity(max_sources),
            doppler_pitches: Vec::with_capacity(max_sources),
            filtered: FilteredVoiceWorld::new(max_sources, max_filtered, sample_rate),
            params: param_channel().1,
            listener: ListenerState::default(),
            sound_speed: DEFAULT_SOUND_SPEED,
        }
    }

    /// SoA 全フィールドが確保しているヒープ実バイト数 (`memory_stats` walker 用)。
    pub(crate) fn memory_bytes(&self) -> usize {
        use crate::memory::vec_cap_bytes;
        vec_cap_bytes(&self.emitter_slots)
            + vec_cap_bytes(&self.attenuation_models)
            + vec_cap_bytes(&self.min_distances)
            + vec_cap_bytes(&self.max_distances)
            + vec_cap_bytes(&self.rolloff_factors)
            + vec_cap_bytes(&self.curve_indices)
            + vec_cap_bytes(&self.spatial_enabled)
            + vec_cap_bytes(&self.doppler_levels)
            + vec_cap_bytes(&self.left_gains)
            + vec_cap_bytes(&self.right_gains)
            + vec_cap_bytes(&self.doppler_pitches)
            + self.filtered.memory_bytes()
    }

    /// 現在保持している spatial エントリ数 (= `SourceWorld::len()` と一致)。
    #[must_use]
    pub fn len(&self) -> usize {
        self.emitter_slots.len()
    }

    /// `len() == 0` を返す (clippy::len_without_is_empty 対策)。
    #[must_use]
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.emitter_slots.is_empty()
    }

    /// `SourceWorld` がソースをスポーンしたタイミングで呼び出す。
    /// デフォルト値でエントリを末尾に追加する。`spatial_enabled = false` がデフォルトなので
    /// 既存の 2D ソースには影響しない。エミッターはグローバル (スロット 0) になる。
    pub fn push_defaults(&mut self) {
        self.emitter_slots.push(crate::emitter::GLOBAL_EMITTER_SLOT);
        self.attenuation_models
            .push(AttenuationModel::InverseDistance);
        self.min_distances.push(1.0);
        self.max_distances.push(500.0);
        self.rolloff_factors.push(1.0);
        self.curve_indices.push(super::CURVE_INDEX_NONE);
        self.spatial_enabled.push(false);
        self.doppler_levels.push(1.0);
        self.left_gains.push(0.0);
        self.right_gains.push(0.0);
        self.doppler_pitches.push(1.0);
        self.filtered.push_voice();
    }

    /// `SourceWorld` がデスポーンしたタイミングで呼び出す（swap-remove）。
    pub fn swap_remove(&mut self, dense_index: usize) {
        if dense_index >= self.emitter_slots.len() {
            return;
        }
        self.emitter_slots.swap_remove(dense_index);
        self.attenuation_models.swap_remove(dense_index);
        self.min_distances.swap_remove(dense_index);
        self.max_distances.swap_remove(dense_index);
        self.rolloff_factors.swap_remove(dense_index);
        self.curve_indices.swap_remove(dense_index);
        self.spatial_enabled.swap_remove(dense_index);
        self.doppler_levels.swap_remove(dense_index);
        self.left_gains.swap_remove(dense_index);
        self.right_gains.swap_remove(dense_index);
        self.doppler_pitches.swap_remove(dense_index);
        self.filtered.swap_remove_voice(dense_index);
        if let Some(p) = self.params.installed() {
            p.swap_remove_voice(dense_index, self.emitter_slots.len());
        }
    }

    // ── 空間コンポーネント setter ──

    /// 距離減衰パラメータを設定する（密配列インデックスで指定）。
    /// `model = Custom` の場合 `rolloff` は無視され、`set_curve_index` で別途指定した
    /// curve registry slot からゲインを読む。
    pub fn set_params(
        &mut self,
        dense_index: usize,
        model: AttenuationModel,
        min_distance: f32,
        max_distance: f32,
        rolloff: f32,
    ) {
        self.attenuation_models[dense_index] = model;
        self.min_distances[dense_index] = min_distance;
        self.max_distances[dense_index] = max_distance;
        self.rolloff_factors[dense_index] = rolloff;
    }

    /// Phase 3-1: Custom Attenuation Curve を参照する curve registry slot index を設定する。
    /// `super::CURVE_INDEX_NONE` で「未指定」(Custom 指定時はゲイン 0 にフォールバック)。
    pub fn set_curve_index(&mut self, dense_index: usize, curve_index: u32) {
        self.curve_indices[dense_index] = curve_index;
    }

    /// 空間演算の有効/無効を設定する（密配列インデックスで指定）。
    pub fn set_enabled(&mut self, dense_index: usize, enabled: bool) {
        self.spatial_enabled[dense_index] = enabled;
    }

    /// コーンを設定する (`None` で外す)。上限を超えたボイスには付かない (音は鳴る)。
    pub(crate) fn set_cone(&mut self, dense_index: usize, cone: Option<ConeDef>) {
        self.filtered.set(dense_index, cone);
    }

    /// 上限を超えてコーンを付けられなかった回数。読むと 0 に戻る。
    pub(crate) fn take_cone_overflow(&mut self) -> u32 {
        self.filtered.take_overflow()
    }

    /// ボイスにかける内蔵 LPF (コーンもこもりのカーブも効かないボイスは `None`)。
    #[inline]
    pub(crate) fn voice_lpf(
        &mut self,
        dense_index: usize,
        src_channels: usize,
    ) -> Option<VoiceLpf<'_>> {
        if !self.spatial_enabled[dense_index] && !self.filtered.has_param_lpf(dense_index) {
            return None;
        }
        self.filtered.lpf(dense_index, src_channels)
    }

    /// まとめて処理したあとの、内蔵 LPF の状態を戻す。
    #[inline]
    pub(crate) fn store_voice_lpf(&mut self, dense_index: usize, state: f32) {
        self.filtered.store_lpf(dense_index, state);
    }

    /// 鳴らさなかったボイスの内蔵 LPF を、最初の状態に戻す。
    #[inline]
    pub(crate) fn reset_voice_lpf(&mut self, dense_index: usize) {
        self.filtered.reset_lpf(dense_index);
    }

    /// コーンを使っているボイスの数。
    #[cfg(test)]
    pub(crate) fn cone_count(&self) -> usize {
        self.filtered.len()
    }

    // ── ゲームパラメータ ──

    pub(crate) fn set_param_sink(&mut self, sink: ParamSink) {
        self.params = sink;
    }

    pub(crate) fn param_command(&mut self, cmd: ParamCommand) {
        if let Some(p) = self.params.world_mut() {
            p.command(cmd, &self.emitter_slots);
        }
    }

    /// ボイスにつなぎを付ける。コーンの設定 (`set_cone`) の後に呼ぶ。
    pub(crate) fn attach_params(&mut self, dense_index: usize, links: &ParamLinks) {
        let Some(p) = self.params.world_mut() else {
            return;
        };
        if p.attach_voice(dense_index, self.emitter_slots[dense_index], links)
            && p.has_low_pass(links)
            && !self.filtered.enable_param_lpf(dense_index)
        {
            p.count_overflow();
        }
    }

    pub(crate) fn detach_params(&mut self, dense_index: usize) {
        if let Some(p) = self.params.installed() {
            p.detach_voice(dense_index);
        }
    }

    pub(crate) fn params_mut(&mut self) -> Option<&mut crate::param::ParamWorld> {
        self.params.installed()
    }

    pub(crate) fn update_param_values(&mut self, frames: u64) {
        if let Some(p) = self.params.installed() {
            p.update_values(frames, &self.emitter_slots);
        }
    }

    /// ボイスが属するエミッターのスロットを設定する。
    pub(crate) fn set_emitter_slot(&mut self, dense_index: usize, slot: u32) {
        self.emitter_slots[dense_index] = slot;
    }

    /// dense 配列のエミッタースロット (ライフサイクル・プロファイラで使用)。
    #[inline]
    #[must_use]
    pub(crate) fn emitter_slots(&self) -> &[u32] {
        &self.emitter_slots
    }

    /// dense 配列の 3D 有効フラグスライス (プロファイラ publish で使用)。
    #[inline]
    #[must_use]
    pub fn spatial_enableds(&self) -> &[bool] {
        &self.spatial_enabled
    }

    /// SP-10: ソースの Doppler レベル `[0.0, 1.0]` を設定する。
    /// 値域外は内部でクランプされる。
    pub fn set_doppler_level(&mut self, dense_index: usize, level: f32) {
        self.doppler_levels[dense_index] = level.clamp(0.0, 1.0);
    }

    /// SP-10: 媒質中の音速 (m/s) を設定する。0 以下の値は無視される。
    pub fn set_sound_speed(&mut self, speed: f32) {
        if speed > 0.0 {
            self.sound_speed = speed;
        }
    }
}
