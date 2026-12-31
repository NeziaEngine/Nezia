//! ゲームパラメータの、出力サンプルによるテスト (デバイス不要)。
//!
//! 2D のボイスは素材の振幅がそのまま出る。3D のボイスは、リスナーの正面 5 m・減衰なしで
//! `CENTER` (中央の等パワーパン) が掛かる。

use crate::adpcm::{AdpcmData, AdpcmLayer};
use crate::config::EngineConfig;
use crate::dictionary::LogicalId;
use crate::emitter::EmitterId;
use crate::notification::Notification;
use crate::param::{
    ClipParam, GameParamCurveId, GameParamDef, GameParamId, GameParamSource, GameParamTarget,
    MAX_CLIP_PARAMS, MAX_PARAM_CURVES,
};
use crate::sound_object::{
    ClipCone, ClipParams, ClipSpatial, SequenceJoin, SequenceParams, SoundId,
};
use crate::spatial::AttenuationModel;

use super::EngineCore;
use super::audio_thread::AudioThread;

mod bus;
mod bypass;

const RATE: f32 = 48_000.0;
const BLOCK: usize = 480; // 10 ms
const CENTER: f32 = std::f32::consts::FRAC_1_SQRT_2;
/// 値 0 で無音、1 で元の音量。間は dB で直線。
const FADE: [f32; 2] = [-40.0, 0.0];

struct Rig {
    core: EngineCore,
    audio: AudioThread,
    emitter: EmitterId,
    notes: Vec<Notification>,
}

impl Rig {
    fn new() -> Self {
        Self::with(EngineConfig::default())
    }

    fn with(config: EngineConfig) -> Self {
        let (mut core, audio) = EngineCore::build(&config, RATE, 2);
        let emitter = core.create_emitter().unwrap();
        core.set_emitter_position(emitter, [0.0, 0.0, 5.0]);
        Self {
            core,
            audio,
            emitter,
            notes: Vec::new(),
        }
    }

    /// 範囲 0〜1、端から端まで `seconds` 秒で動く値。
    fn param(&mut self, default: f32, seconds: f32) -> GameParamId {
        self.core
            .register_game_param(&GameParamDef {
                rise_seconds: seconds,
                fall_seconds: seconds,
                ..GameParamDef::new(0.0, 1.0, default)
            })
            .unwrap()
    }

    fn curve(&mut self, target: GameParamTarget, points: &[f32]) -> GameParamCurveId {
        self.core.create_game_param_curve(target, points).unwrap()
    }

    fn link(&mut self, param: GameParamId, target: GameParamTarget, points: &[f32]) -> ClipParam {
        let curve = self.curve(target, points);
        ClipParam { param, curve }
    }

    fn clip_of(
        &mut self,
        samples: &[f32],
        channels: u16,
        links: &[ClipParam],
        edit: impl FnOnce(&mut ClipParams),
    ) -> SoundId {
        let buf = self.core.load_from_pcm(samples, channels, RATE as u32);
        let mut p = ClipParams::new(buf);
        p.looping = true;
        for &l in links {
            assert!(p.add_param(l));
        }
        edit(&mut p);
        self.core.register_clip(&p).unwrap()
    }

    /// 振幅 0.5 の直流をループする 2D の Clip。
    fn clip(&mut self, links: &[ClipParam]) -> SoundId {
        self.clip_of(&[0.5; 4800], 1, links, |_| {})
    }

    fn play(&mut self, sound: SoundId) {
        self.play_on(sound, self.emitter);
    }

    fn play_on(&mut self, sound: SoundId, emitter: EmitterId) {
        self.core.play_sound(sound, emitter, 1.0, 1.0).unwrap();
    }

    /// 1 コールバック (10 ms) 分の左チャンネル。
    fn block(&mut self) -> Vec<f32> {
        let mut data = vec![0.0; BLOCK * 2];
        self.core.pump();
        self.audio.process(&mut data);
        self.core.pump();
        self.core.take_notifications(&mut self.notes);
        data.chunks(2).map(|f| f[0]).collect()
    }

    /// 1 コールバック描画し、最後の振幅を返す。
    fn level(&mut self) -> f32 {
        self.block()[BLOCK - 1]
    }

    fn run(&mut self, blocks: usize) {
        for _ in 0..blocks {
            self.block();
        }
    }

    fn stop(&mut self) {
        assert!(self.core.stop_all());
        self.run(3);
        assert_eq!(self.level(), 0.0);
    }

    fn overflow(&self) -> u32 {
        self.notes
            .iter()
            .map(|n| match n {
                Notification::ParamVoiceOverflow { count } => *count,
                _ => 0,
            })
            .sum()
    }

    fn rows(&mut self) -> usize {
        self.audio.param_voice_count()
    }
}

fn db(v: f32) -> f32 {
    10f32.powf(v / 20.0)
}

/// `FADE` のカーブで値 `t` のときの、振幅 0.5 の素材の出力。
fn faded(t: f32) -> f32 {
    0.5 * db(-40.0 * (1.0 - t))
}

#[track_caller]
fn near(got: f32, want: f32) {
    assert!(
        (got - want).abs() < 2e-3 + want.abs() * 0.01,
        "{got} != {want}"
    );
}

