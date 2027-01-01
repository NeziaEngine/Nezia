#[cfg(test)]
mod adpcm_tests;
mod audio_thread;
mod buffer_api;
mod buffer_reader;
mod bus_api;
#[cfg(test)]
mod bus_destroy_tests;
mod capture_api;
#[cfg(test)]
mod cone_tests;
mod control;
mod dictionary_api;
mod direct_api;
#[cfg(test)]
mod direct_tests;
mod effect_alloc;
mod effect_api;
#[cfg(test)]
mod effect_limit_tests;
mod emitter_api;
mod event_api;
mod handle;
#[cfg(test)]
mod listener_tests;
mod live_params;
mod metrics_api;
mod notification_dispatch;
mod param_api;
#[cfg(test)]
mod param_tests;
mod playing_api;
mod profiler;
mod profiler_api;
#[cfg(test)]
mod ramp_tests;
#[cfg(test)]
mod rt_alloc_tests;
mod send_alloc;
mod send_api;
#[cfg(test)]
mod sequence_tests;
mod slot_allocator;
mod snapshot_api;
mod sound_object_api;
mod source_api;
mod source_state_cache;
mod spatial_api;
mod switch_api;
#[cfg(test)]
mod voice_batch_tests;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use arc_swap::ArcSwap;
use cpal::Stream;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use ringbuf::{HeapRb, traits::Split};

use crate::audio::AudioBuffer;
use crate::buffer_pool::AudioBufferPool;
use crate::bus::BusWorld;
use crate::capture::{CaptureHost, CaptureShared};
use crate::command::Command;
use crate::config::{EngineConfig, MemoryBudget};
use crate::core::bus_routing::BusRoutingMirror;
use crate::effect::{EffectWorld, EffectWorlds};
use crate::emitter::{
    EmitterAllocator, EmitterReleaseState, EmitterResults, EmitterShared, EmitterWorld,
};
use crate::metrics::EngineMetrics;
use crate::notification::{NOTIFICATION_RING_CAPACITY, Notification, VoiceEndState};
use crate::snapshot::{Snapshot, SnapshotRegistry};
use crate::source::SourceWorld;
use crate::spatial::{AttenuationCurve, CurveRegistry, ListenerState, SpatialWorld};

use audio_thread::AudioThread;
use effect_alloc::EffectIdAllocator;
pub(crate) use live_params::SourceLiveParams;
pub use profiler::{ProfilerBus, ProfilerFrame, ProfilerSource};
use send_alloc::SendIdAllocator;
use slot_allocator::SourceSlotAllocator;
pub(crate) use source_state_cache::SourceSnapshot;
use source_state_cache::{SourceStateCache, build_source_snapshots_buffer};

pub use buffer_reader::BufferReader;
pub use handle::{ProfilerFrameGuard, SoundEngine};
pub use snapshot_api::SnapshotBuilder;

/// コマンドリングバッファの容量。
pub(super) const COMMAND_RING_CAPACITY: usize = 128;

/// マスター出力キャプチャリングの容量 (秒)。device_sample_rate * device_channels * この値を
/// インターリーブサンプル数として確保する。1.0 秒分あれば、Unity Recorder のメインスレッド
/// drain ジッタ (フレーム落ちを含めて 〜500ms) を吸収できる余裕がある。
pub(super) const CAPTURE_RING_SECONDS: f32 = 1.0;

