//! サウンドコーン (SP-11) と、ボイス内蔵の LPF。設計は `docs/design/core/spatial.md`。
//!
//! 使うボイスは一部だけなので、全ボイスの列には足さず、使うボイスだけの密配列
//! ([`FilteredVoiceWorld`]) に置く。空間計算の最後にこの密配列だけを回し、音量と
//! フィルタの係数を決める。使わないボイスの仕事は増えない。

use crate::ramp::Ramp;

/// 量子化したコーン。角度は半角の cos (計算に使う形) で持つ。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConeDef {
    cos_inner: i16,
    cos_outer: i16,
    outer_gain: u8,
    outer_lpf: u8,
}

const _: () = assert!(std::mem::size_of::<ConeDef>() == 6);

const COS_SCALE: f32 = i16::MAX as f32;
/// こもりの量 0 / 1 に当たるカットオフ周波数。
const LPF_OPEN_HZ: f32 = 20_000.0;
const LPF_CLOSED_HZ: f32 = 200.0;

impl ConeDef {
    /// 何もしないコーン (全方向が内側)。
    pub(crate) const NONE: Self = Self {
        cos_inner: -i16::MAX,
        cos_outer: -i16::MAX,
        outer_gain: u8::MAX,
        outer_lpf: 0,
    };

    /// 角度は全角 (度)。範囲外の値は丸め、外角が内角より小さければ内角にそろえる。
    pub(crate) fn new(inner_deg: f32, outer_deg: f32, outer_gain: f32, outer_lpf: f32) -> Self {
        // NaN は「コーンなし」側に倒す (clamp は NaN を通す)。
        let clean = |v: f32, max: f32, nan: f32| if v.is_nan() { nan } else { v.clamp(0.0, max) };
        let inner = clean(inner_deg, 360.0, 360.0);
        let outer = clean(outer_deg, 360.0, 360.0).max(inner);
        let cos = |full: f32| ((full * 0.5).to_radians().cos() * COS_SCALE).round() as i16;
        let unit = |v: f32| (v * 255.0).round() as u8;
        Self {
            cos_inner: cos(inner),
            cos_outer: cos(outer),
            outer_gain: unit(clean(outer_gain, 1.0, 1.0)),
            outer_lpf: unit(clean(outer_lpf, 1.0, 0.0)),
        }
    }

    /// 音源の正面とリスナー方向のなす角の cos から、(音量, こもりの量) を返す。
    #[inline]
    fn evaluate(self, cos_facing: f32) -> (f32, f32) {
        let cos = cos_facing.clamp(-1.0, 1.0);
        let inner = f32::from(self.cos_inner) / COS_SCALE;
        let outer = f32::from(self.cos_outer) / COS_SCALE;
        // 内側で 1、外側で 0。内角 = 外角なら境目で切り替わる (0 除算はここで避ける)。
        let t = if cos >= inner {
            1.0
        } else if cos <= outer {
            0.0
        } else {
            (cos - outer) / (inner - outer)
        };
        let outer_gain = f32::from(self.outer_gain) / 255.0;
        let outer_lpf = f32::from(self.outer_lpf) / 255.0;
        (outer_gain + (1.0 - outer_gain) * t, outer_lpf * (1.0 - t))
    }
}

/// こもりの量 (0..=1) から 1 極 LPF の係数を決める。`1.0` は素通し。
#[inline]
fn lpf_coef(amount: f32, sample_rate: f32) -> f32 {
    if amount <= 0.0 {
        return 1.0;
    }
    let cutoff = LPF_OPEN_HZ * (LPF_CLOSED_HZ / LPF_OPEN_HZ).powf(amount.min(1.0));
    1.0 - (-std::f32::consts::TAU * cutoff / sample_rate).exp()
}

/// ボイス内蔵の 1 極 LPF (ミックスの間だけ借りる)。
pub(crate) struct VoiceLpf<'a> {
    state: &'a mut f32,
    applied: &'a mut f32,
    coef: f32,
}