fn spatial(cone: Option<ClipCone>) -> Option<ClipSpatial> {
    Some(ClipSpatial {
        model: AttenuationModel::None,
        min_distance: 1.0,
        max_distance: 500.0,
        rolloff: 1.0,
        doppler_level: 0.0,
        curve: None,
        cone,
    })
}

fn sine(len: usize, hz: f32) -> Vec<f32> {
    (0..len)
        .map(|i| 0.5 * (std::f32::consts::TAU * hz * i as f32 / RATE).sin())
        .collect()
}

fn peak(out: &[f32]) -> f32 {
    out.iter().fold(0.0, |m, v| m.max(v.abs()))
}

fn rising_edges(out: &[f32]) -> usize {
    out.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count()
}

/// 鳴り始めの 1 サンプル目から、今の値の音量になる (前の値から動き始めない)。
#[test]
fn a_voice_starts_at_the_current_value() {
    let mut r = Rig::new();
    let p = r.param(0.5, 1.0);
    let l = r.link(p, GameParamTarget::Volume, &FADE);
    let c = r.clip(&[l]);
    r.play(c);
    let out = r.block();
    near(out[0], faded(0.5));
    near(out[BLOCK - 1], faded(0.5));
    r.stop();
    assert!(r.core.set_game_param(p, 1.0));
    r.play(c);
    near(r.block()[0], faded(1.0));
    // 書くのと鳴らすのが同じフレームでも、上書きから始まる。
    r.stop();
    assert!(r.core.set_emitter_game_param(r.emitter, p, 0.25));
    r.play(c);
    near(r.block()[0], faded(0.25));
}

/// 鳴っている間は、決めた速さで目標へ近づく。範囲外は丸め、おかしな値は受けない。
#[test]
fn a_sounding_voice_follows_at_the_set_speed() {
    let mut r = Rig::new();
    let p = r
        .core
        .register_game_param(&GameParamDef {
            rise_seconds: 0.1,
            fall_seconds: 0.05,
            ..GameParamDef::new(0.0, 100.0, 0.0)
        })
        .unwrap();
    let l = r.link(p, GameParamTarget::Volume, &FADE);
    let c = r.clip(&[l]);
    r.play(c);
    near(r.level(), faded(0.0));
    assert!(r.core.set_game_param(p, 1000.0));
    for i in 1..=10 {
        near(r.level(), faded(i as f32 / 10.0));
    }
    near(r.level(), faded(1.0));
    assert!(!r.core.set_game_param(p, f32::NAN));
    assert!(r.core.set_game_param(p, -5.0));
    for i in 1..=5 {
        near(r.level(), faded(1.0 - i as f32 / 5.0));
    }
    near(r.level(), faded(0.0));
}

#[test]
fn an_override_wins_and_returns_smoothly() {
    let mut r = Rig::new();
    let p = r.param(0.0, 0.1);
    let l = r.link(p, GameParamTarget::Volume, &FADE);
    let c = r.clip(&[l]);
    let other = r.core.create_emitter().unwrap();
    r.play(c);
    near(r.level(), faded(0.0));
    // 鳴っている途中で上書きすると、全体の値から追いかける。
    assert!(r.core.set_emitter_game_param(r.emitter, p, 1.0));
    near(r.level(), faded(0.1));
    r.run(9);
    near(r.level(), faded(1.0));
    // 全体の値を変えても、上書きしたエミッターには効かない。
    assert!(r.core.set_game_param(p, 0.5));
    r.run(10);
    near(r.level(), faded(1.0));
    // 外すと全体の値へ追いかけて戻る。戻る途中で付け直しても飛ばない。
    assert!(r.core.clear_emitter_game_param(r.emitter, p));
    assert!(!r.core.clear_emitter_game_param(r.emitter, p));
    near(r.level(), faded(0.9));
    assert!(r.core.set_emitter_game_param(r.emitter, p, 1.0));
    near(r.level(), faded(1.0));
    assert!(r.core.clear_emitter_game_param(r.emitter, p));
    r.run(10);
    near(r.level(), faded(0.5));
    // 戻った後は、全体の値で動く。
    assert!(r.core.set_game_param(p, 0.0));
    r.run(10);
    near(r.level(), faded(0.0));
    r.stop();
    // 別のエミッターには、最初から全体の値が効く。
    r.play_on(c, other);
    near(r.level(), faded(0.0));
}

#[test]
fn batch_writes_only_live_emitters() {
    let mut r = Rig::new();
    let p = r.param(0.0, 0.0);
    let l = r.link(p, GameParamTarget::Volume, &FADE);
    let c = r.clip(&[l]);
    let dead = r.core.create_emitter().unwrap();
    assert!(r.core.destroy_emitter(dead, false));
    let n = r
        .core
        .batch_set_emitter_game_param(p, [(r.emitter, 1.0), (dead, 1.0)]);
    assert_eq!(n, 1);
    assert!(!r.core.set_emitter_game_param(dead, p, 1.0));
    assert!(!r.core.clear_emitter_game_param(dead, p));
    r.play(c);
    near(r.level(), faded(1.0));
}

