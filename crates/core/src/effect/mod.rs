mod biquad;
mod compressor;
mod fade;
mod hpf;
mod limiter;
mod lpf;
mod peq;
mod reverb;
mod system;
mod voice_pool;
mod world;
mod worlds;

pub use compressor::CompressorWorld;
pub use hpf::HpfWorld;
pub use limiter::LimiterWorld;
pub use lpf::LpfWorld;
pub use peq::PeakingEqWorld;
pub use reverb::ReverbWorld;
pub use system::EffectSystem;
pub(crate) use voice_pool::VoiceEffectPool;
pub(crate) use world::EffectHost;
pub use world::{EffectKind, EffectPosition, EffectTarget, EffectWorld, Owner};
pub use worlds::EffectWorlds;

use crate::entity::EntityId;

/// メタ層エフェクトプール上限 (種別合算)。後から定数調整可能。
pub const MAX_EFFECTS: usize = 256;

/// Clip の雛形からサウンドスレッドが作るボイスのエフェクトの上限 (同時に存在する数)。
/// メインスレッドが追加する `MAX_EFFECTS` とは別枠。尽きた場合、そのボイスは
/// エフェクトなしで鳴る (`DropoutStats::dropped_clip_effects` で数える)。
pub const MAX_VOICE_EFFECTS: usize = 256;

/// バス内チェーン上限 (Pre + Post 合算ではなく **各 chain あたり**の上限)。
/// 設計ドキュメント (docs/design/core/dsp.md) を参照。
pub const MAX_EFFECTS_PER_BUS: usize = 8;

/// 1 つのエフェクトが持つパラメータ数の最大 (Compressor)。Snapshot の補間の事前確保に使う。
pub(crate) const MAX_PARAMS_PER_EFFECT: usize = 6;

/// Source 内チェーン上限 (Phase 2-3 で実装する Pre-Spatial chain の上限)。
pub const MAX_EFFECTS_PER_SOURCE: usize = 4;

/// LPF/HPF プール上限 (Source 単位 LPF の最悪ケース 256 ソース全数を許容)。
pub const MAX_LPF: usize = 256;
pub const MAX_HPF: usize = 256;

/// Phase 3-5: PeakingEq プール上限。1 体 = 1 バンドで、複数バンド EQ は同一バスに
/// 複数 chain することで構成する。LPF/HPF と同程度の余裕を持たせる。
pub const MAX_PEQ: usize = 256;

/// Phase 3-5: 単体 Limiter プール上限 (Bus 専用)。master / 集約バスに 1 体載せる
/// 用途が中心で、少数に抑える。
pub const MAX_LIMITERS: usize = 16;

/// EffectId は EntityId を再利用する (sparse-set ベースで二層 ID を踏襲)。
pub type EffectId = EntityId;

/// LPF パラメータインデックス (`set_effect_param` の `param: u8` で使用)。
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LpfParam {
    Cutoff = 0,
    Q = 1,
}

/// HPF パラメータインデックス。
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HpfParam {
    Cutoff = 0,
    Q = 1,
}

/// Reverb パラメータインデックス。すべて正規化値 `[0.0, 1.0]`。
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReverbParam {
    RoomSize = 0,
    Damping = 1,
    Wet = 2,
    Dry = 3,
    Width = 4,
}

/// Phase 3-5: 単体 Limiter パラメータインデックス。
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimiterParam {
    /// 出力上限 dB (例: -0.3)。これを超える出力は brick-wall で抑制される。
    CeilingDb = 0,
    /// リリース時間 ms (gain reduction の回復速度)。
    ReleaseMs = 1,
}

/// Phase 3-5: PeakingEq パラメータインデックス。
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeakingEqParam {
    /// 中心周波数 Hz (例: 1000.0)。
    CenterHz = 0,
    /// 帯域幅 Q (大きいほど狭帯域)。
    Q = 1,
    /// ピーク dB。0.0 で素通し、正で boost、負で cut ([-24, +24] にクランプ)。
    GainDb = 2,
}

/// Phase 3-3: Compressor パラメータインデックス。
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressorParam {
    /// 圧縮開始 dB (例: -20.0)。
    ThresholdDb = 0,
    /// 圧縮比。1.0 で無効、無限大で limiter。
    Ratio = 1,
    /// アタック ms (反応速度)。
    AttackMs = 2,
    /// リリース ms (回復速度)。
    ReleaseMs = 3,
    /// ソフトニー幅 dB (0 でハードニー)。
    KneeDb = 4,
    /// メイクアップゲイン dB。
    MakeupDb = 5,
}

/// 型安全パラメータ ID トレイト。種別ごとの enum がこれを実装する。
pub trait EffectParamId: Copy {
    const KIND: EffectKind;
    fn as_u8(self) -> u8;
}

impl EffectParamId for LpfParam {
    const KIND: EffectKind = EffectKind::Lpf;
    fn as_u8(self) -> u8 {
        self as u8
    }
}

impl EffectParamId for HpfParam {
    const KIND: EffectKind = EffectKind::Hpf;
    fn as_u8(self) -> u8 {
        self as u8
    }
}

impl EffectParamId for ReverbParam {
    const KIND: EffectKind = EffectKind::Reverb;
    fn as_u8(self) -> u8 {
        self as u8
    }
}

impl EffectParamId for CompressorParam {
    const KIND: EffectKind = EffectKind::Compressor;
    fn as_u8(self) -> u8 {
        self as u8
    }
}

