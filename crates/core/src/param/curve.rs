//! つなぎのカーブ。値 (0〜1) → 音量・ピッチの倍率、こもりの量。
//!
//! dB や半音から倍率への変換は登録時に済ませ、サウンドスレッドでは `powf` を呼ばない。

use std::sync::Arc;

use arc_swap::ArcSwap;

use super::MAX_PARAM_CURVES;
use crate::published::Published;

/// カーブの点の数。
const SAMPLES: usize = 64;
/// この音量以下は無音にする (dB)。
const SILENCE_DB: f32 = -96.0;
const MAX_DB: f32 = 24.0;
const MAX_SEMITONES: f32 = 60.0;

/// カーブで動かすもの。縦軸の単位もこれで決まる。
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameParamTarget {
    /// 音量 (dB、`+24` まで)。`-96` 以下は無音。元の音量に掛ける。
    Volume = 0,
    /// ピッチ (半音、`±60` まで)。元のピッチに掛ける。
    Pitch = 1,
    /// こもりの量 (`0.0..=1.0`、1 で約 200 Hz まで落とす)。コーンのこもりに足す。
    /// つないだ Clip は、ステレオの素材をモノラルにして鳴らす。
    LowPass = 2,
    /// エフェクトのパラメータの値そのもの (単位はパラメータごと)。`bind_effect_param` 専用。
    EffectParam = 3,
}

/// カーブのハンドル。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GameParamCurveId {
    pub index: u32,
    pub generation: u32,
}

/// 等間隔の表。`min + sample * step` で元の値に戻す。
pub(crate) struct ParamCurve {
    samples: [u16; SAMPLES],
    min: f32,
    step: f32,
    pub(crate) target: GameParamTarget,
}

const _: () = assert!(std::mem::size_of::<ParamCurve>() <= 140);

impl ParamCurve {
    /// `points` は値 0〜1 に等間隔で並べた縦軸の値。空か、有限でない値があれば `None`。
    pub(crate) fn new(target: GameParamTarget, points: &[f32]) -> Option<Self> {
        if points.is_empty() || !points.iter().all(|p| p.is_finite()) {
            return None;
        }
        let last = points.len() - 1;
        // 単位を直す前の値で補間する (dB・半音で直線になるように)。
        let at = |k: usize| {
            let pos = k as f32 / (SAMPLES - 1) as f32 * last as f32;
            let i = (pos as usize).min(last);
            let next = points[(i + 1).min(last)];
            convert(target, points[i] + (next - points[i]) * (pos - i as f32))
        };
        let values: [f32; SAMPLES] = std::array::from_fn(at);
        let min = values.iter().copied().fold(f32::INFINITY, f32::min);
        let max = values.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let step = (max - min) / f32::from(u16::MAX);
        if !step.is_finite() {
            return None;
        }
        let quantize = |v: f32| {
            if step > 0.0 {
                ((v - min) / step).round() as u16
            } else {
                0
            }
        };
        Some(Self {
            samples: values.map(quantize),
            min,
            step,
            target,
        })
    }

    /// `t` は `0.0..=1.0`。
    #[inline]
    pub(crate) fn sample(&self, t: f32) -> f32 {
        let pos = t.clamp(0.0, 1.0) * (SAMPLES - 1) as f32;
        let i = (pos as usize).min(SAMPLES - 2);
        let (a, b) = (f32::from(self.samples[i]), f32::from(self.samples[i + 1]));
        self.min + (a + (b - a) * (pos - i as f32)) * self.step
    }
}

fn convert(target: GameParamTarget, v: f32) -> f32 {
    match target {
        GameParamTarget::Volume if v <= SILENCE_DB => 0.0,
        GameParamTarget::Volume => 10f32.powf(v.min(MAX_DB) / 20.0),
        GameParamTarget::Pitch => 2f32.powf(v.clamp(-MAX_SEMITONES, MAX_SEMITONES) / 12.0),
        GameParamTarget::LowPass => v.clamp(0.0, 1.0),
        GameParamTarget::EffectParam => v,
    }
}

type Table = Vec<Option<Arc<ParamCurve>>>;

/// サウンドスレッドが読む表。
pub(crate) type CurveTable = Arc<ArcSwap<Table>>;

struct Slot {
    generation: u32,
    live: bool,
    /// このカーブを使う Clip とバスのつなぎの数。
    refs: u32,
}

/// カーブの登録簿 (制御側)。
///
/// 破棄しても、使っている Clip と鳴っている音がなくなるまで番号を使い回さない。
pub(super) struct CurveRegistry {
    slots: Vec<Slot>,
    curves: Table,
    shared: Published<Table>,
    free: Vec<u16>,
}

impl CurveRegistry {
    pub(super) fn new() -> (Self, CurveTable) {
        let shared: CurveTable = Arc::new(ArcSwap::from_pointee(Vec::new()));
        (
            Self {
                slots: Vec::new(),
                curves: Vec::new(),
                shared: Published::new(Arc::clone(&shared)),
                free: Vec::new(),
            },
            shared,
        )
    }

