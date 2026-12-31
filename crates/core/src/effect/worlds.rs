//! 種別別 World (LPF / HPF / Reverb / Compressor / PeakingEq / Limiter) を 1 構造体に束ねる。
//!
//! `EffectKind` ごとに独立した `*World` を全関数の引数に個別に糸通すと、種別追加のたびに
//! 数十ファイルのシグネチャに変更が波及していた。本構造体はそれらを単一引数で持ち回るための
//! 単純な「束」であり、フィールドアクセスは inline 展開されるためパフォーマンス影響はない。
//!
//! 借用面は **すべての呼び出し側が 6 World を同時に `&mut` で扱う** 既存挙動を踏襲しているため、
//! 種別単位の split borrow には依存していない。必要な箇所では `&mut worlds.compressor` のように
//! フィールド単位で借用すれば従来 API もそのまま呼べる。

use super::{
    CompressorParam, CompressorWorld, EffectKind, HpfParam, HpfWorld, LimiterParam, LimiterWorld,
    LpfParam, LpfWorld, PeakingEqParam, PeakingEqWorld, ReverbParam, ReverbWorld,
};

/// 種別別 World の束。
///
/// フィールドは公開してあるので、種別単独の借用が必要な箇所 (例: bus_system::apply_sends の
/// CompressorSidechain dest) からは `&mut worlds.compressor` のように直接アクセスできる。
pub struct EffectWorlds {
    pub lpf: LpfWorld,
    pub hpf: HpfWorld,
    pub reverb: ReverbWorld,
    pub compressor: CompressorWorld,
    pub peq: PeakingEqWorld,
    pub limiter: LimiterWorld,
}

impl Default for EffectWorlds {
    fn default() -> Self {
        Self::new()
    }
}

impl EffectWorlds {
    pub fn new() -> Self {
        Self::with_capacity(
            crate::config::DEFAULT_MAX_REVERBS,
            crate::config::DEFAULT_MAX_COMPRESSORS,
        )
    }

    /// Reverb / Compressor の上限を指定して生成する (他の種別は固定の上限)。
    pub fn with_capacity(max_reverbs: usize, max_compressors: usize) -> Self {
        Self {
            lpf: LpfWorld::new(),
            hpf: HpfWorld::new(),
            reverb: ReverbWorld::with_capacity(max_reverbs),
            compressor: CompressorWorld::with_capacity(max_compressors),
            peq: PeakingEqWorld::new(),
            limiter: LimiterWorld::new(),
        }
    }

    /// パラメータの今の値。種別にない番号か、無い行なら `None`。
    #[must_use]
    pub fn param(&self, kind: EffectKind, state: u32, param: u8) -> Option<f32> {
        let i = state as usize;
        match kind {
            EffectKind::Lpf => match param {
                p if p == LpfParam::Cutoff as u8 => self.lpf.cutoffs().get(i).copied(),
                p if p == LpfParam::Q as u8 => self.lpf.qs().get(i).copied(),
                _ => None,
            },
            EffectKind::Hpf => match param {
                p if p == HpfParam::Cutoff as u8 => self.hpf.cutoffs().get(i).copied(),
                p if p == HpfParam::Q as u8 => self.hpf.qs().get(i).copied(),
                _ => None,
            },
            EffectKind::Reverb => {
                let (room_size, damping, wet, dry, width) = self.reverb.params_at(state)?;
                match param {
                    p if p == ReverbParam::RoomSize as u8 => Some(room_size),
                    p if p == ReverbParam::Damping as u8 => Some(damping),
                    p if p == ReverbParam::Wet as u8 => Some(wet),
                    p if p == ReverbParam::Dry as u8 => Some(dry),
                    p if p == ReverbParam::Width as u8 => Some(width),
                    _ => None,
                }
            }
            EffectKind::Compressor => {
                let (threshold, ratio, attack, release, knee, makeup) =
                    self.compressor.params_at(state)?;
                match param {
                    p if p == CompressorParam::ThresholdDb as u8 => Some(threshold),
                    p if p == CompressorParam::Ratio as u8 => Some(ratio),
                    p if p == CompressorParam::AttackMs as u8 => Some(attack),
                    p if p == CompressorParam::ReleaseMs as u8 => Some(release),
                    p if p == CompressorParam::KneeDb as u8 => Some(knee),
                    p if p == CompressorParam::MakeupDb as u8 => Some(makeup),
                    _ => None,
                }
            }
            EffectKind::PeakingEq => match param {
                p if p == PeakingEqParam::CenterHz as u8 => self.peq.center_hzs().get(i).copied(),
                p if p == PeakingEqParam::Q as u8 => self.peq.qs().get(i).copied(),
                p if p == PeakingEqParam::GainDb as u8 => self.peq.gain_dbs().get(i).copied(),
                _ => None,
            },
            EffectKind::Limiter => {
                let (ceiling, release) = self.limiter.params_at(state)?;
                match param {
                    p if p == LimiterParam::CeilingDb as u8 => Some(ceiling),
                    p if p == LimiterParam::ReleaseMs as u8 => Some(release),
                    _ => None,
                }
            }
        }
    }