impl VoiceLpf<'_> {
    /// ボイスをまたいでまとめて処理するときに渡す。(状態, `frames` フレームの間の係数)。
    /// 処理したあとの状態は `FilteredVoiceWorld::store_lpf` で戻す。
    pub(crate) fn hand_over(self, frames: usize) -> (f32, Ramp) {
        let from = std::mem::replace(self.applied, self.coef);
        (*self.state, Ramp::new(from, self.coef, frames))
    }

    /// モノラルの信号にかける。係数を急に変えると波形が跳ねるので、前のコールバックの終わりの値から
    /// 直線で動かす。
    pub(crate) fn process(&mut self, samples: &mut [f32]) {
        let from = std::mem::replace(self.applied, self.coef);
        let coef = Ramp::new(from, self.coef, samples.len());
        if coef.is_flat() && self.coef >= 1.0 {
            // 素通し。次にかけ始めるときに続きになるよう、最後の値だけ残す。
            if let Some(&last) = samples.last() {
                *self.state = last;
            }
            return;
        }
        let Some(&first) = samples.first() else {
            return;
        };
        // 鳴り始めは最初の値から始める (0 から始めるとフェードインになる)。
        let mut y = if self.state.is_nan() {
            first
        } else {
            *self.state
        };
        if coef.is_flat() {
            for s in samples {
                y += self.coef * (*s - y);
                *s = y;
            }
        } else {
            for (n, s) in samples.iter_mut().enumerate() {
                y += coef.at(n) * (*s - y);
                *s = y;
            }
        }
        *self.state = settle(y);
    }
}

/// 次のコールバックへ持ち越す状態。無音が続くと非正規化数まで減り続けて遅くなるので、聞こえない
/// 値は 0 にする。
#[inline]
pub(crate) fn settle(y: f32) -> f32 {
    if y.abs() < 1e-15 { 0.0 } else { y }
}

/// `FilteredVoiceWorld::voices` の印: ゲームパラメータのカーブでもこもる。
const PARAM_LPF: u32 = 1 << 31;

/// `FilteredVoiceWorld::rows` の「コーンを使わない」。
const ROW_NONE: u16 = u16::MAX;

/// コーン / LPF を使うボイスだけの密配列 (任意コンポーネント)。
///
/// `SpatialWorld` が持ち、ボイスの発音・終了と一緒に行を増減する。容量は起動時に確保し、
/// サウンドスレッドでは確保しない。
pub(super) struct FilteredVoiceWorld {
    /// ボイス (dense 添字) → 行。使わないボイスは [`ROW_NONE`]。
    rows: Vec<u16>,
    /// 行 → ボイス (dense 添字、最上位ビットは [`PARAM_LPF`])。
    voices: Vec<u32>,
    cones: Vec<ConeDef>,
    /// LPF の状態。NaN は「まだ鳴っていない」。
    states: Vec<f32>,
    /// 前のコールバックの終わりで使った係数。NaN は「まだ鳴っていない」。
    applied: Vec<f32>,
    /// LPF の係数。[`PARAM_LPF`] の行では、コーンの計算までの間、こもりの量を置く。
    coefs: Vec<f32>,
    capacity: usize,
    sample_rate: f32,
    /// 満杯で入れられなかった回数 (`take_overflow` で 0 に戻る)。
    overflow: u32,
}

impl FilteredVoiceWorld {
    pub(super) fn new(max_sources: usize, capacity: usize, sample_rate: f32) -> Self {
        let capacity = capacity.min(max_sources).min(ROW_NONE as usize);
        Self {
            rows: Vec::with_capacity(max_sources),
            voices: Vec::with_capacity(capacity),
            cones: Vec::with_capacity(capacity),
            states: Vec::with_capacity(capacity),
            applied: Vec::with_capacity(capacity),
            coefs: Vec::with_capacity(capacity),
            capacity,
            sample_rate,
            overflow: 0,
        }
    }

    pub(super) fn memory_bytes(&self) -> usize {
        use crate::memory::vec_cap_bytes;
        vec_cap_bytes(&self.rows)
            + vec_cap_bytes(&self.voices)
            + vec_cap_bytes(&self.cones)
            + vec_cap_bytes(&self.states)
            + vec_cap_bytes(&self.applied)
            + vec_cap_bytes(&self.coefs)
    }

    pub(super) fn take_overflow(&mut self) -> u32 {
        std::mem::take(&mut self.overflow)
    }

    /// ボイスが増えた (コーンなしで始める)。
    pub(super) fn push_voice(&mut self) {
        self.rows.push(ROW_NONE);
    }

    /// ボイスが swap-remove で消えた。末尾のボイスが `dense` に移る。
    pub(super) fn swap_remove_voice(&mut self, dense: usize) {
        self.release(dense);
        self.rows.swap_remove(dense);
        if let Some(&row) = self.rows.get(dense)
            && row != ROW_NONE
        {
            let v = &mut self.voices[row as usize];
            *v = *v & PARAM_LPF | dense as u32;
        }
    }

