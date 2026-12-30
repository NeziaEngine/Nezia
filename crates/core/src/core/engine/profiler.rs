//! ランタイムプロファイラのフレーム publish (M3 可視化基盤)。
//!
//! サウンドスレッドが各コールバック末尾で [`ProfilerFrame`] を triple buffer に
//! publish し、メインスレッド (Editor の可視化ウィンドウ等) が任意頻度で読む。
//! `source_state_cache` と同じ「サウンドスレッド所有の状態を newest-wins で
//! 同期する」パターン (threading.md) を可視化向けに拡張したもの。
//!
//! ガードレール:
//! - publish は `enabled` フラグ (AtomicBool) で丸ごとゲートする。プロファイラ
//!   OFF のとき、サウンドスレッドの追加コストは atomic load 1 回のみ。
//! - triple buffer は **初回 enable 時にメインスレッドで確保** し (遅延確保)、
//!   容量 1 の SPSC リングでサウンドスレッドへ引き渡す。プロファイラを一度も
//!   使わないゲームではフレーム領域を確保しない。
//! - 確保後は publish 経路で再確保・解放しない (capacity 済み Vec への clear + push、
//!   disable しても保持し、解放はエンジン破棄時のみ)。

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use ringbuf::HeapRb;
use ringbuf::traits::{Consumer, Producer, Split};

use crate::bus::{BusWorld, MAX_BUSES};
use crate::snapshot::ActiveSnapshot;
use crate::source::{SourceState, SourceWorld};
use crate::spatial::SpatialWorld;

/// バス 1 本のプロファイル (dense 順)。
#[derive(Debug, Clone, Copy, Default)]
pub struct ProfilerBus {
    /// バスの EntityId (index / generation)。
    pub index: u32,
    pub generation: u32,
    /// 現在の線形ゲイン (Snapshot 補間中はその瞬間値)。
    pub gain: f32,
    pub muted: bool,
    /// 親 (出力先) バスの EntityId。マスターバス (ルート) は `parent_index = u32::MAX`。
    /// フロント側はこれでバスツリーを復元する。
    pub parent_index: u32,
    pub parent_generation: u32,
}

/// アクティブソース 1 本のプロファイル。
#[derive(Debug, Clone, Copy, Default)]
pub struct ProfilerSource {
    /// ソースの EntityId (index / generation)。
    pub index: u32,
    pub generation: u32,
    /// 出力先バスの EntityId。
    pub bus_index: u32,
    pub bus_generation: u32,
    /// 再生中バッファのプールスロット index (`BufferId.index`)。
    /// フロント側でロード済みアセットとの対応付け (クリップ名表示) に使う。
    pub buffer_index: u32,
    pub volume: f32,
    pub pitch: f32,
    /// 再生位置 (ソースフレーム、ピッチ換算前)。
    pub sample_offset: f32,
    /// 0 = Stopped / 1 = Playing / 2 = Scheduled / 3 = Pausing (`SourceState` の写像)。
    pub state: u8,
    /// virtualizer によって mix スキップされているか。
    pub is_virtual: bool,
    /// 3D 空間演算が有効か。false のとき `position` は意味を持たない。
    pub spatial: bool,
    /// ワールド座標 (最後に適用された位置更新)。
    pub position: [f32; 3],
    /// このボイスを生んだ Playing のスロット (`PlayingId::index`)。ゲームは Playing しか
    /// 持たないので、行 → 呼び出し元の逆引きに使う (生きている間はスロットが再利用されない)。
    pub playing: u32,
    /// 層つき ADPCM の、足している層の割合 `[Mid, High]` (Audio LOD)。ADPCM を鳴らして
    /// いなければ `None` (LOD が無効のときも)。
    pub layer_gains: Option<[f32; 2]>,
}

