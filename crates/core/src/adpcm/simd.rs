//! 8 ブロックか 16 ブロックをまとめて復元する SIMD 版。通常版 (`super::scalar`) とビット単位で一致する。
//!
//! Base はサンプル間に依存があるので、ブロックをレーンに並べる。上乗せの層は依存がないので、
//! ブロックごとに 8 サンプルずつ足す。`wide` が NEON / SSE2 に置き換え、それ以外の CPU では
//! 同じ計算を 1 つずつ行う。
//!
//! Base の展開では `array::map` を使わず、`for` で書く。`map` の中身が別の関数に切り出されると、
//! レーンの値をメモリ経由で渡すことになって遅い (埋め込まれるかは rustc の版による)。

#![deny(clippy::disallowed_methods)]

use wide::{CmpEq, i16x8, i32x8};

use super::*;

/// 1 組として同時に復元するブロック数 (レーン数)。
pub(crate) const LANES: usize = 8;

fn word(bytes: &[u8], at: usize) -> i16 {
    i16::from_le_bytes([bytes[at], bytes[at + 1]])
}

/// 8 ブロックの `at` から 16 バイトを、語 × レーンに並べ替える。
fn gather(blocks: &[&[u8; BASE_BYTES]; LANES], at: usize) -> [i16x8; LANES] {
    let mut rows = [i16x8::ZERO; LANES];
    for (row, &b) in rows.iter_mut().zip(blocks) {
        let mut words = [0; LANES];
        for (i, w) in words.iter_mut().enumerate() {
            *w = word(b, at + i * 2);
        }
        *row = i16x8::new(words);
    }
    i16x8::transpose(rows)
}

/// 制御バイトごとの `[c1, c2, 目盛り]`。無音はすべて 0。
static PARAMS: [[i16; 3]; 256] = {
    let mut table = [[0; 3]; 256];
    let mut ctrl = 0;
    while ctrl < 256 {
        let (coef, i) = (ctrl >> 5, ctrl & 31);
        if i != SILENT as usize {
            // 係数は ±126、目盛りは 4096 までなので i16 に収まる。
            table[ctrl] = [COEFS[coef].0 as i16, COEFS[coef].1 as i16, STEPS[i] as i16];
        }
        ctrl += 1;
    }
    table
};

/// 目盛り番号の値。無音は 0。
fn step(i: u8) -> i16 {
    // 表は 4096 までなので i16 に収まる。
    STEPS.get(i as usize).map_or(0, |&s| s as i16)
}

/// 8 サンプル × 8 ブロックの符号 (上位 2bit, 下位 1bit)。
type Codes = [(i16x8, i16x8); BLOCK_FRAMES / LANES];

/// Base の 8 ブロックを並べ替え、直前の 2 サンプル `[h1, h2]` と符号に分ける。
#[inline(always)]
fn unpack(blocks: &[&[u8; BASE_BYTES]; LANES]) -> ([i16x8; 2], Codes) {
    // Base の 16 語: h1, h2, 制御 × 2, 上位 2bit × 8, 下位 1bit × 4。
    let [h1, h2, _, _, a0, a1, a2, a3] = gather(blocks, 0);
    let [a4, a5, a6, a7, b0, b1, b2, b3] = gather(blocks, 16);
    let codes = [
        (a0, b0),
        (a1, b0 >> 8),
        (a2, b1),
        (a3, b1 >> 8),
        (a4, b2),
        (a5, b2 >> 8),
        (a6, b3),
        (a7, b3 >> 8),
    ];
    ([h1, h2], codes)
}

/// 1 グループの `[c1, c2, 目盛り, 目盛り × 7]`。
#[inline(always)]
fn params(blocks: &[&[u8; BASE_BYTES]; LANES], g: usize) -> [i16x8; 4] {
    // 無音のレーンは係数も目盛りも 0 にする。同じ計算で 0 になり、分岐が要らない。
    let (mut c1, mut c2, mut s) = ([0; LANES], [0; LANES], [0; LANES]);
    for (lane, b) in blocks.iter().enumerate() {
        [c1[lane], c2[lane], s[lane]] = PARAMS[b[BASE_CTRL + g] as usize];
    }
    let s = i16x8::new(s);
    [i16x8::new(c1), i16x8::new(c2), s, s * SEVEN]
}

// ループの中で `splat` を呼ぶと、毎回メモリに作る機械語になることがあるので定数にする。
const ROUND: i32x8 = i32x8::new([32; LANES]);
const ONE: i16x8 = i16x8::new([1; LANES]);
const THREE: i16x8 = i16x8::new([3; LANES]);
const SEVEN: i16x8 = i16x8::new([7; LANES]);

/// 次の 1 サンプル × 8 ブロック。符号は `hi` と `lo` の下位のビットを使う。
#[inline(always)]
fn sample([c1, c2, s, bottom]: [i16x8; 4], [h1, h2]: [i16x8; 2], hi: i16x8, lo: i16x8) -> i16x8 {
    let sum = c1.mul_widen(h1) + c2.mul_widen(h2) + ROUND;
    let pred = i16x8::from_i32x8_saturate(sum >> 6);
    // 2q = 上位 2bit << 2 | 下位 1bit << 1
    let q2 = ((hi & THREE) << 2) | ((lo & ONE) << 1);
    pred.saturating_add(q2 * s - bottom)
}

