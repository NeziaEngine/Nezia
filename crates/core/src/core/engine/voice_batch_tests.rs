//! 内蔵 LPF をボイスをまたいでまとめて処理しても、1 体ずつ処理したときと同じ音になることのテスト。

use crate::config::EngineConfig;
use crate::emitter::EmitterId;
use crate::sound_object::{ClipCone, ClipEffect, ClipParams, ClipSpatial};
use crate::spatial::AttenuationModel;

use super::EngineCore;
use super::audio_thread::AudioThread;

const RATE: f32 = 48_000.0;

#[derive(Clone, Copy)]
struct Setup {
    voices: usize,
    physical: usize,
    batch: bool,
    cone: bool,
    /// 出力先を散らすバスの数。`0` なら全部マスター。
    buses: usize,
    looping: bool,
    /// エフェクトチェーンのあるボイスとステレオのボイスを混ぜる。
    mixed: bool,
}

struct Rig {
    core: EngineCore,
    audio: AudioThread,
    emitters: Vec<EmitterId>,
}

fn noise(len: usize, mut seed: u32) -> Vec<f32> {
    (0..len)
        .map(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as f32 / (1 << 24) as f32 - 0.5
        })
        .collect()
}

impl Rig {
    fn new(s: Setup) -> Self {
        let config = EngineConfig {
            max_physical_voices: s.physical,
            max_filtered_voices: s.voices,
            max_emitters: s.voices + 1,
            ..EngineConfig::default()
        };
        let (mut core, mut audio) = EngineCore::build(&config, RATE, 2);
        audio.voice_batch.disabled = !s.batch;
        let buses: Vec<_> = (0..s.buses)
            .map(|_| core.create_bus(1.0).unwrap())
            .collect();
        let mut emitters = Vec::new();
        for i in 0..s.voices {
            let channels = if s.mixed && i % 5 == 1 { 2 } else { 1 };
            let frames = if s.looping { 20_000 } else { 1_500 } + i * 7;
            let samples = noise(frames * channels, i as u32 + 1);
            // 一部は、既定の保持形式の ADPCM にする。
            let buffer = if s.mixed && i % 4 == 0 {
                core.add_buffer(crate::audio::load_pcm_unless(
                    &samples,
                    channels as u16,
                    44_100,
                    crate::LoadOptions::default(),
                    &std::sync::atomic::AtomicBool::new(false),
                ))
            } else {
                core.load_from_pcm(&samples, channels as u16, 44_100)
            };
            let mut p = ClipParams::new(buffer);
            p.looping = s.looping;
            p.volume = 0.05;
            p.output_bus = buses.get(i % s.buses.max(1)).copied();
            if s.mixed && i % 7 == 2 {
                assert!(p.add_effect(ClipEffect::Lpf {
                    cutoff_hz: 2000.0,
                    q: 0.7
                }));
            }
            p.spatial = Some(ClipSpatial {
                model: AttenuationModel::None,
                min_distance: 1.0,
                max_distance: 500.0,
                rolloff: 1.0,
                doppler_level: 0.0,
                curve: None,
                cone: s.cone.then_some(ClipCone {
                    inner_angle: 30.0,
                    outer_angle: 270.0,
                    outer_gain: 0.8,
                    outer_lpf: 0.2 + 0.7 * i as f32 / s.voices as f32,
                }),
            });
            let sound = core.register_clip(&p).unwrap();
            let e = core.create_emitter().unwrap();
            emitters.push(e);
            let angle = i as f32 * 2.4;
            core.set_emitter_position(e, [5.0 * angle.cos(), 0.0, 5.0 * angle.sin()]);
            core.set_emitter_forward(e, [angle.cos(), 0.0, angle.sin()]);
            core.play_sound(sound, e, 1.0, 1.0).unwrap();
            if i % 16 == 15 {
                core.pump();
                audio.process(&mut [0.0; 128]);
            }
        }
        Self {
            core,
            audio,
            emitters,
        }
    }

    /// 向きと位置を変える。音量と LPF の係数が、次のコールバックの間に動く。
    fn turn(&mut self, by: f32) {
        for (i, &e) in self.emitters.iter().enumerate() {
            let (at, facing) = (i as f32 * 2.4 + by * 0.3, i as f32 * 2.4 + by);
            self.core
                .set_emitter_position(e, [5.0 * at.cos(), 0.0, 5.0 * at.sin()]);
            self.core
                .set_emitter_forward(e, [facing.cos(), 0.0, facing.sin()]);
        }
    }

    fn render(&mut self, frames: usize) -> Vec<f32> {
        let mut out = vec![0.0; frames * 2];
        self.core.pump();
        self.audio.process(&mut out);
        out
    }
}