    /// ボイスのコーンを設定する (`None` で外す)。フィルタは最初の状態に戻る。
    /// 満杯なら何も付けず、回数だけ数える。
    pub(super) fn set(&mut self, dense: usize, cone: Option<ConeDef>) {
        let Some(cone) = cone else {
            self.release(dense);
            return;
        };
        let row = self.rows[dense];
        if row != ROW_NONE {
            let row = row as usize;
            self.cones[row] = cone;
            self.states[row] = f32::NAN;
            self.applied[row] = f32::NAN;
            self.coefs[row] = 1.0;
            self.voices[row] &= !PARAM_LPF;
            return;
        }
        if self.voices.len() >= self.capacity {
            self.overflow = self.overflow.saturating_add(1);
            return;
        }
        self.rows[dense] = self.voices.len() as u16;
        self.voices.push(dense as u32);
        self.cones.push(cone);
        self.states.push(f32::NAN);
        self.applied.push(f32::NAN);
        self.coefs.push(1.0);
    }

    /// カーブでこもらせるボイスにする (コーンが無ければ、LPF だけの行を足す)。満杯なら `false`。
    pub(super) fn enable_param_lpf(&mut self, dense: usize) -> bool {
        if self.rows[dense] == ROW_NONE {
            if self.voices.len() >= self.capacity {
                return false;
            }
            self.set(dense, Some(ConeDef::NONE));
        }
        let row = self.rows[dense] as usize;
        self.voices[row] |= PARAM_LPF;
        self.coefs[row] = 0.0;
        true
    }

    /// カーブで求めたこもりの量を渡す。コーンの分と足して係数にするのは [`Self::update_row`]。
    #[inline]
    pub(super) fn set_param_amount(&mut self, dense: usize, amount: f32) {
        if let Some(row) = self.row_of(dense)
            && self.voices[row] & PARAM_LPF != 0
        {
            self.coefs[row] = amount;
        }
    }

    fn release(&mut self, dense: usize) {
        let row = std::mem::replace(&mut self.rows[dense], ROW_NONE);
        if row == ROW_NONE {
            return;
        }
        let r = row as usize;
        self.voices.swap_remove(r);
        self.cones.swap_remove(r);
        self.states.swap_remove(r);
        self.applied.swap_remove(r);
        self.coefs.swap_remove(r);
        if let Some(&moved) = self.voices.get(r) {
            self.rows[(moved & !PARAM_LPF) as usize] = row;
        }
    }

    /// 行の数。
    pub(super) fn len(&self) -> usize {
        self.voices.len()
    }

    /// 行のボイス (dense 添字)。
    #[inline]
    pub(super) fn voice_at(&self, row: usize) -> usize {
        (self.voices[row] & !PARAM_LPF) as usize
    }

    /// カーブでこもらせるボイスか。
    #[inline]
    pub(super) fn has_param_lpf(&self, dense: usize) -> bool {
        self.row_of(dense)
            .is_some_and(|row| self.voices[row] & PARAM_LPF != 0)
    }

    #[inline]
    pub(super) fn row_of(&self, dense: usize) -> Option<usize> {
        let row = self.rows[dense];
        (row != ROW_NONE).then_some(row as usize)
    }

    /// 行の LPF の係数を決め、コーンの音量を返す。`cos_facing` が `None` (2D) ならコーンは効かない。
    #[inline]
    pub(super) fn update_row(&mut self, row: usize, cos_facing: Option<f32>) -> f32 {
        let (gain, mut amount) = cos_facing.map_or((1.0, 0.0), |c| self.cones[row].evaluate(c));
        if self.voices[row] & PARAM_LPF != 0 {
            amount += self.coefs[row];
        }
        self.coefs[row] = lpf_coef(amount, self.sample_rate);
        gain
    }

