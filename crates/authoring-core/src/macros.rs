//! 意図マクロ: 「こもり」のような意図と強さ (`amount` 0〜1) から、エフェクトの設定を求める。
//! 設計は `docs/design/authoring/intent-macro.md`。
//!
//! 状態は持たない。結果は普通のエフェクトの設定で、使う側はマクロだったことを知らなくてよい。

use nezia_core::EffectKind;

/// 1 つの意図。
#[derive(Debug)]
pub struct Macro {
    /// 指定に使う名前 (小文字)。
    pub name: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    /// サウンドに付けられるか。残響はバスでしか使えない。
    pub on_sound: bool,
    /// サウンドで `amount` をゲームの値につなげるか。`GameParamTarget::LowPass` のカーブに
    /// `amount` をそのまま使う。
    pub low_pass_link: bool,
    effects: &'static [Recipe],
}

/// エフェクト 1 つ分の作り方。`params` はそのエフェクトのパラメータの番号順。
#[derive(Debug)]
struct Recipe {
    kind: EffectKind,
    params: &'static [Param],
}

/// パラメータの値が `amount` でどう決まるか。
#[derive(Debug, Clone, Copy)]
enum Param {
    Fixed(f32),
    Linear(f32, f32),
    /// 周波数。音の高さとして均等に動くように、対数で動かす。
    Hz(f32, f32),
}

impl Param {
    fn at(self, amount: f32) -> f32 {
        match self {
            Self::Fixed(v) => v,
            Self::Linear(from, to) => from * (1.0 - amount) + to * amount,
            Self::Hz(from, to) => from * (to / from).powf(amount),
        }
    }
}

/// エフェクトの設定。`params` はそのエフェクトのパラメータの番号順 (`LpfParam` など)。
#[derive(Debug, Clone, PartialEq)]
pub struct EffectSetting {
    pub kind: EffectKind,
    pub params: Vec<f32>,
}

/// `amount` で動くパラメータ 1 つの、`amount` 0〜1 を等間隔に並べた値。
#[derive(Debug, Clone, PartialEq)]
pub struct Curve {
    /// [`Macro::resolve`] が返す並びの番号。
    pub effect: usize,
    pub param: u8,
    pub points: Vec<f32>,
}

const BUTTERWORTH: Param = Param::Fixed(std::f32::consts::FRAC_1_SQRT_2);

/// 同梱するマクロ。`amount` 0 で元の音に聞こえ、1 で最も強い。
pub static MACROS: &[Macro] = &[
    Macro {
        name: "muffle",
        label: "こもり",
        description: "壁や布の向こうで鳴っているように、高い音を削る",
        on_sound: true,
        low_pass_link: true,
        // 範囲はボイス内蔵の LPF (`GameParamTarget::LowPass`) と同じ。
        effects: &[Recipe {
            kind: EffectKind::Lpf,
            params: &[Param::Hz(20_000.0, 200.0), BUTTERWORTH],
        }],
    },
    Macro {
        name: "telephone",
        label: "電話越し",
        description: "電話や無線のように、低い音と高い音を削る",
        on_sound: true,
        low_pass_link: false,
        effects: &[
            Recipe {
                kind: EffectKind::Hpf,
                params: &[Param::Hz(20.0, 450.0), BUTTERWORTH],
            },
            Recipe {
                kind: EffectKind::Lpf,
                params: &[Param::Hz(20_000.0, 3_000.0), BUTTERWORTH],
            },
        ],
    },
    Macro {
        name: "distance",
        label: "距離感",
        description: "遠くで鳴っているように、高い音を削って残響を増やす",
        on_sound: false,
        low_pass_link: false,
        effects: &[
            Recipe {
                kind: EffectKind::Lpf,
                params: &[Param::Hz(20_000.0, 1_500.0), BUTTERWORTH],
            },
            Recipe {
                kind: EffectKind::Reverb,
                // room size / damping / wet / dry / width
                params: &[
                    Param::Fixed(0.7),
                    Param::Fixed(0.5),
                    Param::Linear(0.0, 0.5),
                    Param::Linear(1.0, 0.35),
                    Param::Fixed(1.0),
                ],
            },
        ],
    },
];

