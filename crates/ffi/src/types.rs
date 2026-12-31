//! ABI セーフな型定義。
//!
//! `nezia` クレート側の型は ABI 安定性を持たないため、ここで `#[repr(C)]` の
//! 鏡像を定義し、各エントリポイントで相互変換する。

use nezia_core::{
    AdpcmLayer, AttenuationModel, BufferId, BufferStorage, EngineConfig, EntityId, LoadOptions,
};

/// API 結果コード。
///
/// 状態変更系（`set_*`, `destroy`, `unload`）の戻り値。
/// 値は安定で、追加は末尾のみとする。
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // 一部バリアントは将来用 / C 側からの参照専用
pub enum NeziaResult {
    /// 成功。
    Ok = 0,
    /// 引数が NULL だった。
    NullPointer = -1,
    /// ハンドル（`EntityId` / `BufferId`）が無効。
    InvalidHandle = -2,
    /// コマンドキューが満杯で発行できなかった。0.3.x では要求をフレーム単位のバッファに積み、
    /// 送り切れない分は次の update に持ち越すので、満杯では失敗しない (値は互換のため残す)。
    QueueFull = -3,
    /// I/O エラー（ファイル読込失敗等）。
    IoError = -4,
    /// オーディオデコード失敗。
    DecodeError = -5,
    /// バス循環参照を検出した。
    BusLoopDetected = -6,
    /// 引数が範囲外（NaN, 容量超過 等）。
    InvalidArgument = -7,
    /// パニックを `catch_unwind` で捕捉した。
    Panic = -100,
    /// その他内部エラー。
    InternalError = -101,
}

/// 物理 ID（`core::EntityId` の ABI ミラー）。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeziaEntityId {
    pub index: u32,
    pub generation: u32,
}

impl NeziaEntityId {
    pub(crate) const INVALID: Self = Self {
        index: u32::MAX,
        generation: 0,
    };

    #[inline]
    pub(crate) fn from_core(id: EntityId) -> Self {
        Self {
            index: id.index,
            generation: id.generation,
        }
    }

    #[inline]
    pub(crate) fn to_core(self) -> EntityId {
        EntityId {
            index: self.index,
            generation: self.generation,
        }
    }
}

/// Playing のハンドル (`core::PlayingId` の ABI ミラー)。`nezia_sound_play` /
/// `nezia_event_post` 1 回分の再生を指す。終わったら (`EVENT_ENDED`) 無効になる。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeziaPlayingId {
    pub index: u32,
    pub generation: u32,
}

impl NeziaPlayingId {
    pub(crate) const INVALID: Self = Self {
        index: u32::MAX,
        generation: 0,
    };

    #[inline]
    pub(crate) fn from_core(id: nezia_core::PlayingId) -> Self {
        Self {
            index: id.index,
            generation: id.generation,
        }
    }

    #[inline]
    pub(crate) fn to_core(self) -> nezia_core::PlayingId {
        nezia_core::PlayingId {
            index: self.index,
            generation: self.generation,
        }
    }
}

/// 通知の種類 (`NeziaNotification::kind`)。
pub const NEZIA_NOTIFICATION_VOICE_ENDED: u8 = 0;
pub const NEZIA_NOTIFICATION_STREAMING_UNDERRUN: u8 = 1;
pub const NEZIA_NOTIFICATION_CAPTURE_OVERFLOW: u8 = 2;
pub const NEZIA_NOTIFICATION_EVENT_ENDED: u8 = 3;
pub const NEZIA_NOTIFICATION_USER_NOTIFY: u8 = 4;
pub const NEZIA_NOTIFICATION_EVENT_FAILED: u8 = 5;
pub const NEZIA_NOTIFICATION_EVENT_STARTED: u8 = 6;
pub const NEZIA_NOTIFICATION_PLAY_FAILED: u8 = 7;
pub const NEZIA_NOTIFICATION_CONTAINER_PICKED: u8 = 8;
pub const NEZIA_NOTIFICATION_SNAPSHOT_FADE_COMPLETED: u8 = 9;
pub const NEZIA_NOTIFICATION_DEVICE_LOST: u8 = 10;
pub const NEZIA_NOTIFICATION_VOICE_STARTED: u8 = 11;
pub const NEZIA_NOTIFICATION_VOICE_VIRTUALIZED: u8 = 12;
pub const NEZIA_NOTIFICATION_VOICE_RESTORED: u8 = 13;
pub const NEZIA_NOTIFICATION_LOOP_WRAPPED: u8 = 14;
pub const NEZIA_NOTIFICATION_FILTERED_VOICE_OVERFLOW: u8 = 15;
pub const NEZIA_NOTIFICATION_PARAM_VOICE_OVERFLOW: u8 = 16;
pub const NEZIA_NOTIFICATION_BUFFER_LOADED: u8 = 17;
pub const NEZIA_NOTIFICATION_LOAD_FAILED: u8 = 18;

