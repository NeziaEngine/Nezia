//! 内蔵 LPF を使うボイスの、フィルタとバスへの加算をまとめて行う (`docs/design/core/spatial.md`)。
//!
//! LPF は前のサンプルの結果を使うので、1 体の中では並列にできない。ボイスどうしは無関係なので、
//! [`LANES`] 体のモノラル信号を溜めて、同じ番号のサンプルを同時に進める。

use wide::f32x4;

use crate::ramp::{Ramp, StereoRamp};
use crate::spatial::{SpatialWorld, VoiceLpf, settle};

/// 同時に処理するボイス数。
const LANES: usize = 16;
/// 溜められる長さ (フレーム)。これより長いコールバックでは 1 体ずつ処理する。
const MAX_FRAMES: usize = 1024;
/// 列の先頭が同じキャッシュの組に集まらないように空ける幅 (サンプル)。
const PAD: usize = 16;

type Lane = [f32; LANES];
/// 計算中の [`Lane`]。配列のループに任せると一部しかベクトル化されないので、型で指定する。
type Wide = [f32x4; LANES / 4];

/// 列ごとの [`Ramp`]。
struct LaneRamps {
    start: Lane,
    step: Lane,
}

impl LaneRamps {
    fn flat(value: f32) -> Self {
        Self {
            start: [value; LANES],
            step: [0.0; LANES],
        }
    }

    fn set(&mut self, i: usize, ramp: Ramp) {
        (self.start[i], self.step[i]) = ramp.parts();
    }

    /// どの列も動かない。
    fn is_flat(&self) -> bool {
        self.step == [0.0; LANES]
    }
}

/// [`LaneRamps`] を 1 フレームずつ読む。`MOVING` が偽なら、始まりの値のまま。
struct Walk<const MOVING: bool> {
    start: Wide,
    step: Wide,
}

impl<const MOVING: bool> Walk<MOVING> {
    fn new(ramps: &LaneRamps) -> Self {
        Self {
            start: load(&ramps.start),
            step: load(&ramps.step),
        }
    }

    /// `n` は 1 始まりのフレーム番号。
    #[inline(always)]
    fn at(&self, n: f32x4) -> Wide {
        let mut v = self.start;
        if MOVING {
            for (v, step) in v.iter_mut().zip(&self.step) {
                *v += *step * n;
            }
        }
        v
    }
}

/// 溜めたボイスの信号と、フィルタの係数・状態。初期化時に確保する。
pub(crate) struct VoiceBatch {
    signal: Box<[f32]>,
    /// このコールバックの長さ。
    frames: usize,
    len: usize,
    /// ボイス (dense 添字)。
    voices: [u32; LANES],
    buses: [u32; LANES],
    /// 列ごとの左右の音量。`left` / `right` はこれを SIMD 向けに並べ替えたもの。
    gains: [StereoRamp; LANES],
    left: LaneRamps,
    right: LaneRamps,
    coefs: LaneRamps,
    states: Lane,
    /// 1 体ずつの処理と比べるテスト用。
    #[cfg(test)]
    pub(crate) disabled: bool,
}