/// エンジンの中身 (制御側)。公開ハンドル [`SoundEngine`](crate::SoundEngine) が `Mutex` で包み、
/// 同期モードではゲームスレッドが、非同期モードでは制御スレッドも呼ぶ。
///
/// API は責務ごとに以下のサブモジュールへ分離されている:
/// - [`buffer_api`] — バッファのロード・アンロード
/// - [`source_api`] — Source の再生・ライブ制御
/// - [`spatial_api`] — リスナー / 3D 位置情報の publish
/// - [`bus_api`] — バスの生成・削除・ルーティング
/// - [`effect_api`] — DSP エフェクトの spawn / param
/// - [`send_api`] — Send / Sidechain ルーティング
/// - [`snapshot_api`] — Mixer Snapshot
/// - [`container_api`] — Container (Random / Switch / Sequence)
/// - [`capture_api`] — マスター出力キャプチャと出力フォーマット
/// - [`metrics_api`] — ベンチマーク用メトリクスの読み出し
/// - [`playing_api`] — Playing 単位の制御 (音量・ピッチ・位置・一時停止・3D・Send・状態の取得)
/// - [`dictionary_api`] — 名前 (論理 ID) の登録・`post_event_by_name`
/// - [`switch_api`] — Switch Group の登録と値の設定
/// - [`param_api`] — ゲームパラメータの登録と値の設定
/// - [`event_api`] — Event の登録・`post_event`・`stop_playing`
/// - [`direct_api`] — 停止・一時停止の直接経路 (エミッター / Playing) と順序柵
/// - [`control`] — フレーム単位コマンドバッファと制御側の解決 (`update()`)
/// - [`notification_dispatch`] — `poll_notifications()` での通知の取り出し
pub(crate) struct EngineCore {
    /// コマンドリングバッファのプロデューサ側（制御側だけが送る: `control.rs`）。
    pub(super) command_producer: ringbuf::HeapProd<Command>,
    /// フレーム単位コマンドバッファ (ゲーム側が積み、`update()` が解決する) と、
    /// リングへ送り切れなかったコマンドの持ち越し。
    pub(super) control: control::ControlQueue,
    /// 低頻度通知の小リングのコンシューマ側（メインスレッドが所有）。
    pub(super) notification_consumer: ringbuf::HeapCons<Notification>,
    /// ボイス終了の共有状態 (終了ビットセット + 理由)。サウンドスレッドが書く。
    pub(super) end_state: Arc<VoiceEndState>,
    /// Source 起点 Send を持つボイスのビットセット (スロット index)。ボイス終了時の
    /// Send 解放を、持っているボイスだけに絞るために使う。
    pub(super) source_has_sends: Vec<u64>,
    /// 最後に設定されたリスナー。triple buffer の書き込み先には古い値が入っているので、
    /// 一部だけを変えるときも、ここから全体を書く。
    pub(super) listener: ListenerState,
    /// リスナー姿勢の triple buffer 入力側（newest-wins, alloc 無し）。
    pub(super) listener_input: triple_buffer::Input<ListenerState>,
    /// エミッターの発行・回収 (メインスレッド)。
    pub(super) emitters: EmitterAllocator,
    /// エミッターの姿勢 (atomic SoA)。メインが書き、サウンドスレッドが pass 1 で読む。
    pub(super) emitter_shared: Arc<EmitterShared>,
    /// destroy したエミッターのボイスが尽きたことの通知 (サウンドスレッドが立てる)。
    pub(super) emitter_release: Arc<EmitterReleaseState>,
    /// AudioBuffer のスロット管理。
    pub(super) buffer_pool: AudioBufferPool,
    /// Phase 3-1: Custom Attenuation Curve のレジストリ。
    pub(super) curve_registry: CurveRegistry,
    /// Phase 3-2: Mixer Snapshot のレジストリ。
    pub(super) snapshot_registry: SnapshotRegistry,
    /// デバイスのサンプルレート (`apply_snapshot` の fade 秒 → サンプル換算で使用)。
    pub(super) device_sample_rate: f32,
    /// バスルーティングのメインスレッドミラー（ループ検出・トポロジカルソート用）。
    pub(super) bus_routing: BusRoutingMirror,
    /// 3D ソース用 EntityId のスロット管理（再利用付き、上限 MAX_SOURCES）。
    pub(super) source_slots: SourceSlotAllocator,
    /// 同時に再生している Sequence (Continuous) のスロット。
    pub(super) sequence_slots: crate::sequence::SequenceSlots,
    /// DSP エフェクト用 EntityId のスロット管理（再利用付き、上限 MAX_EFFECTS）。
    pub(super) effect_slots: EffectIdAllocator,
    /// Phase 3-3: Send ハンドル発行。
    pub(super) send_slots: SendIdAllocator,
    /// Source 起点 Send (User-Defined Aux Send) のメインスレッドミラー。
    /// SendId.index → `(SendId, 発行元 Source EntityId)` のマップ。`Event::SourceDespawned`
    /// 受信時に該当 SendId を一括解放するために使う。`MAX_SENDS` で固定確保。
    pub(super) source_sends: Vec<Option<(crate::bus::SendId, crate::entity::EntityId)>>,
    /// サウンドオブジェクト (Clip / Random) の登録簿。Clip 定義はサウンドスレッドと共有。
    pub(super) sound_objects: crate::sound_object::SoundObjectWorld,
    /// Event の定義の登録簿。
    pub(super) events: crate::event::EventWorld,
    /// 名前 (論理 ID) → Event / サウンドオブジェクト。
    pub(super) dictionary: crate::dictionary::SoundDictionary,
    /// Switch Group の値 (全体 + エミッターごとの上書き)。
    pub(super) switches: crate::switch::SwitchWorld,
    /// ゲームパラメータの登録簿 (最初の値を登録するまで確保しない)。
    pub(super) params: crate::param::ParamHost,
    /// 実行中の Event (Playing)。同期モードでは制御スレッドの代わりにメインが更新する。
    pub(super) playings: crate::event::PlayingWorld,
    /// 直接経路 (停止・一時停止) の共有状態。サウンドスレッドと共有。
    pub(super) direct: Arc<crate::direct::DirectPath>,
    /// 順序柵の停止番号。停止 (エミッター / Playing) を呼ぶたびに 1 増やし、再生と
    /// `post_event` のアクションにはその時点の値を刻む (`direct.rs`)。
    pub(super) fence: u32,
    /// メインスレッドで即時に出した通知 (遅延なしの `Notify`)。次の poll で届ける。
    pub(super) pending_notifications: Vec<Notification>,
    /// Playing の実行済み数の読み取り用の作業領域。
    pub(super) playing_done_scratch: Vec<u16>,
    /// バス・Reverb・Compressor の上限 (`EngineConfig`)。
    pub(super) max_buses: usize,
    pub(super) max_reverbs: usize,
    pub(super) max_compressors: usize,
    /// バスに付けたエフェクト → 種別・バス・位置。上限の判定、バス削除時の後始末と、
    /// sidechain Send の DAG エッジ (Compressor の所属バス) に使う。
    pub(super) bus_effects: HashMap<crate::effect::EffectId, effect_api::BusEffect>,
    /// メイン⇄サウンド両スレッドで共有する SoA ライブパラメータ。
    /// `set_source_volume` 等は SPSC コマンドではなくこちらに直接 atomic store する。
    pub(super) live_params: Arc<SourceLiveParams>,
    /// サウンドスレッドが publish する生存ソースのスナップショット出力側。
    /// `poll_notifications()` で update し、`source_state_cache` にコピーされる。
    pub(super) source_snapshots_output: triple_buffer::Output<Vec<SourceSnapshot>>,
    /// M3 可視化: プロファイラの遅延確保状態 (読み口含む) と有効フラグ。
    /// `set_profiling_enabled(&self)` から確保するため Mutex で包む (メインスレッド専用、
    /// サウンドスレッドは触らない)。
    /// 公開ハンドル (`SoundEngine::profiler_frame`) と共有する。
    pub(super) profiler_host: Arc<std::sync::Mutex<profiler::ProfilerHost>>,
    /// 制御側が処理した通知 (ゲーム側が `poll_notifications()` で取り出す)。
    pub(super) outbox: Vec<Notification>,
    /// 通知の購読マスク。サウンドスレッドと共有する。
    pub(super) notify_mask: Arc<crate::notification::NotificationMask>,
    /// 出力デバイスが失われたら cpal のエラーコールバックが立てる。
    pub(super) device_lost: Arc<std::sync::atomic::AtomicBool>,
    /// `DeviceLost` を通知済みか (1 回だけ届ける)。
    pub(super) device_lost_reported: bool,
    /// ボイスの状態 (鳴り始め・仮想化・ループ回数) の共有。サウンドスレッドが書く。
    pub(super) voice_state: Arc<crate::notification::VoiceStateShared>,
    /// 制御側の差分の基準: 鳴り始めを通知済みのボイス、前回の仮想化のビット、
    /// 前回のループ回数 (ループ回数を購読したときに確保)。
    pub(super) voice_tracking: notification_dispatch::VoiceTracking,
    pub(super) profiler_enabled: profiler::ProfilerEnabled,
    /// メインスレッド側の最新スナップショット（SoA）。
    /// `playing_position()` / `batch_playing_positions()` がここを参照する。
    /// SoA レイアウトにより、batch query の hot path（`indices` だけ舐める）で
    /// L1 キャッシュ親和性が高い。
    pub(super) source_state_cache: SourceStateCache,
    /// デバイス出力チャンネル数 (通常 2)。`output_format()` で公開する。
    pub(super) device_channels: u16,
    /// マスター出力キャプチャの enabled フラグ + ドロップ累積。audio thread と共有。
    pub(super) capture_shared: Arc<CaptureShared>,
    /// 録音用リングの遅延確保 (初回 `enable_master_capture()` で確保する)。
    pub(super) capture_host: CaptureHost,
    /// エンジン起動以降の累積処理フレーム数。`dsp_time_samples()` で公開。
    pub(super) dsp_time_frames: Arc<AtomicU64>,
    /// audio thread と共有するベンチマーク用ランタイム計測値。
    pub(super) metrics: Arc<EngineMetrics>,

