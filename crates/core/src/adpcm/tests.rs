use super::scalar::{add_high, add_mid, decode_base};
use super::*;

const LAYERS: [AdpcmLayer; 3] = [AdpcmLayer::Base, AdpcmLayer::Mid, AdpcmLayer::High];

/// 再現できる疑似乱数 (xorshift)。
struct Rng(u32);

impl Rng {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0
    }
}

fn encode(x: &[i16], channels: u16, layer: AdpcmLayer) -> AdpcmData {
    AdpcmData::encode(x, channels, 48_000, layer).unwrap()
}

fn sine(frames: usize, hz: f32, gain: f32) -> Vec<i16> {
    (0..frames)
        .map(|i| ((i as f32 * hz * std::f32::consts::TAU / 48_000.0).sin() * gain) as i16)
        .collect()
}

fn snr(x: &[i16], y: &[i16]) -> f64 {
    let signal: f64 = x.iter().map(|&x| (x as f64).powi(2)).sum();
    let noise: f64 = x
        .iter()
        .zip(y)
        .map(|(&x, &y)| (x as f64 - y as f64).powi(2))
        .sum();
    10.0 * (signal / noise).log10()
}

#[test]
fn silence_decodes_to_exact_zero() {
    let d = encode(&[0; 1000], 2, AdpcmLayer::High);
    for layer in LAYERS {
        assert_eq!(d.decode(layer), vec![0; 1000]);
    }
}

#[test]
fn any_length_keeps_its_frame_count_and_size() {
    for channels in 1..=MAX_CHANNELS {
        for frames in [0, 1, 15, 16, 17, 63, 64, 65, 200] {
            let x = sine(frames * channels as usize, 440.0, 8000.0);
            let d = encode(&x, channels, AdpcmLayer::High);
            let blocks = frames.div_ceil(64) * channels as usize;
            assert_eq!(d.frame_count(), frames);
            assert_eq!(d.byte_size(), blocks * 60);
            assert_eq!(d.decode(AdpcmLayer::High).len(), x.len());
        }
    }
}

#[test]
fn each_layer_raises_the_quality() {
    let x = sine(48_000, 440.0, 16_000.0);
    let d = encode(&x, 1, AdpcmLayer::High);
    let [base, mid, high] = LAYERS.map(|l| snr(&x, &d.decode(l)));
    assert!(base > 30.0, "{base}");
    assert!(mid > base + 3.0, "{base} → {mid}");
    assert!(high > mid + 6.0, "{mid} → {high}");
}

#[test]
fn full_scale_noise_and_squares_do_not_overflow() {
    let mut rng = Rng(1);
    let noise: Vec<i16> = (0..6400).map(|_| rng.next() as i16).collect();
    let square: Vec<i16> = (0..6400)
        .map(|i| if i / 7 % 2 == 0 { i16::MIN } else { i16::MAX })
        .collect();
    let peak = vec![i16::MIN; 640];
    for x in [noise, square, peak] {
        let y = encode(&x, 1, AdpcmLayer::High).decode(AdpcmLayer::High);
        assert!(snr(&x, &y) > 15.0, "{}", snr(&x, &y));
    }
}

#[test]
fn channels_do_not_affect_each_other() {
    let l = sine(500, 440.0, 16_000.0);
    let r = sine(500, 3000.0, 500.0);
    let both: Vec<i16> = l.iter().zip(&r).flat_map(|(&l, &r)| [l, r]).collect();
    let y = encode(&both, 2, AdpcmLayer::High).decode(AdpcmLayer::High);
    for (ch, x) in [l, r].iter().enumerate() {
        let alone = encode(x, 1, AdpcmLayer::High).decode(AdpcmLayer::High);
        let mixed: Vec<i16> = y.iter().skip(ch).step_by(2).copied().collect();
        assert_eq!(alone, mixed);
    }
}