/// ボイスの終了理由 (`NeziaNotification::reason`、`kind == VOICE_ENDED` のとき有効)。
/// 0 = 自然終了 / 1 = 停止 / 2 = StopAll / 3 = 発音失敗。
pub type NeziaEndReason = u8;

/// エンジンからの通知 (`core::Notification` の ABI ミラー、16 B)。
///
/// | kind | a | b | c |
/// |---|---|---|---|
/// | `VOICE_ENDED` | ボイスを生んだ Playing の index | generation | — (`reason` = 終了理由) |
/// | `STREAMING_UNDERRUN` | バッファの index | generation | — |
/// | `CAPTURE_OVERFLOW` | 捨てたサンプル数 | — | — |
/// | `EVENT_ENDED` | Playing の index | generation | — |
/// | `USER_NOTIFY` | Playing の index | generation | タグ |
/// | `EVENT_FAILED` | Playing の index | generation | — (`reason` = 失敗理由、0 = 時刻付きアクションの表が満杯、1 = 名前が登録されていない) |
/// | `EVENT_STARTED` | Playing の index | generation | — |
/// | `PLAY_FAILED` | Playing の index | generation | — (`reason` = 0 サウンドが無い / 1 バッファが解放済み / 2 ボイスの上限) |
/// | `CONTAINER_PICKED` | Playing の index | generation | 選ばれた子の位置 (登録時の配列の何番目か。Switch の既定の子は配列の長さ) |
/// | `SNAPSHOT_FADE_COMPLETED` | Snapshot の index | generation | — |
/// | `DEVICE_LOST` | — | — | — |
/// | `VOICE_STARTED` / `VOICE_VIRTUALIZED` / `VOICE_RESTORED` | ボイスを生んだ Playing の index | generation | — |
/// | `LOOP_WRAPPED` | ボイスを生んだ Playing の index | generation | 前回の poll から先頭に戻った回数 |
/// | `FILTERED_VOICE_OVERFLOW` | コーンを付けられなかったボイスの数 | — | — |
/// | `PARAM_VOICE_OVERFLOW` | ゲームパラメータのカーブを付けられなかったボイスの数 | — | — |
/// | `BUFFER_LOADED` | バッファの index | generation | 非同期ロードの ID |
/// | `LOAD_FAILED` | — | — | 非同期ロードの ID (`reason` = 0 読めない・未対応のデータ / 1 キャンセル) |
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NeziaNotification {
    pub kind: u8,
    pub reason: NeziaEndReason,
    pub _pad: [u8; 2],
    pub a: u32,
    pub b: u32,
    pub c: u32,
}

const _: () = assert!(std::mem::size_of::<NeziaNotification>() == 16);

impl NeziaNotification {
    /// 非同期ロードの結果か。
    pub(crate) fn is_load_result(&self) -> bool {
        matches!(
            self.kind,
            NEZIA_NOTIFICATION_BUFFER_LOADED | NEZIA_NOTIFICATION_LOAD_FAILED
        )
    }

    fn playing(kind: u8, playing: nezia_core::PlayingId) -> Self {
        Self {
            kind,
            a: playing.index,
            b: playing.generation,
            ..Self::default()
        }
    }