/// 破棄したエミッターの音は最後まで自分の値で鳴り、同じスロットを使い回した次のエミッターには
/// 残らない。
#[test]
fn values_do_not_leak_to_the_next_emitter_in_the_slot() {
    let mut r = Rig::with(EngineConfig {
        max_emitters: 4,
        max_param_overrides: 4,
        ..EngineConfig::default()
    });
    let p = r.param(0.0, 0.0);
    let l = r.link(p, GameParamTarget::Volume, &FADE);
    let one_shot = r.clip_of(&[0.2; 2400], 1, &[l], |p| p.looping = false);
    let mut slots = std::collections::HashSet::new();
    for _ in 0..40 {
        let e = r.core.create_emitter().unwrap();
        slots.insert(e.index);
        r.play_on(one_shot, e);
        near(r.level(), 0.4 * faded(0.0));
        assert!(r.core.set_emitter_game_param(e, p, 1.0));
        r.play_on(one_shot, e);
        // 撃ちっぱなし: 発音の要求と同じフレームに破棄しても、残りは自分の値で鳴る。
        assert!(r.core.destroy_emitter(e, false));
        near(r.level(), 0.4);
        r.run(8);
        assert_eq!(r.level(), 0.0);
    }
    assert!(slots.len() < 5, "スロットを使い回していること");
    // 上書きの行も全部返っている。
    let e = r.emitter;
    for _ in 0..3 {
        let q = r.param(0.0, 0.0);
        assert!(r.core.set_emitter_game_param(e, q, 1.0));
    }
    assert!(r.core.set_emitter_game_param(e, p, 1.0));
}

#[test]
fn pitch_and_volume_stack_and_do_not_touch_the_original() {
    let mut r = Rig::new();
    let p = r.param(1.0, 0.0);
    let octave = r.link(p, GameParamTarget::Pitch, &[0.0, 12.0]);
    let half = r.link(p, GameParamTarget::Volume, &[0.0, -6.0]);
    let c = r.clip_of(&sine(48_000, 1000.0), 1, &[octave, half, half], |_| {});
    r.play(c);
    r.run(2);
    let out: Vec<f32> = (0..10).flat_map(|_| r.block()).collect();
    let edges = rising_edges(&out);
    assert!((199..=201).contains(&edges), "{edges}");
    near(peak(&out), 0.5 * db(-12.0));
    assert!(r.core.set_game_param(p, 0.0));
    r.run(1);
    let out: Vec<f32> = (0..10).flat_map(|_| r.block()).collect();
    let edges = rising_edges(&out);
    assert!((99..=101).contains(&edges), "{edges}");
    near(peak(&out), 0.5);
}

/// 2D / 3D のどちらでもこもり、コーンのこもりとは足し合わせる。量が 0 なら素通し。
#[test]
fn low_pass_in_2d_3d_and_with_a_cone() {
    let hi = sine(48_000, 6000.0);
    let run = |amount: Option<f32>, space: Option<ClipSpatial>| {
        let mut r = Rig::new();
        // リスナーに背を向ける。
        r.core.set_emitter_forward(r.emitter, [0.0, 0.0, 1.0]);
        let links = amount.map(|a| {
            let p = r.param(a, 0.0);
            r.link(p, GameParamTarget::LowPass, &[0.0, 1.0])
        });
        let c = r.clip_of(&hi, 1, links.as_slice(), |p| p.spatial = space);
        r.play(c);
        r.run(4);
        peak(&r.block())
    };
    let cone = |outer_lpf| {
        spatial(Some(ClipCone {
            inner_angle: 60.0,
            outer_angle: 180.0,
            outer_gain: 0.5,
            outer_lpf,
        }))
    };
    near(run(Some(0.0), None), 0.5);
    near(run(Some(0.0), spatial(None)), 0.5 * CENTER);
    let muffled = run(Some(0.6), None);
    assert!(muffled < 0.15, "{muffled}");
    near(run(Some(0.6), spatial(None)), muffled * CENTER);
    // コーンの音量も一緒に効く。
    near(run(Some(0.6), cone(0.0)), muffled * CENTER * 0.5);
    near(run(Some(0.3), cone(0.3)), run(Some(0.6), cone(0.0)));
    near(run(Some(0.0), cone(0.6)), run(None, cone(0.6)));
}