/// サウンドスレッドが publish する 1 フレームぶんの一貫スナップショット。
#[derive(Debug)]
pub struct ProfilerFrame {
    /// マスター出力 (soft limiter 後) の callback 内 max |sample|。ch 0 / 1。
    /// モノラルデバイスでは [0] のみ有効。
    pub master_peak: [f32; 2],
    /// Mixer Snapshot フェードの全長 (サンプル)。0 = フェード非進行。
    pub snapshot_fade_total: u64,
    /// Mixer Snapshot フェードの残り (サンプル)。
    pub snapshot_fade_remaining: u64,
    /// 生存バス (dense 順)。
    pub buses: Vec<ProfilerBus>,
    /// 生存ソース (dense 順)。
    pub sources: Vec<ProfilerSource>,
}

/// `Vec::clone` は capacity を引き継がない (len ぶんしか確保しない) ため、
/// derive ではなく capacity を保つ Clone を実装する。`triple_buffer` は初期値を
/// clone して 3 スロットを作るので、これがないと事前確保が無効になり、
/// サウンドスレッドの初回 publish で再確保が起きる。
impl Clone for ProfilerFrame {
    fn clone(&self) -> Self {
        let mut buses = Vec::with_capacity(self.buses.capacity());
        buses.extend_from_slice(&self.buses);
        let mut sources = Vec::with_capacity(self.sources.capacity());
        sources.extend_from_slice(&self.sources);
        Self {
            master_peak: self.master_peak,
            snapshot_fade_total: self.snapshot_fade_total,
            snapshot_fade_remaining: self.snapshot_fade_remaining,
            buses,
            sources,
        }
    }
}

impl ProfilerFrame {
    /// 容量 0 の空フレーム (ヒープ確保なし)。未確保時の読み口として返す。
    fn empty() -> Self {
        Self {
            master_peak: [0.0; 2],
            snapshot_fade_total: 0,
            snapshot_fade_remaining: 0,
            buses: Vec::new(),
            sources: Vec::new(),
        }
    }

    fn with_capacity(max_sources: usize) -> Self {
        Self {
            master_peak: [0.0; 2],
            snapshot_fade_total: 0,
            snapshot_fade_remaining: 0,
            buses: Vec::with_capacity(MAX_BUSES),
            sources: Vec::with_capacity(max_sources),
        }
    }
}

pub(crate) type ProfilerFrameIn = triple_buffer::Input<ProfilerFrame>;
pub(crate) type ProfilerFrameOut = triple_buffer::Output<ProfilerFrame>;

/// プロファイラの有効フラグ (メインスレッドが書き、サウンドスレッドが読む)。
pub(crate) type ProfilerEnabled = Arc<AtomicBool>;

/// プロファイラ用 triple buffer を初期化する。
/// 全 3 スロットに `MAX_BUSES` / `max_sources` ぶんの capacity を確保しておき、
/// サウンドスレッドの `clear + push` で再確保が起きないようにする。
pub(crate) fn build_profiler_buffer(max_sources: usize) -> (ProfilerFrameIn, ProfilerFrameOut) {
    let initial = ProfilerFrame::with_capacity(max_sources);
    triple_buffer::triple_buffer(&initial)
}

/// プロファイラ triple buffer 1 組 (3 スロット) が確保するヒープバイト数。
#[must_use]
pub(crate) fn profiler_buffer_bytes(max_sources: usize) -> u64 {
    let per_slot = MAX_BUSES * std::mem::size_of::<ProfilerBus>()
        + max_sources * std::mem::size_of::<ProfilerSource>();
    (3 * per_slot) as u64
}

/// メインスレッド側のプロファイラ状態 (遅延確保の主体)。
pub(crate) struct ProfilerHost {
    /// 確保した `ProfilerFrameIn` をサウンドスレッドへ渡す容量 1 のリング。
    install_tx: ringbuf::HeapProd<ProfilerFrameIn>,
    /// 確保済みなら読み口。未確保の間は `None`。
    output: Option<ProfilerFrameOut>,
    /// 未確保時に返す空フレーム (容量 0)。
    empty: ProfilerFrame,
    max_sources: usize,
}

impl ProfilerHost {
    /// 未確保なら triple buffer を確保してサウンドスレッドへ送る。2 回目以降は no-op。
    pub(crate) fn ensure_allocated(&mut self) {
        if self.output.is_some() {
            return;
        }
        let (input, output) = build_profiler_buffer(self.max_sources);
        // 容量 1 のリングへの送信は 1 度きりなので失敗しない。万一失敗しても
        // input はここで (メインスレッド上で) 破棄され、未確保のまま扱う。
        if self.install_tx.try_push(input).is_ok() {
            self.output = Some(output);
        }
    }

