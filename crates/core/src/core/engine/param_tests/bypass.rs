//! エフェクトのオン・オフと、いまの値では音を変えないエフェクトを飛ばす処理。

use super::*;
use crate::effect::{
    CompressorParam, EffectId, EffectKind, EffectParamId, EffectPosition, EffectTarget, HpfParam,
    LimiterParam, LpfParam, PeakingEqParam, ReverbParam,
};

const TONE: f32 = 220.0;

fn tone() -> Vec<f32> {
    sine(4800, TONE)
}

/// (種別, 音を変えない設定, 音を大きく変える設定)。Limiter には音を変えない設定がない。
type Case = (EffectKind, &'static [(u8, f32)], &'static [(u8, f32)]);

const CASES: [Case; 6] = [
    (
        EffectKind::Lpf,
        &[(LpfParam::Cutoff as u8, 20_000.0)],
        &[(LpfParam::Cutoff as u8, 200.0)],
    ),
    (
        EffectKind::Hpf,
        &[(HpfParam::Cutoff as u8, 20.0)],
        &[(HpfParam::Cutoff as u8, 1000.0)],
    ),
    (
        EffectKind::PeakingEq,
        &[
            (PeakingEqParam::CenterHz as u8, TONE),
            (PeakingEqParam::GainDb as u8, 0.0),
        ],
        &[(PeakingEqParam::GainDb as u8, -24.0)],
    ),
    (
        EffectKind::Reverb,
        &[(ReverbParam::Wet as u8, 0.0), (ReverbParam::Dry as u8, 1.0)],
        &[(ReverbParam::Wet as u8, 0.5), (ReverbParam::Dry as u8, 0.3)],
    ),
    (
        EffectKind::Compressor,
        &[
            (CompressorParam::Ratio as u8, 1.0),
            (CompressorParam::MakeupDb as u8, 0.0),
        ],
        &[
            (CompressorParam::ThresholdDb as u8, -40.0),
            (CompressorParam::Ratio as u8, 8.0),
        ],
    ),
    (
        EffectKind::Limiter,
        &[],
        &[(LimiterParam::CeilingDb as u8, -30.0)],
    ),
];

impl Rig {
    fn set(&mut self, id: EffectId, kind: EffectKind, values: &[(u8, f32)]) {
        for &(param, value) in values {
            let ok = match kind {
                EffectKind::Lpf => self.core.set_effect_param(id, Raw::<0>(param), value),
                EffectKind::Hpf => self.core.set_effect_param(id, Raw::<1>(param), value),
                EffectKind::Reverb => self.core.set_effect_param(id, Raw::<2>(param), value),
                EffectKind::Compressor => self.core.set_effect_param(id, Raw::<3>(param), value),
                EffectKind::PeakingEq => self.core.set_effect_param(id, Raw::<4>(param), value),
                EffectKind::Limiter => self.core.set_effect_param(id, Raw::<5>(param), value),
            };
            assert!(ok);
        }
    }
}

/// 種別と番号だけで書くための型。
#[derive(Clone, Copy)]
struct Raw<const K: u8>(u8);

impl<const K: u8> EffectParamId for Raw<K> {
    const KIND: EffectKind = [
        EffectKind::Lpf,
        EffectKind::Hpf,
        EffectKind::Reverb,
        EffectKind::Compressor,
        EffectKind::PeakingEq,
        EffectKind::Limiter,
    ][K as usize];
    fn as_u8(self) -> u8 {
        self.0
    }
}

/// 波形の折れ (2 階差分) の最大。鳴らしている正弦波では約 0.0004、段差があるとその大きさになる。
fn kink(out: &[f32]) -> f32 {
    out.windows(3)
        .map(|w| (w[2] - 2.0 * w[1] + w[0]).abs())
        .fold(0.0, f32::max)
}

/// `change(rig, 回)` を 1 回ずつ挟みながら描画し、段差が出ないことを確かめる。
#[track_caller]
fn assert_no_steps(r: &mut Rig, name: &str, mut change: impl FnMut(&mut Rig, usize)) {
    r.run(50);
    let mut out = r.block();
    for i in 0..12 {
        change(r, i);
        for _ in 0..3 {
            out.extend(r.block());
        }
    }
    assert!(kink(&out) < 0.01, "{name}: 段差 {}", kink(&out));
}

#[test]
fn toggling_a_bus_effect_has_no_step() {
    for (kind, _, active) in CASES {
        let mut r = Rig::new();
        let bus = r.core.create_bus(1.0).unwrap();
        let fx = r.effect(bus, kind);
        r.set(fx, kind, active);
        r.play_into(bus, &tone());
        assert_no_steps(&mut r, &format!("{kind:?}"), |r, i| {
            assert!(r.core.set_effect_enabled(fx, i % 2 == 1));
        });
    }
}

