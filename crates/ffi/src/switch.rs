//! Switch Group と Switch Container。設計は `docs/design/core/container.md`。

use core::slice;

use nezia_core::{SoundId, SwitchGroupId};

use crate::engine::NeziaEngine;
use crate::panic::{guard_result, guard_value};
use crate::sound_object::NeziaSoundId;
use crate::types::{NeziaEmitterId, NeziaResult};

/// Switch Group のハンドル (`core::SwitchGroupId` の ABI ミラー)。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeziaSwitchGroupId {
    pub index: u32,
    pub generation: u32,
}

impl NeziaSwitchGroupId {
    const INVALID: Self = Self {
        index: u32::MAX,
        generation: 0,
    };

    fn to_core(self) -> SwitchGroupId {
        SwitchGroupId {
            index: self.index,
            generation: self.generation,
        }
    }
}

/// Switch Container の 1 件: `value` のときに `sound` を鳴らす。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeziaSwitchCase {
    pub sound: NeziaSoundId,
    pub value: u16,
    pub _pad: u16,
}

fn ok_or_invalid(ok: bool) -> NeziaResult {
    if ok {
        NeziaResult::Ok
    } else {
        NeziaResult::InvalidHandle
    }
}

/// Switch Group を登録する。`value` は全体の値の初期値。失敗時は INVALID。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_switch_group_register(
    engine: *mut NeziaEngine,
    value: u16,
) -> NeziaSwitchGroupId {
    guard_value(NeziaSwitchGroupId::INVALID, || {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaSwitchGroupId::INVALID;
        };
        engine
            .inner
            .register_switch_group(value)
            .map(|id| NeziaSwitchGroupId {
                index: id.index,
                generation: id.generation,
            })
            .unwrap_or(NeziaSwitchGroupId::INVALID)
    })
}

/// Switch Group の登録を解除する。この Group を使う Switch Container は既定の子を鳴らす。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_switch_group_unregister(
    engine: *mut NeziaEngine,
    group: NeziaSwitchGroupId,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        ok_or_invalid(engine.inner.unregister_switch_group(group.to_core()))
    })
}

/// Switch Group の全体の値を変える。この後に呼んだ再生から新しい値を使う。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_switch_set(
    engine: *mut NeziaEngine,
    group: NeziaSwitchGroupId,
    value: u16,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        ok_or_invalid(engine.inner.set_switch(group.to_core(), value))
    })
}

/// Switch Group の値を、このエミッターだけ上書きする (エミッターを破棄すると消える)。
/// 上書きは 1 エミッターにつき 4 件まで。エミッター・Group が無効、または上限なら `InvalidHandle`。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_emitter_set_switch(
    engine: *mut NeziaEngine,
    emitter: NeziaEmitterId,
    group: NeziaSwitchGroupId,
    value: u16,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        ok_or_invalid(
            engine
                .inner
                .set_emitter_switch(emitter.to_core(), group.to_core(), value),
        )
    })
}

/// エミッターの上書きを外し、全体の値に戻す。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_emitter_clear_switch(
    engine: *mut NeziaEngine,
    emitter: NeziaEmitterId,
    group: NeziaSwitchGroupId,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        ok_or_invalid(
            engine
                .inner
                .clear_emitter_switch(emitter.to_core(), group.to_core()),
        )
    })
}

/// Switch Container を登録する。どの値にも当てはまらなければ `default_sound` を鳴らす
/// (`has_default = 0` なら何も鳴らさない)。子はすべて登録済みであること。
/// Group・子が無効、値が重複、子が 1 つも無い場合は INVALID。
///
/// # 安全性
/// `cases` は `count` 要素分の有効領域を指すこと (`count = 0` なら NULL 可)。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_sound_register_switch(
    engine: *mut NeziaEngine,
    group: NeziaSwitchGroupId,
    cases: *const NeziaSwitchCase,
    count: usize,
    default_sound: NeziaSoundId,
    has_default: u8,
) -> NeziaSoundId {
    guard_value(NeziaSoundId::INVALID, || {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaSoundId::INVALID;
        };
        let src: &[NeziaSwitchCase] = if count == 0 {
            &[]
        } else if cases.is_null() {
            return NeziaSoundId::INVALID;
        } else {
            // SAFETY: 呼出側契約により count 要素分の有効領域。
            unsafe { slice::from_raw_parts(cases, count) }
        };
        let cases: Vec<(u16, SoundId)> = src.iter().map(|c| (c.value, c.sound.to_core())).collect();
        let default = (has_default != 0).then(|| default_sound.to_core());
        engine
            .inner
            .register_switch(group.to_core(), &cases, default)
            .map(NeziaSoundId::from_core)
            .unwrap_or(NeziaSoundId::INVALID)
    })
}
