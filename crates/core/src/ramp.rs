//! 音量を 1 コールバックかけて直線で動かす。
//!
//! 音量をコールバックの中で一定にすると、動かしたときに境目で波形が跳び、ノイズになる。前の
//! コールバックの終わりの値から始め、最後のフレームでちょうど目標に着く。

use wide::f32x4;

use crate::entity::EntityId;

/// `start` から 1 フレームごとに `step` ずつ動く値。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Ramp {
    start: f32,
    step: f32,
}

impl Ramp {
    /// ずっと同じ値。
    #[inline]
    pub(crate) fn flat(value: f32) -> Self {
        Self {
            start: value,
            step: 0.0,
        }
    }

    /// `frames` フレームで `from` から `to` へ動く。`from` が NaN (前の値が無い) なら `to` で一定。
    #[inline]
    pub(crate) fn new(from: f32, to: f32, frames: usize) -> Self {
        let step = (to - from) / frames.max(1) as f32;
        if step == 0.0 || !step.is_finite() {
            Self::flat(to)
        } else {
            Self { start: from, step }
        }
    }

    #[inline]
    pub(crate) fn is_flat(self) -> bool {
        self.step == 0.0
    }

    /// `n` 番目 (0 始まり) のフレームの値。
    #[inline(always)]
    pub(crate) fn at(self, n: usize) -> f32 {
        self.start + self.step * (n as f32 + 1.0)
    }

    /// (始まりの値, 1 フレームで動く量)。`n` 番目のフレームの値は `始まり + 動く量 * (n + 1)`。
    #[inline]
    pub(crate) fn parts(self) -> (f32, f32) {
        (self.start, self.step)
    }

    /// 動かないときの値。
    #[inline]
    pub(crate) fn value(self) -> f32 {
        self.start
    }
}

/// 値の組を、前のコールバックの終わりの値 `applied` から `to` へつなぐ。`applied` は `to` に
/// 置き換える (NaN から始めれば、最初から目標の値)。
#[inline]
pub(crate) fn ramp_all<const N: usize>(
    applied: &mut [f32; N],
    to: [f32; N],
    frames: usize,
) -> [Ramp; N] {
    let from = std::mem::replace(applied, to);
    std::array::from_fn(|i| Ramp::new(from[i], to[i], frames))
}

/// 左右の音量。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct StereoRamp {
    start: [f32; 2],
    step: [f32; 2],
}

impl StereoRamp {
    #[inline]
    pub(crate) fn new(left: Ramp, right: Ramp) -> Self {
        Self {
            start: [left.start, right.start],
            step: [left.step, right.step],
        }
    }

    #[inline]
    pub(crate) fn flat(left: f32, right: f32) -> Self {
        Self::new(Ramp::flat(left), Ramp::flat(right))
    }

    /// [左, 右]。
    #[inline]
    pub(crate) fn channels(&self) -> [Ramp; 2] {
        std::array::from_fn(|i| Ramp {
            start: self.start[i],
            step: self.step[i],
        })
    }

    #[inline]
    pub(crate) fn is_flat(&self) -> bool {
        self.step == [0.0; 2]
    }

    /// `frame` 番目のフレームから順に読む。`scale` は値に掛ける係数。
    #[inline]
    pub(crate) fn walk(&self, frame: usize, scale: f32) -> StereoWalk {
        StereoWalk {
            start: pair(self.start) * scale,
            step: pair(self.step) * scale,
            n: frame as f32,
        }
    }
}

/// [`StereoRamp`] を 1 フレームずつ読む位置。値は足し込まずに毎回計算するので、途中で区切っても
/// 結果が変わらない。
///
/// 左右は SIMD の 1 語にまとめて計算する。自動ベクトル化に任せると、コンパイラの版によって外れて
/// 1 割ほど遅くなる。
#[derive(Debug, Clone, Copy)]
pub(crate) struct StereoWalk {
    start: f32x4,
    step: f32x4,
    n: f32,
}

impl StereoWalk {
    /// 次のフレームの音量。
    #[inline(always)]
    pub(crate) fn next(&mut self) -> StereoGain {
        self.n += 1.0;
        StereoGain(self.start + self.step * f32x4::splat(self.n))
    }
}

/// 1 フレームの左右の音量。
#[derive(Debug, Clone, Copy)]
pub(crate) struct StereoGain(f32x4);

impl StereoGain {
    /// [左, 右]。
    #[inline(always)]
    pub(crate) fn get(self) -> [f32; 2] {
        let [left, right, ..] = self.0.to_array();
        [left, right]
    }

    /// `frame` に、左右それぞれの `samples` を音量を掛けて足す。
    #[inline(always)]
    pub(crate) fn add_to(self, frame: &mut [f32; 2], samples: [f32; 2]) {
        self.add(frame, pair(samples));
    }

    /// `frame` に、左右で同じ `sample` を音量を掛けて足す。
    #[inline(always)]
    pub(crate) fn add_mono_to(self, frame: &mut [f32; 2], sample: f32) {
        self.add(frame, f32x4::splat(sample));
    }

    #[inline(always)]
    fn add(self, frame: &mut [f32; 2], samples: f32x4) {
        let [l, r, ..] = (pair(*frame) + samples * self.0).to_array();
        *frame = [l, r];
    }
}

#[inline(always)]
fn pair([l, r]: [f32; 2]) -> f32x4 {
    f32x4::from([l, r, 0.0, 0.0])
}

#[derive(Debug, Clone, Copy)]
struct Applied {
    id: EntityId,
    left: f32,
    right: f32,
}

