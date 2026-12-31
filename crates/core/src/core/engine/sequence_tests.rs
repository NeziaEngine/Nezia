//! Sequence Container (Continuous) の、出力サンプルによるテスト。
//!
//! デバイスを使わず、制御側の `pump()` とサウンドスレッドの `process()` を交互に呼ぶ。

use crate::config::EngineConfig;
use crate::effect::{EffectKind, EffectPosition, EffectTarget};
use crate::emitter::EmitterOverride;
use crate::event::PlayingId;
use crate::notification::{EndReason, Notification, NotificationKind, PlayFailReason};
use crate::sound_object::{ClipEffect, ClipParams, SequenceJoin, SequenceParams, SoundId};

use super::EngineCore;
use super::audio_thread::AudioThread;

const RATE: f32 = 48_000.0;

struct Rig {
    core: EngineCore,
    audio: AudioThread,
    block: usize,
    notes: Vec<Notification>,
}

impl Rig {
    fn new(block: usize) -> Self {
        Self::with_config(block, &EngineConfig::default())
    }

    fn with_config(block: usize, config: &EngineConfig) -> Self {
        let (core, audio) = EngineCore::build(config, RATE, 2);
        Self {
            core,
            audio,
            block,
            notes: Vec::new(),
        }
    }

    fn clip(&mut self, samples: &[f32], rate: u32) -> SoundId {
        self.clip_with(samples, rate, |_| {})
    }

    fn clip_with(
        &mut self,
        samples: &[f32],
        rate: u32,
        edit: impl FnOnce(&mut ClipParams),
    ) -> SoundId {
        let buf = self.core.load_from_pcm(samples, 1, rate);
        let mut p = ClipParams::new(buf);
        edit(&mut p);
        self.core.register_clip(&p).unwrap()
    }

    fn sequence(&mut self, children: &[SoundId], join: SequenceJoin, looping: bool) -> SoundId {
        self.core
            .register_sequence_continuous(children, &SequenceParams { join, looping })
            .unwrap()
    }

    fn play(&mut self, sound: SoundId, pitch: f32) -> PlayingId {
        let g = self.core.global_emitter();
        self.core.play_sound(sound, g, 1.0, pitch).unwrap()
    }

    /// `frames` フレーム以上 (ブロック単位) を描画し、左チャンネルを返す。
    fn render(&mut self, frames: usize) -> Vec<f32> {
        let mut out = Vec::new();
        let mut data = vec![0.0; self.block * 2];
        while out.len() < frames {
            self.poll();
            self.audio.process(&mut data);
            for f in data.chunks(2) {
                assert_eq!(f[0], f[1], "2D なので左右は同じ");
                out.push(f[0]);
            }
        }
        self.poll();
        out
    }

    fn poll(&mut self) {
        self.core.pump();
        let mut got = Vec::new();
        self.core.take_notifications(&mut got);
        self.notes.append(&mut got);
    }

    fn count(&self, n: Notification) -> usize {
        self.notes.iter().filter(|x| **x == n).count()
    }

    fn assert_ended_once(&self, playing: PlayingId, reason: EndReason) {
        assert_eq!(
            self.count(Notification::VoiceEnded { playing, reason }),
            1,
            "{:?}",
            self.notes
        );
        let ends = |n: &&Notification| matches!(n, Notification::VoiceEnded { playing: p, .. } if *p == playing);
        assert_eq!(self.notes.iter().filter(ends).count(), 1);
        assert_eq!(self.count(Notification::EventEnded { playing }), 1);
    }
}

/// i16 の格子に乗る、隣り合うフレームの差が `step` 以下の三角波。
fn triangle(len: usize, step: i32) -> Vec<f32> {
    let (mut v, mut d) = (0, step);
    (0..len)
        .map(|_| {
            v += d;
            if v.abs() + step > 16_000 {
                d = -d;
            }
            v as f32 / 32768.0
        })
        .collect()
}

fn dc(len: usize, v: f32) -> Vec<f32> {
    vec![v; len]
}

const GAPLESS: SequenceJoin = SequenceJoin::Gap(0.0);

