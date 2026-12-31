//! エンジン初期化時のキャパシティ設定。
//!
//! `MAX_SOURCES` / `MAX_PHYSICAL_VOICES` といった「同時発音数」「物理ボイス数」を
//! ランタイムで上書きできるようにする。`SoundEngine::with_config` に渡す。
//! デフォルト値は `crate::source::DEFAULT_MAX_SOURCES` / `DEFAULT_MAX_PHYSICAL_VOICES`
//! と同値で、`SoundEngine::new()` はこのデフォルトを使う。
//!
//! ## 配分の指針
//! - `max_sources`: 論理ボイス上限。同時に存在しうる Source の総数。仮想化されたものを含む。
//! - `max_physical_voices`: 実際にミキシング DSP を流すボイス数。`max_sources` 以下。
//!
//! モバイルなら `max_sources=512, max_physical_voices=24` 程度、PC なら
//! `max_sources=4096, max_physical_voices=64` などタイトル別にチューニングできる。

use crate::bus::MAX_BUSES;
use crate::effect::MAX_EFFECTS;

/// 既定の Playing (実行中の Event) の上限。
pub const DEFAULT_MAX_PLAYING: usize = 4096;

/// 既定の、同時に再生できる Sequence (Continuous) の上限。
pub const DEFAULT_MAX_SEQUENCES: usize = 64;

/// 既定の、コーン / 内蔵 LPF を同時に使えるボイスの上限。
pub const DEFAULT_MAX_FILTERED_VOICES: usize = 512;

/// 既定の、Audio LOD で増えてよいノイズ (dBFS)。
pub const DEFAULT_AUDIO_LOD_NOISE_DB: f32 = -72.0;

/// 既定のバスの上限 (マスターを含む)。
pub const DEFAULT_MAX_BUSES: usize = 32;

/// 既定の Reverb の上限。
pub const DEFAULT_MAX_REVERBS: usize = 4;

/// 既定の Compressor の上限。
pub const DEFAULT_MAX_COMPRESSORS: usize = 4;

/// 既定の、ゲームパラメータの種類の上限。
pub const DEFAULT_MAX_GAME_PARAMS: usize = 128;

/// 既定の、エミッターごとのゲームパラメータの値の上限 (全エミッターの合計)。
pub const DEFAULT_MAX_PARAM_OVERRIDES: usize = 512;

/// 既定の、ゲームパラメータのカーブを同時に使えるボイスの上限。
pub const DEFAULT_MAX_PARAM_VOICES: usize = 256;

/// 制御側の処理 (`update()` と通知の処理) をどのスレッドで回すか
/// (`docs/design/core/threading.md` の「制御スレッドと実行モード」)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdateMode {
    /// ゲームスレッドが自分で回す (`poll_notifications()` / `update()` の中で)。
    /// エンジン専用のスレッドを既に持つ呼び出し側 (daemon など) 向け。
    #[default]
    Sync,
    /// NEZIA が制御スレッドを起動して回す。ゲームスレッドの API は要求を積むだけになり、
    /// `poll_notifications()` は処理済みの通知を受け取るだけになる。ゲームエンジン統合向け。
    Async,
}

