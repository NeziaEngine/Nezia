//! エミッター (音を出す主体) の生成・破棄・姿勢更新。設計は `docs/design/core/emitter.md`。

use core::slice;

use crate::attenuation_curve::NeziaAttenuationCurveId;
use crate::engine::NeziaEngine;
use crate::panic::{guard_result, guard_value};
use crate::types::{
    NeziaAttenuationModel, NeziaEmitterId, NeziaEmitterTransform, NeziaEntityId, NeziaResult,
};
use nezia_core::{EmitterOverride, EmitterTransform, SpatialOverride};

/// `NeziaEmitterOverride::mask` のビット。立っている項目だけ Clip の値を上書きする。
pub const NEZIA_OVERRIDE_OUTPUT_BUS: u8 = 1 << 0;
pub const NEZIA_OVERRIDE_LOOP: u8 = 1 << 1;
pub const NEZIA_OVERRIDE_PRIORITY: u8 = 1 << 2;
/// `spatial` / `model` / `min_distance` / `max_distance` / `rolloff` をまとめて上書きする。
pub const NEZIA_OVERRIDE_SPATIAL: u8 = 1 << 3;
pub const NEZIA_OVERRIDE_DOPPLER: u8 = 1 << 4;
pub const NEZIA_OVERRIDE_CURVE: u8 = 1 << 5;

/// エミッターの Source Override (`core::EmitterOverride` の ABI 版)。
/// `mask` のビットが立っていない項目の値は無視する。`mask = 0` で上書きの解除。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NeziaEmitterOverride {
    pub mask: u8,
    /// 0 = ループしない / 1 = ループ。
    pub looping: u8,
    pub priority: u8,
    /// 0 = 2D / 1 = 3D。
    pub spatial: u8,
    pub output_bus: NeziaEntityId,
    pub model: NeziaAttenuationModel,
    pub min_distance: f32,
    pub max_distance: f32,
    pub rolloff: f32,
    pub doppler_level: f32,
    pub curve: NeziaAttenuationCurveId,
}

impl NeziaEmitterOverride {
    fn to_core(self) -> EmitterOverride {
        let has = |bit: u8| self.mask & bit != 0;
        EmitterOverride {
            output_bus: has(NEZIA_OVERRIDE_OUTPUT_BUS).then(|| self.output_bus.to_core()),
            looping: has(NEZIA_OVERRIDE_LOOP).then_some(self.looping != 0),
            priority: has(NEZIA_OVERRIDE_PRIORITY).then_some(self.priority),
            spatial: has(NEZIA_OVERRIDE_SPATIAL).then(|| SpatialOverride {
                enabled: self.spatial != 0,
                model: self.model.to_core(),
                min_distance: self.min_distance,
                max_distance: self.max_distance,
                rolloff: self.rolloff,
            }),
            doppler_level: has(NEZIA_OVERRIDE_DOPPLER).then_some(self.doppler_level),
            curve: has(NEZIA_OVERRIDE_CURVE).then(|| self.curve.to_core()),
        }
    }
}

/// エミッターの Source Override を置き換える。以後このエミッターで鳴らす音
/// (`nezia_sound_play`) に効く。鳴っている音は変わらない。
/// エミッター・出力バス・カーブが無効なら `InvalidHandle`。
///
/// # 安全性
/// `o` は有効な `NeziaEmitterOverride` を指すこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_emitter_set_override(
    engine: *mut NeziaEngine,
    emitter: NeziaEmitterId,
    o: *const NeziaEmitterOverride,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        // SAFETY: 呼出側契約により o は NULL か有効な構造体を指す。
        let Some(o) = (unsafe { o.as_ref() }) else {
            return NeziaResult::NullPointer;
        };
        if engine
            .inner
            .set_emitter_override(emitter.to_core(), &o.to_core())
        {
            NeziaResult::Ok
        } else {
            NeziaResult::InvalidHandle
        }
    })
}

// `NeziaEmitterTransform` と `core::EmitterTransform` は両方 `#[repr(C)]` で同じバイト並び
// (`{ index, generation: u32, position, velocity, forward: [f32; 3] }`)。一括更新で
// FFI から受け取った配列を変換コピーなしで core に渡すため、レイアウト一致を保証する。
const _: () = {
    use core::mem::{align_of, size_of};
    assert!(size_of::<NeziaEmitterTransform>() == size_of::<EmitterTransform>());
    assert!(align_of::<NeziaEmitterTransform>() == align_of::<EmitterTransform>());
    assert!(size_of::<NeziaEmitterTransform>() == 44);
};

/// グローバルエミッター (位置を持たない音のためのエミッター) を返す。`engine` が NULL なら INVALID。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_engine_global_emitter(engine: *const NeziaEngine) -> NeziaEmitterId {
    guard_value(NeziaEmitterId::INVALID, || {
        let Some(engine) = (unsafe { engine.as_ref() }) else {
            return NeziaEmitterId::INVALID;
        };
        NeziaEmitterId::from_core(engine.inner.global_emitter())
    })
}

/// エミッターを生成する。上限なら INVALID (`index == u32::MAX`)。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_emitter_create(engine: *mut NeziaEngine) -> NeziaEmitterId {
    guard_value(NeziaEmitterId::INVALID, || {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaEmitterId::INVALID;
        };
        engine
            .inner
            .create_emitter()
            .map(NeziaEmitterId::from_core)
            .unwrap_or(NeziaEmitterId::INVALID)
    })
}