    /// 最新フレーム (newest-wins)。未確保なら空フレームを返す。
    pub(crate) fn read(&mut self) -> &ProfilerFrame {
        match self.output.as_mut() {
            Some(output) => output.read(),
            None => &self.empty,
        }
    }

    /// 直近の `read()` で取り込んだフレーム (取り込みはしない)。未確保なら空フレーム。
    pub(crate) fn current(&self) -> &ProfilerFrame {
        match self.output.as_ref() {
            Some(output) => output.peek_output_buffer(),
            None => &self.empty,
        }
    }

    /// 確保済みのフレーム領域 (バイト)。未確保なら 0。
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> u64 {
        if self.output.is_some() {
            profiler_buffer_bytes(self.max_sources)
        } else {
            0
        }
    }
}

/// サウンドスレッド側のプロファイラ状態。
pub(crate) struct ProfilerSink {
    install_rx: ringbuf::HeapCons<ProfilerFrameIn>,
    input: Option<ProfilerFrameIn>,
}

impl ProfilerSink {
    /// publish 先を返す。未受領ならリングから取り出す (move のみで alloc/free なし)。
    /// メイン側の確保がまだ届いていなければ `None` (その callback は publish しない)。
    pub(crate) fn input_mut(&mut self) -> Option<&mut ProfilerFrameIn> {
        if self.input.is_none() {
            self.input = self.install_rx.try_pop();
        }
        self.input.as_mut()
    }
}

/// 遅延確保用のメイン/サウンド両側ハンドルを作る。フレーム領域はまだ確保しない。
pub(crate) fn build_profiler_channel(max_sources: usize) -> (ProfilerHost, ProfilerSink) {
    let (install_tx, install_rx) = HeapRb::<ProfilerFrameIn>::new(1).split();
    (
        ProfilerHost {
            install_tx,
            output: None,
            empty: ProfilerFrame::empty(),
            max_sources,
        },
        ProfilerSink {
            install_rx,
            input: None,
        },
    )
}