    /// パラメータを書く。今と同じ値なら何もしない (係数を計算し直さない)。
    pub fn set_param(&mut self, kind: EffectKind, state: u32, param: u8, value: f32) {
        match self.param(kind, state, param) {
            Some(now) if now != value => {}
            _ => return,
        }
        match kind {
            EffectKind::Lpf => match param {
                p if p == LpfParam::Cutoff as u8 => self.lpf.set_cutoff(state, value),
                _ => self.lpf.set_q(state, value),
            },
            EffectKind::Hpf => match param {
                p if p == HpfParam::Cutoff as u8 => self.hpf.set_cutoff(state, value),
                _ => self.hpf.set_q(state, value),
            },
            EffectKind::Reverb => match param {
                p if p == ReverbParam::RoomSize as u8 => self.reverb.set_room_size(state, value),
                p if p == ReverbParam::Damping as u8 => self.reverb.set_damping(state, value),
                p if p == ReverbParam::Wet as u8 => self.reverb.set_wet(state, value),
                p if p == ReverbParam::Dry as u8 => self.reverb.set_dry(state, value),
                _ => self.reverb.set_width(state, value),
            },
            EffectKind::Compressor => {
                let c = &mut self.compressor;
                match param {
                    p if p == CompressorParam::ThresholdDb as u8 => {
                        c.set_threshold_db(state, value)
                    }
                    p if p == CompressorParam::Ratio as u8 => c.set_ratio(state, value),
                    p if p == CompressorParam::AttackMs as u8 => c.set_attack_ms(state, value),
                    p if p == CompressorParam::ReleaseMs as u8 => c.set_release_ms(state, value),
                    p if p == CompressorParam::KneeDb as u8 => c.set_knee_db(state, value),
                    _ => c.set_makeup_db(state, value),
                }
            }
            EffectKind::PeakingEq => match param {
                p if p == PeakingEqParam::CenterHz as u8 => self.peq.set_center_hz(state, value),
                p if p == PeakingEqParam::Q as u8 => self.peq.set_q(state, value),
                _ => self.peq.set_gain_db(state, value),
            },
            EffectKind::Limiter => match param {
                p if p == LimiterParam::CeilingDb as u8 => {
                    self.limiter.set_ceiling_db(state, value)
                }
                _ => self.limiter.set_release_ms(state, value),
            },
        }
    }

    /// いまの設定では音を変えないので、処理を飛ばしてよいか。
    ///
    /// Limiter は、いまの音が上限に届くかを見ないと分からないので飛ばさない。
    #[inline]
    pub(super) fn is_neutral(&self, kind: EffectKind, state: u32) -> bool {
        match kind {
            EffectKind::Lpf => self.lpf.is_neutral(state),
            EffectKind::Hpf => self.hpf.is_neutral(state),
            EffectKind::PeakingEq => self.peq.is_neutral(state),
            EffectKind::Reverb => self.reverb.is_neutral(state),
            EffectKind::Compressor => self.compressor.is_neutral(state),
            EffectKind::Limiter => false,
        }
    }

    /// 全種別の `flush_dirty` をまとめて呼ぶ (コールバック冒頭の係数再計算)。
    /// `ReverbWorld::flush_dirty` のみ sample_rate 不要だが内側で吸収する。
    #[inline]
    pub fn flush_dirty(&mut self, sample_rate: f32) {
        self.lpf.set_sample_rate(sample_rate);
        self.hpf.set_sample_rate(sample_rate);
        self.reverb.flush_dirty();
        self.compressor.flush_dirty(sample_rate);
        self.peq.set_sample_rate(sample_rate);
        self.limiter.flush_dirty(sample_rate);
    }

    /// Compressor sidechain buffer のゼロクリア (Send tap 書き込み前の必須前処理)。
    #[inline]
    pub fn clear_compressor_sidechain_buffers(&mut self, sample_count: usize) {
        self.compressor.clear_sidechain_buffers(sample_count);
    }

    /// 全種別 World が確保しているヒープ実バイト数の合計 (`memory_stats` walker 用)。
    pub(crate) fn memory_bytes(&self) -> usize {
        self.lpf.memory_bytes()
            + self.hpf.memory_bytes()
            + self.reverb.memory_bytes()
            + self.compressor.memory_bytes()
            + self.peq.memory_bytes()
            + self.limiter.memory_bytes()
    }
}
