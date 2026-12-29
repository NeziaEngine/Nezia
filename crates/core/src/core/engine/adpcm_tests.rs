//! 層つき ADPCM のバッファを、エンジン全体で鳴らすテスト。
//!
//! 同じ層を先に全部展開した i16 のバッファと、出力がビット単位で一致することを確かめる。

use crate::adpcm::{AdpcmData, AdpcmLayer};
use crate::audio::I16_TO_F32;
use crate::buffer_pool::BufferId;
use crate::config::EngineConfig;
use crate::sound_object::{ClipEffect, ClipParams, SequenceJoin, SequenceParams, SoundId};

use super::EngineCore;
use super::audio_thread::AudioThread;

const RATE: f32 = 48_000.0;

struct Rig {
    core: EngineCore,
    audio: AudioThread,
    adpcm: bool,
}

/// 再現できる疑似乱数。
struct Rng(u32);

impl Rng {
    fn below(&mut self, n: u32) -> u32 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (self.0 >> 8) % n
    }
}

fn pcm(frames: usize, channels: usize, seed: u32) -> Vec<i16> {
    let mut rng = Rng(seed);
    (0..frames * channels)
        .map(|i| {
            let tone = (i as f32 * (0.02 + seed as f32 * 0.003)).sin() * 9000.0;
            tone as i16 + rng.below(1500) as i16
        })
        .collect()
}

impl Rig {
    fn new(adpcm: bool, voices: usize) -> Self {
        let config = EngineConfig {
            max_physical_voices: voices,
            ..EngineConfig::default()
        };
        let (core, audio) = EngineCore::build(&config, RATE, 2);
        Self { core, audio, adpcm }
    }

    fn buffer(&mut self, x: &[i16], channels: u16, rate: u32, layer: AdpcmLayer) -> BufferId {
        let data = AdpcmData::encode(x, channels, rate, layer).unwrap();
        if self.adpcm {
            self.core.load_from_memory(&data.to_bytes()).unwrap()
        } else {
            let full: Vec<f32> = data
                .decode(layer)
                .iter()
                .map(|&v| v as f32 * I16_TO_F32)
                .collect();
            self.core.load_from_pcm(&full, channels, rate)
        }
    }

    fn render(&mut self, frames: usize) -> Vec<f32> {
        let mut out = vec![0.0; frames * 2];
        self.core.pump();
        self.audio.process(&mut out);
        let mut notes = Vec::new();
        self.core.take_notifications(&mut notes);
        out
    }
}

/// いろいろな音を次々に鳴らし、止め、ピッチを変える。
fn scenario(adpcm: bool) -> Vec<f32> {
    let mut r = Rig::new(adpcm, 300);
    let mut sounds: Vec<SoundId> = Vec::new();
    let layers = [AdpcmLayer::Base, AdpcmLayer::Mid, AdpcmLayer::High];
    for i in 0..12_u32 {
        let channels = 1 + i as usize % 2;
        let frames = [1, 64, 700, 3000, 4097, 9000][i as usize % 6];
        let x = pcm(frames, channels, i + 1);
        // 3 つに 1 つは、どちらの実行でも i16 のまま。
        let buffer = if i % 3 == 2 {
            let x: Vec<f32> = x.iter().map(|&v| v as f32 * I16_TO_F32).collect();
            r.core.load_from_pcm(&x, channels as u16, 44_100)
        } else {
            r.buffer(&x, channels as u16, 44_100, layers[i as usize % 3])
        };
        let mut p = ClipParams::new(buffer);
        p.volume = 0.05;
        p.looping = i % 4 == 0;
        if i % 5 == 1 {
            assert!(p.add_effect(ClipEffect::Lpf {
                cutoff_hz: 2000.0,
                q: 0.7
            }));
        }
        sounds.push(r.core.register_clip(&p).unwrap());
    }
    let children = [sounds[1], sounds[3], sounds[2], sounds[4]];
    for join in [SequenceJoin::Gap(0.0), SequenceJoin::Crossfade(0.01)] {
        let params = SequenceParams {
            join,
            looping: false,
        };
        sounds.push(
            r.core
                .register_sequence_continuous(&children, &params)
                .unwrap(),
        );
    }

    let g = r.core.global_emitter();
    let mut rng = Rng(99);
    let mut playing = Vec::new();
    let mut out = Vec::new();
    for step in 0..60 {
        // 展開領域 (256 ブロック) を何度も使い切る数まで増やす。
        for _ in 0..rng.below(8) {
            let sound = sounds[rng.below(sounds.len() as u32) as usize];
            let pitch = [0.3, 0.71, 1.0, 1.5, 4.0, 90.0][rng.below(6) as usize];
            playing.extend(r.core.play_sound(sound, g, 1.0, pitch));
        }
        if step % 4 == 3 && !playing.is_empty() {
            let p = playing.swap_remove(rng.below(playing.len() as u32) as usize);
            r.core.stop_playing(p, 0.0);
            let p = playing[rng.below(playing.len() as u32) as usize];
            let _ = r.core.set_playing_pitch(p, 1.27);
        }
        out.extend(r.render([64, 77, 128, 300][rng.below(4) as usize]));
    }
    out
}