/// 距離と向き。書き込みは受けず、2D では初期値を使う。
#[test]
fn automatic_values() {
    let mut r = Rig::new();
    let auto = |r: &mut Rig, source, max, default| {
        r.core
            .register_game_param(&GameParamDef {
                source,
                ..GameParamDef::new(0.0, max, default)
            })
            .unwrap()
    };
    let dist = auto(&mut r, GameParamSource::Distance, 20.0, 20.0);
    let dir = auto(&mut r, GameParamSource::Direction, 180.0, 0.0);
    assert!(!r.core.set_game_param(dist, 1.0));
    assert!(!r.core.set_emitter_game_param(r.emitter, dir, 1.0));

    let by_dist = r.link(dist, GameParamTarget::Volume, &[0.0, -40.0]);
    let c = r.clip_of(&[0.5; 4800], 1, &[by_dist], |p| p.spatial = spatial(None));
    r.play(c);
    near(r.level(), 0.5 * CENTER * db(-10.0));
    r.core.set_emitter_position(r.emitter, [0.0, 0.0, 10.0]);
    near(r.level(), 0.5 * CENTER * db(-20.0));
    r.stop();
    let flat = r.clip(&[by_dist]);
    r.play(flat);
    near(r.level(), 0.5 * db(-40.0));
    r.stop();

    let by_dir = r.link(dir, GameParamTarget::Volume, &[0.0, -40.0]);
    let c = r.clip_of(&[0.5; 4800], 1, &[by_dir], |p| p.spatial = spatial(None));
    r.play(c);
    for (forward, want) in [
        ([0.0, 0.0, -1.0], 0.0),
        ([1.0, 0.0, 0.0], -20.0),
        ([0.0, 0.0, 1.0], -40.0),
    ] {
        r.core.set_emitter_forward(r.emitter, forward);
        near(r.level(), 0.5 * CENTER * db(want));
    }
}

/// Sequence は子ごとにつなぎを付け替える。コールバックの途中から始まる子にも効く。
#[test]
fn sequence_children_use_their_own_links() {
    let mut r = Rig::new();
    let p = r.param(0.5, 0.0);
    let l = r.link(p, GameParamTarget::Volume, &FADE);
    // 1.5 コールバック分。
    let len = BLOCK * 3 / 2;
    let one = |r: &mut Rig, links: &[ClipParam]| {
        r.clip_of(&vec![0.5; len], 1, links, |p| p.looping = false)
    };
    let kids = [one(&mut r, &[l]), one(&mut r, &[]), one(&mut r, &[l])];
    let s = r
        .core
        .register_sequence_continuous(
            &kids,
            &SequenceParams {
                looping: false,
                join: SequenceJoin::Gap(0.0),
            },
        )
        .unwrap();
    r.play(s);
    let out: Vec<f32> = (0..6).flat_map(|_| r.block()).collect();
    for (k, want) in [faded(0.5), 0.5, faded(0.5)].into_iter().enumerate() {
        near(out[k * len + 4], want);
        near(out[(k + 1) * len - 4], want);
    }
    assert_eq!(out[BLOCK * 6 - 1], 0.0);
    r.run(2);
    assert_eq!(r.rows(), 0);
}

#[test]
fn over_the_voice_limit_plays_without_curves() {
    let mut r = Rig::with(EngineConfig {
        max_param_voices: 2,
        max_filtered_voices: 1,
        ..EngineConfig::default()
    });
    let p = r.param(0.0, 0.0);
    let l = r.link(p, GameParamTarget::Volume, &FADE);
    let c = r.clip(&[l]);
    for _ in 0..3 {
        r.play(c);
    }
    near(r.level(), 2.0 * faded(0.0) + 0.5);
    assert_eq!(r.overflow(), 1);
    r.stop();
    assert_eq!(r.rows(), 0);
    r.play(c);
    near(r.level(), faded(0.0));
    r.stop();

    // こもりの枠だけが足りないときは、音量のカーブは効く。
    let m = r.link(p, GameParamTarget::LowPass, &[1.0]);
    let c = r.clip(&[l, m]);
    r.play(c);
    r.play(c);
    near(r.level(), 2.0 * faded(0.0));
    assert_eq!(r.overflow(), 2);
}

/// カーブで無音になった音は、鳴らせる数の上限を超えたときに枠を譲る。
#[test]
fn a_silent_voice_yields_its_slot() {
    let mut r = Rig::with(EngineConfig {
        max_physical_voices: 1,
        ..EngineConfig::default()
    });
    let p = r.param(0.0, 0.0);
    let down = r.link(p, GameParamTarget::Volume, &[-96.0, 0.0]);
    let up = r.link(p, GameParamTarget::Volume, &[0.0, -96.0]);
    let a = r.clip_of(&[0.2; 4800], 1, &[down], |_| {});
    let b = r.clip_of(&[0.4; 4800], 1, &[up], |_| {});
    r.play(a);
    r.play(b);
    r.run(2);
    near(r.level(), 0.4);
    assert!(r.core.set_game_param(p, 1.0));
    r.run(2);
    near(r.level(), 0.2);
}

/// 途中のボイスが止まっても、残りのボイスのつなぎはずれない。
#[test]
fn rows_follow_voices_when_others_stop() {
    let mut r = Rig::new();
    let mut voices = Vec::new();
    let mut want = 0.0;
    for i in 0..24 {
        let p = r.param(i as f32 / 24.0, 0.0);
        let l = r.link(p, GameParamTarget::Volume, &FADE);
        let links: &[_] = if i % 3 == 0 { &[] } else { &[l] };
        let c = r.clip_of(&[0.02; 4800], 1, links, |_| {});
        let level = if i % 3 == 0 {
            0.02
        } else {
            faded(i as f32 / 24.0) * 0.04
        };
        want += level;
        let v = r.core.play_sound(c, r.emitter, 1.0, 1.0).unwrap();
        voices.push((v, level, i % 3 != 0));
    }
    near(r.level(), want);
    let mut rows = 16;
    while !voices.is_empty() {
        let (v, level, linked) = voices.remove(voices.len() * 5 / 7);
        assert!(r.core.stop_playing(v, 0.0));
        r.run(2);
        want -= level;
        rows -= usize::from(linked);
        assert!((r.level() - want).abs() < 2e-3, "{want}");
        assert_eq!(r.rows(), rows);
    }
}

