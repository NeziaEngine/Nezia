//! エンコーダ。
//!
//! Base はグループごとに、復元しながら誤差が最小になる係数と目盛りを選ぶ。総当たりは遅いので、
//! 元の値から予測した残差の大きさで目盛りの候補を絞り、係数 8 組をまとめて (SIMD で) 試す。

use std::sync::atomic::{AtomicBool, Ordering};

use super::*;

/// 係数の数 = 同時に試すレーンの数。
const LANES: usize = COEFS.len();
/// 残差から見積もった目盛りに対して試す番号の差。総当たりと同じ SNR になる。
const TRIES: [i32; 3] = [-1, 0, 1];
/// 中止の確認の間隔 (フレーム)。1 チャンネルで 1 ms 弱。
const CANCEL_FRAMES: usize = BLOCK_FRAMES * 256;

/// Base の 1 グループの候補。
#[derive(Clone, Copy)]
struct Group {
    error: f32,
    ctrl: u8,
    codes: [u8; GROUP],
    out: [i32; GROUP],
}

impl AdpcmData {
    /// インターリーブの i16 PCM を圧縮する。`max_layer` より上の層は作らない。
    pub fn encode(
        samples: &[i16],
        channels: u16,
        sample_rate: u32,
        max_layer: AdpcmLayer,
    ) -> Result<Self, &'static str> {
        let never = AtomicBool::new(false);
        Self::encode_unless(samples, channels, sample_rate, max_layer, &never)
    }

    /// `encode` と同じ。`cancel` が立ったら、途中でやめて `Err` を返す。
    pub(crate) fn encode_unless(
        samples: &[i16],
        channels: u16,
        sample_rate: u32,
        max_layer: AdpcmLayer,
        cancel: &AtomicBool,
    ) -> Result<Self, &'static str> {
        if channels == 0 || channels > MAX_CHANNELS {
            return Err("ADPCM: channels must be 1..=8");
        }
        if sample_rate == 0 {
            return Err("ADPCM: sample rate must not be 0");
        }
        let ch_count = channels as usize;
        let frame_count = samples.len() / ch_count;
        let blocks = frame_count.div_ceil(BLOCK_FRAMES) * ch_count;
        let mut base = Vec::with_capacity(blocks * BASE_BYTES);
        let mut mid = Vec::with_capacity(layer_len(max_layer, AdpcmLayer::Mid, blocks, MID_BYTES));
        let mut high =
            Vec::with_capacity(layer_len(max_layer, AdpcmLayer::High, blocks, HIGH_BYTES));

        for ch in 0..ch_count {
            let mut history = (0, 0);
            for part in samples[..frame_count * ch_count].chunks(CANCEL_FRAMES * ch_count) {
                if cancel.load(Ordering::Relaxed) {
                    return Err("ADPCM: cancelled");
                }
                for frames in part.chunks(BLOCK_FRAMES * ch_count) {
                    let mut x = [0; BLOCK_FRAMES];
                    for (x, frame) in x.iter_mut().zip(frames.chunks_exact(ch_count)) {
                        *x = frame[ch] as i32;
                    }
                    let mut out = [0; BLOCK_FRAMES];
                    let b = encode_base(&x, &mut history, &mut out);
                    if max_layer >= AdpcmLayer::Mid {
                        mid.extend_from_slice(&encode_mid(&x, &b, &mut out));
                    }
                    if max_layer >= AdpcmLayer::High {
                        high.extend_from_slice(&encode_high(&x, &out));
                    }
                    base.extend_from_slice(&b);
                }
            }
        }
        Ok(Self {
            channels,
            sample_rate,
            frame_count,
            base: base.into_boxed_slice(),
            mid: (max_layer >= AdpcmLayer::Mid).then(|| mid.into_boxed_slice()),
            high: (max_layer >= AdpcmLayer::High).then(|| high.into_boxed_slice()),
        })
    }
}

fn layer_len(max: AdpcmLayer, layer: AdpcmLayer, blocks: usize, bytes: usize) -> usize {
    if max >= layer { blocks * bytes } else { 0 }
}

/// 若いサンプルほど下位のビットに入れる。
fn put(codes: &mut [u8], bits: usize, i: usize, code: u8) {
    let per_byte = 8 / bits;
    codes[i / per_byte] |= code << (i % per_byte * bits);
}

/// `step * reach` が `peak` 以上になる、一番小さい目盛りの番号。
fn step_covering(peak: i32, reach: i32) -> i32 {
    let i = STEPS.partition_point(|&s| s * reach < peak);
    i.min(STEPS.len() - 1) as i32
}

fn clamp_step(i: i32) -> usize {
    i.clamp(0, STEPS.len() as i32 - 1) as usize
}