#[test]
fn toggling_a_voice_effect_has_no_step() {
    for (kind, _, active) in &CASES[..3] {
        let mut r = Rig::new();
        let c = r.clip_of(&tone(), 1, &[], |_| {});
        let p = r.core.play_sound(c, r.emitter, 1.0, 1.0).unwrap();
        r.run(1);
        let fx = r
            .core
            .add_effect(EffectTarget::Playing(p), *kind, EffectPosition::Pre)
            .unwrap();
        r.set(fx, *kind, active);
        assert_no_steps(&mut r, &format!("{kind:?}"), |r, i| {
            assert!(r.core.set_effect_enabled(fx, i % 2 == 1));
        });
    }
}

/// 音を変えない設定に入るときも出るときも、段差が出ない。
#[test]
fn reaching_and_leaving_a_neutral_setting_has_no_step() {
    for (kind, neutral, active) in &CASES[..5] {
        let mut r = Rig::new();
        let bus = r.core.create_bus(1.0).unwrap();
        let fx = r.effect(bus, *kind);
        r.set(fx, *kind, neutral);
        r.play_into(bus, &tone());
        r.run(20);
        let dry = peak(&r.block());
        assert_no_steps(&mut r, &format!("{kind:?}"), |r, i| {
            r.set(fx, *kind, if i % 2 == 0 { active } else { neutral });
        });
        r.set(fx, *kind, active);
        r.run(20);
        let wet = peak(&r.block());
        assert!((wet - dry).abs() > 0.1 * dry, "{kind:?}: 効いていない");
    }
}

/// 音を変えない設定のエフェクトは、入力を 1 ビットも変えない。
#[test]
fn neutral_effects_are_skipped() {
    let render = |case: Option<&Case>| {
        let mut r = Rig::new();
        let bus = r.core.create_bus(1.0).unwrap();
        if let Some((kind, neutral, _)) = case {
            let fx = r.effect(bus, *kind);
            r.set(fx, *kind, neutral);
        }
        r.play_into(bus, &tone());
        (0..10).flat_map(|_| r.block()).collect::<Vec<f32>>()
    };
    let plain = render(None);
    for case in &CASES[..5] {
        assert!(render(Some(case)) == plain, "{:?}", case.0);
    }
}

/// Reverb を止めている間に音が消えたら、戻したときに前の残響は鳴らない。
#[test]
fn a_reverb_does_not_replay_its_old_tail() {
    let (kind, neutral, active) = CASES[3];
    for by_param in [false, true] {
        let mut r = Rig::new();
        let bus = r.core.create_bus(1.0).unwrap();
        let fx = r.effect(bus, kind);
        r.set(fx, kind, active);
        r.play_into(bus, &tone());
        r.run(50);
        let switch = |r: &mut Rig, on: bool| {
            if by_param {
                r.set(fx, kind, if on { active } else { neutral });
            } else {
                assert!(r.core.set_effect_enabled(fx, on));
            }
        };
        switch(&mut r, false);
        r.run(2);
        assert!(r.core.stop_all());
        r.run(10);
        assert_eq!(peak(&r.block()), 0.0);
        switch(&mut r, true);
        for _ in 0..20 {
            let p = peak(&r.block());
            assert!(p < 1e-6, "前の残響が鳴った: {p}");
        }
        // 止める前と同じように、新しい音には効く。
        r.play_into(bus, &tone());
        r.run(50);
        assert!(r.core.stop_all());
        r.run(3);
        assert!(peak(&r.block()) > 1e-3, "残響が付いていない");
    }
}