impl EffectParamId for LimiterParam {
    const KIND: EffectKind = EffectKind::Limiter;
    fn as_u8(self) -> u8 {
        self as u8
    }
}

impl EffectParamId for PeakingEqParam {
    const KIND: EffectKind = EffectKind::PeakingEq;
    fn as_u8(self) -> u8 {
        self as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::EntityId;

    #[test]
    fn effect_world_spawn_resolve_despawn() {
        let mut meta = EffectWorld::new();
        let id = EntityId {
            index: 0,
            generation: 0,
        };
        assert!(meta.spawn_with_id(
            id,
            EffectKind::Lpf,
            0,
            Owner::Bus(0),
            EffectPosition::Pre,
            0,
            0
        ));
        assert!(meta.contains(id));
        assert_eq!(meta.kind(id), Some(EffectKind::Lpf));
        let removed = meta.despawn(id).expect("despawn");
        assert_eq!(removed, (EffectKind::Lpf, 0));
        assert!(!meta.contains(id));
    }

    #[test]
    fn lpf_chain_attenuates_high_freq_in_buf() {
        // 1 LPF が 10kHz サイン波を 1kHz cutoff で減衰させることをチェーン経由で確認。
        let mut meta = EffectWorld::new();
        let mut lpf = LpfWorld::new();
        let id = EntityId {
            index: 0,
            generation: 0,
        };
        let state_idx = lpf.spawn(id, 1000.0, 0.707).unwrap();
        meta.spawn_with_id(
            id,
            EffectKind::Lpf,
            0,
            Owner::Bus(0),
            EffectPosition::Pre,
            0,
            state_idx,
        );
        lpf.set_sample_rate(44100.0);

        // 10kHz サイン波を 4096 サンプル生成 (mono)
        let n = 4096;
        let mut buf: Vec<f32> = (0..n)
            .map(|k| (2.0 * std::f32::consts::PI * 10_000.0 * k as f32 / 44100.0).sin())
            .collect();
        let mut worlds = EffectWorlds::new();
        // 上で構築した lpf state を worlds に移し替える。
        worlds.lpf = lpf;
        EffectSystem::apply_chain(&mut meta, &mut worlds, &[id], &mut buf, 1);
        let max_abs = buf[2048..].iter().map(|v| v.abs()).fold(0.0_f32, f32::max);
        assert!(
            max_abs < 0.2,
            "expected strong LPF attenuation, got {max_abs}"
        );
    }

    /// どのパラメータも、書いた値が読める。同じ値を書いても係数を計算し直さない。
    #[test]
    fn params_read_back_and_equal_writes_are_ignored() {
        let mut w = EffectWorlds::new();
        let id = EntityId {
            index: 0,
            generation: 0,
        };
        w.lpf.spawn(id, 1000.0, 0.7).unwrap();
        w.hpf.spawn(id, 1000.0, 0.7).unwrap();
        w.peq.spawn(id, 1000.0, 1.0, 0.0).unwrap();
        w.reverb.spawn(id).unwrap();
        w.compressor.spawn(id).unwrap();
        w.limiter.spawn(id).unwrap();
        for (kind, count) in [
            (EffectKind::Lpf, 2),
            (EffectKind::Hpf, 2),
            (EffectKind::Reverb, 5),
            (EffectKind::Compressor, 6),
            (EffectKind::PeakingEq, 3),
            (EffectKind::Limiter, 2),
        ] {
            // 先に全部書いてから読む (別のパラメータに書いていないこと)。Ratio は 1 以上。
            let value = |p: u8| {
                if kind == EffectKind::Reverb {
                    0.1 * f32::from(p + 1)
                } else {
                    f32::from(p + 2)
                }
            };
            for p in 0..count {
                w.set_param(kind, 0, p, value(p));
            }
            for p in 0..count {
                assert_eq!(w.param(kind, 0, p), Some(value(p)), "{kind:?} {p}");
            }
            assert_eq!(w.param(kind, 0, count), None);
            assert_eq!(w.param(kind, 1, 0), None);
            w.set_param(kind, 0, count, 9.0);
            w.set_param(kind, 1, 0, 9.0);
        }
        w.flush_dirty(48_000.0);
        w.lpf.apply(0, &mut [0.0; 8], 2, fade::Fade::Start);
        w.set_param(EffectKind::Lpf, 0, 0, 2.0);
        assert!(!w.lpf.dirty[0]);
        w.set_param(EffectKind::Lpf, 0, 0, 300.0);
        assert!(w.lpf.dirty[0]);
    }

    #[test]
    fn disabled_effect_passes_through() {
        let mut meta = EffectWorld::new();
        let mut lpf = LpfWorld::new();
        let id = EntityId {
            index: 0,
            generation: 0,
        };
        let state_idx = lpf.spawn(id, 1000.0, 0.707).unwrap();
        meta.spawn_with_id(
            id,
            EffectKind::Lpf,
            0,
            Owner::Bus(0),
            EffectPosition::Pre,
            0,
            state_idx,
        );
        lpf.set_sample_rate(44100.0);
        meta.set_enabled(id, false);

        let mut buf = vec![0.5_f32; 256];
        let original = buf.clone();
        let mut worlds = EffectWorlds::new();
        worlds.lpf = lpf;
        EffectSystem::apply_chain(&mut meta, &mut worlds, &[id], &mut buf, 1);
        assert_eq!(buf, original, "disabled effect must pass through");
    }
}