#[test]
fn any_run_of_blocks_decodes_to_the_same_samples() {
    let x = sine(20 * BLOCK_FRAMES, 440.0, 16_000.0);
    let d = encode(&x, 1, AdpcmLayer::High);
    for layer in LAYERS {
        let all = d.decode(layer);
        for first in 0..20 {
            for n in 1..=20 - first {
                let mut out = vec![[0; BLOCK_FRAMES]; n];
                d.decode_blocks(0, first, layer, &mut out);
                assert_eq!(
                    out.as_flattened(),
                    &all[first * BLOCK_FRAMES..][..n * BLOCK_FRAMES]
                );
            }
        }
    }
}

#[test]
fn lower_layers_are_the_same_with_or_without_upper_layers() {
    let x = sine(1000, 440.0, 16_000.0);
    let full = encode(&x, 1, AdpcmLayer::High);
    for layer in LAYERS {
        let cut = encode(&x, 1, layer);
        assert_eq!(cut.max_layer(), layer);
        assert_eq!(cut.decode(AdpcmLayer::High), full.decode(layer));
        // 保存した全層のデータから、下の層だけを読む。
        assert_eq!(AdpcmData::from_bytes(&full.to_bytes(), layer), Ok(cut));
    }
}

#[test]
fn dropping_upper_layers_is_a_truncation() {
    let x = sine(1000, 440.0, 16_000.0);
    let full = encode(&x, 2, AdpcmLayer::High).to_bytes();
    for layer in LAYERS {
        let want = encode(&x, 2, layer);
        let mut cut = full[..want.to_bytes().len()].to_vec();
        cut[12] = layer as u8 + 1;
        assert_eq!(AdpcmData::from_bytes(&cut, AdpcmLayer::High), Ok(want));
    }
}

#[test]
fn bad_input_is_rejected() {
    let good = encode(&sine(300, 440.0, 16_000.0), 2, AdpcmLayer::High).to_bytes();
    let read = |b: &[u8]| AdpcmData::from_bytes(b, AdpcmLayer::Base);
    assert!(read(&good).is_ok());
    for len in 0..good.len() {
        assert!(read(&good[..len]).is_err(), "{len} バイト");
    }
    assert!(read(&[&good[..], &[0]].concat()).is_err(), "余分なデータ");
    let with = |at: usize, v: &[u8]| {
        let mut b = good.clone();
        b[at..at + v.len()].copy_from_slice(v);
        b
    };
    let high = 32 + 6 * (BASE_BYTES + MID_BYTES);
    for (at, v) in [
        (0, &b"RIFF"[..]),
        (4, &[2, 0]),
        (6, &[0, 0]),
        (6, &[9, 0]),
        (8, &[0; 4]),
        (12, &[0, 0]),
        (12, &[4, 0]),
        (16, &[0xff; 8]),
        (16, &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x1f]),
        (high, &[32]),
        (high, &[255]),
    ] {
        assert!(read(&with(at, v)).is_err(), "{at}: {v:?}");
    }
}

#[test]
fn random_payloads_never_panic() {
    let mut rng = Rng(7);
    let header = encode(&[0; 128], 1, AdpcmLayer::High).to_bytes();
    let mut accepted = 0;
    for _ in 0..2000 {
        let mut b = header.clone();
        for v in &mut b[32..] {
            *v = rng.next() as u8;
        }
        // High の目盛り番号はときどき正しい範囲に入れ、復元まで進める。
        if rng.next() % 2 == 0 {
            for block in 0..2 {
                for g in 0..GROUPS {
                    b[32 + 2 * (BASE_BYTES + MID_BYTES) + block * HIGH_BYTES + g] &= 31;
                }
            }
        }
        if let Ok(d) = AdpcmData::from_bytes(&b, AdpcmLayer::High) {
            accepted += 1;
            let _ = d.decode(AdpcmLayer::High);
        }
    }
    assert!(accepted >= 900);
}

#[test]
fn encode_rejects_unsupported_formats() {
    for (channels, rate) in [(0, 48_000), (9, 48_000), (1, 0)] {
        assert!(AdpcmData::encode(&[0; 18], channels, rate, AdpcmLayer::High).is_err());
    }
}