/// サウンドスレッド: 現在の状態を 1 フレームに詰めて publish する。
///
/// 呼び出し側 (audio_thread) が `enabled` を確認してから呼ぶこと。
/// alloc なし (capacity 済み Vec への clear + push のみ)。
#[allow(clippy::too_many_arguments)]
pub(crate) fn publish_profiler_frame(
    input: &mut ProfilerFrameIn,
    master_data: &[f32],
    channels: usize,
    bus_world: &BusWorld,
    source_world: &SourceWorld,
    spatial_world: &SpatialWorld,
    emitter_shared: &crate::emitter::EmitterShared,
    active_snapshot: &ActiveSnapshot,
) {
    let frame = input.input_buffer_mut();

    // ── master peak (soft limiter 後の callback 内 max |sample|) ──
    let mut peak = [0.0f32; 2];
    if channels >= 2 {
        for pair in master_data.chunks_exact(2) {
            let l = pair[0].abs();
            let r = pair[1].abs();
            if l > peak[0] {
                peak[0] = l;
            }
            if r > peak[1] {
                peak[1] = r;
            }
        }
    } else {
        for &s in master_data {
            let v = s.abs();
            if v > peak[0] {
                peak[0] = v;
            }
        }
        peak[1] = peak[0];
    }
    frame.master_peak = peak;

    // ── Mixer Snapshot フェード進行 ──
    frame.snapshot_fade_total = active_snapshot.fade_total_samples;
    frame.snapshot_fade_remaining = active_snapshot.fade_remaining_samples;

    // ── バス (dense 順) ──
    frame.buses.clear();
    let gains = bus_world.gains();
    let muteds = bus_world.muteds();
    let parents = bus_world.output_bus_denses();
    let master = bus_world.master_entity();
    for dense in 0..bus_world.len() {
        let Some(id) = bus_world.entity_at_dense(dense) else {
            continue;
        };
        // マスターは自己参照 (dense 0) を持つので、ルートとして u32::MAX を返す。
        let (parent_index, parent_generation) = if id == master {
            (u32::MAX, 0)
        } else {
            bus_world
                .entity_at_dense(parents[dense] as usize)
                .map(|b| (b.index, b.generation))
                .unwrap_or((u32::MAX, 0))
        };
        frame.buses.push(ProfilerBus {
            index: id.index,
            generation: id.generation,
            gain: gains[dense],
            muted: muteds[dense],
            parent_index,
            parent_generation,
        });
    }

    // ── ソース (dense 順) ──
    frame.sources.clear();
    let vols = source_world.vols();
    let pitches = source_world.pitches();
    let states = source_world.states();
    let virtuals = source_world.is_virtuals();
    let buses = source_world.output_buses();
    let offsets = source_world.sample_offsets();
    let buffer_indices = source_world.audio_buffer_indices();
    // SpatialWorld は SourceWorld と dense index を共有する (同時に push / swap_remove)。
    // 位置はボイスではなくエミッターが持つので、ボイスのエミッタースロットから引く。
    let emitter_slots = spatial_world.emitter_slots();
    let spatial_enableds = spatial_world.spatial_enableds();
    let playings = source_world.playings();
    let lods = source_world.lods();
    for dense in 0..source_world.len() {
        // Sequence は今の子の行だけを載せる。
        if source_world.sequence_at(dense).is_hidden() {
            continue;
        }
        let Some(id) = source_world.entity_at_dense(dense) else {
            continue;
        };
        let (bus_index, bus_generation) = bus_world
            .entity_at_dense(buses[dense] as usize)
            .map(|b| (b.index, b.generation))
            .unwrap_or((u32::MAX, 0));
        frame.sources.push(ProfilerSource {
            index: id.index,
            generation: id.generation,
            bus_index,
            bus_generation,
            buffer_index: buffer_indices[dense],
            volume: vols[dense],
            pitch: pitches[dense],
            sample_offset: offsets[dense] as f32,
            state: match states[dense] {
                SourceState::Stopped | SourceState::Finished => 0,
                SourceState::Playing => 1,
                SourceState::Scheduled => 2,
                SourceState::Pausing => 3,
            },
            is_virtual: virtuals[dense],
            spatial: spatial_enableds.get(dense).copied().unwrap_or(false),
            position: emitter_slots
                .get(dense)
                .map_or([0.0; 3], |&slot| emitter_shared.position(slot)),
            playing: playings[dense],
            layer_gains: lods[dense].gains(),
        });
    }

    input.publish();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lazy_allocation_hands_buffer_to_sink_once() {
        let (mut host, mut sink) = build_profiler_channel(4);
        // 未確保: 何も確保されず、サウンドスレッド側も publish 先を持たない。
        assert_eq!(host.allocated_bytes(), 0);
        assert!(sink.input_mut().is_none());
        assert!(host.read().buses.is_empty());
        assert_eq!(host.read().sources.capacity(), 0);

        host.ensure_allocated();
        assert_eq!(host.allocated_bytes(), profiler_buffer_bytes(4));
        // 2 回目は no-op (再確保しない)。
        host.ensure_allocated();

        let bus_world = BusWorld::new();
        let source_world = SourceWorld::new();
        let spatial_world = SpatialWorld::new();
        let emitters = crate::emitter::EmitterShared::new(4);
        let active = ActiveSnapshot::with_capacity(4);
        let input = sink.input_mut().expect("installed after ensure_allocated");
        publish_profiler_frame(
            input,
            &[0.25, -0.5],
            2,
            &bus_world,
            &source_world,
            &spatial_world,
            &emitters,
            &active,
        );
        let frame = host.read();
        assert_eq!(frame.master_peak, [0.25, 0.5]);
        assert_eq!(frame.buses.len(), 1);
        // 3 スロットすべてが事前確保の capacity を持つ (Clone が capacity を保つ)。
        assert!(frame.sources.capacity() >= 4);
        assert!(frame.buses.capacity() >= MAX_BUSES);
    }

    #[test]
    fn build_profiler_buffer_preallocates_every_slot() {
        let (mut input, mut output) = build_profiler_buffer(8);
        assert!(input.input_buffer_mut().sources.capacity() >= 8);
        assert!(input.input_buffer_mut().buses.capacity() >= MAX_BUSES);
        // publish で input/back を入れ替え、3 スロット目も確認する。
        input.publish();
        assert!(output.read().sources.capacity() >= 8);
        assert!(input.input_buffer_mut().sources.capacity() >= 8);
        assert!(output.output_buffer_mut().buses.capacity() >= MAX_BUSES);
    }

    #[test]
    fn peak_computed_from_interleaved_stereo() {
        let (mut input, mut output) = build_profiler_buffer(4);
        let bus_world = BusWorld::new();
        let source_world = SourceWorld::new();
        let spatial_world = SpatialWorld::new();
        let emitters = crate::emitter::EmitterShared::new(4);
        let active = ActiveSnapshot::with_capacity(4);
        // L=0.5 / R=-0.9 が最大になるインターリーブ列。
        let data = [0.1, -0.2, 0.5, -0.9, -0.3, 0.4];
        publish_profiler_frame(
            &mut input,
            &data,
            2,
            &bus_world,
            &source_world,
            &spatial_world,
            &emitters,
            &active,
        );
        let frame = output.read();
        assert_eq!(frame.master_peak, [0.5, 0.9]);
        // BusWorld::new() は Master 1 本を持つ。
        assert_eq!(frame.buses.len(), 1);
        // マスターはルートなので親を持たない。
        assert_eq!(frame.buses[0].parent_index, u32::MAX);
        assert!(frame.sources.is_empty());
        assert_eq!(frame.snapshot_fade_total, 0);
    }

    #[test]
    fn bus_tree_and_source_position_published() {
        use crate::bus::BusComponent;
        use crate::source::SourceComponent;

        let (mut input, mut output) = build_profiler_buffer(4);
        let mut bus_world = BusWorld::new();
        let master = bus_world.master_entity();
        // Master ← Sfx ← Footsteps の 3 段ツリー。
        let sfx = bus_world
            .spawn(BusComponent {
                gain: 1.0,
                output_bus_dense: 0,
            })
            .expect("spawn sfx");
        let sfx_dense = bus_world.resolve(sfx).expect("resolve sfx") as u32;
        let footsteps = bus_world
            .spawn(BusComponent {
                gain: 0.5,
                output_bus_dense: sfx_dense,
            })
            .expect("spawn footsteps");

        let mut source_world = SourceWorld::new();
        let mut spatial_world = SpatialWorld::new();
        source_world
            .spawn(SourceComponent::default())
            .expect("spawn source");
        spatial_world.push_defaults();
        spatial_world.set_enabled(0, true);
        spatial_world.set_emitter_slot(0, 2);

        let emitters = crate::emitter::EmitterShared::new(4);
        emitters.set_vec(2, crate::emitter::Field::PosX, [1.0, 2.0, -3.0]);
        let active = ActiveSnapshot::with_capacity(4);
        publish_profiler_frame(
            &mut input,
            &[0.0; 4],
            2,
            &bus_world,
            &source_world,
            &spatial_world,
            &emitters,
            &active,
        );
        let frame = output.read();

        let find = |id: crate::entity::EntityId| {
            frame
                .buses
                .iter()
                .find(|b| b.index == id.index && b.generation == id.generation)
                .copied()
                .expect("bus in frame")
        };
        assert_eq!(find(master).parent_index, u32::MAX);
        let sfx_p = find(sfx);
        assert_eq!(
            (sfx_p.parent_index, sfx_p.parent_generation),
            (master.index, master.generation)
        );
        let fs_p = find(footsteps);
        assert_eq!(
            (fs_p.parent_index, fs_p.parent_generation),
            (sfx.index, sfx.generation)
        );

        assert_eq!(frame.sources.len(), 1);
        assert!(frame.sources[0].spatial);
        assert_eq!(frame.sources[0].position, [1.0, 2.0, -3.0]);
    }
}