#[test]
fn split_audio_is_identical_to_the_whole() {
    // ばらばらの長さ (1 フレームを含む) に分けても、つないだ出力は元と完全に一致する。
    let whole = triangle(3000, 700);
    let cuts = [0, 1, 38, 39, 700, 1212, 3000];
    for block in [7, 64, 512] {
        let mut r = Rig::new(block);
        let w = r.clip(&whole, 48_000);
        r.play(w, 1.0);
        let expected = r.render(3200);
        assert!(expected[10] != 0.0);

        let mut r = Rig::new(block);
        let parts: Vec<SoundId> = cuts
            .windows(2)
            .map(|c| r.clip(&whole[c[0]..c[1]], 48_000))
            .collect();
        let s = r.sequence(&parts, GAPLESS, false);
        let p = r.play(s, 1.0);
        assert_eq!(r.render(3200), expected, "block {block}");
        r.assert_ended_once(p, EndReason::Finished);
    }
}

#[test]
fn joins_stay_in_phase_while_the_pitch_changes() {
    // 再生中にピッチを変えても、継ぎ目の後ろで位相がずれない。誤差は、子の最後の 1 フレームを
    // 次の子と補間しない分だけ (隣り合うフレームの差以下)。
    let step = 40;
    let whole = triangle(6000, step);
    let run = |parts: &[&[f32]]| {
        let mut r = Rig::new(128);
        let c: Vec<SoundId> = parts.iter().map(|p| r.clip(p, 44_100)).collect();
        let s = r.sequence(&c, GAPLESS, false);
        let p = r.play(s, 1.3);
        let mut out = r.render(1000);
        assert!(r.core.set_playing_pitch(p, 0.71));
        out.extend(r.render(2000));
        assert!(r.core.set_playing_pitch(p, 1.9));
        out.extend(r.render(3000));
        out
    };
    let expected = run(&[&whole]);
    let got = run(&[
        &whole[..777],
        &whole[777..1500],
        &whole[1500..4001],
        &whole[4001..],
    ]);
    let tolerance = step as f32 / 32768.0 * 1.01;
    for (i, (a, b)) in got.iter().zip(&expected).enumerate() {
        assert!((a - b).abs() <= tolerance, "{i}: {a} {b}");
    }
}

#[test]
fn gap_inserts_exact_silence_and_loop_wraps() {
    let mut r = Rig::new(100);
    r.core
        .set_notification_enabled(NotificationKind::LoopWrapped, true);
    r.core
        .set_notification_enabled(NotificationKind::VoiceStarted, true);
    let (a, b) = (r.clip(&dc(150, 0.25), 48_000), r.clip(&dc(70, 0.5), 48_000));
    let s = r.sequence(&[a, b], SequenceJoin::Gap(30.0 / RATE), true);
    let p = r.play(s, 1.0);
    let out = r.render(700);
    let period: Vec<f32> = [dc(150, 0.25), dc(30, 0.0), dc(70, 0.5), dc(30, 0.0)].concat();
    let expected: Vec<f32> = period.iter().copied().cycle().take(700).collect();
    assert_eq!(out, expected);
    let wraps: u32 = r
        .notes
        .iter()
        .filter_map(|n| match n {
            Notification::LoopWrapped { count, .. } => Some(*count),
            _ => None,
        })
        .sum();
    assert_eq!(wraps, 2);
    assert_eq!(r.count(Notification::VoiceStarted { playing: p }), 1);

    // ループを切ると、最後の子まで鳴って終わる (700 = 3 周目の 140 フレーム目)。
    assert!(r.core.set_playing_loop(p, false));
    let out = r.render(300);
    assert_eq!(out[..110], period[140..250]);
    assert!(out[110..].iter().all(|v| *v == 0.0));
    r.assert_ended_once(p, EndReason::Finished);
}

#[test]
fn looping_child_holds_until_the_loop_is_turned_off() {
    // BGM のイントロ → ループ。
    let mut r = Rig::new(64);
    let intro = r.clip(&dc(100, 0.125), 48_000);
    let body = r.clip_with(&dc(50, 0.25), 48_000, |p| p.looping = true);
    let s = r.sequence(&[intro, body], GAPLESS, false);
    let p = r.play(s, 1.0);
    let out = r.render(640);
    assert_eq!(out[..100], dc(100, 0.125));
    assert_eq!(out[100..], dc(540, 0.25));
    assert!(r.core.set_playing_loop(p, false));
    let out = r.render(64);
    assert_eq!(out[..10], dc(10, 0.25), "今の回の残りだけ鳴る");
    assert_eq!(out[10..], dc(54, 0.0));
    r.assert_ended_once(p, EndReason::Finished);
}