/// 実際に混ぜたボイスが、前のコールバックの終わりで使っていた音量。
///
/// 全ボイス分の列にすると既定で 32 KB になるので、混ぜたものだけを持つ。ボイスは毎回ほぼ同じ順に
/// 混ぜるので、探す手間はほとんどかからない。
pub(crate) struct VoiceGains {
    /// `[..done]` はこのコールバックで混ぜたもの、残りは前のコールバックの分。
    rows: Vec<Applied>,
    done: usize,
}

impl VoiceGains {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            rows: Vec::with_capacity(capacity),
            done: 0,
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        crate::memory::vec_cap_bytes(&self.rows)
    }

    /// `id` を `frames` フレーム混ぜる間の音量。前のコールバックで混ぜていなければ、最初から目標の値。
    #[inline]
    pub(crate) fn next(&mut self, id: EntityId, to: (f32, f32), frames: usize) -> StereoRamp {
        let (left, right) = self.swap(id, to).unwrap_or((f32::NAN, f32::NAN));
        StereoRamp::new(
            Ramp::new(left, to.0, frames),
            Ramp::new(right, to.1, frames),
        )
    }

    /// 新しい値を書き、前の値を返す。
    #[inline]
    fn swap(&mut self, id: EntityId, (left, right): (f32, f32)) -> Option<(f32, f32)> {
        let new = Applied { id, left, right };
        let k = match self.rows[self.done..].iter().position(|r| r.id == id) {
            Some(k) => self.done + k,
            // Sequence は 1 コールバックを何度かに分けて混ぜる。
            None => match self.rows[..self.done].iter().rposition(|r| r.id == id) {
                Some(k) => {
                    let old = std::mem::replace(&mut self.rows[k], new);
                    return Some((old.left, old.right));
                }
                None => {
                    // 満杯なら覚えない (次も目標の値から始まるだけ)。
                    if self.rows.len() < self.rows.capacity() {
                        let end = self.rows.len();
                        self.rows.push(new);
                        self.rows.swap(self.done, end);
                        self.done += 1;
                    }
                    return None;
                }
            },
        };
        let old = std::mem::replace(&mut self.rows[k], new);
        self.rows.swap(self.done, k);
        self.done += 1;
        Some((old.left, old.right))
    }

    /// ボイスが別の音を鳴らし始める。前の音の音量からつながない。
    pub(crate) fn forget(&mut self, id: EntityId) {
        if let Some(r) = self.rows.iter_mut().find(|r| r.id == id) {
            (r.left, r.right) = (f32::NAN, f32::NAN);
        }
    }

    /// ボイスを無音から始める (クロスフェードで入る音)。
    pub(crate) fn start_silent(&mut self, id: EntityId) {
        self.swap(id, (0.0, 0.0));
    }

    /// コールバックの終わり。混ぜなかったボイスを忘れる。
    pub(crate) fn finish(&mut self) {
        self.rows.truncate(self.done);
        self.done = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(index: u32) -> EntityId {
        EntityId {
            index,
            generation: 0,
        }
    }

    #[test]
    fn a_ramp_ends_at_the_target() {
        let r = Ramp::new(1.0, 0.0, 4);
        let got: Vec<f32> = (0..4).map(|n| r.at(n)).collect();
        assert_eq!(got, [0.75, 0.5, 0.25, 0.0]);
        for (from, to) in [(f32::NAN, 0.5), (0.5, 0.5)] {
            assert_eq!(Ramp::new(from, to, 4), Ramp::flat(0.5));
        }
        assert!(Ramp::new(0.0, f32::INFINITY, 4).is_flat());
    }

    #[test]
    fn walking_in_pieces_gives_the_same_values() {
        let r = StereoRamp::new(Ramp::new(0.1, 0.9, 100), Ramp::new(1.0, 0.0, 100));
        let mut whole = r.walk(0, 0.3);
        for n in 0..100 {
            let want = whole.next().get();
            assert_eq!(r.walk(n, 0.3).next().get(), want);
        }
    }

    #[test]
    fn only_voices_mixed_last_time_continue() {
        let mut g = VoiceGains::new(3);
        let mix = |g: &mut VoiceGains, order: &[u32], v: f32| {
            let from: Vec<bool> = order
                .iter()
                .map(|&i| g.next(id(i), (v, v), 8).is_flat())
                .collect();
            g.finish();
            from
        };
        assert_eq!(mix(&mut g, &[0, 1, 2], 0.0), [true; 3]);
        // 順番が変わっても見つかる。
        assert_eq!(mix(&mut g, &[2, 0, 1], 1.0), [false; 3]);
        // 混ぜなかったものは忘れる。
        assert_eq!(mix(&mut g, &[1], 2.0), [false]);
        assert_eq!(mix(&mut g, &[0, 1], 3.0), [true, false]);
        // 満杯なら、入らないものだけ毎回目標から始まる。
        assert_eq!(mix(&mut g, &[0, 1, 2, 3], 4.0), [false, false, true, true]);
        assert_eq!(mix(&mut g, &[0, 1, 2, 3], 5.0), [false, false, false, true]);
        g.forget(id(1));
        assert_eq!(mix(&mut g, &[0, 1], 6.0), [false, true]);
    }

    #[test]
    fn one_voice_can_be_mixed_in_several_pieces() {
        let mut g = VoiceGains::new(2);
        g.next(id(0), (0.0, 0.0), 8);
        g.next(id(1), (0.0, 0.0), 8);
        assert_eq!(
            g.next(id(0), (1.0, 0.0), 4).walk(3, 1.0).next().get(),
            [1.0, 0.0]
        );
        assert_eq!(
            g.next(id(0), (3.0, 0.0), 4).walk(1, 1.0).next().get(),
            [2.0, 0.0]
        );
        g.finish();
        assert_eq!(g.next(id(0), (3.0, 0.0), 4), StereoRamp::flat(3.0, 0.0));
    }
}