/// `i` 番目の 8 サンプルを、ブロックごとに並べ直して書く。
#[inline(always)]
fn store(rows: [i16x8; LANES], out: &mut [Block; LANES], i: usize) {
    for (out, lane) in out.iter_mut().zip(i16x8::transpose(rows)) {
        out.as_chunks_mut::<LANES>().0[i] = lane.to_array();
    }
}

/// Base を 8 ブロック復元する。
pub(crate) fn decode_base8(blocks: &[&[u8; BASE_BYTES]; LANES], out: &mut [Block; LANES]) {
    let (mut h, codes) = unpack(blocks);
    for g in 0..GROUPS {
        let p = params(blocks, g);
        for i in [g * 2, g * 2 + 1] {
            let (mut hi, mut lo) = codes[i];
            let mut rows = [i16x8::ZERO; LANES];
            for row in &mut rows {
                *row = sample(p, h, hi, lo);
                h = [*row, h[0]];
                (hi, lo) = (hi >> 2, lo >> 1);
            }
            store(rows, out, i);
        }
    }
}

/// Base を 16 ブロック復元する。1 ブロックあたりは [`decode_base8`] より速い。
///
/// 各サンプルの計算は 1 つ前のサンプルの結果を待つので、8 ブロックだけだと CPU の演算器が空く。
/// 2 組を交互に進め、待ち時間にもう 1 組を計算する。組についてのループにすると、rustc の版に
/// よっては 1 組ずつの順番に戻されるので、2 組を並べて書く。
pub(crate) fn decode_base16(
    [blocks_a, blocks_b]: &[[&[u8; BASE_BYTES]; LANES]; 2],
    [out_a, out_b]: &mut [[Block; LANES]; 2],
) {
    let (mut ha, codes_a) = unpack(blocks_a);
    let (mut hb, codes_b) = unpack(blocks_b);
    for g in 0..GROUPS {
        let (pa, pb) = (params(blocks_a, g), params(blocks_b, g));
        for i in [g * 2, g * 2 + 1] {
            let ((mut hi_a, mut lo_a), (mut hi_b, mut lo_b)) = (codes_a[i], codes_b[i]);
            let (mut rows_a, mut rows_b) = ([i16x8::ZERO; LANES], [i16x8::ZERO; LANES]);
            for (a, b) in rows_a.iter_mut().zip(&mut rows_b) {
                *a = sample(pa, ha, hi_a, lo_a);
                *b = sample(pb, hb, hi_b, lo_b);
                (ha, hb) = ([*a, ha[0]], [*b, hb[0]]);
                (hi_a, lo_a) = (hi_a >> 2, lo_a >> 1);
                (hi_b, lo_b) = (hi_b >> 2, lo_b >> 1);
            }
            store(rows_a, out_a, i);
            store(rows_b, out_b, i);
        }
    }
}

/// `out` に、8 サンプルごとの差分 `diff(i)` を割合を掛けて足す。
///
/// 割合は 8 サンプルの中では一定にする。0.2 ms ごとに変わるので、段差は差分の 1% に満たない。
#[inline(always)]
fn add_layer(ramp: &LayerRamp, out: &mut Block, diff: impl Fn(usize) -> i16x8) {
    let groups = out.chunks_exact_mut(LANES).enumerate();
    if ramp.is_full() {
        for (i, out) in groups {
            add(out, diff(i));
        }
    } else {
        for (i, out) in groups {
            let gain = ramp.at((i * LANES) as f32 + 3.5) * i16::MAX as f32;
            add(out, diff(i).mul_scale_round_n(gain as i16));
        }
    }
}

/// `out` の 8 サンプルに `diff` を足す。
fn add(out: &mut [i16], diff: i16x8) {
    if let Some(out) = out.first_chunk_mut::<LANES>() {
        *out = i16x8::new(*out).saturating_add(diff).to_array();
    }
}

/// `bits` のうち、レーンごとに `masks` のビットが立っているところを全ビット 1 にする。
fn test(bits: i16x8, masks: i16x8) -> i16x8 {
    (bits & masks).cmp_eq(masks)
}

/// Mid を 1 ブロック足す。
pub(crate) fn add_mid(
    base: &[u8; BASE_BYTES],
    mid: &[u8; MID_BYTES],
    ramp: &LayerRamp,
    out: &mut Block,
) {
    let bits = i16x8::new([1, 2, 4, 8, 16, 32, 64, 128]);
    add_layer(ramp, out, |i| {
        let (_, s) = split_ctrl(base[BASE_CTRL + i * LANES / GROUP]);
        let half = step(s) >> 1;
        let up = test(i16x8::splat(mid[i] as i16), bits);
        (up & i16x8::splat(half * 2)) - i16x8::splat(half)
    });
}

/// High を 1 ブロック足す。
pub(crate) fn add_high(high: &[u8; HIGH_BYTES], ramp: &LayerRamp, out: &mut Block) {
    let low = i16x8::new([1, 1 << 2, 1 << 4, 1 << 6, 1 << 8, 1 << 10, 1 << 12, 1 << 14]);
    let top = low + low;
    add_layer(ramp, out, |i| {
        let t = step(high[i * LANES / GROUP]);
        let code = i16x8::splat(word(high, HIGH_CODES + i * 2));
        // (2r - 3) * t = -3t + 2t * (下位ビット) + 4t * (上位ビット)
        (test(code, low) & i16x8::splat(t * 2)) + (test(code, top) & i16x8::splat(t * 4))
            - i16x8::splat(t * 3)
    });
}