    pub(super) fn memory_bytes(&self) -> usize {
        use crate::memory::vec_cap_bytes;
        // 中身は `Arc` の参照数 2 つと一緒に置かれる。
        let one = std::mem::size_of::<ParamCurve>() + 2 * std::mem::size_of::<usize>();
        vec_cap_bytes(&self.slots)
            + 2 * vec_cap_bytes(&self.curves)
            + vec_cap_bytes(&self.free)
            + self.curves.iter().flatten().count() * one
    }

    pub(super) fn collect_garbage(&mut self) {
        self.shared.collect_garbage();
    }

    pub(super) fn create(&mut self, curve: ParamCurve) -> Option<GameParamCurveId> {
        let index = match self.free.pop() {
            Some(i) => i,
            None if self.slots.len() < MAX_PARAM_CURVES => {
                self.slots.push(Slot {
                    generation: 0,
                    live: false,
                    refs: 0,
                });
                self.curves.push(None);
                (self.slots.len() - 1) as u16
            }
            None => return None,
        };
        let i = usize::from(index);
        self.slots[i].live = true;
        self.curves[i] = Some(Arc::new(curve));
        self.shared.publish(self.curves.clone());
        Some(GameParamCurveId {
            index: u32::from(index),
            generation: self.slots[i].generation,
        })
    }

    pub(super) fn resolve(&self, id: GameParamCurveId) -> Option<u16> {
        self.slots
            .get(id.index as usize)
            .filter(|s| s.live && s.generation == id.generation)
            .map(|_| id.index as u16)
    }

    /// 有効なカーブの番号を、動かすものが条件に合うときだけ返す。
    pub(super) fn resolve_for(
        &self,
        id: GameParamCurveId,
        ok: impl FnOnce(GameParamTarget) -> bool,
    ) -> Option<u16> {
        let index = self.resolve(id)?;
        let curve = self.curves[usize::from(index)].as_ref()?;
        ok(curve.target).then_some(index)
    }

    pub(super) fn retain(&mut self, index: u16) {
        self.slots[usize::from(index)].refs += 1;
    }

    /// Clip が使い終わった。破棄済みで、ほかに使う Clip もなければ `true`。
    pub(super) fn release(&mut self, index: u16) -> bool {
        let s = &mut self.slots[usize::from(index)];
        s.refs -= 1;
        s.refs == 0 && !s.live
    }

    /// 破棄する。無効な ID なら `None`、使う Clip が残っていなければ `Some(true)`。
    pub(super) fn destroy(&mut self, id: GameParamCurveId) -> Option<bool> {
        self.resolve(id)?;
        let s = &mut self.slots[id.index as usize];
        s.live = false;
        s.generation = s.generation.wrapping_add(1);
        Some(s.refs == 0)
    }

    /// 鳴っている音も使い終わった番号を空ける。
    pub(super) fn free(&mut self, indices: &[u16]) {
        if indices.is_empty() {
            return;
        }
        for &i in indices {
            self.curves[usize::from(i)] = None;
            self.free.push(i);
        }
        self.shared.publish(self.curves.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn curve(target: GameParamTarget, points: &[f32]) -> ParamCurve {
        ParamCurve::new(target, points).unwrap()
    }

    #[track_caller]
    fn near(got: f32, want: f32) {
        assert!(
            (got - want).abs() < 1e-3 * want.abs().max(1.0),
            "{got} != {want}"
        );
    }

    #[test]
    fn units_become_multipliers() {
        let v = curve(GameParamTarget::Volume, &[-96.0, 0.0]);
        assert_eq!(v.sample(0.0), 0.0, "下端は完全な無音");
        near(v.sample(1.0), 1.0);
        near(v.sample(56.0 / 63.0), 10f32.powf(-96.0 / 9.0 / 20.0));
        let p = curve(GameParamTarget::Pitch, &[-12.0, 12.0]);
        near(p.sample(0.0), 0.5);
        near(p.sample(0.5), 1.0);
        near(p.sample(1.0), 2.0);
        let l = curve(GameParamTarget::LowPass, &[-1.0, 0.5, 2.0]);
        near(l.sample(0.0), 0.0);
        near(l.sample(0.5), 0.5);
        near(l.sample(1.0), 1.0);
        let e = curve(GameParamTarget::EffectParam, &[20_000.0, 200.0]);
        near(e.sample(0.0), 20_000.0);
        near(e.sample(1.0), 200.0);
    }

    #[test]
    fn flat_and_out_of_range() {
        let c = curve(GameParamTarget::Volume, &[-6.0]);
        for t in [-1.0, 0.0, 0.3, 1.0, 9.0] {
            near(c.sample(t), 10f32.powf(-0.3));
        }
        assert!(ParamCurve::new(GameParamTarget::Volume, &[]).is_none());
        assert!(ParamCurve::new(GameParamTarget::Pitch, &[0.0, f32::NAN]).is_none());
        assert!(ParamCurve::new(GameParamTarget::EffectParam, &[f32::MIN, f32::MAX]).is_none());
    }
}
