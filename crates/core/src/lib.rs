mod adpcm;
mod audio;
mod buffer_pool;
mod bus;
mod capture;
mod command;
mod config;
mod core;
mod dictionary;
mod direct;
mod effect;
mod emitter;
mod entity;
mod event;
mod limiter;
mod loader;
mod memory;
mod metrics;
mod notification;
mod param;
mod published;
mod ramp;
#[cfg(test)]
mod rt_check;
mod sequence;
mod snapshot;
mod sound_object;
mod source;
mod spatial;
mod streaming;
mod switch;

// ── 公開 API ──────────────────────────────────────────────────────────────────
// 外部クレートが必要とする型だけをここで再エクスポートする。
// 内部モジュール（audio, bus, command, source 等）は公開しない。

pub use core::engine::{ProfilerBus, ProfilerFrame, ProfilerSource};
/// サウンドエンジン本体。
pub use core::engine::{ProfilerFrameGuard, SnapshotBuilder, SoundEngine};

/// エンジン初期化時のキャパシティ設定 (`SoundEngine::with_config` に渡す)。
pub use config::{EngineConfig, MemoryBudget, UpdateMode};

/// 層つき ADPCM (音声データの圧縮保持)。
pub use adpcm::{AdpcmData, AdpcmLayer};

/// メモリ上のバイト列からオーディオメタデータを取得する。
pub use audio::{
    AudioBuffer, AudioMetadata, BufferStorage, I16_TO_F32, LoadOptions, encode_adpcm,
    load_from_memory_with, load_from_pcm_with, load_with, peek_metadata,
};

/// バッファリーダー（任意スレッドから PCM を読める読み取りハンドル）。
pub use core::engine::BufferReader;

/// マスター出力 PCM のキャプチャリーダー (Unity Recorder 等の外部録音向け)。
pub use capture::CaptureReader;

/// ロード済みオーディオバッファへのハンドル。
pub use buffer_pool::BufferId;

/// 非同期ロード。設計は `docs/design/core/async-load.md`。
pub use loader::{LoadFailReason, LoadId, LoadSource};

/// ストリーミング再生オプション (Phase 2-4)。
pub use streaming::StreamingOpts;

/// Mixer Snapshot のハンドル (Phase 3-2)。
pub use snapshot::SnapshotId;

/// Phase 3-3: Send (副ルート) のハンドルとタップ位置。
pub use bus::{SendId, SendPosition};

/// バス・ソースを識別するランタイムハンドル。
pub use entity::EntityId;

/// エンジンからの通知。`SoundEngine::poll_notifications()` で受け取る
/// (設計は `docs/design/core/notification.md`)。
pub use notification::{EndReason, Notification, NotificationKind, PlayFailReason};

/// ベンチマーク / プロファイリング用の DSP CPU 計測値とドロップアウトカウンタ。
pub use metrics::{DropoutStats, DspStats};

/// メモリ使用量計測の公開 API。
/// `TrackingAllocator` を `#[global_allocator]` として登録した cdylib (`nezia-ffi`) で
/// グローバル統計が有効になる。breakdown は常時取得可能。
pub use memory::{NeziaMemoryStats, TrackingAllocator};

/// Event 層 (Event / Playing)。設計は `docs/design/core/event.md`。
pub use event::{
    ActionScope, EventAction, EventFailReason, EventId, MAX_EVENT_DEPTH, MAX_TIMED_ACTIONS,
    PlayingId,
};

/// Sound Dictionary (名前 → Event / サウンドオブジェクト)。設計は `docs/design/core/dictionary.md`。
pub use dictionary::{LogicalId, NamedObject, RegisterNamesError};

/// サウンドオブジェクト (Clip / Container) のハンドルと登録用の定義。
pub use sound_object::{
    ClipCone, ClipEffect, ClipParams, ClipSend, ClipSendTarget, ClipSpatial, MAX_CLIP_EFFECTS,
    MAX_CLIP_SENDS, MAX_SEQUENCE_CHILDREN, SequenceJoin, SequenceParams, SoundId,
};

/// Switch Group のハンドルと、エミッターごとの上書きの上限。設計は `docs/design/core/container.md`。
pub use switch::{MAX_EMITTER_SWITCHES, SwitchGroupId};

/// ゲームパラメータ (ゲームの値で、鳴っている音を連続的に変える)。設計は
/// `docs/design/core/game-parameter.md`。
pub use param::{
    ClipParam, GameParamBindingId, GameParamCurveId, GameParamDef, GameParamId, GameParamSource,
    GameParamTarget, MAX_BUS_PARAMS, MAX_CLIP_PARAMS, MAX_PARAM_CURVES,
};

/// エミッター (音を出す主体) のハンドルと、姿勢の一括更新要素。
pub use emitter::{
    DEFAULT_MAX_EMITTERS, EmitterId, EmitterOverride, EmitterTransform, SpatialOverride,
};

/// 距離減衰モデル。
pub use spatial::AttenuationModel;

/// Phase 3-1: Custom Attenuation Curve のハンドル。
pub use spatial::AttenuationCurveId;

/// DSP エフェクト関連の公開型。
pub use effect::{
    CompressorParam, EffectId, EffectKind, EffectParamId, EffectPosition, EffectTarget, HpfParam,
    LimiterParam, LpfParam, PeakingEqParam, ReverbParam,
};