#[test]
fn crossfade_overlaps_with_equal_power() {
    let mut r = Rig::new(256);
    let (a, b) = (
        r.clip(&dc(4000, 0.25), 48_000),
        r.clip(&dc(3000, 0.25), 48_000),
    );
    let s = r.sequence(&[a, b], SequenceJoin::Crossfade(1000.0 / RATE), false);
    let p = r.play(s, 1.0);
    let out = r.render(7000);
    let sounding = out.iter().filter(|v| **v != 0.0).count();
    assert_eq!(sounding, 6000, "1000 フレーム重なる");
    assert!(
        out[..3000]
            .iter()
            .chain(&out[4000..6000])
            .all(|v| *v == 0.25)
    );
    // 同じ音どうしの等パワーなので、中央で √2 倍になる。
    let peak = out.iter().copied().fold(0.0, f32::max);
    assert!((peak - 0.25 * 2.0_f32.sqrt()).abs() < 1e-3, "{peak}");
    // ゲインは 32 フレームごとに決め、間は直線でつなぐ。傾きは端が一番大きい (√(32/1000) / 32)。
    let step = out
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f32::max);
    assert!(step == 0.25, "段差は最後に鳴り終わるところだけ: {step}");
    assert!(
        out[..5999]
            .windows(2)
            .all(|w| (w[1] - w[0]).abs() < 0.25 * 0.006)
    );
    r.assert_ended_once(p, EndReason::Finished);
}

#[test]
fn crossfade_is_limited_to_half_of_the_shorter_child() {
    // 短い子が並んでも、3 つ以上は重ならず、最後まで鳴って終わる。
    let mut r = Rig::new(128);
    let c: Vec<SoundId> = [400, 100, 400]
        .map(|n| r.clip(&dc(n, 0.25), 48_000))
        .to_vec();
    let s = r.sequence(&c, SequenceJoin::Crossfade(1.0), false);
    let p = r.play(s, 1.0);
    let out = r.render(1200);
    let sounding = out.iter().filter(|v| **v != 0.0).count();
    assert_eq!(sounding, 800, "50 フレームずつ重なる");
    r.assert_ended_once(p, EndReason::Finished);
}

#[test]
fn pause_freezes_the_gap() {
    let mut r = Rig::new(50);
    let a = r.clip(&dc(50, 0.25), 48_000);
    let s = r.sequence(&[a, a], SequenceJoin::Gap(200.0 / RATE), false);
    let p = r.play(s, 1.0);
    r.render(100); // 子 50 + 無音 50
    assert!(r.core.pause_playing(p));
    assert_eq!(r.render(500), dc(500, 0.0));
    assert!(r.core.resume_playing(p));
    let out = r.render(250);
    assert_eq!(out[..150], dc(150, 0.0), "無音の残りから続く");
    assert_eq!(out[150..200], dc(50, 0.25));
    r.assert_ended_once(p, EndReason::Finished);
}

#[test]
fn stop_fades_across_children() {
    // 子より長いフェードアウトの間も、次の子が鳴り続ける。
    let mut r = Rig::new(48);
    let a = r.clip(&dc(100, 0.5), 48_000);
    let s = r.sequence(&[a], GAPLESS, true);
    let p = r.play(s, 1.0);
    r.render(480);
    assert!(r.core.stop_playing(p, 960.0 / RATE));
    let out = r.render(1200);
    for w in out[..900].windows(2) {
        assert!(w[1] <= w[0] && w[1] > 0.0, "途切れずに下がる: {w:?}");
    }
    assert!(out[960..].iter().all(|v| *v == 0.0));
    r.assert_ended_once(p, EndReason::Stopped);

    // 一時停止中・全停止でも 1 回だけ終わる。
    let p = r.play(s, 1.0);
    r.render(480);
    assert!(r.core.pause_playing(p));
    r.render(48);
    assert!(r.core.stop_playing(p, 1.0));
    r.render(96);
    r.assert_ended_once(p, EndReason::Stopped);
    let p = r.play(s, 1.0);
    r.render(480);
    assert!(r.core.stop_all());
    r.render(96);
    r.assert_ended_once(p, EndReason::StopAll);
}