    pub(crate) fn from_core(n: nezia_core::Notification) -> Self {
        use nezia_core::Notification as N;
        match n {
            N::VoiceEnded { playing, reason } => Self {
                kind: NEZIA_NOTIFICATION_VOICE_ENDED,
                reason: reason as u8,
                a: playing.index,
                b: playing.generation,
                ..Self::default()
            },
            N::StreamingUnderrun { buffer } => Self {
                kind: NEZIA_NOTIFICATION_STREAMING_UNDERRUN,
                a: buffer.index,
                b: buffer.generation,
                ..Self::default()
            },
            N::CaptureOverflow { dropped_samples } => Self {
                kind: NEZIA_NOTIFICATION_CAPTURE_OVERFLOW,
                a: dropped_samples,
                ..Self::default()
            },
            N::EventEnded { playing } => Self {
                kind: NEZIA_NOTIFICATION_EVENT_ENDED,
                a: playing.index,
                b: playing.generation,
                ..Self::default()
            },
            N::UserNotify { playing, tag } => Self {
                kind: NEZIA_NOTIFICATION_USER_NOTIFY,
                a: playing.index,
                b: playing.generation,
                c: tag,
                ..Self::default()
            },
            N::EventFailed { playing, reason } => Self {
                kind: NEZIA_NOTIFICATION_EVENT_FAILED,
                reason: reason as u8,
                a: playing.index,
                b: playing.generation,
                ..Self::default()
            },
            N::EventStarted { playing } => Self {
                kind: NEZIA_NOTIFICATION_EVENT_STARTED,
                a: playing.index,
                b: playing.generation,
                ..Self::default()
            },
            N::PlayFailed { playing, reason } => Self {
                kind: NEZIA_NOTIFICATION_PLAY_FAILED,
                reason: reason as u8,
                a: playing.index,
                b: playing.generation,
                ..Self::default()
            },
            N::ContainerPicked { playing, index } => Self {
                kind: NEZIA_NOTIFICATION_CONTAINER_PICKED,
                a: playing.index,
                b: playing.generation,
                c: index,
                ..Self::default()
            },
            N::SnapshotFadeCompleted { snapshot } => Self {
                kind: NEZIA_NOTIFICATION_SNAPSHOT_FADE_COMPLETED,
                a: snapshot.index,
                b: snapshot.generation,
                ..Self::default()
            },
            N::DeviceLost => Self {
                kind: NEZIA_NOTIFICATION_DEVICE_LOST,
                ..Self::default()
            },
            N::VoiceStarted { playing } => Self::playing(NEZIA_NOTIFICATION_VOICE_STARTED, playing),
            N::VoiceVirtualized { playing } => {
                Self::playing(NEZIA_NOTIFICATION_VOICE_VIRTUALIZED, playing)
            }
            N::VoiceRestored { playing } => {
                Self::playing(NEZIA_NOTIFICATION_VOICE_RESTORED, playing)
            }
            N::LoopWrapped { playing, count } => Self {
                c: count,
                ..Self::playing(NEZIA_NOTIFICATION_LOOP_WRAPPED, playing)
            },
            N::FilteredVoiceOverflow { count } => Self {
                kind: NEZIA_NOTIFICATION_FILTERED_VOICE_OVERFLOW,
                a: count,
                ..Self::default()
            },
            N::ParamVoiceOverflow { count } => Self {
                kind: NEZIA_NOTIFICATION_PARAM_VOICE_OVERFLOW,
                a: count,
                ..Self::default()
            },
            N::BufferLoaded { load, buffer } => Self {
                kind: NEZIA_NOTIFICATION_BUFFER_LOADED,
                a: buffer.index,
                b: buffer.generation,
                c: load.0,
                ..Self::default()
            },
            N::LoadFailed { load, reason } => Self {
                kind: NEZIA_NOTIFICATION_LOAD_FAILED,
                reason: reason as u8,
                c: load.0,
                ..Self::default()
            },
        }
    }
}

/// バッファ ID（`core::BufferId` の ABI ミラー）。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeziaBufferId {
    pub index: u32,
    pub generation: u32,
}

impl NeziaBufferId {
    pub(crate) const INVALID: Self = Self {
        index: u32::MAX,
        generation: 0,
    };

    #[inline]
    pub(crate) fn from_core(id: BufferId) -> Self {
        Self {
            index: id.index,
            generation: id.generation,
        }
    }