/// 解除した値・カーブの番号は、使う Clip と鳴っている音がなくなってから使い回す。
#[test]
fn numbers_are_reused_only_after_the_last_use() {
    let mut r = Rig::with(EngineConfig {
        max_game_params: 1,
        max_param_overrides: 1,
        ..EngineConfig::default()
    });
    let def = GameParamDef {
        rise_seconds: 0.0,
        fall_seconds: 0.0,
        ..GameParamDef::new(0.0, 1.0, 1.0)
    };
    for _ in 0..5 {
        let p = r.core.register_game_param(&def).unwrap();
        assert!(r.core.register_game_param(&def).is_none());
        let l = r.link(p, GameParamTarget::Volume, &FADE);
        let c = r.clip(&[l]);
        assert!(r.core.set_emitter_game_param(r.emitter, p, 0.5));
        r.play(c);
        near(r.level(), faded(0.5));

        assert!(r.core.unregister_game_param(p));
        assert!(!r.core.unregister_game_param(p));
        assert!(!r.core.set_game_param(p, 0.0));
        assert!(!r.core.set_emitter_game_param(r.emitter, p, 0.0));
        assert!(r.core.destroy_game_param_curve(l.curve));
        assert!(!r.core.destroy_game_param_curve(l.curve));
        r.run(3);
        assert!(r.core.register_game_param(&def).is_none(), "Clip が使う");
        let mut params = ClipParams::new(r.core.load_from_pcm(&[0.5], 1, 48_000));
        assert!(params.add_param(l));
        assert!(r.core.register_clip(&params).is_none(), "無効なつなぎ");

        assert!(r.core.unregister_sound(c));
        // ほかのカーブを作っても、鳴っている音のカーブは入れ替わらない。
        let extra = r.curve(GameParamTarget::Volume, &[-90.0]);
        assert_ne!(extra.index, l.curve.index);
        near(r.level(), faded(0.5));
        r.run(3);
        assert!(r.core.register_game_param(&def).is_none(), "音が使う");
        assert!(r.core.destroy_game_param_curve(extra));
        r.stop();
        r.run(2);
    }
    // カーブの番号も返っている (2 種類を使い回す)。
    for _ in 0..3 {
        assert!(r.curve(GameParamTarget::Volume, &[0.0]).index < 3);
    }
}

/// つなぎを持つ Clip を一度に大量に外しても、直後の再生は次のコールバックで始まる。
#[test]
fn retiring_many_curves_does_not_delay_the_next_sound() {
    let mut r = Rig::new();
    let p = r.param(1.0, 0.0);
    let next = r.clip(&[]);
    let buf = r.core.load_from_pcm(&[0.5], 1, RATE as u32);
    for _ in 0..2 {
        let clips: Vec<_> = (0..1000)
            .map(|_| {
                let l = r.link(p, GameParamTarget::Volume, &FADE);
                let mut c = ClipParams::new(buf);
                assert!(c.add_param(l));
                let c = r.core.register_clip(&c).unwrap();
                assert!(r.core.destroy_game_param_curve(l.curve));
                c
            })
            .collect();
        r.run(2);
        for c in clips {
            assert!(r.core.unregister_sound(c));
        }
        r.play(next);
        near(r.level(), 0.5);
        r.stop();
    }
    // 番号はすべて返っている (2 周目も同じ番号で足りる)。
    for _ in 0..1000 {
        assert!(r.curve(GameParamTarget::Volume, &FADE).index < 1000);
    }
}

/// 名前は登録中の値だけを指す。解除すれば、鳴っている音が残っていても別の値に付け直せる。
#[test]
fn names_point_to_registered_values() {
    let mut r = Rig::new();
    let named = |default, name| GameParamDef {
        rise_seconds: 0.0,
        fall_seconds: 0.0,
        name,
        ..GameParamDef::new(0.0, 1.0, default)
    };
    let (rpm, rain) = (LogicalId::from_name("rpm"), LogicalId::from_name("rain"));
    let p = r.core.register_game_param(&named(1.0, Some(rpm))).unwrap();
    let q = r.core.register_game_param(&named(1.0, Some(rain))).unwrap();
    // 名前のない値は、ハッシュが 0 の名前でも引けない。
    let _ = r.param(0.0, 0.0);
    assert_eq!(r.core.find_game_param(LogicalId(0)), None);
    assert_eq!(r.core.find_game_param(LogicalId::from_name("RPM")), Some(p));
    assert_eq!(r.core.find_game_param(rain), Some(q));
    let again = named(0.0, Some(rpm));
    assert!(r.core.register_game_param(&again).is_none(), "重複");

    let l = r.link(p, GameParamTarget::Volume, &FADE);
    let c = r.clip(&[l]);
    r.play(c);
    near(r.level(), faded(1.0));
    assert!(r.core.set_game_param_by_name(rpm, 0.5));
    r.run(1);
    near(r.level(), faded(0.5));
    let e = r.emitter;
    assert!(r.core.set_emitter_game_param_by_name(e, rpm, 0.25));
    r.run(1);
    near(r.level(), faded(0.25));

    assert!(r.core.unregister_game_param(p));
    assert_eq!(r.core.find_game_param(rpm), None);
    assert!(!r.core.set_game_param_by_name(rpm, 1.0));
    assert!(!r.core.set_emitter_game_param_by_name(e, rpm, 1.0));
    let p2 = r.core.register_game_param(&again).unwrap();
    assert_eq!(r.core.find_game_param(rpm), Some(p2));
    assert!(r.core.set_game_param_by_name(rpm, 1.0));
    r.run(1);
    near(r.level(), faded(0.25));
}