impl VoiceBatch {
    pub(crate) fn new() -> Self {
        Self {
            signal: vec![0.0; LANES * (MAX_FRAMES + PAD)].into_boxed_slice(),
            frames: 0,
            len: 0,
            voices: [0; LANES],
            buses: [0; LANES],
            gains: [StereoRamp::flat(0.0, 0.0); LANES],
            left: LaneRamps::flat(0.0),
            right: LaneRamps::flat(0.0),
            coefs: LaneRamps::flat(1.0),
            states: [0.0; LANES],
            #[cfg(test)]
            disabled: false,
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        size_of_val(&*self.signal)
    }

    /// コールバックの先頭で、長さを決める。
    pub(super) fn begin(&mut self, frames: usize) {
        debug_assert_eq!(self.len, 0, "前のコールバックのボイスが残っている");
        self.frames = frames;
    }

    /// `[from, to)` を鳴らすボイスを載せられるか。途中から鳴る・途中で止まるボイスは載せない。
    pub(super) fn accepts(&self, from: usize, to: usize) -> bool {
        #[cfg(test)]
        if self.disabled {
            return false;
        }
        from == 0 && to == self.frames && to <= MAX_FRAMES
    }

    pub(super) fn is_full(&self) -> bool {
        self.len == LANES
    }

    /// ボイスを 1 体載せ、モノラル信号を書く場所を返す。満杯なら先に [`Self::flush`] を呼ぶ。
    pub(super) fn push(
        &mut self,
        voice: usize,
        bus: u32,
        gains: StereoRamp,
        lpf: VoiceLpf<'_>,
    ) -> &mut [f32] {
        let i = self.len;
        self.len += 1;
        self.voices[i] = voice as u32;
        self.buses[i] = bus;
        self.gains[i] = gains;
        let [left, right] = gains.channels();
        self.left.set(i, left);
        self.right.set(i, right);
        let (state, coef) = lpf.hand_over(self.frames);
        self.states[i] = state;
        self.coefs.set(i, coef);
        &mut self.signal[i * (self.frames + PAD)..][..self.frames]
    }

    /// 溜めたボイスに LPF をかけてバス (ステレオ) に足し、状態を `spatial` に戻す。
    pub(super) fn flush(&mut self, spatial: &mut SpatialWorld, mix: &mut [f32], bus_stride: usize) {
        let n = std::mem::take(&mut self.len);
        if n == 0 {
            return;
        }
        let stride = self.frames + PAD;
        for i in 0..n {
            // 鳴り始めは最初の値から始める (0 から始めるとフェードインになる)。
            if self.states[i].is_nan() {
                self.states[i] = self.signal[i * stride];
            }
        }
        // 空いた列は、無音を素通しする。
        self.signal[n * stride..LANES * stride].fill(0.0);
        self.states[n..].fill(0.0);
        for i in n..LANES {
            self.coefs.set(i, Ramp::flat(1.0));
            self.left.set(i, Ramp::flat(0.0));
            self.right.set(i, Ramp::flat(0.0));
        }
        let flat = self.coefs.is_flat() && self.left.is_flat() && self.right.is_flat();

        if self.buses[1..n].iter().all(|&b| b == self.buses[0]) {
            let bus = &mut mix[self.buses[0] as usize * bus_stride..][..self.frames * 2];
            if flat {
                self.filter_into::<false>(bus);
            } else {
                self.filter_into::<true>(bus);
            }
        } else {
            if flat {
                self.filter_in_place::<false>();
            } else {
                self.filter_in_place::<true>();
            }
            for i in 0..n {
                let bus = &mut mix[self.buses[i] as usize * bus_stride..][..self.frames * 2];
                let signal = &self.signal[i * stride..][..self.frames];
                add_voice(bus, signal, &self.gains[i]);
            }
        }
        for i in 0..n {
            spatial.store_voice_lpf(self.voices[i] as usize, settle(self.states[i]));
        }
    }

    /// 全部の列が同じバスに出るとき。フィルタをかけながら合計する。
    fn filter_into<const MOVING: bool>(&mut self, bus: &mut [f32]) {
        let coefs = Walk::<MOVING>::new(&self.coefs);
        let left = Walk::<MOVING>::new(&self.left);
        let right = Walk::<MOVING>::new(&self.right);
        let mut y = load(&self.states);
        let lanes = lanes(&mut self.signal, self.frames);
        for (t, [l, r]) in bus.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let n = f32x4::splat(t as f32 + 1.0);
            step(&mut y, &gather(&lanes, t), &coefs.at(n));
            *l += dot(&y, &left.at(n));
            *r += dot(&y, &right.at(n));
        }
        self.states = store(&y);
    }