/// (種別, 行き来する 2 つの設定)。マスターの上限で折れないよう、大きくしすぎない。
type Jump = (EffectKind, [&'static [(u8, f32)]; 2]);

const JUMPS: [Jump; 6] = [
    (EffectKind::Lpf, [&[(0, 200.0)], &[(0, 19_000.0)]]),
    (EffectKind::Lpf, [&[(0, 200.0)], &[(0, 5000.0)]]),
    (
        EffectKind::Lpf,
        [&[(0, 200.0), (1, 8.0)], &[(0, 19_000.0), (1, 0.7)]],
    ),
    (EffectKind::Hpf, [&[(0, 1000.0)], &[(0, 30.0)]]),
    (
        EffectKind::PeakingEq,
        [&[(0, TONE), (2, -24.0)], &[(0, TONE), (2, 12.0)]],
    ),
    (
        EffectKind::PeakingEq,
        [&[(0, TONE), (2, 12.0)], &[(0, 15_000.0), (2, 12.0)]],
    ),
];

/// カットオフなどを一気に変えても、波形が跳ねない。
#[test]
fn jumping_a_bus_filter_has_no_step() {
    for (kind, settings) in JUMPS {
        let mut r = Rig::new();
        let bus = r.core.create_bus(0.2).unwrap();
        let fx = r.effect(bus, kind);
        r.set(fx, kind, settings[0]);
        r.play_into(bus, &tone());
        assert_no_steps(&mut r, &format!("{kind:?} {settings:?}"), |r, i| {
            r.set(fx, kind, settings[(i + 1) % 2]);
        });
    }
}

#[test]
fn jumping_a_voice_filter_has_no_step() {
    for (kind, settings) in JUMPS {
        let mut r = Rig::new();
        let c = r.clip_of(&tone(), 1, &[], |_| {});
        let p = r.core.play_sound(c, r.emitter, 0.2, 1.0).unwrap();
        r.run(1);
        let fx = r
            .core
            .add_effect(EffectTarget::Playing(p), kind, EffectPosition::Pre)
            .unwrap();
        r.set(fx, kind, settings[0]);
        assert_no_steps(&mut r, &format!("{kind:?} {settings:?}"), |r, i| {
            r.set(fx, kind, settings[(i + 1) % 2]);
        });
    }
}

/// ゲームの値でかけるボイス内蔵の LPF も、一気に変えて跳ねない。素通し (0) との行き来も含む。
#[test]
fn jumping_the_built_in_low_pass_has_no_step() {
    for channels in [1, 2] {
        for from in [0.0, 0.1] {
            let mut r = Rig::new();
            let p = r.param(1.0, 0.0);
            let l = r.link(p, GameParamTarget::LowPass, &[from, 1.0]);
            let samples: Vec<f32> = tone()
                .iter()
                .flat_map(|&s| std::iter::repeat_n(s, usize::from(channels)))
                .collect();
            let c = r.clip_of(&samples, channels, &[l], |_| {});
            r.play(c);
            assert_no_steps(&mut r, &format!("{channels} ch, {from}"), |r, i| {
                assert!(r.core.set_game_param(p, (i % 2) as f32));
            });
        }
    }
}

/// 新しい設定へは 1 コールバックで移り終わり、最初からその設定だったときと同じ音になる。
#[test]
fn a_jump_ends_at_the_new_setting() {
    for (kind, settings) in JUMPS {
        let render = |start: usize| {
            let mut r = Rig::new();
            let bus = r.core.create_bus(1.0).unwrap();
            let fx = r.effect(bus, kind);
            r.set(fx, kind, settings[start]);
            r.play_into(bus, &tone());
            r.run(20);
            r.set(fx, kind, settings[1]);
            r.run(20);
            r.block()
        };
        let (jumped, steady) = (render(0), render(1));
        let diff: Vec<f32> = jumped.iter().zip(&steady).map(|(a, b)| a - b).collect();
        assert!(peak(&diff) < 1e-3, "{kind:?}");
    }
}

/// `cargo test --release -p nezia --lib measure_bypass -- --ignored --nocapture`
#[test]
#[ignore = "計測用"]
fn measure_bypass_cpu() {
    for (kind, neutral, active) in &CASES {
        let t = [Some(*neutral), Some(*active), None].map(|values| {
            let mut r = Rig::new();
            for _ in 0..4 {
                let bus = r.core.create_bus(1.0).unwrap();
                if let Some(values) = values {
                    let fx = r.effect(bus, *kind);
                    r.set(fx, *kind, values);
                }
                r.play_into(bus, &tone());
            }
            r.run(20);
            time_blocks(&mut r, 6000)
        });
        println!(
            "{kind:?} 4 個: 音を変えない設定 {:.2} / 効いている {:.2} / エフェクトなし {:.2} us",
            t[0], t[1], t[2]
        );
    }
}

/// 設定を一気に変えたときの跳ね (音の大きさに対する 2 階差分の最大) を出す。
#[test]
#[ignore = "計測用"]
fn measure_filter_jumps() {
    for (kind, settings) in JUMPS {
        let mut r = Rig::new();
        let bus = r.core.create_bus(0.2).unwrap();
        let fx = r.effect(bus, kind);
        r.play_into(bus, &tone());
        let mut out = Vec::new();
        for i in 0..40 {
            r.set(fx, kind, settings[i % 2]);
            for _ in 0..3 {
                out.extend(r.block());
            }
        }
        let out = &out[BLOCK * 30..];
        let kink = kink(out) / peak(out);
        println!("{kind:?} {settings:?}: {kink:.4}");
    }
}

/// `cargo test --release -p nezia --lib measure_voice_filter -- --ignored --nocapture`
#[test]
#[ignore = "計測用"]
fn measure_voice_filter_cpu() {
    let [closed, open] = JUMPS[1].1;
    for moving in [false, true] {
        let mut r = Rig::new();
        let mut effects = Vec::new();
        for _ in 0..16 {
            let c = r.clip_of(&tone(), 1, &[], |_| {});
            let p = r.core.play_sound(c, r.emitter, 0.05, 1.0).unwrap();
            r.run(1);
            let target = EffectTarget::Playing(p);
            let fx = r
                .core
                .add_effect(target, EffectKind::Lpf, EffectPosition::Pre)
                .unwrap();
            r.set(fx, EffectKind::Lpf, closed);
            effects.push(fx);
        }
        r.run(20);
        let mut data = vec![0.0; BLOCK * 2];
        let mut t: Vec<f32> = (0..3000)
            .map(|k| {
                if moving {
                    for &fx in &effects {
                        r.set(fx, EffectKind::Lpf, [open, closed][k % 2]);
                    }
                }
                r.core.pump();
                let s = std::time::Instant::now();
                r.audio.process(&mut data);
                s.elapsed().as_secs_f32() * 1e6
            })
            .collect();
        t.sort_by(f32::total_cmp);
        println!("LPF つき 16 ボイス 動く {moving}: {:.2} us", t[t.len() / 2]);
    }
}
