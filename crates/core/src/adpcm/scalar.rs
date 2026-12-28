//! 1 サンプルずつ復元する通常版。形式の定義どおりに書いた基準で、SIMD 版の検証に使う。

use super::*;

fn bits1(codes: &[u8], i: usize) -> i32 {
    (codes[i / 8] >> (i % 8)) as i32 & 1
}

fn bits2(codes: &[u8], i: usize) -> i32 {
    (codes[i / 4] >> (i % 4 * 2)) as i32 & 3
}

pub(super) fn decode_base(block: &[u8; BASE_BYTES], out: &mut [i16; BLOCK_FRAMES]) {
    let mut h1 = i16::from_le_bytes([block[0], block[1]]) as i32;
    let mut h2 = i16::from_le_bytes([block[2], block[3]]) as i32;
    for (g, group) in out.chunks_exact_mut(GROUP).enumerate() {
        let (coef, step) = split_ctrl(block[BASE_CTRL + g]);
        if step == SILENT {
            group.fill(0);
            (h1, h2) = (0, 0);
            continue;
        }
        let s = STEPS[step as usize];
        for (k, v) in group.iter_mut().enumerate() {
            let i = g * GROUP + k;
            let q = bits2(&block[BASE_HI..], i) << 1 | bits1(&block[BASE_LO..], i);
            let x = sat(predict(coef, h1, h2) + (2 * q - 7) * s);
            (h2, h1) = (h1, x);
            *v = x as i16;
        }
    }
}

pub(super) fn add_mid(
    base: &[u8; BASE_BYTES],
    mid: &[u8; MID_BYTES],
    out: &mut [i16; BLOCK_FRAMES],
) {
    for (g, group) in out.chunks_exact_mut(GROUP).enumerate() {
        let (_, step) = split_ctrl(base[BASE_CTRL + g]);
        if step == SILENT {
            continue;
        }
        let half = STEPS[step as usize] >> 1;
        for (k, v) in group.iter_mut().enumerate() {
            *v = sat(*v as i32 + (2 * bits1(mid, g * GROUP + k) - 1) * half) as i16;
        }
    }
}

pub(super) fn add_high(high: &[u8; HIGH_BYTES], out: &mut [i16; BLOCK_FRAMES]) {
    for (g, group) in out.chunks_exact_mut(GROUP).enumerate() {
        if high[g] == SILENT {
            continue;
        }
        let t = STEPS[high[g] as usize];
        for (k, v) in group.iter_mut().enumerate() {
            let r = bits2(&high[HIGH_CODES..], g * GROUP + k);
            *v = sat(*v as i32 + (2 * r - 3) * t) as i16;
        }
    }
}