fn encode_base(
    x: &[i32; BLOCK_FRAMES],
    history: &mut (i32, i32),
    out: &mut [i32; BLOCK_FRAMES],
) -> [u8; BASE_BYTES] {
    let mut block = [0; BASE_BYTES];
    block[0..2].copy_from_slice(&(history.0 as i16).to_le_bytes());
    block[2..4].copy_from_slice(&(history.1 as i16).to_le_bytes());
    for g in 0..GROUPS {
        let at = g * GROUP;
        let target: &[i32; GROUP] = x[at..at + GROUP].try_into().unwrap_or(&[0; GROUP]);
        let best = best_group(target, *history);
        block[BASE_CTRL + g] = best.ctrl;
        for (k, &q) in best.codes.iter().enumerate() {
            put(&mut block[BASE_HI..BASE_LO], 2, at + k, q >> 1);
            put(&mut block[BASE_LO..], 1, at + k, q & 1);
        }
        out[at..at + GROUP].copy_from_slice(&best.out);
        *history = (best.out[GROUP - 1], best.out[GROUP - 2]);
    }
    block
}

fn best_group(x: &[i32; GROUP], (h1, h2): (i32, i32)) -> Group {
    // 0 のまま出す場合を基準にする。
    let mut best = Group {
        error: x.iter().map(|&v| (v * v) as f32).sum(),
        ctrl: SILENT,
        codes: [0; GROUP],
        out: [0; GROUP],
    };
    if best.error == 0.0 {
        return best;
    }

    // 元の値から予測したときの残差で、係数ごとに目盛りを見積もる。
    let mut peak = [0; LANES];
    let (mut a, mut b) = (h1, h2);
    for &v in x {
        for (c, p) in peak.iter_mut().enumerate() {
            *p = (*p).max((v - predict(c, a, b)).abs());
        }
        (b, a) = (a, v);
    }
    // 符号は ±7 目盛りまで、その外側の 1 目盛りも同じ符号に丸められる。
    let guess = peak.map(|p| step_covering(p, 8));

    for d in TRIES {
        let idx = guess.map(|g| clamp_step(g + d));
        let step = idx.map(|i| STEPS[i]);
        let inv = step.map(|s| 0.5 / s as f32);
        let (mut a, mut b) = ([h1; LANES], [h2; LANES]);
        let mut error = [0.0_f32; LANES];
        let mut codes = [[0_i32; LANES]; GROUP];
        let mut out = [[0_i32; LANES]; GROUP];
        for ((&v, codes), out) in x.iter().zip(&mut codes).zip(&mut out) {
            for c in 0..LANES {
                let pred = predict(c, a[c], b[c]);
                let q = ((v - pred) as f32 * inv[c] + 4.0).clamp(0.0, 7.0) as i32;
                let y = sat(pred + (2 * q - 7) * step[c]);
                let e = (v - y) as f32;
                error[c] += e * e;
                b[c] = a[c];
                a[c] = y;
                codes[c] = q;
                out[c] = y;
            }
        }
        for c in 0..LANES {
            if error[c] < best.error {
                best = Group {
                    error: error[c],
                    ctrl: (c << 5 | idx[c]) as u8,
                    codes: codes.map(|q| q[c] as u8),
                    out: out.map(|y| y[c]),
                };
            }
        }
    }
    best
}

fn encode_mid(
    x: &[i32; BLOCK_FRAMES],
    base: &[u8; BASE_BYTES],
    out: &mut [i32; BLOCK_FRAMES],
) -> [u8; MID_BYTES] {
    let mut mid = [0; MID_BYTES];
    for (i, (&x, y)) in x.iter().zip(out).enumerate() {
        let (_, step) = split_ctrl(base[BASE_CTRL + i / GROUP]);
        if step == SILENT {
            continue;
        }
        let half = STEPS[step as usize] >> 1;
        let up = x >= *y;
        put(&mut mid, 1, i, up as u8);
        *y = sat(*y + if up { half } else { -half });
    }
    mid
}

fn encode_high(x: &[i32; BLOCK_FRAMES], out: &[i32; BLOCK_FRAMES]) -> [u8; HIGH_BYTES] {
    let mut high = [0; HIGH_BYTES];
    for g in 0..GROUPS {
        let at = g * GROUP;
        let (x, y) = (&x[at..at + GROUP], &out[at..at + GROUP]);
        // 上乗せしない場合を基準にする。
        let mut best = 0.0;
        let mut peak = 0;
        for (&x, &y) in x.iter().zip(y) {
            peak = peak.max((x - y).abs());
            let e = (x - y) as f32;
            best += e * e;
        }
        high[g] = SILENT;
        let mut best_codes = [0; GROUP];
        // 符号は ±3 目盛りまで、その外側の 1 目盛りも同じ符号に丸められる。
        let guess = step_covering(peak, 4);
        for d in TRIES {
            let i = clamp_step(guess + d);
            let t = STEPS[i];
            let inv = 0.5 / t as f32;
            let mut codes = [0; GROUP];
            let mut error = 0.0;
            for ((&x, &y), code) in x.iter().zip(y).zip(&mut codes) {
                let r = ((x - y) as f32 * inv + 2.0).clamp(0.0, 3.0) as i32;
                let e = (x - sat(y + (2 * r - 3) * t)) as f32;
                error += e * e;
                *code = r as u8;
            }
            if error < best {
                (best, best_codes, high[g]) = (error, codes, i as u8);
            }
        }
        for (k, &r) in best_codes.iter().enumerate() {
            put(&mut high[HIGH_CODES..], 2, at + k, r);
        }
    }
    high
}
