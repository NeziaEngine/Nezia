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
fn blocks_decode_independently() {
    let x = sine(640, 440.0, 16_000.0);
    let d = encode(&x, 1, AdpcmLayer::High);
    let all = d.decode(AdpcmLayer::High);
    let mut block = [0; BLOCK_FRAMES];
    for b in (0..10).rev() {
        d.decode_block(0, b, AdpcmLayer::High, &mut block);
        assert_eq!(block, all[b * 64..b * 64 + 64]);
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