/// エンジン初期化時のキャパシティ設定。
#[derive(Debug, Clone, Copy)]
#[must_use]
pub struct EngineConfig {
    /// 論理ソース数上限 (`SourceWorld` のスロット総数)。
    pub max_sources: usize,
    /// 物理ボイス数上限 (実 DSP / ミキシングを行うボイス数)。
    /// `max_sources` を超えてはならない。
    pub max_physical_voices: usize,
    /// エミッター数上限 (グローバルエミッター 1 個を含む)。既定 1024。
    /// エミッターは「音を出す主体」(Unity では GameObject)。統合層は最初の再生で
    /// 取得し無効化で返すので、同時に存在するのは実際に鳴っている主体の数に近い。
    pub max_emitters: usize,
    /// 同時に実行中にできる Event (Playing) の上限。既定 4096。
    /// Playing は `post_event` 1 回ごとに 1 件使い、ボイスと遅延付きのアクションが
    /// すべて終わるまで保持される。
    pub max_playing: usize,
    /// 同時に再生できる Sequence (Continuous) の上限。既定 64 (約 24 KB)。`0` なら使わない。
    pub max_sequences: usize,
    /// コーン (`ClipSpatial::cone`) を同時に使えるボイスの上限。既定 512 (約 9 KB)。超えた
    /// ボイスはコーンなしで鳴り、`Notification::FilteredVoiceOverflow` が届く。`0` なら使わない。
    pub max_filtered_voices: usize,
    /// バスの上限 (マスターを含む、`1..=64`)。既定 32。1 本あたり約 33 KB。超えると
    /// `create_bus` が `None` を返す。
    pub max_buses: usize,
    /// 同時に使える Reverb の上限 (`0..=256`)。既定 4。1 個あたり約 102 KB。超えると
    /// `add_effect` が `None` を返す。`0` なら使わない。
    pub max_reverbs: usize,
    /// 同時に使える Compressor の上限 (`0..=256`)。既定 4。1 個あたり約 33 KB
    /// (sidechain の入力バッファ)。超えると `add_effect` が `None` を返す。`0` なら使わない。
    pub max_compressors: usize,
    /// ゲームパラメータの種類の上限。既定 128。`0` なら使わない。
    ///
    /// ゲームパラメータの 3 つの上限で決まるメモリは、最初の値を登録したときに確保する
    /// (`MemoryBudget::game_param_bytes`)。
    pub max_game_params: usize,
    /// エミッターごとのゲームパラメータの値の上限 (全エミッターの合計)。既定 512。超えると
    /// `set_emitter_game_param` が `false` を返す。
    pub max_param_overrides: usize,
    /// ゲームパラメータのカーブを同時に使えるボイスの上限。既定 256。超えたボイスはカーブなしで
    /// 鳴り、`Notification::ParamVoiceOverflow` が届く。
    pub max_param_voices: usize,
    /// 音が小さいボイスで、層つき ADPCM の上の層を省く (Audio LOD)。既定は有効。
    pub audio_lod: bool,
    /// 層を省いて増えるノイズの上限 (dBFS、実効値)。既定 -72。低いほど省かなくなる。
    pub audio_lod_noise_db: f32,
    /// 制御側の処理を回すスレッド。既定は [`UpdateMode::Sync`]。
    pub update_mode: UpdateMode,
}

impl EngineConfig {
    /// 設定値の整合性を検査する。違反があれば `Err(&'static str)`。
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.max_sources == 0 {
            return Err("max_sources must be > 0");
        }
        if self.max_physical_voices == 0 {
            return Err("max_physical_voices must be > 0");
        }
        if self.max_physical_voices > self.max_sources {
            return Err("max_physical_voices must be <= max_sources");
        }
        if self.max_emitters < 2 {
            return Err("max_emitters must be >= 2 (global emitter + 1)");
        }
        if self.max_playing == 0 || self.max_playing > u32::MAX as usize {
            return Err("max_playing must be in 1..=u32::MAX");
        }
        if self.max_sequences > crate::source::SequenceTag::MAX_SLOTS {
            return Err("max_sequences is too large");
        }
        if self.max_filtered_voices >= u16::MAX as usize {
            return Err("max_filtered_voices must be < 65535");
        }
        if self.max_buses == 0 || self.max_buses > MAX_BUSES {
            return Err("max_buses must be in 1..=64");
        }
        if self.max_reverbs > MAX_EFFECTS || self.max_compressors > MAX_EFFECTS {
            return Err("max_reverbs and max_compressors must be <= 256");
        }
        if self.max_game_params > crate::param::MAX_PARAMS {
            return Err("max_game_params is too large");
        }
        if self.max_game_params + self.max_param_overrides >= u16::MAX as usize {
            return Err("max_game_params + max_param_overrides must be < 65535");
        }
        if !(-200.0..=0.0).contains(&self.audio_lod_noise_db) {
            return Err("audio_lod_noise_db must be in -200..=0");
        }
        Ok(())
    }

    /// この設定でエンジンが使うメモリ量を、デバイスを開かずに求める (メモリ予算の確認用)。
    /// `sample_rate` / `channels` は出力デバイスのもので、録音用リングの大きさだけに効く。
    ///
    /// 実際と同じ確保を行ってから数えて捨てるので、起動時やツールで呼ぶ (毎フレーム呼ばない)。
    ///
    /// # Errors
    /// 設定が `validate()` を通らないとき。
    pub fn memory_budget(
        &self,
        sample_rate: u32,
        channels: u16,
    ) -> Result<MemoryBudget, &'static str> {
        self.validate()?;
        Ok(crate::core::engine::memory_budget(
            self,
            sample_rate,
            channels,
        ))
    }
}

