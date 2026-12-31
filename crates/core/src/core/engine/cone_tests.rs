//! サウンドコーンと、ボイス内蔵 LPF の、出力サンプルによるテスト (デバイス不要)。
//!
//! リスナーは原点で +z を向き、エミッターは正面の 5 m 先にいる。減衰は使わないので、左右の
//! ゲインはどちらも `CENTER` (中央の等パワーパン) にコーンの音量を掛けたものになる。

use crate::config::EngineConfig;
use crate::emitter::{EmitterId, EmitterOverride, SpatialOverride};
use crate::notification::{EndReason, Notification};
use crate::sound_object::{
    ClipCone, ClipParams, ClipSpatial, SequenceJoin, SequenceParams, SoundId,
};
use crate::spatial::AttenuationModel;

use super::EngineCore;
use super::audio_thread::AudioThread;

const RATE: f32 = 48_000.0;
const BLOCK: usize = 64;
const CENTER: f32 = std::f32::consts::FRAC_1_SQRT_2;
const TOWARD: [f32; 3] = [0.0, 0.0, -1.0];
const AWAY: [f32; 3] = [0.0, 0.0, 1.0];

struct Rig {
    core: EngineCore,
    audio: AudioThread,
    emitter: EmitterId,
    notes: Vec<Notification>,
}

