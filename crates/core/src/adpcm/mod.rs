//! 層つき ADPCM (`docs/design/core/adpcm.md`)。
//!
//! 64 フレームのブロックごとに独立して復元できる、Base (3bit) + Mid (1bit) + High (2bit) の
//! 上乗せ層。予測は Base だけで行うので、上の層は途中で足したり外したりできる。
//!
//! ここにあるのは形式の定義と、基準になる通常版のデコーダ。

mod encode;
mod nzad;
#[cfg(test)]
mod tests;

/// 1 ブロックのフレーム数。
pub(crate) const BLOCK_FRAMES: usize = 64;
/// 予測係数と目盛りを共有するサンプル数。
pub(crate) const GROUP: usize = 16;
pub(crate) const GROUPS: usize = BLOCK_FRAMES / GROUP;

/// 1 ブロック × 1 チャンネルのバイト数。
pub(crate) const BASE_BYTES: usize = 32;
pub(crate) const MID_BYTES: usize = 8;
pub(crate) const HIGH_BYTES: usize = 20;

/// Base の 1 ブロックの中の位置。`h1` (i16), `h2` (i16), 制御 × 4, 上位 2bit × 64, 下位 1bit × 64。
/// 符号はどれも、若いサンプルほど下位のビットに入れる。
pub(crate) const BASE_CTRL: usize = 4;
pub(crate) const BASE_HI: usize = 8;
pub(crate) const BASE_LO: usize = 24;
/// High の 1 ブロックの中の位置。目盛り × 4, 2bit × 64。
pub(crate) const HIGH_CODES: usize = 4;

pub(crate) const MAX_CHANNELS: u16 = 8;

/// 予測係数 (6bit 固定小数)。`pred = (c1 * h1 + c2 * h2 + 32) >> 6`。
pub(crate) const COEFS: [(i32, i32); 8] = [
    (0, 0),
    (60, 0),
    (115, -52),
    (98, -55),
    (122, -60),
    (126, -62),
    (90, -32),
    (107, -45),
];

/// 目盛り。約 1.3 倍刻みで 1〜4096。[`SILENT`] と合わせて 5bit を使い切る。
pub(crate) const STEPS: [i32; 31] = [
    1, 2, 3, 4, 5, 6, 8, 10, 13, 17, 23, 29, 38, 49, 64, 83, 108, 140, 181, 235, 304, 395, 512,
    664, 861, 1117, 1448, 1878, 2435, 3158, 4096,
];

/// 無音グループの目盛り番号。Base では値も上乗せの Mid も 0、High では上乗せが 0 になる。
pub(crate) const SILENT: u8 = 31;

/// 使う層の上限。上の層ほど音質が高く、サイズが大きい。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum AdpcmLayer {
    /// i16 の 1/4。
    Base,
    /// Base + Mid。i16 の 1/3.2。
    Mid,
    /// 全層。i16 の 1/2.13。
    #[default]
    High,
}

impl AdpcmLayer {
    /// 含む層の数 (1〜3)。
    fn count(self) -> u16 {
        self as u16 + 1
    }
}

/// 層つき ADPCM の音声データ。
///
/// 層ごとに別の配列で、その中はチャンネル 0 の全ブロック、チャンネル 1 の全ブロック…と並ぶ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdpcmData {
    channels: u16,
    sample_rate: u32,
    frame_count: usize,
    base: Box<[u8]>,
    mid: Option<Box<[u8]>>,
    /// Mid があるときだけ持つ。
    high: Option<Box<[u8]>>,
}

impl AdpcmData {
    #[must_use]
    pub fn channels(&self) -> u16 {
        self.channels
    }

    #[must_use]
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// 元のフレーム数 (最後のブロックの余りを含まない)。
    #[must_use]
    pub fn frame_count(&self) -> usize {
        self.frame_count
    }

    /// 持っている一番上の層。
    #[must_use]
    pub fn max_layer(&self) -> AdpcmLayer {
        match (&self.mid, &self.high) {
            (Some(_), Some(_)) => AdpcmLayer::High,
            (Some(_), None) => AdpcmLayer::Mid,
            _ => AdpcmLayer::Base,
        }
    }

    /// 全層の合計バイト数。
    #[must_use]
    pub fn byte_size(&self) -> usize {
        self.base.len()
            + self.mid.as_ref().map_or(0, |l| l.len())
            + self.high.as_ref().map_or(0, |l| l.len())
    }

    /// 全体をインターリーブの i16 に復元する。`layer` より上の層は使わない。
    #[must_use]
    pub fn decode(&self, layer: AdpcmLayer) -> Vec<i16> {
        let channels = self.channels as usize;
        let mut out = vec![0; self.frame_count * channels];
        let mut block = [0; BLOCK_FRAMES];
        for (b, frames) in out.chunks_mut(BLOCK_FRAMES * channels).enumerate() {
            for ch in 0..channels {
                self.decode_block(ch, b, layer, &mut block);
                for (frame, &v) in frames.chunks_exact_mut(channels).zip(&block) {
                    frame[ch] = v;
                }
            }
        }
        out
    }

    /// 1 チャンネルの 1 ブロックを復元する。
    pub(crate) fn decode_block(
        &self,
        channel: usize,
        block: usize,
        layer: AdpcmLayer,
        out: &mut [i16; BLOCK_FRAMES],
    ) {
        let i = channel * self.frame_count.div_ceil(BLOCK_FRAMES) + block;
        let base = nth::<BASE_BYTES>(&self.base, i);
        decode_base(base, out);
        if let Some(mid) = &self.mid
            && layer >= AdpcmLayer::Mid
        {
            add_mid(base, nth(mid, i), out);
            if let Some(high) = &self.high
                && layer >= AdpcmLayer::High
            {
                add_high(nth(high, i), out);
            }
        }
    }
}

/// 層の `i` 番目のブロック。
fn nth<const N: usize>(layer: &[u8], i: usize) -> &[u8; N] {
    &layer.as_chunks::<N>().0[i]
}

pub(crate) fn sat(v: i32) -> i32 {
    v.clamp(i16::MIN as i32, i16::MAX as i32)
}

/// 係数番号 `c` の予測値。
pub(crate) fn predict(c: usize, h1: i32, h2: i32) -> i32 {
    let (c1, c2) = COEFS[c];
    sat((c1 * h1 + c2 * h2 + 32) >> 6)
}

/// 制御バイトを (係数番号, 目盛り番号) に分ける。
pub(crate) fn split_ctrl(ctrl: u8) -> (usize, u8) {
    ((ctrl >> 5) as usize, ctrl & 31)
}

fn bits1(codes: &[u8], i: usize) -> i32 {
    (codes[i / 8] >> (i % 8)) as i32 & 1
}

fn bits2(codes: &[u8], i: usize) -> i32 {
    (codes[i / 4] >> (i % 4 * 2)) as i32 & 3
}

fn decode_base(block: &[u8; BASE_BYTES], out: &mut [i16; BLOCK_FRAMES]) {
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

fn add_mid(base: &[u8; BASE_BYTES], mid: &[u8; MID_BYTES], out: &mut [i16; BLOCK_FRAMES]) {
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

fn add_high(high: &[u8; HIGH_BYTES], out: &mut [i16; BLOCK_FRAMES]) {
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