    #[inline]
    pub(crate) fn to_core(self) -> BufferId {
        BufferId {
            index: self.index,
            generation: self.generation,
        }
    }
}

/// 3 次元ベクトル（位置・方向）。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NeziaVec3 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

impl NeziaVec3 {
    #[inline]
    pub(crate) fn to_array(self) -> [f32; 3] {
        [self.x, self.y, self.z]
    }
}

/// 距離減衰モデル。`core::AttenuationModel` の ABI ミラー。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // 各バリアントは C 側からのみ構築される
pub enum NeziaAttenuationModel {
    None = 0,
    Linear = 1,
    InverseDistance = 2,
    Exponential = 3,
    /// Custom Attenuation Curve (Phase 3-1)。
    /// `nezia_source_set_attenuation_curve` で割り当てた curve を距離→ゲイン変換に使う。
    /// curve 未設定または curve 破棄済みの場合は silent (gain=0) フォールバックする。
    Custom = 4,
}

impl NeziaAttenuationModel {
    #[inline]
    pub(crate) fn to_core(self) -> AttenuationModel {
        match self {
            Self::None => AttenuationModel::None,
            Self::Linear => AttenuationModel::Linear,
            Self::InverseDistance => AttenuationModel::InverseDistance,
            Self::Exponential => AttenuationModel::Exponential,
            Self::Custom => AttenuationModel::Custom,
        }
    }
}

/// エミッターのハンドル（`core::EmitterId` の ABI ミラー）。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeziaEmitterId {
    pub index: u32,
    pub generation: u32,
}

impl NeziaEmitterId {
    pub(crate) const INVALID: Self = Self {
        index: u32::MAX,
        generation: 0,
    };

    #[inline]
    pub(crate) fn from_core(id: nezia_core::EmitterId) -> Self {
        Self {
            index: id.index,
            generation: id.generation,
        }
    }

    #[inline]
    pub(crate) fn to_core(self) -> nezia_core::EmitterId {
        nezia_core::EmitterId {
            index: self.index,
            generation: self.generation,
        }
    }
}

/// `nezia_emitter_batch_set_transforms` の入力要素 (`core::EmitterTransform` の ABI ミラー、44 B)。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NeziaEmitterTransform {
    pub emitter: NeziaEmitterId,
    pub position: NeziaVec3,
    /// 速度 (m/s)。ドップラーに使う。
    pub velocity: NeziaVec3,
    /// 向き (正規化不要)。サウンドコーンに使う。
    pub forward: NeziaVec3,
}

/// オーディオファイルのメタデータ（`nezia_audio_peek_metadata` の出力）。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NeziaAudioMetadata {
    pub sample_rate: u32,
    pub channels: u16,
    /// 16-bit alignment padding（`channels` の後）。常に 0。
    pub _pad: u16,
    /// 総フレーム数（チャンネル数で割る前のサンプル数）。
    /// コンテナがフレーム数を持たない場合は 0。
    pub total_frames: u64,
}

/// `NeziaLoadOptions::storage`: 層つき ADPCM で持つ。
pub const NEZIA_BUFFER_STORAGE_ADPCM: u32 = 0;
/// `NeziaLoadOptions::storage`: i16 のまま持つ。
pub const NEZIA_BUFFER_STORAGE_PCM16: u32 = 1;

/// 層つき ADPCM の層: Base だけ (i16 の 1/4)。
pub const NEZIA_ADPCM_LAYER_BASE: u32 = 0;
/// 層つき ADPCM の層: Base + Mid (i16 の 1/3.2)。
pub const NEZIA_ADPCM_LAYER_MID: u32 = 1;
/// 層つき ADPCM の層: 全層 (i16 の 1/2.13)。
pub const NEZIA_ADPCM_LAYER_HIGH: u32 = 2;

/// 層の番号を core の型に変える。未知の値は `None`。
pub(crate) fn adpcm_layer(layer: u32) -> Option<AdpcmLayer> {
    match layer {
        NEZIA_ADPCM_LAYER_BASE => Some(AdpcmLayer::Base),
        NEZIA_ADPCM_LAYER_MID => Some(AdpcmLayer::Mid),
        NEZIA_ADPCM_LAYER_HIGH => Some(AdpcmLayer::High),
        _ => None,
    }
}