#[test]
fn rejects_bad_definitions() {
    let mut r = Rig::new();
    let ok = GameParamDef::new(0.0, 1.0, 0.0);
    for bad in [
        GameParamDef::new(1.0, 1.0, 1.0),
        GameParamDef::new(0.0, f32::INFINITY, 0.0),
        GameParamDef::new(0.0, 1.0, f32::NAN),
        GameParamDef {
            rise_seconds: -1.0,
            ..ok
        },
    ] {
        assert!(r.core.register_game_param(&bad).is_none(), "{bad:?}");
    }
    let mut clip = ClipParams::new(r.core.load_from_pcm(&[0.0], 1, 48_000));
    let p = r.param(0.0, 0.0);
    let l = r.link(p, GameParamTarget::Volume, &[0.0]);
    for _ in 0..MAX_CLIP_PARAMS {
        assert!(clip.add_param(l));
    }
    assert!(!clip.add_param(l));

    let mut off = Rig::with(EngineConfig {
        max_game_params: 0,
        ..EngineConfig::default()
    });
    assert!(off.core.register_game_param(&ok).is_none());
    assert!(
        off.core
            .create_game_param_curve(GameParamTarget::Volume, &[0.0])
            .is_none()
    );
}

#[test]
fn curve_limit() {
    let mut r = Rig::new();
    let all: Vec<_> = (0..MAX_PARAM_CURVES)
        .map(|_| r.curve(GameParamTarget::Volume, &[0.0]))
        .collect();
    assert!(
        r.core
            .create_game_param_curve(GameParamTarget::Volume, &[0.0])
            .is_none()
    );
    for c in all {
        assert!(r.core.destroy_game_param_curve(c));
    }
    r.curve(GameParamTarget::Volume, &[0.0]);
}

/// 使わなければ 0。最初の登録で、`memory_budget()` に出した量だけ増える。
#[test]
fn memory_is_allocated_on_first_use() {
    let config = EngineConfig::default();
    let mut r = Rig::with(config);
    // 要求の待ち列は `memory_budget()` に含まないので、先に伸ばしておく。
    for _ in 0..256 {
        let e = r.core.create_emitter().unwrap();
        assert!(r.core.destroy_emitter(e, false));
    }
    r.run(4);
    let before = r.core.memory_stats().breakdown_total();
    let budget = config.memory_budget(RATE as u32, 2).unwrap();
    assert!(
        budget.game_param_bytes <= 26 * 1024,
        "{}",
        budget.game_param_bytes
    );
    r.param(0.0, 0.0);
    let one = r.core.memory_stats().breakdown_total() - before;
    assert_eq!(one, budget.game_param_bytes);
    for _ in 1..config.max_game_params {
        r.param(0.0, 0.0);
    }
    r.run(2);
    assert_eq!(r.core.memory_stats().breakdown_total() - before, one);
}

/// 上限まで使い、付け外し・解除・一斉停止をしても、サウンドスレッドが確保しない
/// (`AudioThread::process` の検査で見つかる)。
#[test]
fn full_use_does_not_allocate_on_the_audio_thread() {
    let mut r = Rig::with(EngineConfig {
        max_sources: 512,
        ..EngineConfig::default()
    });
    let params: Vec<_> = (0..128).map(|i| r.param(i as f32 / 128.0, 0.05)).collect();
    let v = r.curve(GameParamTarget::Volume, &FADE);
    let m = r.curve(GameParamTarget::LowPass, &[0.0, 1.0]);
    let clips: Vec<_> = params
        .iter()
        .map(|&param| {
            let links = [v, m].map(|curve| ClipParam { param, curve });
            r.clip(&links)
        })
        .collect();
    let emitters: Vec<_> = (0..256).map(|_| r.core.create_emitter().unwrap()).collect();
    for round in 0..3 {
        for (i, &e) in emitters.iter().enumerate() {
            r.play_on(clips[(i + round) % 128], e);
            for k in 0..2 {
                assert!(
                    r.core
                        .set_emitter_game_param(e, params[(i + round + k) % 128], 0.5)
                );
            }
        }
        assert!(!r.core.set_emitter_game_param(r.emitter, params[0], 0.5));
        // 要求はリングの大きさ (256 件) ずつ届く。
        r.run(8);
        assert_eq!(r.rows(), 256);
        for (i, &e) in emitters.iter().enumerate() {
            for k in 0..2 {
                assert!(
                    r.core
                        .clear_emitter_game_param(e, params[(i + round + k) % 128])
                );
            }
        }
        r.run(8);
        r.stop();
        r.run(3);
    }
    for c in clips {
        assert!(r.core.unregister_sound(c));
    }
    for p in params {
        assert!(r.core.unregister_game_param(p));
    }
    r.run(3);
    r.param(0.0, 0.0);
}