/// 名前から引く (大文字小文字は区別しない)。
#[must_use]
pub fn find(name: &str) -> Option<&'static Macro> {
    MACROS.iter().find(|m| m.name.eq_ignore_ascii_case(name))
}

impl Macro {
    /// `amount` のときのエフェクトの設定を、つなぐ順に返す。`amount` は 0〜1 に丸める。
    /// 数と並びは `amount` によらない。
    #[must_use]
    pub fn resolve(&self, amount: f32) -> Vec<EffectSetting> {
        let amount = clamp(amount);
        self.effects
            .iter()
            .map(|e| EffectSetting {
                kind: e.kind,
                params: e.params.iter().map(|p| p.at(amount)).collect(),
            })
            .collect()
    }

    /// `amount` で動くパラメータの表。`points` が 2 未満なら空。
    #[must_use]
    pub fn curves(&self, points: usize) -> Vec<Curve> {
        if points < 2 {
            return Vec::new();
        }
        let last = (points - 1) as f32;
        let mut out = Vec::new();
        for (effect, recipe) in self.effects.iter().enumerate() {
            for (param, p) in recipe.params.iter().enumerate() {
                if matches!(p, Param::Fixed(_)) {
                    continue;
                }
                out.push(Curve {
                    effect,
                    param: param as u8,
                    points: (0..points).map(|i| p.at(i as f32 / last)).collect(),
                });
            }
        }
        out
    }
}

fn clamp(amount: f32) -> f32 {
    if amount.is_nan() {
        0.0
    } else {
        amount.clamp(0.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nezia_core::{LpfParam, ReverbParam};

    fn near(got: f32, want: f32) {
        assert!((got - want).abs() <= want.abs() * 1e-4, "{got} != {want}");
    }

    /// 0 では、どのエフェクトも音を (ほとんど) 変えない値になる。
    #[test]
    fn zero_leaves_the_sound_alone() {
        for m in MACROS {
            for e in m.resolve(0.0) {
                match e.kind {
                    EffectKind::Lpf => near(e.params[0], 20_000.0),
                    EffectKind::Hpf => near(e.params[0], 20.0),
                    EffectKind::Reverb => {
                        assert_eq!(e.params[ReverbParam::Wet as usize], 0.0);
                        assert_eq!(e.params[ReverbParam::Dry as usize], 1.0);
                    }
                    other => panic!("{}: {other:?} の素通しの値を決めていない", m.name),
                }
            }
        }
    }

    #[test]
    fn params_match_the_effect() {
        for m in MACROS {
            for e in m.effects {
                let want = match e.kind {
                    EffectKind::Lpf | EffectKind::Hpf => 2,
                    EffectKind::Reverb => 5,
                    other => panic!("{}: {other:?} の数を書いていない", m.name),
                };
                assert_eq!(e.params.len(), want, "{}", m.name);
            }
            let voice_ok = |e: &Recipe| matches!(e.kind, EffectKind::Lpf | EffectKind::Hpf);
            assert_eq!(m.on_sound, m.effects.iter().all(voice_ok), "{}", m.name);
        }
    }

    #[test]
    fn frequency_moves_by_pitch() {
        let m = find("Muffle").unwrap();
        // 20 kHz と 200 Hz の、音の高さでの真ん中。
        near(m.resolve(0.5)[0].params[LpfParam::Cutoff as usize], 2_000.0);
        near(m.resolve(9.0)[0].params[0], 200.0);
        near(m.resolve(f32::NAN)[0].params[0], 20_000.0);
    }

    /// 表を引いた値が、その強さで求めた設定と同じになる。
    #[test]
    fn curves_agree_with_resolve() {
        for m in MACROS {
            let curves = m.curves(5);
            assert!(!curves.is_empty());
            for i in 0..5 {
                let settings = m.resolve(i as f32 / 4.0);
                for c in &curves {
                    assert_eq!(c.points[i], settings[c.effect].params[c.param as usize]);
                }
            }
            assert!(m.curves(1).is_empty());
        }
    }

    #[test]
    fn names_are_unique() {
        for m in MACROS {
            assert!(std::ptr::eq(find(m.name).unwrap(), m));
        }
        assert!(find("nope").is_none());
    }
}