/// ロードの設定 (`nezia_buffer_load_ex` など)。`nezia_load_options_default` で既定値を書き込む。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NeziaLoadOptions {
    /// メモリでの持ち方 (`NEZIA_BUFFER_STORAGE_*`)。入力が圧縮済み (`NZAD`) なら無視する。
    pub storage: u32,
    /// これより上の層は持たない (`NEZIA_ADPCM_LAYER_*`)。i16 で持つときは無視する。
    pub max_layer: u32,
}

impl NeziaLoadOptions {
    /// 未知の値があれば `None`。
    pub(crate) fn to_core(self) -> Option<LoadOptions> {
        Some(LoadOptions {
            storage: match self.storage {
                NEZIA_BUFFER_STORAGE_ADPCM => BufferStorage::Adpcm,
                NEZIA_BUFFER_STORAGE_PCM16 => BufferStorage::Pcm16,
                _ => return None,
            },
            max_layer: adpcm_layer(self.max_layer)?,
        })
    }

    pub(crate) fn from_core(o: LoadOptions) -> Self {
        Self {
            storage: match o.storage {
                BufferStorage::Adpcm => NEZIA_BUFFER_STORAGE_ADPCM,
                BufferStorage::Pcm16 => NEZIA_BUFFER_STORAGE_PCM16,
            },
            max_layer: o.max_layer as u32,
        }
    }
}

/// NEZIA が確保したバイト列。使い終わったら `nezia_bytes_free` に渡す。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NeziaBytes {
    pub ptr: *mut u8,
    pub len: usize,
}

/// エンジン初期化時のキャパシティ設定 (`core::EngineConfig` の ABI ミラー)。
///
/// `nezia_engine_new_with_config` に渡す。各値は `>= 1` (`max_sequences` / `max_filtered_voices` / `max_reverbs` / `max_compressors` / ゲームパラメータの 3 項目は `>= 0`) で
/// `max_physical_voices <= max_sources` を満たす必要がある。違反時は
/// `nezia_engine_new_with_config` が NULL を返す。
///
/// `nezia_engine_config_default` で「現行ビルドのデフォルト値」を書き戻せる。
/// プロジェクトで部分的に上書きするときの推奨パターン:
///
/// ```c
/// NeziaEngineConfig cfg;
/// nezia_engine_config_default(&cfg);
/// cfg.max_sources = 1024;
/// NeziaEngine* eng = nezia_engine_new_with_config(&cfg);
/// ```
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NeziaEngineConfig {
    /// 論理ソース上限。同時に存在しうる Source の総数 (仮想化されたものを含む)。
    pub max_sources: u32,
    /// 物理ボイス数上限。実 DSP / ミキシングを行うボイス数。`max_sources` 以下。
    pub max_physical_voices: u32,
    /// エミッター上限 (グローバルエミッターを含む)。
    pub max_emitters: u32,
    /// 同時に実行中にできる Playing (`nezia_sound_play` / `nezia_event_post` 1 回分) の上限。
    pub max_playing: u32,
    /// 同時に再生できる Sequence (Continuous) の上限。`0` なら使わない。
    pub max_sequences: u32,
    /// サウンドコーンを同時に使えるボイスの上限 (`< 65535`)。`0` なら使わない。
    pub max_filtered_voices: u32,
    /// 制御側の処理を回すスレッド。`NEZIA_UPDATE_MODE_SYNC` (0、既定) はゲームスレッドが
    /// `nezia_engine_poll_notifications` / `nezia_engine_update` の中で回す。
    /// `NEZIA_UPDATE_MODE_ASYNC` (1) は NEZIA の制御スレッドが回す (ゲームエンジン統合向け)。
    /// それ以外の値は同期として扱う。
    pub update_mode: u32,
    /// 音が小さいボイスで、層つき ADPCM の上の層を省く (Audio LOD)。0 = 無効 / 1 = 有効 (既定)。
    pub audio_lod: u32,
    /// 層を省いて増えるノイズの上限 (dBFS、-200..=0)。既定 -72。低いほど省かなくなる。
    pub audio_lod_noise_db: f32,
    /// バスの上限 (マスターを含む、`1..=64`)。既定 32。1 本あたり約 33 KB。
    pub max_buses: u32,
    /// 同時に使える Reverb の上限 (`0..=256`)。既定 4。1 個あたり約 102 KB。
    pub max_reverbs: u32,
    /// 同時に使える Compressor の上限 (`0..=256`)。既定 4。1 個あたり約 33 KB。
    pub max_compressors: u32,
    /// ゲームパラメータの種類の上限 (`0..=16383`)。既定 128。`0` なら使わない。
    /// 最初に登録するまで、以下 3 つの分のメモリは確保しない。
    pub max_game_params: u32,
    /// エミッターごとのゲームパラメータの値の、全エミッターの合計の上限
    /// (`max_game_params` との和が 65535 未満)。既定 512。
    pub max_param_overrides: u32,
    /// ゲームパラメータのカーブを同時に使えるボイスの上限。既定 256。
    pub max_param_voices: u32,
}