#[test]
fn batched_output_matches_one_by_one() {
    // 1 体だけ、ちょうど 1 組、端数あり。`physical` が少ないときは仮想化も混ざる。
    for (voices, physical) in [(1, 64), (16, 64), (37, 64), (37, 20)] {
        for buses in [0, 3] {
            for (looping, mixed) in [(true, false), (true, true), (false, true)] {
                let render = |batch| {
                    let mut r = Rig::new(Setup {
                        voices,
                        physical,
                        batch,
                        cone: true,
                        buses,
                        looping,
                        mixed,
                    });
                    // 溜められる長さ (1024) を超えるコールバックも挟む。
                    [512, 128, 1, 1024, 1500, 64, 512, 512]
                        .into_iter()
                        .enumerate()
                        .flat_map(|(k, frames)| {
                            // 3 回に 1 回は動かさない (音量と係数が一定のとき)。
                            if k % 3 != 2 {
                                r.turn(k as f32 * 0.7);
                            }
                            r.render(frames)
                        })
                        .collect::<Vec<_>>()
                };
                let (one, many) = (render(false), render(true));
                assert!(one.iter().any(|v| v.abs() > 0.001));
                let worst = one
                    .iter()
                    .zip(&many)
                    .fold(0.0_f32, |m, (a, b)| m.max((a - b).abs()));
                assert!(
                    worst < 1e-5,
                    "{voices} 体 (物理 {physical}), バス {buses}, ループ {looping}, 混在 {mixed}: {worst}"
                );
            }
        }
    }
}

/// `cargo test --release -p nezia --lib voice_batch_tests::speed -- --ignored --nocapture`
#[test]
#[ignore = "計測用"]
fn speed() {
    println!(
        "| ボイス | フレーム | バス | LPF なし | 1 体ずつ | まとめて |\n|---|---|---|---|---|---|"
    );
    // 向きと位置を毎回動かす (音量と係数がいつも動いている、ゲームに近い条件)。
    for (voices, buses) in [(1, 0), (2, 0), (4, 0), (8, 0), (32, 0), (256, 0), (256, 8)] {
        let mut rigs = [(false, true), (true, false), (true, true)].map(|(cone, batch)| {
            Rig::new(Setup {
                voices,
                physical: voices,
                batch,
                cone,
                buses,
                looping: true,
                mixed: false,
            })
        });
        for frames in [512, 128] {
            let mut out = vec![0.0; frames * 2];
            let mut times = [vec![], vec![], vec![]];
            // 1 回ずつ順番に測り、周波数や温度の変化を全条件に均す。
            for round in 0..640 {
                for (r, t) in rigs.iter_mut().zip(&mut times) {
                    r.turn(round as f32 * 0.01);
                    r.core.pump();
                    let start = std::time::Instant::now();
                    r.audio.process(&mut out);
                    if round >= 40 {
                        t.push(start.elapsed().as_nanos() as f64);
                    }
                }
            }
            let budget = frames as f64 / f64::from(RATE) * 1e9;
            let [none, one, many] = times.map(|mut t| {
                t.sort_by(f64::total_cmp);
                t[t.len() / 2] / budget * 100.0
            });
            println!(
                "| {voices} | {frames} | {} | {none:.3}% | {one:.3}% | {many:.3}% |",
                buses.max(1)
            );
        }
    }
}

/// 供給が間に合わないストリーミングの音から、前に鳴っていた音が聞こえないこと。
#[test]
fn a_starved_stream_does_not_replay_another_voice() {
    // 無音の 1 秒 (16bit、モノラル)。
    let mut wav = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0".to_vec();
    wav.extend(48_000_u32.to_le_bytes());
    wav.extend(96_000_u32.to_le_bytes());
    wav.extend([2, 0, 16, 0]);
    wav.extend(b"data");
    wav.extend(96_000_u32.to_le_bytes());
    wav.resize(wav.len() + 96_000, 0);
    let riff = (wav.len() - 8) as u32;
    wav[4..8].copy_from_slice(&riff.to_le_bytes());
    let path = std::env::temp_dir().join(format!("nezia_starved_{}.wav", std::process::id()));
    std::fs::write(&path, wav).unwrap();

    let mut worst = 0.0_f32;
    for _ in 0..20 {
        let mut r = Rig::new(Setup {
            voices: 1,
            physical: 64,
            batch: true,
            cone: true,
            buses: 0,
            looping: true,
            mixed: false,
        });
        assert!(r.render(512).iter().any(|v| v.abs() > 0.001));
        assert!(r.core.stop_all());
        r.render(512);
        assert!(r.render(512).iter().all(|&v| v == 0.0));
        let handle = crate::streaming::spawn_streaming_worker(
            &path,
            crate::streaming::StreamingOpts::default(),
        )
        .unwrap();
        let mut p = ClipParams::new(r.core.add_streaming(handle));
        p.spatial = Some(ClipSpatial {
            model: AttenuationModel::None,
            min_distance: 1.0,
            max_distance: 500.0,
            rolloff: 1.0,
            doppler_level: 0.0,
            curve: None,
            cone: Some(ClipCone {
                inner_angle: 30.0,
                outer_angle: 270.0,
                outer_gain: 0.8,
                outer_lpf: 0.5,
            }),
        });
        let sound = r.core.register_clip(&p).unwrap();
        r.core.play_sound(sound, r.emitters[0], 1.0, 1.0).unwrap();
        for v in r.render(512) {
            worst = worst.max(v.abs());
        }
    }
    let _ = std::fs::remove_file(&path);
    assert_eq!(worst, 0.0, "無音の曲から音が出た");
}
