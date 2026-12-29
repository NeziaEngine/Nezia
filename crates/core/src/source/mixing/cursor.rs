//! メモリに全体があるバッファ (i16 / ADPCM) を読む位置。

use std::cmp::max;

/// 1 フレーム。
const ONE: f64 = (1u64 << 32) as f64;
/// 1 出力フレームで進む量の上限 (フレーム)。足しても `u64` を超えないようにする。
const MAX_ADVANCE: f64 = (1u64 << 31) as f64;

/// 読む位置。上位 32 ビットがフレーム、下位 32 ビットが 1 フレーム未満の固定小数点で持つ。
///
/// 浮動小数点で足していくと、長いバッファの後ろのほうで端数を表せなくなる (`f32` は 2^24
/// フレームで 1 フレームも進めない)。固定小数点なら、どこでも同じ細かさで進む。途中で
/// 区切っても結果が変わらず、フレームと端数に分けるのも速い。
#[derive(Debug, Clone, Copy)]
pub(super) struct Cursor {
    pos: u64,
    step: u64,
    /// ループするときの長さ。ループしなければ 0。
    period: u64,
    /// 鳴らしたフレーム数。
    pub(super) produced: usize,
}

impl Cursor {
    /// `offset` フレームから、1 出力フレームごとに `advance` ずつ進む。`advance` が 0 以下や
    /// 非有限なら進めない (その場のフレームを読み続ける)。
    pub(super) fn new(offset: f64, advance: f32, looping: bool, frame_count: usize) -> Self {
        let mut cursor = Self {
            pos: (offset * ONE) as u64,
            step: (forward(advance).min(MAX_ADVANCE) * ONE) as u64,
            period: if looping {
                max((frame_count as u64) << 32, 1)
            } else {
                0
            },
            produced: 0,
        };
        cursor.wrap();
        cursor
    }

    /// ループするボイスの位置を、バッファの中に戻す。
    #[inline]
    pub(super) fn wrap(&mut self) {
        if self.period != 0 && self.pos >= self.period {
            self.pos %= self.period;
        }
    }

    /// 今のフレーム。
    #[inline(always)]
    pub(super) fn frame(&self) -> usize {
        (self.pos >> 32) as usize
    }

    /// 今のフレームから次のフレームまでの割合。
    #[inline(always)]
    pub(super) fn frac(&self) -> f32 {
        self.pos as u32 as f32 * (1.0 / ONE as f32)
    }

    pub(super) fn offset(&self) -> f64 {
        self.pos as f64 / ONE
    }

    pub(super) fn advance(&self) -> f64 {
        self.step as f64 / ONE
    }

    /// 1 出力フレーム進む。
    #[inline(always)]
    pub(super) fn step(&mut self) {
        self.pos = self.pos.saturating_add(self.step);
        self.produced += 1;
    }

    /// `out` が尽きるか、位置が `end` に着くまで、`f(出力先, 位置, 補間の割合)` を呼ぶ。
    /// 位置は `base` からの相対。
    #[inline(always)]
    pub(super) fn walk<T>(
        &mut self,
        out: impl Iterator<Item = T>,
        base: usize,
        end: usize,
        mut f: impl FnMut(T, usize, f32),
    ) {
        let mut cursor = *self;
        for out in out {
            let at = cursor.frame();
            if at >= end {
                break;
            }
            f(out, at - base, cursor.frac());
            cursor.step();
        }
        *self = cursor;
    }
}

/// 進む量。0 以下や非有限なら進めない。
pub(super) fn forward(advance: f32) -> f64 {
    if advance > 0.0 && advance.is_finite() {
        advance.into()
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_are_the_same_anywhere_in_the_buffer() {
        for far in [0u32, 1 << 20, 1 << 24, 1 << 30] {
            let mut c = Cursor::new(far.into(), 0.75, false, usize::MAX);
            for _ in 0..10_001 {
                c.step();
            }
            assert_eq!(c.offset() - f64::from(far), 7500.75);
            assert_eq!((c.frame(), c.frac()), (far as usize + 7500, 0.75));
        }
    }

    #[test]
    fn extreme_values_never_overflow() {
        for offset in [-1.0, 0.0, 1e30, f64::NAN, f64::INFINITY] {
            for advance in [-1.0, 1e30, f32::MAX, f32::NAN, f32::INFINITY] {
                for looping in [false, true] {
                    for frames in [0, 1, 1000] {
                        let mut c = Cursor::new(offset, advance, looping, frames);
                        for _ in 0..4 {
                            c.step();
                            c.wrap();
                            assert!(!looping || c.frame() < frames.max(1));
                        }
                    }
                }
            }
        }
    }
}
