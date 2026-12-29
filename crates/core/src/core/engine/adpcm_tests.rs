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
        Self::with_lod(adpcm, voices, false)
    }

    fn with_lod(adpcm: bool, voices: usize, audio_lod: bool) -> Self {
        let config = EngineConfig {
            max_physical_voices: voices,
            audio_lod,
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
fn scenario(adpcm: bool, lod: bool) -> Vec<f32> {
    let mut r = Rig::with_lod(adpcm, 300, lod);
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
        let got = s.spawn(|| scenario(true, false));
        let want = scenario(false, false);
        (got.join().unwrap(), want)
    });
    assert!(want.iter().any(|v| v.abs() > 0.1));
    let diff = got
        .iter()
        .zip(&want)
        .position(|(a, b)| a.to_bits() != b.to_bits());
    assert_eq!(diff, None);
}

/// 層を外しながら同じことをしても、差は小さなノイズだけ (位置や音量はずれない)。
#[test]
fn lod_only_adds_a_little_noise() {
    let (got, want) = std::thread::scope(|s| {
        let got = s.spawn(|| scenario(true, true));
        let want = scenario(true, false);
        (got.join().unwrap(), want)
    });
    let error: Vec<f32> = got.iter().zip(&want).map(|(a, b)| a - b).collect();
    // 1 体あたり -72 dB 以下。最大で 200 体ほどが重なる。
    let noise = db(&error);
    assert!((-100.0..-50.0).contains(&noise), "{noise}");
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
    let file = crate::audio::load_with(&path, Default::default());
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

/// 秒から音量 (dB) への曲線。
type Curve = fn(f32) -> f32;

/// 48 kHz の素材を鳴らし、`[層を外した出力, 全層の出力]` を返す。`control` はコールバックごとに呼ぶ。
fn lod_pair(
    x: &[i16],
    blocks: usize,
    mut control: impl FnMut(&mut Rig, crate::event::PlayingId, usize),
) -> [Vec<f32>; 2] {
    [true, false].map(|lod| {
        let mut r = Rig::with_lod(true, 32, lod);
        let buffer = r.buffer(x, 1, 48_000, AdpcmLayer::High);
        let mut p = ClipParams::new(buffer);
        p.looping = true;
        let sound = r.core.register_clip(&p).unwrap();
        let g = r.core.global_emitter();
        let playing = r.core.play_sound(sound, g, 1.0, 1.0).unwrap();
        let mut out = Vec::new();
        for i in 0..blocks {
            control(&mut r, playing, i);
            out.extend(r.render(480));
        }
        out
    })
}

/// 層を外して増えたノイズ。
fn lod_error(
    x: &[i16],
    blocks: usize,
    control: impl FnMut(&mut Rig, crate::event::PlayingId, usize),
) -> Vec<f32> {
    let [lod, full] = lod_pair(x, blocks, control);
    lod.iter().zip(full).map(|(a, b)| a - b).collect()
}

/// 試聴用の素材を書き出す。素材は `NEZIA_LOD_WAV`、出力先のフォルダは `NEZIA_LOD_OUT`。
#[test]
#[ignore = "試聴用"]
fn lod_listening() {
    let out = std::env::var("NEZIA_LOD_OUT").unwrap();
    let curves: [(&str, usize, Curve); 2] = [
        // 近づいて、離れる。
        ("pass", 600, |t| -10.0 * (t - 3.0).abs() - 6.0),
        ("jump", 300, |t| if t % 1.0 < 0.5 { -50.0 } else { -6.0 }),
    ];
    for path in std::env::var("NEZIA_LOD_WAV").unwrap().split(':') {
        let b = crate::audio::load_with(path, Default::default()).unwrap();
        let x: Vec<i16> = b
            .samples()
            .unwrap()
            .chunks_exact(b.channels as usize)
            .map(|f| f[0])
            .collect();
        let stem = std::path::Path::new(path).file_stem().unwrap();
        for (name, blocks, curve) in curves {
            // 素材は 48 kHz とみなして鳴らし、ヘッダに元の値を書く (変換の誤差を混ぜない)。
            let pair = lod_pair(&x, blocks, |r, p, i| {
                let v = 10.0_f32.powf(curve(i as f32 * 0.01) / 20.0);
                let _ = r.core.set_playing_volume(p, v);
            });
            for (kind, y) in ["lod", "full"].into_iter().zip(pair) {
                let data: Vec<u8> = y
                    .chunks_exact(2)
                    .flat_map(|f| ((f[0] * 32767.0).round() as i16).to_le_bytes())
                    .collect();
                let (rate, len) = (b.sample_rate, data.len() as u32);
                let mut wav = b"RIFF".to_vec();
                wav.extend((36 + len).to_le_bytes());
                wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
                wav.extend(rate.to_le_bytes());
                wav.extend((rate * 2).to_le_bytes());
                wav.extend(b"\x02\0\x10\0data");
                wav.extend(len.to_le_bytes());
                wav.extend(data);
                let file = format!("{out}/{}.{name}.{kind}.wav", stem.display());
                std::fs::write(file, wav).unwrap();
            }
        }
    }
}

fn db(x: &[f32]) -> f32 {
    10.0 * (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).log10()
}

#[test]
fn lod_noise_stays_under_the_limit() {
    let x = pcm(48_000, 1, 3);
    let mut dropped = 0;
    for volume_db in [0, -6, -12, -18, -24, -30, -36, -42, -60] {
        let volume = 10.0_f32.powf(volume_db as f32 / 20.0);
        let error = lod_error(&x, 120, |r, p, i| {
            if i == 0 {
                let _ = r.core.set_playing_volume(p, volume);
            }
        });
        let noise = db(&error);
        assert!(
            noise < -72.0,
            "{volume_db} dB で鳴らしたときの差が {noise} dB"
        );
        dropped += u32::from(noise > -120.0);
    }
    // 大きい音では全層、小さい音では層を外している。
    assert!((2..9).contains(&dropped), "{dropped}");
}

/// 実素材で、音量を変えたときに増えるノイズを測る。`NEZIA_LOD_WAV` に WAV を `:` 区切りで渡す。
/// `cargo test --release -p nezia --lib adpcm_tests::lod_report -- --ignored --nocapture`
#[test]
#[ignore = "計測用"]
fn lod_report() {
    let files = std::env::var("NEZIA_LOD_WAV").unwrap();
    println!("| 素材 | 操作 | 許容を超えた時間 | 最大のノイズ | そのときの音量との差 |");
    for path in files.split(':') {
        let b = crate::audio::load_with(path, Default::default()).unwrap();
        let x: Vec<i16> = b
            .samples()
            .unwrap()
            .chunks_exact(b.channels as usize)
            .take(48_000 * 8)
            .map(|f| f[0])
            .collect();
        let ramps: [(&str, Curve); 5] = [
            ("一定 -20 dB", |_| -20.0),
            ("一定 -40 dB", |_| -40.0),
            ("-60 → 0 dB を 2 秒", |t| {
                -60.0 + (t % 4.0).min(2.0) * 30.0
            }),
            ("-60 → 0 dB を 0.2 秒", |t| {
                -60.0 + (t % 2.0).min(0.2) * 300.0
            }),
            ("-60 → 0 dB を瞬時", |t| {
                if t % 2.0 < 1.0 { -60.0 } else { 0.0 }
            }),
        ];
        for (name, curve) in ramps {
            let set = move |r: &mut Rig, p, i: usize| {
                let v = 10.0_f32.powf(curve(i as f32 * 0.01) / 20.0);
                let _ = r.core.set_playing_volume(p, v);
            };
            let error = lod_error(&x, 800, set);
            let windows: Vec<f32> = error.chunks_exact(960).map(db).collect();
            let over = windows.iter().filter(|&&v| v > -72.0).count();
            let (at, worst) = windows
                .iter()
                .copied()
                .enumerate()
                .max_by(|a, b| a.1.total_cmp(&b.1))
                .unwrap();
            let volume = 10.0_f32.powf(curve(at as f32 * 0.01) / 20.0);
            let signal: Vec<f32> = (0..480)
                .map(|k| x[(at * 480 + k) % x.len()] as f32 * I16_TO_F32 * volume)
                .collect();
            let file = path.rsplit('/').next().unwrap();
            println!(
                "| {file} | {name} | {:.1}% | {worst:.1} dB | {:.1} dB |",
                over as f32 / windows.len() as f32 * 100.0,
                worst - db(&signal)
            );
        }
    }
}

/// 長いバッファの後ろのほうでも、同じ速さで進んで終わる (位置を `f32` で持つと 2^24 フレームで止まる)。
#[test]
fn long_buffers_keep_the_rate_to_the_end() {
    const FAR: usize = 1 << 24;
    const REST: usize = 9_187; // 0.91875 倍速で 10,000 フレーム弱
    for storage in [crate::BufferStorage::Pcm16, crate::BufferStorage::Adpcm] {
        for voices in [1, 0] {
            // 0 なら、ずっと仮想化されたまま進む。
            let mut r = Rig::new(false, voices);
            let buffer = if storage == crate::BufferStorage::Adpcm {
                let silence = AdpcmData::encode(&[0; 64], 1, 48_000, AdpcmLayer::Base).unwrap();
                let mut bytes = silence.to_bytes();
                bytes[16..24].copy_from_slice(&((FAR + REST) as u64).to_le_bytes());
                bytes.resize(32 + (FAR + REST).div_ceil(64) * 32, 0);
                r.core.load_from_memory(&bytes).unwrap()
            } else {
                r.core.load_from_pcm(&vec![0.0; FAR + REST], 1, 48_000)
            };
            let sound = r.core.register_clip(&ClipParams::new(buffer)).unwrap();
            let g = r.core.global_emitter();
            let p = r.core.play_sound(sound, g, 1.0, 0.918_75).unwrap();
            r.render(1);
            assert!(r.core.seek_playing(p, FAR as f32));
            let mut blocks = 0;
            while r.core.is_playing_alive(p) && blocks < 40 {
                r.render(512);
                blocks += 1;
            }
            // 10,000 フレーム = 20 ブロック弱。終わりの通知まで、もう 1〜2 ブロックかかる。
            assert!(
                (19..=22).contains(&blocks),
                "{storage:?} {voices} 体: {blocks}"
            );
        }
    }
}

/// `cargo test --release -p nezia --lib adpcm_tests::speed -- --ignored --nocapture`
#[test]
#[ignore = "計測用"]
fn speed() {
    use std::time::Instant;
    println!("| ボイス | フレーム | ch | i16 | 全層 | LOD あり |\n|---|---|---|---|---|---|");
    for (voices, frames) in [(32, 128), (32, 512), (256, 128), (512, 512)] {
        for channels in [1, 2] {
            let run = |adpcm, lod| {
                let mut r = Rig::with_lod(adpcm, voices, lod);
                let g = r.core.global_emitter();
                for i in 0..voices as u32 {
                    let x = pcm(20_000 + i as usize * 7, channels, i % 40 + 1);
                    let b = r.buffer(&x, channels as u16, 44_100, AdpcmLayer::High);
                    let mut p = ClipParams::new(b);
                    p.looping = true;
                    p.volume = 0.001;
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
            let [pcm, full, lod] = [(false, false), (true, false), (true, true)].map(|(a, lod)| {
                let mut t = run(a, lod);
                t.sort_by(f64::total_cmp);
                t[t.len() / 2] / budget * 100.0
            });
            println!("| {voices} | {frames} | {channels} | {pcm:.2}% | {full:.2}% | {lod:.2}% |");
        }
    }
}
