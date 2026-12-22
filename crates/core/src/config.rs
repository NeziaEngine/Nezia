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