    /// audio thread に move した World 群が確保している論理ヒープバイト数の静的合算。
    /// 初期化時 (`AudioThread::new` に渡す直前) に計算してキャッシュする。
    /// audio thread 側 World は capacity を増やさない設計なので静的でよい。
    /// `memory_stats()` の breakdown 集計で使う。
    pub(super) audio_thread_static_bytes: u64,
}

/// 録音用リングのサンプル数。
fn capture_ring_samples(sample_rate: f32, channels: usize) -> usize {
    ((sample_rate * CAPTURE_RING_SECONDS) as usize).max(1) * channels.max(1)
}

/// [`EngineConfig::memory_budget`] の中身。式の写しではなく本物を作って数えるので、
/// 構造が変わってもずれない。
pub(crate) fn memory_budget(
    config: &EngineConfig,
    sample_rate: u32,
    channels: u16,
) -> MemoryBudget {
    let channels = usize::from(channels.max(1));
    let (mut core, _audio) = EngineCore::build(config, sample_rate as f32, channels);
    let fixed_bytes = core.memory_stats().breakdown_total();
    core.params.ensure_allocated();
    MemoryBudget {
        fixed_bytes,
        game_param_bytes: core.memory_stats().breakdown_total() - fixed_bytes,
        capture_bytes: (capture_ring_samples(sample_rate as f32, channels)
            * std::mem::size_of::<f32>()) as u64,
        profiler_bytes: profiler::profiler_buffer_bytes(config.max_sources),
    }
}