/// 8 ブロック分の (Base, Mid, High)。
type Layers = (
    [[u8; BASE_BYTES]; 8],
    [[u8; MID_BYTES]; 8],
    [[u8; HIGH_BYTES]; 8],
);

/// 復元できる値だけを入れた、でたらめな 8 ブロック。係数・目盛り・無音・飽和を広く踏む。
fn random_layers(rng: &mut Rng) -> Layers {
    let mut byte = || (rng.next() >> 8) as u8;
    let base = [(); 8].map(|()| [(); BASE_BYTES].map(|()| byte()));
    let mid = [(); 8].map(|()| [(); MID_BYTES].map(|()| byte()));
    let high = [(); 8].map(|()| {
        let mut b = [(); HIGH_BYTES].map(|()| byte());
        b[..HIGH_CODES].iter_mut().for_each(|s| *s &= 31);
        b
    });
    (base, mid, high)
}

#[test]
fn simd_matches_the_scalar_decoder_bit_for_bit() {
    let mut rng = Rng(3);
    for _ in 0..3000 {
        let (base, mid, high) = random_layers(&mut rng);
        let mut got = [[0; BLOCK_FRAMES]; 8];
        let mut want = got;
        simd::decode_base8(&base.each_ref(), &mut got);
        for (b, out) in base.iter().zip(&mut want) {
            decode_base(b, out);
        }
        assert_eq!(got, want, "Base");
        for i in 0..8 {
            simd::add_mid(&base[i], &mid[i], &LayerRamp::FULL, &mut got[i]);
            add_mid(&base[i], &mid[i], &mut want[i]);
            assert_eq!(got[i], want[i], "Mid");
            simd::add_high(&high[i], &LayerRamp::FULL, &mut got[i]);
            add_high(&high[i], &mut want[i]);
            assert_eq!(got[i], want[i], "High");
        }
    }
}

/// 2 組を交互に進めても、組どうしが混ざらない。
#[test]
fn interleaved_sets_match_the_scalar_decoder_bit_for_bit() {
    let mut rng = Rng(4);
    for _ in 0..3000 {
        let sets = [random_layers(&mut rng).0, random_layers(&mut rng).0];
        let mut got = [[[0; BLOCK_FRAMES]; 8]; 2];
        let mut want = got;
        simd::decode_base16(&sets.each_ref().map(|s| s.each_ref()), &mut got);
        for (b, out) in sets.as_flattened().iter().zip(want.as_flattened_mut()) {
            decode_base(b, out);
        }
        assert_eq!(got, want);
    }
}

/// どの個数でも、1 個ずつ復元したのと同じになり、`n` 個より後ろに書かない。
#[test]
fn any_number_of_blocks_decodes_the_same() {
    let x: Vec<i16> = (0..BLOCK_FRAMES * 40)
        .map(|i| ((i as f32 * 0.07).sin() * 9000.0) as i16 + (i * 7919 % 800) as i16)
        .collect();
    let data = AdpcmData::encode(&x, 1, 48_000, AdpcmLayer::High).unwrap();
    let block = |index| {
        Some(BlockRef {
            data: &data,
            index,
            layers: LayerRamps::up_to(AdpcmLayer::High),
        })
    };
    let mut want = [[0; BLOCK_FRAMES]; 40];
    for (i, out) in want.iter_mut().enumerate() {
        decode_refs(1, std::slice::from_mut(out), |_| block(i));
    }
    for n in 0..=want.len() {
        let mut got = vec![[0; BLOCK_FRAMES]; n];
        decode_refs(n, &mut got, block);
        assert_eq!(got, want[..n], "{n} 個");
    }
}