#[test]
fn output_matches_fully_decoded_pcm_bit_for_bit() {
    let (got, want) = std::thread::scope(|s| {
        let got = s.spawn(|| scenario(true));
        let want = scenario(false);
        (got.join().unwrap(), want)
    });
    assert!(want.iter().any(|v| v.abs() > 0.1));
    let diff = got
        .iter()
        .zip(&want)
        .position(|(a, b)| a.to_bits() != b.to_bits());
    assert_eq!(diff, None);
}

#[test]
fn compressed_bytes_are_kept_as_they_are() {
    let mut r = Rig::new(true, 32);
    let x = pcm(48_000, 2, 1);
    let bytes = AdpcmData::encode(&x, 2, 44_100, AdpcmLayer::Mid)
        .unwrap()
        .to_bytes();
    let meta = crate::audio::peek_metadata(&bytes).unwrap();
    assert_eq!(
        (meta.sample_rate, meta.channels, meta.total_frames),
        (44_100, 2, 48_000)
    );
    let before = r.core.memory_stats().buffers_bytes;
    let id = r.core.load_from_memory(&bytes).unwrap();
    let added = r.core.memory_stats().buffers_bytes - before;
    // Base + Mid = 40 バイト × 2 チャンネル × 750 ブロック (と管理用の数十バイト)。
    assert!((60_000..60_500).contains(&added), "{added}");

    // ファイルからでも同じ。
    let path = std::env::temp_dir().join(format!("nezia-{}.nzad", std::process::id()));
    std::fs::write(&path, &bytes).unwrap();
    let file = crate::audio::load(&path);
    std::fs::remove_file(&path).unwrap();
    assert_eq!(file.unwrap().payload_bytes(), 60_000);

    // 壊れたデータは、ほかの形式として読もうとせずに失敗する。
    assert!(r.core.load_from_memory(&bytes[..bytes.len() - 1]).is_err());

    // 読み取り用のハンドルは展開した値を返す。
    let reader = r.core.open_buffer_reader(id).unwrap();
    let full = AdpcmData::from_bytes(&bytes, AdpcmLayer::High)
        .unwrap()
        .decode(AdpcmLayer::High);
    assert_eq!(reader.read_frames(48_001, &mut [0.0; 8]), 0);
    for (at, frames) in [(0, 10), (63, 2), (500, 3000), (47_990, 100)] {
        let mut got = vec![0.0; frames * 2];
        let n = reader.read_frames(at, &mut got);
        assert_eq!(n, frames.min(48_000 - at));
        let want: Vec<f32> = full[at * 2..(at + n) * 2]
            .iter()
            .map(|&v| v as f32 * I16_TO_F32)
            .collect();
        assert_eq!(got[..n * 2], want);
    }
}

/// `cargo test --release -p nezia --lib adpcm_tests::speed -- --ignored --nocapture`
#[test]
#[ignore = "計測用"]
fn speed() {
    use std::time::Instant;
    println!("| ボイス | フレーム | ch | i16 | ADPCM | 差 |\n|---|---|---|---|---|---|");
    for (voices, frames) in [(32, 128), (32, 512), (256, 128), (512, 512)] {
        for channels in [1, 2] {
            let run = |adpcm| {
                let mut r = Rig::new(adpcm, voices);
                let g = r.core.global_emitter();
                for i in 0..voices as u32 {
                    let x = pcm(20_000 + i as usize * 7, channels, i % 40 + 1);
                    let b = r.buffer(&x, channels as u16, 44_100, AdpcmLayer::High);
                    let mut p = ClipParams::new(b);
                    p.looping = true;
                    p.volume = 0.01;
                    let s = r.core.register_clip(&p).unwrap();
                    r.core.play_sound(s, g, 1.0, 1.0).unwrap();
                    if i % 32 == 31 {
                        r.render(frames);
                    }
                }
                assert!(r.render(frames).iter().any(|&v| v != 0.0));
                let mut out = vec![0.0; frames * 2];
                (0..800)
                    .map(|_| {
                        let t = Instant::now();
                        r.audio.process(&mut out);
                        t.elapsed().as_nanos() as f64
                    })
                    .collect::<Vec<_>>()
            };
            let budget = frames as f64 / RATE as f64 * 1e9;
            let [pcm, adpcm] = [false, true].map(|a| {
                let mut t = run(a);
                t.sort_by(f64::total_cmp);
                t[t.len() / 2] / budget * 100.0
            });
            println!(
                "| {voices} | {frames} | {channels} | {pcm:.2}% | {adpcm:.2}% | +{:.2}% |",
                adpcm - pcm
            );
        }
    }
}
