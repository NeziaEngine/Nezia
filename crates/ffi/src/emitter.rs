//! エミッター (音を出す主体) の生成・破棄・姿勢更新。設計は `docs/design/core/emitter.md`。

use core::slice;

use crate::engine::NeziaEngine;
use crate::panic::{guard_result, guard_value};
use crate::types::{NeziaEmitterId, NeziaEmitterTransform, NeziaResult};
use nezia_core::EmitterTransform;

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