/// [`EngineConfig::memory_budget`] の結果 (バイト)。
///
/// 音声データ・Clip・Event・名前・カーブなど登録した量に比例するもの、1 フレームに積んだ要求の数で
/// 伸びる待ち列、OS・オーディオドライバ・
/// スレッドのスタックは含まない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct MemoryBudget {
    /// 起動時に確保し、終了まで変わらない分。
    pub fixed_bytes: u64,
    /// 初めて `enable_master_capture()` したときに加わる分。
    pub capture_bytes: u64,
    /// 初めて `set_profiling_enabled(true)` したときに加わる分。
    pub profiler_bytes: u64,
    /// 初めてゲームパラメータを登録したときに加わる分。
    pub game_param_bytes: u64,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            max_sources: crate::source::DEFAULT_MAX_SOURCES,
            max_physical_voices: crate::source::DEFAULT_MAX_PHYSICAL_VOICES,
            max_emitters: crate::emitter::DEFAULT_MAX_EMITTERS,
            max_playing: DEFAULT_MAX_PLAYING,
            max_sequences: DEFAULT_MAX_SEQUENCES,
            max_filtered_voices: DEFAULT_MAX_FILTERED_VOICES,
            max_buses: DEFAULT_MAX_BUSES,
            max_reverbs: DEFAULT_MAX_REVERBS,
            max_compressors: DEFAULT_MAX_COMPRESSORS,
            max_game_params: DEFAULT_MAX_GAME_PARAMS,
            max_param_overrides: DEFAULT_MAX_PARAM_OVERRIDES,
            max_param_voices: DEFAULT_MAX_PARAM_VOICES,
            audio_lod: true,
            audio_lod_noise_db: DEFAULT_AUDIO_LOD_NOISE_DB,
            update_mode: UpdateMode::Sync,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_valid() {
        assert!(EngineConfig::default().validate().is_ok());
    }

    #[test]
    fn rejects_zero() {
        let cfg = EngineConfig {
            max_sources: 0,
            max_physical_voices: 1,
            ..EngineConfig::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn rejects_physical_gt_logical() {
        let cfg = EngineConfig {
            max_sources: 8,
            max_physical_voices: 16,
            ..EngineConfig::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn rejects_out_of_range_graph_limits() {
        let base = EngineConfig::default();
        for cfg in [
            EngineConfig {
                max_buses: 0,
                ..base
            },
            EngineConfig {
                max_buses: MAX_BUSES + 1,
                ..base
            },
            EngineConfig {
                max_reverbs: MAX_EFFECTS + 1,
                ..base
            },
            EngineConfig {
                max_compressors: MAX_EFFECTS + 1,
                ..base
            },
        ] {
            assert!(cfg.validate().is_err());
            assert!(cfg.memory_budget(48_000, 2).is_err());
        }
    }
}