impl EngineCore {
    /// エンジンの中身を作り、オーディオ再生を開始する。cpal のストリームは別に返す
    /// (`Stream` はスレッドをまたげないので、ゲーム側の `SoundEngine` が持つ)。
    pub(crate) fn with_config(
        config: &EngineConfig,
    ) -> Result<(Self, Stream), Box<dyn std::error::Error>> {
        config.validate()?;
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or("no output device available")?;
        let stream_config = device.default_output_config()?;

        let device_name = device
            .description()
            .map(|d| d.name().to_string())
            .unwrap_or_else(|_| "unknown".to_string());
        println!("Output device: {device_name}");
        println!("Sample rate: {}", stream_config.sample_rate());
        println!("Channels: {}", stream_config.channels());

        let device_sample_rate = stream_config.sample_rate() as f32;
        let device_channels = stream_config.channels() as usize;

        let (core, mut audio_thread) = Self::build(config, device_sample_rate, device_channels);

        let stream = device.build_output_stream(
            &stream_config.into(),
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                audio_thread.process(data);
            },
            {
                let device_lost = Arc::clone(&core.device_lost);
                move |err| {
                    if matches!(err, cpal::StreamError::DeviceNotAvailable) {
                        device_lost.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    eprintln!("stream error: {err}");
                }
            },
            None,
        )?;

        stream.play()?;
        Ok((core, stream))
    }