#[test]
fn playing_controls_apply_to_later_children() {
    let mut r = Rig::new(100);
    let a = r.clip_with(&dc(300, 0.5), 48_000, |p| p.volume = 0.5);
    let b = r.clip(&dc(300, 0.5), 48_000);
    let s = r.sequence(&[a, b], GAPLESS, true);
    let p = r.play(s, 1.0);
    // 設定するまでは子ごとの音量。
    let out = r.render(600);
    assert_eq!((out[0], out[300]), (0.25, 0.5));
    assert!(r.core.set_playing_volume(p, 0.25));
    assert_eq!(r.render(900), dc(900, 0.125));

    // 位置は今の子のもの (1500 = 6 番目の子の先頭)。
    r.render(100);
    assert_eq!(r.core.playing_position(p), Some(100.0));
    assert!(r.core.seek_playing(p, 250.0));
    r.render(100);
    assert_eq!(r.core.playing_position(p), Some(50.0));

    // Send は子が変わっても付いてくる。
    let aux = r.core.create_bus(1.0).unwrap();
    let send = r
        .core
        .add_playing_send(p, aux, crate::bus::SendPosition::Post, 1.0)
        .unwrap();
    let out = r.render(900);
    assert_eq!(out, dc(900, 0.25));
    assert!(r.core.remove_send(send));
    assert_eq!(r.render(400), dc(400, 0.125));
}

#[test]
fn effects_follow_the_children_and_are_returned() {
    let mut r = Rig::new(100);
    // 雛形のエフェクトは子ごと: 直流は HPF で消える。
    let a = r.clip_with(&dc(6000, 0.5), 48_000, |p| {
        assert!(p.add_effect(ClipEffect::Hpf {
            cutoff_hz: 2000.0,
            q: 0.7
        }));
    });
    let b = r.clip(&dc(300, 0.5), 48_000);
    let s = r.sequence(&[a, b], GAPLESS, true);
    let p = r.play(s, 1.0);
    let out = r.render(25_200);
    for lap in out.chunks(6300) {
        assert!(lap[3000..6000].iter().all(|v| v.abs() < 1e-3));
        assert_eq!(lap[6000..], dc(300, 0.5));
    }
    // ゲーム側が付けたエフェクトは子をまたいで残り、外せる。
    let added = r
        .core
        .add_effect(
            EffectTarget::Playing(p),
            EffectKind::Hpf,
            EffectPosition::Pre,
        )
        .unwrap();
    let out = r.render(12_600);
    assert!(out[6200..6300].iter().all(|v| *v != 0.5));
    assert!(r.core.remove_effect(added));
    let out = r.render(6300);
    assert_eq!(out[6000..], dc(300, 0.5));
    assert!(r.core.stop_playing(p, 0.0));
    r.render(200);
    let (effects, free) = r.audio.voice_effect_counts();
    assert_eq!((effects, free), (0, crate::effect::MAX_VOICE_EFFECTS));
}

#[test]
fn emitter_loop_override_loops_the_whole_sequence() {
    let mut r = Rig::new(50);
    let (a, b) = (r.clip(&dc(50, 0.25), 48_000), r.clip(&dc(50, 0.5), 48_000));
    let s = r.sequence(&[a, b], GAPLESS, false);
    let e = r.core.create_emitter().unwrap();
    let over = EmitterOverride {
        looping: Some(true),
        ..EmitterOverride::default()
    };
    assert!(r.core.set_emitter_override(e, &over));
    let p = r.core.play_sound(s, e, 1.0, 1.0).unwrap();
    let out = r.render(400);
    assert_eq!(
        out,
        [dc(50, 0.25), dc(50, 0.5)].concat().repeat(4),
        "最初の子でループしない"
    );
    assert!(r.core.destroy_emitter(e, true));
    r.render(100);
    r.assert_ended_once(p, EndReason::Stopped);
}

#[test]
fn concurrent_sequences_are_limited_and_slots_are_reused() {
    let mut r = Rig::with_config(
        64,
        &EngineConfig {
            max_sequences: 2,
            max_sources: 5,
            max_physical_voices: 5,
            ..EngineConfig::default()
        },
    );
    let a = r.clip(&dc(100, 0.125), 48_000);
    let s = r.sequence(&[a, a], GAPLESS, false);
    for _ in 0..20 {
        let ok = [r.play(s, 1.0), r.play(s, 1.0)];
        let over = r.play(s, 1.0);
        let out = r.render(256);
        assert_eq!(out[..200], dc(200, 0.25));
        assert_eq!(
            r.count(Notification::PlayFailed {
                playing: over,
                reason: PlayFailReason::VoiceLimit
            }),
            1
        );
        for p in ok {
            r.assert_ended_once(p, EndReason::Finished);
        }
        r.notes.clear();
    }
}