/// 3D のボイスをループで `count` 鳴らし、`process` 1 回の時間 (µs、中央値) を返す。
fn time_voices(count: usize, links: impl Fn(&mut Rig, usize) -> Vec<ClipParam>) -> f32 {
    let mut r = Rig::new();
    for i in 0..count {
        let l = links(&mut r, i);
        let c = r.clip_of(&[0.001; 4800], 1, &l, |p| p.spatial = spatial(None));
        r.play(c);
    }
    r.run(20);
    time_blocks(&mut r, 6000)
}

fn time_blocks(r: &mut Rig, blocks: usize) -> f32 {
    let mut data = vec![0.0; BLOCK * 2];
    let mut t: Vec<f32> = (0..blocks)
        .map(|_| {
            r.core.pump();
            let s = std::time::Instant::now();
            r.audio.process(&mut data);
            s.elapsed().as_secs_f32() * 1e6
        })
        .collect();
    t.sort_by(f32::total_cmp);
    t[t.len() / 2]
}

/// `cargo test --release -p nezia --lib measure_plain -- --ignored --nocapture`
#[test]
#[ignore = "計測用"]
fn measure_plain() {
    for n in [32, 128, 256] {
        let t: Vec<f32> = (0..5).map(|_| time_voices(n, |_, _| Vec::new())).collect();
        println!("plain {n}: {t:.2?} us");
    }
}

/// 音量が止まっているときと、毎コールバック動くときの `process` の時間 (実際に `count` 体を混ぜる)。
#[test]
#[ignore = "計測用"]
fn measure_moving_gain() {
    let x: Vec<i16> = sine(48_000, 220.0)
        .iter()
        .map(|v| (v * 300.0) as i16)
        .collect();
    let data = AdpcmData::encode(&x, 1, RATE as u32, AdpcmLayer::High).unwrap();
    for count in [32, 128] {
        for adpcm in [false, true] {
            for moving in [false, true] {
                let mut r = Rig::with(EngineConfig {
                    max_physical_voices: count,
                    ..EngineConfig::default()
                });
                let pcm: Vec<f32> = x.iter().map(|&v| f32::from(v) / 32768.0).collect();
                for _ in 0..count {
                    let buffer = if adpcm {
                        r.core.load_from_memory(&data.to_bytes()).unwrap()
                    } else {
                        r.core.load_from_pcm(&pcm, 1, RATE as u32)
                    };
                    let c = r.clip_of(&[0.0], 1, &[], |p| {
                        p.spatial = spatial(None);
                        p.buffer = buffer;
                    });
                    r.play(c);
                }
                r.run(20);
                let mut data = vec![0.0; BLOCK * 2];
                let mut t: Vec<f32> = (0..6000)
                    .map(|k| {
                        if moving {
                            let gain = 0.5 + 0.25 * (k % 2) as f32;
                            r.core.set_emitter_gain(r.emitter, gain);
                        }
                        r.core.pump();
                        let s = std::time::Instant::now();
                        r.audio.process(&mut data);
                        s.elapsed().as_secs_f32() * 1e6
                    })
                    .collect();
                t.sort_by(f32::total_cmp);
                println!(
                    "混ぜる音 {count} ADPCM {adpcm} 動く {moving}: {:.2} us",
                    t[t.len() / 2]
                );
            }
        }
    }
}