    /// 制御側とサウンドスレッド側の状態を作ってつなぐ (デバイスには触らない)。
    /// テストは `AudioThread::process` を直接呼んで、時計に頼らず出力を確かめる。
    fn build(
        config: &EngineConfig,
        device_sample_rate: f32,
        device_channels: usize,
    ) -> (Self, AudioThread) {
        let ring = HeapRb::<Command>::new(COMMAND_RING_CAPACITY);
        let (command_producer, command_consumer) = ring.split();

        let notification_ring = HeapRb::<Notification>::new(NOTIFICATION_RING_CAPACITY);
        let (notification_producer, notification_consumer) = notification_ring.split();
        let end_state = Arc::new(VoiceEndState::new(config.max_sources));
        let notify_mask = Arc::new(crate::notification::NotificationMask::new());
        let voice_state = Arc::new(crate::notification::VoiceStateShared::new(
            config.max_sources,
        ));

        let (listener_input, listener_output) =
            triple_buffer::triple_buffer(&ListenerState::default());
        let emitter_shared = Arc::new(EmitterShared::new(config.max_emitters));
        let emitter_release = Arc::new(EmitterReleaseState::new(config.max_emitters));
        let (source_snapshots_input, source_snapshots_output) =
            build_source_snapshots_buffer(config.max_sources);
        let (profiler_host, profiler_sink) = profiler::build_profiler_channel(config.max_sources);
        let profiler_enabled: profiler::ProfilerEnabled =
            Arc::new(std::sync::atomic::AtomicBool::new(false));
        let profiler_enabled_audio = Arc::clone(&profiler_enabled);

        let shared_buffers: Arc<ArcSwap<Vec<Option<Arc<AudioBuffer>>>>> =
            Arc::new(ArcSwap::from_pointee(Vec::new()));
        let shared_buffers_clone = Arc::clone(&shared_buffers);

        // Phase 3-1: Custom Attenuation Curve のレジストリ snapshot を作成。
        let shared_curves: Arc<ArcSwap<Vec<Option<Arc<AttenuationCurve>>>>> =
            Arc::new(ArcSwap::from_pointee(Vec::new()));
        let shared_curves_clone = Arc::clone(&shared_curves);

        // サウンドオブジェクト (Clip) の定義表。メインが書き、サウンドスレッドが読む。
        let (clip_table, clip_reader) = crate::sound_object::ClipTable::new();
        let (chain_table, chain_reader) = crate::sound_object::ChainTable::new();
        let sound_object_reader = crate::sound_object::SoundObjectReader {
            clips: clip_reader,
            chains: chain_reader,
        };

        // Phase 3-2: Mixer Snapshot のレジストリ snapshot を作成。
        let shared_snapshots: Arc<ArcSwap<Vec<Option<Arc<Snapshot>>>>> =
            Arc::new(ArcSwap::from_pointee(Vec::new()));
        let shared_snapshots_clone = Arc::clone(&shared_snapshots);

        let bus_world = BusWorld::with_capacity(config.max_buses);
        let master_bus_id = bus_world.master_entity();

        let source_world = SourceWorld::with_capacity(config.max_sources)
            // Sequence は、次の子を始めたコールバックだけ上限より 1 体多く混ぜる。
            .with_max_mixed(
                config.max_sources.min(
                    config
                        .max_physical_voices
                        .saturating_add(config.max_sequences),
                ),
            );
        let mut spatial_world = SpatialWorld::with_filtered(
            config.max_sources,
            config.max_filtered_voices,
            device_sample_rate,
        );
        let (param_install, param_sink) = crate::param::param_channel();
        spatial_world.set_param_sink(param_sink);
        let effect_world = EffectWorld::new();
        let effect_worlds = EffectWorlds::with_capacity(config.max_reverbs, config.max_compressors);

        let live_params = Arc::new(SourceLiveParams::with_capacity(config.max_sources));
        let live_params_audio = Arc::clone(&live_params);

        // 録音用リングは初回の `enable_master_capture()` まで確保しない。
        let (capture_host, capture_sink) =
            CaptureHost::new(capture_ring_samples(device_sample_rate, device_channels));
        let capture_shared = Arc::new(CaptureShared::new());
        let capture_shared_audio = Arc::clone(&capture_shared);
        let dsp_time_frames = Arc::new(AtomicU64::new(0));
        let dsp_time_frames_audio = Arc::clone(&dsp_time_frames);
        let metrics = Arc::new(EngineMetrics::new());
        let metrics_audio = Arc::clone(&metrics);

        // Audio thread 側 World が確保している静的ヒープを memory_stats() 用に集計しておく。
        // `AudioThread::new` で move される前にこのタイミングでしか観測できない。
        // capacity 増加は audio thread 側で起こさない設計。
        let emitter_world = EmitterWorld::new(config.max_emitters);
        let emitter_results = EmitterResults::new(config.max_emitters);
        let voice_effects = crate::effect::VoiceEffectPool::new();
        let emitter_overrides = crate::emitter::OverrideTable::new(config.max_emitters);
        let timed_actions = crate::event::TimedActionWorld::new();
        let sequence_slots =
            crate::sequence::SequenceSlots::new(config.max_sequences, config.max_sources);
        let sequences =
            crate::sequence::SequenceWorld::new(config.max_sequences, sequence_slots.shared());
        let playings = crate::event::PlayingWorld::new(config.max_playing, config.max_sources);
        let direct = Arc::new(crate::direct::DirectPath::new(
            config.max_emitters,
            config.max_playing,
        ));
        // サウンドスレッドが直接経路のビットを取り出す作業領域 (停止・一時停止 × 2 種類)。
        let direct_scratch_bytes =
            2 * (direct.emitters.words() + direct.playings.words()) * std::mem::size_of::<u64>();
        // ボイスの状態の公開に使う作業領域 (ミキシングの結果 + 鳴り始め・仮想化の語 × 3)。
        let voice_state_scratch_bytes = config.max_sources * std::mem::size_of::<u32>()
            + 3 * voice_state.words() * std::mem::size_of::<u64>();
        let adpcm = crate::source::AdpcmWork::new(crate::source::AudioLod::new(
            config.audio_lod,
            config.audio_lod_noise_db,
            device_sample_rate,
        ));
        let voice_batch = crate::source::VoiceBatch::new();
        let active_snapshot = crate::snapshot::ActiveSnapshot::with_capacity(config.max_buses);
        let audio_thread_static_bytes = (direct_scratch_bytes
            + active_snapshot.memory_bytes()
            + voice_state_scratch_bytes
            + adpcm.memory_bytes()
            + voice_batch.memory_bytes()
            + bus_world.memory_bytes()
            + timed_actions.memory_bytes()
            + sequences.memory_bytes()
            + emitter_overrides.memory_bytes()
            + voice_effects.memory_bytes()
            + source_world.memory_bytes()
            + spatial_world.memory_bytes()
            + effect_world.memory_bytes()
            + effect_worlds.memory_bytes()
            + emitter_world.memory_bytes()
            + emitter_results.memory_bytes()) as u64;

        let audio_thread = AudioThread::new(
            command_consumer,
            notification_producer,
            Arc::clone(&notify_mask),
            Arc::clone(&voice_state),
            Arc::clone(&end_state),
            listener_output,
            emitter_world,
            emitter_results,
            Arc::clone(&emitter_shared),
            Arc::clone(&emitter_release),
            emitter_overrides,
            source_snapshots_input,
            profiler_sink,
            profiler_enabled_audio,
            bus_world,
            source_world,
            spatial_world,
            effect_world,
            effect_worlds,
            voice_effects,
            shared_buffers_clone,
            shared_curves_clone,
            sound_object_reader,
            shared_snapshots_clone,
            active_snapshot,
            live_params_audio,
            master_bus_id,
            device_sample_rate,
            device_channels,
            config.max_physical_voices,
            config.max_sources,
            capture_sink,
            capture_shared_audio,
            dsp_time_frames_audio,
            metrics_audio,
            timed_actions,
            sequences,
            playings.shared(),
            Arc::clone(&direct),
            adpcm,
            voice_batch,
        );

        let core = Self {
            command_producer,
            control: control::ControlQueue::new(),
            notification_consumer,
            end_state,
            source_has_sends: vec![0; config.max_sources.div_ceil(64).max(1)],
            listener: ListenerState::default(),
            listener_input,
            emitters: EmitterAllocator::with_capacity(config.max_emitters),
            emitter_shared,
            emitter_release,
            buffer_pool: AudioBufferPool::new(shared_buffers),
            curve_registry: CurveRegistry::new(shared_curves),
            snapshot_registry: SnapshotRegistry::new(shared_snapshots),
            device_sample_rate,
            bus_routing: BusRoutingMirror::new(master_bus_id),
            source_slots: SourceSlotAllocator::with_capacity(config.max_sources),
            sequence_slots,
            effect_slots: EffectIdAllocator::new(),
            send_slots: SendIdAllocator::new(),
            source_sends: vec![None; crate::bus::MAX_SENDS],
            sound_objects: crate::sound_object::SoundObjectWorld::new(clip_table, chain_table),
            events: crate::event::EventWorld::new(),
            dictionary: crate::dictionary::SoundDictionary::new(),
            switches: crate::switch::SwitchWorld::new(),
            params: crate::param::ParamHost::new(config, device_sample_rate, param_install),
            playing_done_scratch: Vec::with_capacity(config.max_playing),
            playings,
            direct,
            fence: 0,
            pending_notifications: Vec::new(),
            bus_effects: HashMap::new(),
            max_buses: config.max_buses,
            max_reverbs: config.max_reverbs,
            max_compressors: config.max_compressors,
            live_params,
            source_snapshots_output,
            profiler_host: Arc::new(std::sync::Mutex::new(profiler_host)),
            outbox: Vec::with_capacity(256),
            notify_mask,
            device_lost: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            device_lost_reported: false,
            voice_tracking: notification_dispatch::VoiceTracking::new(voice_state.words()),
            voice_state,
            profiler_enabled,
            source_state_cache: SourceStateCache::with_capacity(config.max_sources),
            device_channels: device_channels as u16,
            capture_shared,
            capture_host,
            dsp_time_frames,
            metrics,
            audio_thread_static_bytes,
        };
        (core, audio_thread)
    }
}