#[test]
fn unloaded_children_are_skipped_and_never_spin() {
    let mut r = Rig::new(64);
    let (a, b) = (
        r.clip(&dc(100, 0.25), 48_000),
        r.clip(&dc(100, 0.5), 48_000),
    );
    let s = r.sequence(&[a, b], GAPLESS, true);
    let p = r.play(s, 1.0);
    r.render(64);
    assert!(r.core.unregister_sound(b));
    assert_eq!(r.render(256), dc(256, 0.25), "解除した子は飛ばす");
    assert!(r.core.unregister_sound(a));
    let out = r.render(256);
    // 今の子は最後まで鳴り、次の子が無いので終わる。
    assert_eq!(out[..80], dc(80, 0.25));
    assert_eq!(out[80..], dc(176, 0.0));
    r.assert_ended_once(p, EndReason::Finished);
}

#[test]
fn virtual_voices_keep_time() {
    // 物理ボイス 1 本を大きい音が使う間、Sequence は鳴らないまま同じ速さで進む。
    let mut r = Rig::with_config(
        64,
        &EngineConfig {
            max_physical_voices: 1,
            ..EngineConfig::default()
        },
    );
    r.core
        .set_notification_enabled(NotificationKind::VoiceVirtualized, true);
    r.core
        .set_notification_enabled(NotificationKind::VoiceRestored, true);
    let loud = r.clip(&dc(1024, 0.75), 48_000);
    let part = r.clip_with(&triangle(100, 100), 48_000, |p| p.volume = 0.01);
    let s = r.sequence(&[part, part], GAPLESS, true);
    r.play(loud, 1.0);
    let p = r.play(s, 1.0);
    assert_eq!(r.render(1024), dc(1024, 0.75));
    let out = r.render(256);
    let expected: Vec<f32> = (1024..1280)
        .map(|i| triangle(100, 100)[i % 100] * 0.01)
        .collect();
    for (a, b) in out.iter().zip(&expected) {
        assert!((a - b).abs() < 1e-6);
    }
    assert_eq!(r.count(Notification::VoiceVirtualized { playing: p }), 1);
    assert_eq!(r.count(Notification::VoiceRestored { playing: p }), 1);
}