/// エミッターを破棄する。`stop != 0` なら鳴っている音を止め、`0` なら最後まで鳴らす。
/// スロットはボイスがすべて終わってから再利用される。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_emitter_destroy(
    engine: *mut NeziaEngine,
    emitter: NeziaEmitterId,
    stop: u8,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if engine.inner.destroy_emitter(emitter.to_core(), stop != 0) {
            NeziaResult::Ok
        } else {
            NeziaResult::InvalidHandle
        }
    })
}

/// エミッターの操作を 1 つ行い、結果を `NeziaResult` にする (無効なエミッターは `InvalidHandle`)。
fn emitter_op(
    engine: *mut NeziaEngine,
    emitter: NeziaEmitterId,
    op: impl FnOnce(&mut nezia_core::SoundEngine, nezia_core::EmitterId) -> bool,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if op(&mut engine.inner, emitter.to_core()) {
            NeziaResult::Ok
        } else {
            NeziaResult::InvalidHandle
        }
    })
}

/// エミッターで鳴っている音をすべて `fade_seconds` かけて止め、そのエミッターで呼ばれた
/// 未実行の遅延付きアクションを捨てる。この呼び出しより後に鳴らした音は止めない
/// (同じフレームで停止 → 再生と呼べば鳴り直す)。コマンドキューを使わないので満杯で失敗しない。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_emitter_stop(
    engine: *mut NeziaEngine,
    emitter: NeziaEmitterId,
    fade_seconds: f32,
) -> NeziaResult {
    emitter_op(engine, emitter, |e, id| e.stop_emitter(id, fade_seconds))
}

/// エミッターを一時停止する。以後このエミッターで鳴らす音も一時停止した状態で始まる。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_emitter_pause(
    engine: *mut NeziaEngine,
    emitter: NeziaEmitterId,
) -> NeziaResult {
    emitter_op(engine, emitter, |e, id| e.pause_emitter(id))
}

/// エミッターの一時停止を解く。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_emitter_resume(
    engine: *mut NeziaEngine,
    emitter: NeziaEmitterId,
) -> NeziaResult {
    emitter_op(engine, emitter, |e, id| e.resume_emitter(id))
}

/// 位置・速度・向きをまとめて更新する (毎フレーム想定)。無効な ID の要素は無視する。
///
/// # 安全性
/// `transforms_ptr` は `transforms_len` 要素分の有効領域を指すこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_emitter_batch_set_transforms(
    engine: *mut NeziaEngine,
    transforms_ptr: *const NeziaEmitterTransform,
    transforms_len: usize,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if transforms_len == 0 {
            return NeziaResult::Ok;
        }
        if transforms_ptr.is_null() {
            return NeziaResult::NullPointer;
        }
        // SAFETY: 呼出側契約により transforms_len 要素分の有効領域。レイアウト一致は
        // 上の const アサーションで保証しているので、ゼロコピーで読み替えてよい。
        let transforms: &[EmitterTransform] = unsafe {
            slice::from_raw_parts(transforms_ptr.cast::<EmitterTransform>(), transforms_len)
        };
        engine.inner.batch_set_emitter_transforms(transforms);
        NeziaResult::Ok
    })
}

/// エミッター単位の音量倍率 (そのエミッターのすべてのボイスに掛かる)。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_emitter_set_gain(
    engine: *mut NeziaEngine,
    emitter: NeziaEmitterId,
    gain: f32,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if engine.inner.set_emitter_gain(emitter.to_core(), gain) {
            NeziaResult::Ok
        } else {
            NeziaResult::InvalidHandle
        }
    })
}

/// エミッター単位のピッチ倍率 (そのエミッターのすべてのボイスに掛かる)。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_emitter_set_pitch(
    engine: *mut NeziaEngine,
    emitter: NeziaEmitterId,
    pitch: f32,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if engine.inner.set_emitter_pitch(emitter.to_core(), pitch) {
            NeziaResult::Ok
        } else {
            NeziaResult::InvalidHandle
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn override_mask_selects_fields() {
        let o = NeziaEmitterOverride {
            mask: NEZIA_OVERRIDE_LOOP | NEZIA_OVERRIDE_SPATIAL,
            looping: 1,
            priority: 7,
            spatial: 0,
            output_bus: NeziaEntityId {
                index: 1,
                generation: 0,
            },
            model: NeziaAttenuationModel::Linear,
            min_distance: 2.0,
            max_distance: 9.0,
            rolloff: 1.0,
            doppler_level: 0.5,
            curve: NeziaAttenuationCurveId {
                index: u32::MAX,
                generation: 0,
            },
        };
        let c = o.to_core();
        assert_eq!(c.looping, Some(true));
        assert_eq!(
            c.spatial.map(|s| (s.enabled, s.max_distance)),
            Some((false, 9.0))
        );
        assert!(c.output_bus.is_none() && c.priority.is_none());
        assert!(c.doppler_level.is_none() && c.curve.is_none());
        let none = NeziaEmitterOverride { mask: 0, ..o }.to_core();
        assert_eq!(none, EmitterOverride::default());
    }
}
