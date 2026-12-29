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

/// 既定の Playing (実行中の Event) の上限。
pub const DEFAULT_MAX_PLAYING: usize = 4096;

/// 既定の、同時に再生できる Sequence (Continuous) の上限。
pub const DEFAULT_MAX_SEQUENCES: usize = 64;

/// 既定の、コーン / 内蔵 LPF を同時に使えるボイスの上限。
pub const DEFAULT_MAX_FILTERED_VOICES: usize = 512;

/// 既定の、Audio LOD で増えてよいノイズ (dBFS)。
pub const DEFAULT_AUDIO_LOD_NOISE_DB: f32 = -72.0;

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
        if !(-200.0..=0.0).contains(&self.audio_lod_noise_db) {
            return Err("audio_lod_noise_db must be in -200..=0");
        }
        Ok(())
    }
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
}