#[test]
fn streaming_keeps_the_exact_rate_across_callbacks() {
    // 1 コールバックで進む量が整数にならなくても、波形が跳ばず、遅れもたまらない。
    let samples: Vec<i16> = (0..20_000)
        .map(|i| ((i as f32 * 0.05).sin() * 12_000.0) as i16)
        .collect();
    let path = std::env::temp_dir().join(format!("nezia_phase_{}.wav", std::process::id()));
    std::fs::write(&path, wav(&samples)).unwrap();
    for (pitch, block) in [
        (0.918_75_f32, 512),
        (1.088_435_4, 128),
        (0.3, 64),
        (1.7, 256),
    ] {
        let mut r = Rig::new(block);
        let opts = crate::streaming::StreamingOpts::default();
        let worker = crate::streaming::spawn_streaming_worker(&path, opts).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200)); // 読み込みを待つ
        let buf = r.core.add_streaming(worker);
        let sound = r.core.register_clip(&ClipParams::new(buf)).unwrap();
        let p = r.play(sound, pitch);
        let out = r.render((20_000.0 / pitch) as usize + block * 2);
        for (i, v) in out.iter().enumerate() {
            let at = i as f64 * f64::from(pitch);
            let get = |k: usize| f64::from(samples[k.min(samples.len() - 1)]) / 32768.0;
            let k = at as usize;
            let expected = if k < samples.len() {
                get(k) + (get(k + 1) - get(k)) * at.fract()
            } else {
                0.0
            };
            assert!(
                (f64::from(*v) - expected).abs() < 2e-4,
                "x{pitch} {i}: {v} != {expected}"
            );
        }
        r.assert_ended_once(p, EndReason::Finished);
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn virtual_streaming_voices_keep_time_and_end() {
    // 物理ボイス 1 本を大きい音が使う間も、ストリーミングのボイスは同じ速さで進む。
    let samples: Vec<i16> = (0..2400).map(|i| 8000 + i).collect();
    let path = std::env::temp_dir().join(format!("nezia_virtual_{}.wav", std::process::id()));
    std::fs::write(&path, wav(&samples)).unwrap();
    // (大きい音の長さ, 倍速)。2 つ目は、仮想のまま終わりに着く。
    for (loud_frames, pitch) in [(1024, 1.0), (4096, 1.0), (640, 2.0)] {
        let mut r = Rig::with_config(
            64,
            &EngineConfig {
                max_physical_voices: 1,
                ..EngineConfig::default()
            },
        );
        let worker = crate::streaming::spawn_streaming_worker(
            &path,
            crate::streaming::StreamingOpts::default(),
        );
        let buf = r.core.add_streaming(worker.unwrap());
        let mut params = ClipParams::new(buf);
        params.volume = 0.01;
        let stream = r.core.register_clip(&params).unwrap();
        let loud = r.clip(&dc(loud_frames, 0.75), 48_000);
        std::thread::sleep(std::time::Duration::from_millis(200)); // 読み込みを待つ
        r.play(loud, 1.0);
        let p = r.play(stream, pitch);
        assert_eq!(r.render(loud_frames), dc(loud_frames, 0.75));
        let rest = r.render(2560);
        for (i, v) in rest.iter().enumerate() {
            let at = (loud_frames + i) * pitch as usize;
            let expected = samples
                .get(at)
                .map_or(0.0, |&s| f32::from(s) / 32768.0 * 0.01);
            assert!(
                (v - expected).abs() < 1e-6,
                "{loud_frames} x{pitch} {i}: {v} != {expected}"
            );
        }
        r.assert_ended_once(p, EndReason::Finished);
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn streaming_children_join_without_a_gap_and_replay() {
    // 終わりまで読み込める短いファイルを使い、ワーカを待ってから描画する。
    let samples: Vec<i16> = (0..2400).map(|i| 8000 + i).collect();
    let path = std::env::temp_dir().join(format!("nezia_seq_{}.wav", std::process::id()));
    std::fs::write(&path, wav(&samples)).unwrap();
    let mut r = Rig::new(64);
    let worker =
        crate::streaming::spawn_streaming_worker(&path, crate::streaming::StreamingOpts::default());
    let buf = r.core.add_streaming(worker.unwrap());
    let stream = r.core.register_clip(&ClipParams::new(buf)).unwrap();
    let still = r.clip(&dc(1600, 0.5), 48_000);
    let s = r.sequence(&[stream, still], SequenceJoin::Crossfade(0.01), true);
    let wait = || std::thread::sleep(std::time::Duration::from_millis(200));
    wait();
    let p = r.play(s, 1.0);
    let expected: Vec<f32> = samples
        .iter()
        .map(|&v| f32::from(v) / 32768.0)
        .chain(dc(1600, 0.5))
        .collect();
    let mut out = r.render(3200);
    wait(); // 巻き戻しを待つ
    out.extend(r.render(4800));
    for (i, v) in out.iter().enumerate() {
        assert!((v - expected[i % 4000]).abs() < 1e-6, "{i}: {v}");
    }
    assert!(r.core.set_playing_loop(p, false));
    wait(); // 3 周目のための巻き戻しを待つ
    r.render(8000);
    r.assert_ended_once(p, EndReason::Finished);
    let _ = std::fs::remove_file(&path);
}

/// 1ch 48 kHz 16bit の WAV。
fn wav(samples: &[i16]) -> Vec<u8> {
    let data = (samples.len() * 2) as u32;
    let mut f = Vec::new();
    f.extend(b"RIFF");
    f.extend((36 + data).to_le_bytes());
    f.extend(b"WAVEfmt ");
    f.extend(16u32.to_le_bytes());
    for v in [1u16, 1] {
        f.extend(v.to_le_bytes());
    }
    for v in [48_000u32, 96_000] {
        f.extend(v.to_le_bytes());
    }
    for v in [2u16, 16] {
        f.extend(v.to_le_bytes());
    }
    f.extend(b"data");
    f.extend(data.to_le_bytes());
    for s in samples {
        f.extend(s.to_le_bytes());
    }
    f
}
