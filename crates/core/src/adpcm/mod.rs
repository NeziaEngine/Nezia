//! 層つき ADPCM (`docs/design/core/adpcm.md`)。
//!
//! 64 フレームのブロックごとに独立して復元できる、Base (3bit) + Mid (1bit) + High (2bit) の
//! 上乗せ層。予測は Base だけで行うので、上の層は途中で足したり外したりできる。
//!
//! 復元は [`simd`]。形式の定義どおりの通常版 (`scalar`) と一致することをテストで確かめる。

mod encode;
mod nzad;
#[cfg(test)]
mod scalar;
mod simd;

pub(crate) use nzad::{MAGIC as NZAD_MAGIC, NzadHeader};
use simd::LANES;
#[cfg(test)]
mod tests;

/// 1 ブロックのフレーム数。
pub(crate) const BLOCK_FRAMES: usize = 64;
/// 予測係数と目盛りを共有するサンプル数。
pub(crate) const GROUP: usize = 16;
pub(crate) const GROUPS: usize = BLOCK_FRAMES / GROUP;

/// 復元した 1 ブロック × 1 チャンネル。
pub(crate) type Block = [i16; BLOCK_FRAMES];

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

/// 上乗せする層の割合。ブロックの列の先頭からのフレーム数に対して直線で変わる。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct LayerRamp {
    /// 0 フレーム目の値 (`min..=max` に丸める前)。
    pub start: f32,
    /// 1 フレームごとの変化。
    pub slope: f32,
    pub min: f32,
    pub max: f32,
}

impl LayerRamp {
    pub(crate) const FULL: Self = Self::constant(1.0);
    pub(crate) const OFF: Self = Self::constant(0.0);

    pub(crate) const fn constant(v: f32) -> Self {
        Self {
            start: v,
            slope: 0.0,
            min: v,
            max: v,
        }
    }

    /// 層をそのまま足す (割合を掛けなくてよい)。
    pub(crate) fn is_full(&self) -> bool {
        self.min >= 1.0
    }

    /// 層を読まなくてよい。
    pub(crate) fn is_off(&self) -> bool {
        self.max <= 0.0
    }

    pub(crate) fn at(&self, frame: f32) -> f32 {
        (self.start + self.slope * frame).clamp(self.min, self.max)
    }

    /// `frames` フレーム先を先頭にする。
    fn skip(self, frames: usize) -> Self {
        Self {
            start: self.start + self.slope * frames as f32,
            ..self
        }
    }
}

/// Mid と High の割合。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct LayerRamps {
    pub mid: LayerRamp,
    pub high: LayerRamp,
}

impl LayerRamps {
    /// `layer` までをそのまま足す。
    pub(crate) const fn up_to(layer: AdpcmLayer) -> Self {
        let (mid, high) = match layer {
            AdpcmLayer::Base => (LayerRamp::OFF, LayerRamp::OFF),
            AdpcmLayer::Mid => (LayerRamp::FULL, LayerRamp::OFF),
            AdpcmLayer::High => (LayerRamp::FULL, LayerRamp::FULL),
        };
        Self { mid, high }
    }

    /// `frames` フレーム先を先頭にする。
    pub(crate) fn skip(self, frames: usize) -> Self {
        Self {
            mid: self.mid.skip(frames),
            high: self.high.skip(frames),
        }
    }
}