/// 割合を掛けて足した結果が、差分に割合を掛けた値から 1 LSB 以上ずれない。
#[test]
fn ramped_layers_scale_the_difference() {
    let x: Vec<i16> = (0..BLOCK_FRAMES)
        .map(|i| ((i as f32 * 0.3).sin() * 9000.0) as i16 + (i * 7919 % 800) as i16)
        .collect();
    let data = AdpcmData::encode(&x, 1, 48_000, AdpcmLayer::High).unwrap();
    let block = |layers| {
        let mut out = [[0; BLOCK_FRAMES]];
        decode_refs(1, &mut out, |_| {
            Some(BlockRef {
                data: &data,
                index: 0,
                layers,
            })
        });
        out[0].map(f32::from)
    };
    let [base, mid, high] = [AdpcmLayer::Base, AdpcmLayer::Mid, AdpcmLayer::High]
        .map(|layer| block(LayerRamps::up_to(layer)));
    let ramp = LayerRamp {
        start: -0.5,
        slope: 0.03,
        min: 0.1,
        max: 0.9,
    };
    let only_mid = block(LayerRamps {
        mid: ramp,
        high: LayerRamp::OFF,
    });
    let both = block(LayerRamps {
        mid: LayerRamp::FULL,
        high: ramp,
    });
    for i in 0..BLOCK_FRAMES {
        let gain = ramp.at((i / 8 * 8) as f32 + 3.5);
        assert!((only_mid[i] - base[i] - (mid[i] - base[i]) * gain).abs() < 1.0);
        assert!((both[i] - mid[i] - (high[i] - mid[i]) * gain).abs() < 1.0);
    }
}

/// `cargo test --release -p nezia --lib adpcm::tests::speed -- --ignored --nocapture`
#[test]
#[ignore = "計測用"]
fn speed() {
    use std::hint::black_box;
    use std::time::Instant;

    // 実際の音で測る (でたらめな値は飽和や無音が多すぎる)。
    let mut rng = Rng(5);
    let x: Vec<i16> = sine(BLOCK_FRAMES * 4096, 440.0, 8000.0)
        .iter()
        .map(|v| v + (rng.next() % 400) as i16)
        .collect();
    let d = encode(&x, 1, AdpcmLayer::High);
    let (base, mid, high) = (
        d.base.as_chunks::<BASE_BYTES>().0,
        d.mid.as_deref().unwrap().as_chunks::<MID_BYTES>().0,
        d.high.as_deref().unwrap().as_chunks::<HIGH_BYTES>().0,
    );
    let mut out = vec![[0; BLOCK_FRAMES]; base.len()];
    let mut time = |name: &str, f: &mut dyn FnMut(&mut [[i16; BLOCK_FRAMES]])| {
        let best = (0..200)
            .map(|_| {
                let start = Instant::now();
                f(black_box(&mut out));
                start.elapsed()
            })
            .min()
            .unwrap();
        println!(
            "{name}: {:.3} ns/サンプル",
            best.as_nanos() as f64 / x.len() as f64
        );
    };
    time("Base 通常版", &mut |o| {
        o.iter_mut().zip(base).for_each(|(o, b)| decode_base(b, o));
    });
    time("Base SIMD", &mut |o| {
        for (o, b) in o
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(base.as_chunks::<8>().0)
        {
            simd::decode_base8(&b.each_ref(), o);
        }
    });
    time("Base SIMD (2 組)", &mut |o| {
        for (o, b) in o
            .as_chunks_mut::<8>()
            .0
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(base.as_chunks::<8>().0.as_chunks::<2>().0)
        {
            simd::decode_base16(&b.each_ref().map(|b| b.each_ref()), o);
        }
    });
    time("Mid 通常版", &mut |o| {
        for ((o, b), m) in o.iter_mut().zip(base).zip(mid) {
            add_mid(b, m, o);
        }
    });
    time("Mid SIMD", &mut |o| {
        for ((o, b), m) in o.iter_mut().zip(base).zip(mid) {
            simd::add_mid(b, m, &LayerRamp::FULL, o);
        }
    });
    time("High 通常版", &mut |o| {
        o.iter_mut().zip(high).for_each(|(o, h)| add_high(h, o));
    });
    time("High SIMD", &mut |o| {
        o.iter_mut()
            .zip(high)
            .for_each(|(o, h)| simd::add_high(h, &LayerRamp::FULL, o));
    });
}