    /// 出力先のバスが混ざっているとき。フィルタをかけた信号を書き戻す。
    ///
    /// 4 フレーム × 4 列ずつレジスタの上で行と列を入れ替え、1 サンプルずつの書き戻しを避ける。
    fn filter_in_place<const MOVING: bool>(&mut self) {
        let coefs = Walk::<MOVING>::new(&self.coefs);
        let mut y = load(&self.states);
        let mut lanes = lanes(&mut self.signal, self.frames);
        let whole = self.frames / 4 * 4;
        for t in (0..whole).step_by(4) {
            // x[列の組][フレーム]
            let mut x: [[f32x4; 4]; LANES / 4] = std::array::from_fn(|q| {
                f32x4::transpose(std::array::from_fn(|i| four(&lanes[q * 4 + i][t..])))
            });
            for k in 0..4 {
                let n = f32x4::splat((t + k) as f32 + 1.0);
                step(&mut y, &[x[0][k], x[1][k], x[2][k], x[3][k]], &coefs.at(n));
                for (x, y) in x.iter_mut().zip(&y) {
                    x[k] = *y;
                }
            }
            for (lanes, x) in lanes.as_chunks_mut::<4>().0.iter_mut().zip(x) {
                for (lane, v) in lanes.iter_mut().zip(f32x4::transpose(x)) {
                    lane[t..t + 4].copy_from_slice(v.as_array_ref());
                }
            }
        }
        for t in whole..self.frames {
            let n = f32x4::splat(t as f32 + 1.0);
            step(&mut y, &gather(&lanes, t), &coefs.at(n));
            for (lane, v) in lanes.iter_mut().zip(store(&y)) {
                lane[t] = v;
            }
        }
        self.states = store(&y);
    }
}

/// 1 体の信号を、音量を掛けてステレオのバスに足す。
fn add_voice(bus: &mut [f32], signal: &[f32], gains: &StereoRamp) {
    let bus = bus.as_chunks_mut::<2>().0.iter_mut().zip(signal);
    if gains.is_flat() {
        let [left, right] = gains.channels().map(Ramp::value);
        for ([l, r], &s) in bus {
            *l += s * left;
            *r += s * right;
        }
    } else {
        let mut gains = gains.walk(0, 1.0);
        for (frame, &s) in bus {
            gains.next().add_mono_to(frame, s);
        }
    }
}

/// 先頭の 4 サンプル。
#[inline(always)]
fn four(v: &[f32]) -> f32x4 {
    f32x4::from([v[0], v[1], v[2], v[3]])
}

fn lanes(signal: &mut [f32], frames: usize) -> [&mut [f32]; LANES] {
    let mut lanes = signal.chunks_exact_mut(frames + PAD);
    std::array::from_fn(|_| lanes.next().map_or(&mut [][..], |l| &mut l[..frames]))
}

#[inline(always)]
fn load(v: &Lane) -> Wide {
    let q = v.as_chunks::<4>().0;
    [q[0].into(), q[1].into(), q[2].into(), q[3].into()]
}

#[inline(always)]
fn store(v: &Wide) -> Lane {
    let mut out = [0.0; LANES];
    for (o, v) in out.as_chunks_mut::<4>().0.iter_mut().zip(v) {
        *o = v.to_array();
    }
    out
}

/// 全部の列の `t` 番目のサンプル。
#[inline(always)]
fn gather(lanes: &[&mut [f32]; LANES], t: usize) -> Wide {
    let at = |i: usize| {
        f32x4::from([
            lanes[i][t],
            lanes[i + 1][t],
            lanes[i + 2][t],
            lanes[i + 3][t],
        ])
    };
    [at(0), at(4), at(8), at(12)]
}

/// 1 極 LPF を、全部の列で 1 サンプル進める。
#[inline(always)]
fn step(y: &mut Wide, x: &Wide, coefs: &Wide) {
    for i in 0..LANES / 4 {
        y[i] += coefs[i] * (x[i] - y[i]);
    }
}

#[inline(always)]
fn dot(x: &Wide, gain: &Wide) -> f32 {
    ((x[0] * gain[0] + x[1] * gain[1]) + (x[2] * gain[2] + x[3] * gain[3])).reduce_add()
}