    /// ボイスにかける LPF。こもらないコーンなら `None`。
    ///
    /// LPF はモノラルにしてからかけるので、ステレオの素材では素通しのときも `Some` を返す
    /// (向きが変わるたびに、ステレオとモノラルが切り替わらないように)。
    #[inline]
    pub(super) fn lpf(&mut self, dense: usize, src_channels: usize) -> Option<VoiceLpf<'_>> {
        let row = self.row_of(dense)?;
        if self.cones[row].outer_lpf == 0 && self.voices[row] & PARAM_LPF == 0 {
            return None;
        }
        let coef = self.coefs[row];
        let applied = &mut self.applied[row];
        // 素通しへ移り終えるまでは、もう 1 回かける。
        if coef >= 1.0 && src_channels <= 1 && (*applied >= 1.0 || applied.is_nan()) {
            self.states[row] = f32::NAN;
            *applied = 1.0;
            return None;
        }
        Some(VoiceLpf {
            state: &mut self.states[row],
            applied,
            coef,
        })
    }

    /// まとめて処理したあとの LPF の状態を戻す。
    #[inline]
    pub(super) fn store_lpf(&mut self, dense: usize, state: f32) {
        if let Some(row) = self.row_of(dense) {
            self.states[row] = state;
        }
    }

    /// 鳴らさなかった (仮想化された) ボイスの LPF を、最初の状態に戻す。
    #[inline]
    pub(super) fn reset_lpf(&mut self, dense: usize) {
        if let Some(row) = self.row_of(dense) {
            self.states[row] = f32::NAN;
            self.applied[row] = f32::NAN;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f32 = 48_000.0;

    fn deg(d: f32) -> f32 {
        d.to_radians().cos()
    }

    #[test]
    fn cone_interpolates_between_inner_and_outer() {
        let c = ConeDef::new(90.0, 180.0, 0.2, 0.6);
        assert_eq!(c.evaluate(1.0), (1.0, 0.0));
        assert_eq!(c.evaluate(deg(44.0)), (1.0, 0.0), "内角の半分まで満額");
        let (g, l) = c.evaluate(deg(91.0));
        assert!((g - 0.2).abs() < 1e-3 && (l - 0.6).abs() < 1e-3);
        // cos で補間するので、cos が中間のところで半分になる。
        let (g, l) = c.evaluate(deg(45.0) * 0.5);
        assert!((g - 0.6).abs() < 1e-3 && (l - 0.3).abs() < 1e-3, "{g} {l}");
    }

    #[test]
    fn cone_input_is_clamped() {
        // 全角 360 度はどこから聞いても内側。誤差で -1 をわずかに下回っても同じ。
        let all = ConeDef::new(360.0, 360.0, 0.0, 1.0);
        assert_eq!(all.evaluate(-1.000_001), (1.0, 0.0));
        assert_eq!(ConeDef::NONE.evaluate(-1.0), (1.0, 0.0));
        // 外角 < 内角は内角にそろう (境目で切り替わる)。
        let hard = ConeDef::new(90.0, 10.0, 0.0, 0.0);
        assert_eq!(hard, ConeDef::new(90.0, 90.0, 0.0, 0.0));
        assert_eq!(hard.evaluate(deg(44.0)).0, 1.0);
        assert_eq!(hard.evaluate(deg(46.0)).0, 0.0);
        assert_eq!(
            ConeDef::new(-5.0, 900.0, 7.0, -1.0),
            ConeDef::new(0.0, 360.0, 1.0, 0.0)
        );
        let nan = f32::NAN;
        assert_eq!(ConeDef::new(nan, nan, nan, nan).evaluate(-1.0), (1.0, 0.0));
    }

    #[test]
    fn lpf_coef_falls_with_the_amount() {
        assert_eq!(lpf_coef(0.0, RATE), 1.0);
        let c: Vec<f32> = [0.1, 0.5, 1.0].map(|a| lpf_coef(a, RATE)).into();
        assert!(
            c[0] < 1.0 && c[0] > c[1] && c[1] > c[2] && c[2] > 0.0,
            "{c:?}"
        );
    }

    #[test]
    fn rows_follow_swap_removes() {
        let cone = |g: f32| Some(ConeDef::new(0.0, 0.0, g, 0.0));
        let mut w = FilteredVoiceWorld::new(8, 3, RATE);
        for _ in 0..5 {
            w.push_voice();
        }
        w.set(1, cone(0.1));
        w.set(3, cone(0.3));
        w.set(4, cone(0.4));
        w.set(0, cone(0.0));
        assert_eq!((w.take_overflow(), w.take_overflow()), (1, 0), "上限は 3");
        assert_eq!(w.row_of(0), None);

        // ボイス 1 が消えて、末尾の 4 が 1 に移る。
        w.swap_remove_voice(1);
        assert_eq!(w.len(), 2);
        for (dense, want) in [(1, 0.4), (3, 0.3)] {
            let row = w.row_of(dense).unwrap();
            assert_eq!(w.voice_at(row), dense);
            assert!((w.update_row(row, Some(-1.0)) - want).abs() < 1e-2);
        }
        assert_eq!((w.row_of(0), w.row_of(2)), (None, None));

        w.set(3, None);
        w.swap_remove_voice(3);
        assert_eq!(w.len(), 1);
        assert_eq!(w.row_of(1), Some(0));
        w.swap_remove_voice(1);
        w.swap_remove_voice(1);
        w.swap_remove_voice(0);
        assert_eq!((w.len(), w.rows.len()), (0, 0));
    }
}