/// `cargo test --release -p nezia --lib measure_param -- --ignored --nocapture --test-threads=1`
#[test]
#[ignore = "計測用"]
fn measure_param_cpu() {
    for linked in [0, 32, 128, 256] {
        for (name, targets) in [
            ("音量", &[GameParamTarget::Volume][..]),
            (
                "音量+ピッチ",
                &[GameParamTarget::Volume, GameParamTarget::Pitch],
            ),
            ("こもり", &[GameParamTarget::LowPass]),
        ] {
            let t: Vec<f32> = (0..3)
                .map(|_| {
                    time_voices(256, |r, i| {
                        if i >= linked {
                            return Vec::new();
                        }
                        let p = if i < 64 {
                            r.param(0.5, 0.1)
                        } else {
                            GameParamId {
                                index: i as u32 % 64,
                                generation: 0,
                            }
                        };
                        targets.iter().map(|&t| r.link(p, t, &[0.0, 0.5])).collect()
                    })
                })
                .collect();
            println!("256 ボイス中 {linked} 件 {name}: {t:.2?} us");
        }
    }

    // 256 件が同じコールバックで終わる。
    for linked in [false, true] {
        let mut worst = Vec::new();
        let mut r = Rig::new();
        let p = r.param(0.5, 0.1);
        let l = r.link(p, GameParamTarget::Volume, &FADE);
        let links: &[_] = if linked { &[l] } else { &[] };
        let c = r.clip_of(&[0.001; 2400], 1, links, |p| p.looping = false);
        for _ in 0..200 {
            for _ in 0..256 {
                r.play(c);
            }
            let mut data = vec![0.0; BLOCK * 2];
            let mut max = 0f32;
            for k in 0..8 {
                r.core.pump();
                let s = std::time::Instant::now();
                r.audio.process(&mut data);
                if k >= 4 {
                    max = max.max(s.elapsed().as_secs_f32() * 1e6);
                }
            }
            worst.push(max);
        }
        worst.sort_by(f32::total_cmp);
        println!("256 件同時終了 つなぎ {linked}: {:.2} us", worst[100]);
    }

    for outer_lpf in [0.0, 0.5] {
        let mut r = Rig::new();
        r.core.set_emitter_forward(r.emitter, [0.0, 0.0, 1.0]);
        let space = spatial(Some(ClipCone {
            inner_angle: 60.0,
            outer_angle: 180.0,
            outer_gain: 1.0,
            outer_lpf,
        }));
        for _ in 0..32 {
            let c = r.clip_of(&[0.001; 4800], 1, &[], |p| p.spatial = space);
            r.play(c);
        }
        r.run(20);
        let t = time_blocks(&mut r, 6000);
        println!("コーン 32 件 こもり {outer_lpf}: {t:.2} us");
    }

    // 1 台 5 層のエンジン音。回転数で隣り合う 2 層だけが聞こえる。
    let layer = |k: usize| -> Vec<f32> {
        (0..9)
            .map(|i| {
                if (i - 2 * k as i32).abs() < 2 {
                    0.0
                } else {
                    -96.0
                }
            })
            .collect()
    };
    for (cars, linked) in [(6, false), (6, true), (40, false), (40, true)] {
        let mut r = Rig::new();
        let rpm = r.param(0.0, 0.1);
        let clips: Vec<_> = (0..5)
            .map(|k| {
                let l = r.link(rpm, GameParamTarget::Volume, &layer(k));
                // 音量をつながないときも、ピッチは動かす。
                let pitch = r.link(rpm, GameParamTarget::Pitch, &[-5.0, 7.0]);
                let links: &[_] = if linked { &[pitch, l] } else { &[pitch] };
                let x: Vec<i16> = sine(48_000, 220.0)
                    .iter()
                    .map(|v| (v * 3000.0) as i16)
                    .collect();
                let data = AdpcmData::encode(&x, 1, RATE as u32, AdpcmLayer::High).unwrap();
                let adpcm = r.core.load_from_memory(&data.to_bytes()).unwrap();
                r.clip_of(&[0.0], 1, links, |p| {
                    p.spatial = spatial(None);
                    p.buffer = adpcm;
                })
            })
            .collect();
        for car in 0..cars {
            let e = r.core.create_emitter().unwrap();
            r.core.set_emitter_position(e, [0.0, 0.0, 5.0]);
            assert!(
                r.core
                    .set_emitter_game_param(e, rpm, car as f32 / (cars - 1) as f32)
            );
            for &c in &clips {
                r.play_on(c, e);
            }
        }
        r.run(20);
        let t = time_blocks(&mut r, 6000);
        println!("エンジン {cars} 台 × 5 層 つなぎ {linked}: {t:.2} us");
    }
}

/// ゲインはコールバックの中で一定なので、値が動くと段差ができる。理想 (1 サンプルごとに直線で
/// つないだゲイン) との差のうち、2 kHz より上の成分を、元の音に対する dB で出す。
#[test]
#[ignore = "計測用"]
fn measure_param_steps() {
    let src = sine(48_000, 220.0);
    for block in [256, 512, 1024] {
        for seconds in [0.1, 0.5, 2.0] {
            let mut r = Rig::new();
            let p = r.param(0.0, seconds);
            let l = r.link(p, GameParamTarget::Volume, &FADE);
            let c = r.clip_of(&src, 1, &[l], |_| {});
            r.play(c);
            let mut data = vec![0.0; block * 2];
            let mut out = Vec::new();
            for k in 0..(RATE * seconds) as usize / block + 8 {
                if k == 4 {
                    assert!(r.core.set_game_param(p, 1.0));
                }
                r.core.pump();
                r.audio.process(&mut data);
                out.extend(data.chunks(2).map(|f| f[0]));
            }
            let start = 4 * block;
            let len = (RATE * seconds) as usize;
            let (mut low, mut noise, mut signal) = ([0f64; 2], 0f64, 0f64);
            let a = 1.0 - (-std::f64::consts::TAU * 2000.0 / f64::from(RATE)).exp();
            for i in 0..len {
                let t = (i as f32 / len as f32).min(1.0);
                let s = src[(start + i) % src.len()];
                let ideal = s * db(-40.0 * (1.0 - t));
                let mut e = f64::from(out[start + i] - ideal);
                for l in &mut low {
                    *l += a * (e - *l);
                    e -= *l;
                }
                noise += e * e;
                signal += f64::from(ideal * ideal);
            }
            println!(
                "block {block} 範囲全体を {seconds} 秒: {:.1} dB",
                10.0 * (noise / signal).log10()
            );
        }
    }
}