/// `nezia_engine_config_memory_budget` の結果 (バイト)。音声データ・Clip・Event など、
/// 登録した量に比例するものは含まない。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NeziaMemoryBudget {
    /// 起動時に確保し、終了まで変わらない分。
    pub fixed_bytes: u64,
    /// 初めてマスター出力キャプチャを有効にしたときに加わる分。
    pub capture_bytes: u64,
    /// 初めてプロファイラを有効にしたときに加わる分。
    pub profiler_bytes: u64,
    /// 初めてゲームパラメータを登録したときに加わる分。
    pub game_param_bytes: u64,
}

/// `NeziaEngineConfig::update_mode`: ゲームスレッドが制御側の処理を回す。
pub const NEZIA_UPDATE_MODE_SYNC: u32 = 0;
/// `NeziaEngineConfig::update_mode`: NEZIA の制御スレッドが制御側の処理を回す。
pub const NEZIA_UPDATE_MODE_ASYNC: u32 = 1;

impl NeziaEngineConfig {
    #[inline]
    pub(crate) fn to_core(self) -> EngineConfig {
        EngineConfig {
            max_sources: self.max_sources as usize,
            max_physical_voices: self.max_physical_voices as usize,
            max_emitters: self.max_emitters as usize,
            max_playing: self.max_playing as usize,
            max_sequences: self.max_sequences as usize,
            max_filtered_voices: self.max_filtered_voices as usize,
            update_mode: if self.update_mode == NEZIA_UPDATE_MODE_ASYNC {
                nezia_core::UpdateMode::Async
            } else {
                nezia_core::UpdateMode::Sync
            },
            audio_lod: self.audio_lod != 0,
            audio_lod_noise_db: self.audio_lod_noise_db,
            max_buses: self.max_buses as usize,
            max_reverbs: self.max_reverbs as usize,
            max_compressors: self.max_compressors as usize,
            max_game_params: self.max_game_params as usize,
            max_param_overrides: self.max_param_overrides as usize,
            max_param_voices: self.max_param_voices as usize,
        }
    }

    #[inline]
    pub(crate) fn from_core(c: EngineConfig) -> Self {
        Self {
            max_sources: c.max_sources as u32,
            max_physical_voices: c.max_physical_voices as u32,
            max_emitters: c.max_emitters as u32,
            max_playing: c.max_playing as u32,
            max_sequences: c.max_sequences as u32,
            max_filtered_voices: c.max_filtered_voices as u32,
            update_mode: match c.update_mode {
                nezia_core::UpdateMode::Sync => NEZIA_UPDATE_MODE_SYNC,
                nezia_core::UpdateMode::Async => NEZIA_UPDATE_MODE_ASYNC,
            },
            audio_lod: u32::from(c.audio_lod),
            audio_lod_noise_db: c.audio_lod_noise_db,
            max_buses: c.max_buses as u32,
            max_reverbs: c.max_reverbs as u32,
            max_compressors: c.max_compressors as u32,
            max_game_params: c.max_game_params as u32,
            max_param_overrides: c.max_param_overrides as u32,
            max_param_voices: c.max_param_voices as u32,
        }
    }
}