/// 復元する 1 ブロック。
pub(crate) struct BlockRef<'a> {
    pub data: &'a AdpcmData,
    /// 層の中での番号。
    pub index: usize,
    pub layers: LayerRamps,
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
        let mut blocks = [[0; BLOCK_FRAMES]; simd::LANES];
        for ch in 0..channels {
            let mut frames = out.chunks_exact_mut(channels);
            for first in (0..self.blocks()).step_by(simd::LANES) {
                let n = (self.blocks() - first).min(simd::LANES);
                self.decode_blocks(ch, first, layer, &mut blocks[..n]);
                for (v, frame) in blocks[..n].as_flattened().iter().zip(&mut frames) {
                    frame[ch] = *v;
                }
            }
        }
        out
    }

    /// `first` フレーム目から `out` のぶんだけ、全層を使って f32 で読む。範囲は呼び出し側が確かめる。
    pub(crate) fn read(&self, first: usize, out: &mut [f32]) {
        let channels = self.channels as usize;
        let frames = out.len() / channels;
        let mut blocks = [[0; BLOCK_FRAMES]; LANES];
        for ch in 0..channels {
            let mut done = 0;
            while done < frames {
                let (block, skip) = ((first + done) / BLOCK_FRAMES, (first + done) % BLOCK_FRAMES);
                let n = (skip + frames - done).div_ceil(BLOCK_FRAMES).min(LANES);
                self.decode_blocks(ch, block, AdpcmLayer::High, &mut blocks[..n]);
                let samples = &blocks[..n].as_flattened()[skip..];
                for (frame, &v) in out.chunks_exact_mut(channels).skip(done).zip(samples) {
                    frame[ch] = v as f32 * crate::audio::I16_TO_F32;
                }
                done += samples.len();
            }
        }
    }

    /// `index` 番目のブロックの、Base の目盛りの最大値 (無音なら 0)。
    pub(crate) fn max_step(&self, index: usize) -> i32 {
        let block: &[u8; BASE_BYTES] = nth(&self.base, index);
        block[BASE_CTRL..BASE_CTRL + GROUPS]
            .iter()
            .map(|&ctrl| STEPS.get(split_ctrl(ctrl).1 as usize).copied())
            .fold(0, |max, step| max.max(step.unwrap_or(0)))
    }

    /// 1 チャンネルあたりのブロック数。
    pub(crate) fn blocks(&self) -> usize {
        self.frame_count.div_ceil(BLOCK_FRAMES)
    }

    /// 1 チャンネルの `first` 番目から、`out` の数だけブロックを復元する。
    pub(crate) fn decode_blocks(
        &self,
        channel: usize,
        first: usize,
        layer: AdpcmLayer,
        out: &mut [Block],
    ) {
        let at = channel * self.blocks() + first;
        decode_refs(out.len(), out, |i| {
            Some(BlockRef {
                data: self,
                index: at + i,
                layers: LayerRamps::up_to(layer),
            })
        });
    }
}

/// `n` 個のブロックを `out` の先頭から詰めて復元する。
///
/// 別々のデータのブロックを混ぜてよい。`None` のブロックは中身を決めない (呼び出し側は使わない)。
pub(crate) fn decode_refs<'a>(
    n: usize,
    out: &mut [Block],
    block: impl Fn(usize) -> Option<BlockRef<'a>>,
) {
    let mut first = 0;
    while first < n {
        let out = &mut out[first..];
        first += if n - first > LANES {
            decode_sets(n - first, out, |i| block(first + i), simd::decode_base16)
        } else {
            decode_sets(
                n - first,
                out,
                |i| block(first + i),
                |[b], [o]| simd::decode_base8(b, o),
            )
        };
    }
}

/// 先頭から最大 `SETS * LANES` 個を復元し、その数を返す。
fn decode_sets<'a, const SETS: usize>(
    n: usize,
    out: &mut [Block],
    block: impl Fn(usize) -> Option<BlockRef<'a>>,
    decode_base: impl Fn(&[[&[u8; BASE_BYTES]; LANES]; SETS], &mut [[Block; LANES]; SETS]),
) -> usize {
    static EMPTY: [u8; BASE_BYTES] = [0; BASE_BYTES];
    let used = n.min(SETS * LANES);
    // 満たなければ、空きレーンに最後のブロックを入れて捨てる。
    let refs: [[_; LANES]; SETS] = std::array::from_fn(|set| {
        std::array::from_fn(|lane| block((set * LANES + lane).min(used - 1)))
    });
    let mut base = [[&EMPTY; LANES]; SETS];
    for (base, r) in base.as_flattened_mut().iter_mut().zip(refs.as_flattened()) {
        if let Some(r) = r {
            *base = nth(&r.data.base, r.index);
        }
    }
    if let Some(out) = out.as_chunks_mut().0.first_chunk_mut::<SETS>() {
        decode_base(&base, out);
    } else {
        let mut all = [[[0; BLOCK_FRAMES]; LANES]; SETS];
        decode_base(&base, &mut all);
        out[..used].copy_from_slice(&all.as_flattened()[..used]);
    }
    for ((out, base), r) in out[..used]
        .iter_mut()
        .zip(base.as_flattened())
        .zip(refs.as_flattened())
    {
        let Some(BlockRef {
            data,
            index,
            layers,
        }) = r
        else {
            continue;
        };
        if let Some(mid) = &data.mid
            && !layers.mid.is_off()
        {
            simd::add_mid(base, nth(mid, *index), &layers.mid, out);
        }
        if let Some(high) = &data.high
            && !layers.high.is_off()
        {
            simd::add_high(nth(high, *index), &layers.high, out);
        }
    }
    used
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