impl Rig {
    fn new(max_filtered_voices: usize) -> Self {
        let config = EngineConfig {
            max_filtered_voices,
            ..EngineConfig::default()
        };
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

    fn face(&mut self, forward: [f32; 3]) {
        assert!(self.core.set_emitter_forward(self.emitter, forward));
    }

    fn clip(&mut self, samples: &[f32], channels: u16, cone: Option<ClipCone>) -> SoundId {
        let buf = self.core.load_from_pcm(samples, channels, RATE as u32);
        let mut p = ClipParams::new(buf);
        p.spatial = Some(ClipSpatial {
            model: AttenuationModel::None,
            min_distance: 1.0,
            max_distance: 500.0,
            rolloff: 1.0,
            doppler_level: 0.0,
            curve: None,
            cone,
        });
        self.core.register_clip(&p).unwrap()
    }

    fn play(&mut self, sound: SoundId) {
        self.core.play_sound(sound, self.emitter, 1.0, 1.0).unwrap();
    }

    /// `frames` フレーム以上を描画し、(左, 右) の列を返す。
    fn render(&mut self, frames: usize) -> Vec<(f32, f32)> {
        let mut out = Vec::new();
        let mut data = vec![0.0; BLOCK * 2];
        while out.len() < frames {
            self.core.pump();
            self.audio.process(&mut data);
            out.extend(data.chunks(2).map(|f| (f[0], f[1])));
        }
        self.core.pump();
        let mut got = Vec::new();
        self.core.take_notifications(&mut got);
        self.notes.append(&mut got);
        out
    }

    fn cones(&self) -> usize {
        self.audio.spatial_world().cone_count()
    }

    fn overflow(&self) -> u32 {
        self.notes
            .iter()
            .map(|n| match n {
                Notification::FilteredVoiceOverflow { count } => *count,
                _ => 0,
            })
            .sum()
    }
}

fn cone(outer_gain: f32, outer_lpf: f32) -> Option<ClipCone> {
    Some(ClipCone {
        inner_angle: 60.0,
        outer_angle: 180.0,
        outer_gain,
        outer_lpf,
    })
}

fn sine(len: usize, hz: f32) -> Vec<f32> {
    (0..len)
        .map(|i| 0.5 * (std::f32::consts::TAU * hz * i as f32 / RATE).sin())
        .collect()
}

fn peak(out: &[(f32, f32)]) -> f32 {
    out.iter().fold(0.0, |m, f| m.max(f.0.abs()))
}

#[track_caller]
fn assert_level(out: &[(f32, f32)], want: f32) {
    for (i, f) in out.iter().enumerate() {
        assert!(
            (f.0 - want).abs() < 2e-3 && (f.1 - want).abs() < 2e-3,
            "{i}: {f:?} != {want}"
        );
    }
}

#[test]
fn gain_follows_the_facing_direction() {
    let mut r = Rig::new(8);
    r.face(TOWARD);
    let c = r.clip(&vec![0.5; 48_000], 1, cone(0.2, 0.0));
    r.play(c);
    assert_level(&r.render(BLOCK), 0.5 * CENTER);
    r.face(AWAY);
    r.render(BLOCK); // 動いている途中
    assert_level(&r.render(BLOCK), 0.5 * CENTER * 0.2);
    // cos が内角 (30 度) と外角 (90 度) の中間なら、音量も中間。
    let cos = 30f32.to_radians().cos() * 0.5;
    r.face([(1.0 - cos * cos).sqrt(), 0.0, -cos]);
    r.render(BLOCK);
    assert_level(&r.render(BLOCK), 0.5 * CENTER * 0.6);

    // 2D に切り替えると、コーンも効かない。
    let o = EmitterOverride {
        spatial: Some(SpatialOverride {
            enabled: false,
            model: AttenuationModel::None,
            min_distance: 1.0,
            max_distance: 500.0,
            rolloff: 1.0,
        }),
        ..EmitterOverride::default()
    };
    r.face(AWAY);
    assert!(r.core.stop_all());
    r.render(BLOCK);
    assert!(r.core.set_emitter_override(r.emitter, &o));
    r.play(c);
    assert_level(&r.render(BLOCK), 0.5);
}

#[test]
fn lpf_muffles_only_outside() {
    let hi = sine(48_000, 8_000.0);
    let run = |c: Option<ClipCone>, forward| {
        let mut r = Rig::new(8);
        r.face(forward);
        let c = r.clip(&hi, 1, c);
        r.play(c);
        r.render(2048)
    };
    let plain = run(None, AWAY);
    assert_eq!(run(cone(1.0, 1.0), TOWARD), plain, "正面では素通し");
    let muffled = run(cone(1.0, 1.0), AWAY);
    let ratio = peak(&muffled[1024..]) / peak(&plain[1024..]);
    assert!(ratio < 0.05, "8 kHz は 200 Hz の LPF でほぼ消える: {ratio}");
    let half = peak(&run(cone(1.0, 0.3), AWAY)[1024..]) / peak(&plain[1024..]);
    assert!(half > ratio && half < 0.95, "{half}");

    // 低い音は残り、鳴り始めもフェードインにならない。
    let mut r = Rig::new(8);
    r.face(AWAY);
    let c = r.clip(&vec![0.5; 4800], 1, cone(1.0, 1.0));
    r.play(c);
    assert_level(&r.render(BLOCK * 4), 0.5 * CENTER);
}

#[test]
fn turning_does_not_click() {
    // 200 Hz の音源が 1 コールバックで真後ろを向き、また戻る。隣り合うサンプルの差は、
    // 音そのものの傾きと同じ程度に収まる。
    let mut r = Rig::new(8);
    r.face(TOWARD);
    let c = r.clip(&sine(48_000, 200.0), 1, cone(1.0, 0.3));
    r.play(c);
    let mut out = r.render(1024);
    let step = |o: &[(f32, f32)]| {
        o.windows(2)
            .map(|w| (w[1].0 - w[0].0).abs())
            .fold(0.0, f32::max)
    };
    let natural = step(&out);
    for f in [AWAY, TOWARD, AWAY, TOWARD] {
        r.face(f);
        out.extend(r.render(BLOCK * 3));
    }
    assert!(step(&out) < natural * 2.0, "{} {natural}", step(&out));
}

#[test]
fn stereo_material_stays_mono_while_turning() {
    // 左だけに音がある素材。LPF を使うコーンでは、向きによらずモノラルで鳴る。
    let left_only: Vec<f32> = (0..9600).flat_map(|_| [0.5, 0.0]).collect();
    let mut r = Rig::new(8);
    r.face(TOWARD);
    let c = r.clip(&left_only, 2, cone(1.0, 0.5));
    r.play(c);
    assert_level(&r.render(BLOCK), 0.25 * CENTER);
    r.face(AWAY);
    assert_level(&r.render(BLOCK), 0.25 * CENTER);
    // 音量だけのコーンなら、ステレオのまま。
    assert!(r.core.stop_all());
    r.render(BLOCK);
    let c = r.clip(&left_only, 2, cone(1.0, 0.0));
    r.play(c);
    let out = r.render(BLOCK);
    assert!((out[0].0 - 0.5 * CENTER).abs() < 2e-3 && out[0].1 == 0.0);
}

#[test]
fn voices_over_the_limit_play_without_the_cone() {
    let mut r = Rig::new(2);
    r.face(AWAY);
    let c = r.clip(&vec![0.1; 6400], 1, cone(0.0, 0.0));
    for _ in 0..5 {
        r.play(c);
    }
    // 2 つはコーンで無音、残り 3 つはコーンなし。
    assert_level(&r.render(BLOCK), 0.3 * CENTER);
    assert_eq!((r.cones(), r.overflow()), (2, 3));
    let notes = |r: &Rig| {
        r.notes
            .iter()
            .filter(|n| matches!(n, Notification::FilteredVoiceOverflow { .. }))
            .count()
    };
    assert_eq!(notes(&r), 1, "1 コールバックに 1 件");
    r.render(6400);
    assert_eq!((r.cones(), notes(&r)), (0, 1), "終わったボイスの行は返る");

    // 0 なら、だれにも付かない。
    let mut r = Rig::new(0);
    r.face(AWAY);
    let c = r.clip(&vec![0.1; 6400], 1, cone(0.0, 0.0));
    r.play(c);
    assert_level(&r.render(BLOCK), 0.1 * CENTER);
    assert_eq!(r.overflow(), 1);
}

#[test]
fn rows_follow_voices_that_end_at_different_times() {
    // コーンの有無と長さがばらばらのボイスが順に終わっても、残りのコーンが入れ替わらない。
    let mut r = Rig::new(64);
    r.face(AWAY);
    let mut clips = Vec::new();
    for i in 0..24usize {
        let gain = (i % 5) as f32 * 0.25;
        let c = (i % 3 != 0).then(|| cone(gain, 0.0).unwrap());
        let frames = BLOCK * (1 + (i * 7) % 11);
        let id = r.clip(&vec![0.02; frames], 1, c);
        clips.push((frames, c.map_or(1.0, |c| c.outer_gain)));
        r.play(id);
    }
    for block in 0..12 {
        let want: f32 = clips
            .iter()
            .filter(|(frames, _)| *frames > block * BLOCK)
            .map(|(_, g)| 0.02 * g * CENTER)
            .sum();
        assert_level(&r.render(BLOCK), want);
    }
    assert_eq!(r.cones(), 0);
}

#[test]
fn stop_all_frees_cones_and_keeps_the_listener() {
    let mut r = Rig::new(4);
    r.face(AWAY);
    assert!(r.core.set_listener_focus([1.0, 2.0, 3.0], 0.5, 0.25));
    assert!(r.core.set_sound_speed(100.0));
    let c = r.clip(&vec![0.1; 48_000], 1, cone(0.5, 0.0));
    r.play(c);
    r.play(c);
    r.render(BLOCK);
    assert_eq!(r.cones(), 2);

    assert!(r.core.stop_all());
    assert!(r.render(BLOCK).iter().all(|f| f.0 == 0.0));
    let ended = |n: &&Notification| {
        matches!(
            n,
            Notification::VoiceEnded {
                reason: EndReason::StopAll,
                ..
            }
        )
    };
    assert_eq!(r.notes.iter().filter(ended).count(), 2);
    let w = r.audio.spatial_world();
    assert_eq!((w.len(), w.cone_count()), (0, 0));
    assert_eq!(w.sound_speed, 100.0);
    assert_eq!(w.listener.focus_point, [1.0, 2.0, 3.0]);
    assert_eq!(w.listener.distance_focus_level, 0.5);

    // 止めた後も普通に鳴らせる。
    assert!(r.core.set_listener_focus([0.0; 3], 0.0, 0.0));
    r.play(c);
    assert_level(&r.render(BLOCK), 0.05 * CENTER);
}

#[test]
fn sequence_children_use_their_own_cone() {
    let mut r = Rig::new(4);
    r.face(AWAY);
    let a = r.clip(&[0.5; 100], 1, cone(0.2, 0.0));
    let b = r.clip(&[0.5; 100], 1, None);
    let c = r.clip(&[0.5; 100], 1, cone(0.6, 0.0));
    let s = r
        .core
        .register_sequence_continuous(
            &[a, b, c],
            &SequenceParams {
                join: SequenceJoin::Gap(0.0),
                looping: false,
            },
        )
        .unwrap();
    r.play(s);
    let mut out = Vec::new();
    for _ in 0..6 {
        out.extend(r.render(BLOCK));
        assert!(r.cones() <= 1, "待っている行はコーンを持たない");
    }
    assert_level(&out[..100], 0.1 * CENTER);
    assert_level(&out[100..200], 0.5 * CENTER);
    assert_level(&out[200..300], 0.3 * CENTER);
    assert_level(&out[300..], 0.0);
    assert_eq!((r.cones(), r.overflow()), (0, 0));
}
