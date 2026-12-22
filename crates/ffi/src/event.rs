//! Event (アクションのリスト) の登録と呼び出し。設計は `docs/design/core/event.md`。
//!
//! アクションは 1 つの平らな構造体 [`NeziaEventAction`] で渡す (`kind` で種類を選び、
//! 使わないフィールドは無視される)。

use core::slice;

use nezia_core::{ActionScope, EventAction, EventId};

use crate::engine::NeziaEngine;
use crate::panic::{guard_result, guard_value};
use crate::snapshot::NeziaSnapshotId;
use crate::sound_object::NeziaSoundId;
use crate::types::{NeziaEmitterId, NeziaPlayingId, NeziaResult};

/// Event のハンドル (`core::EventId` の ABI ミラー)。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeziaEventId {
    pub index: u32,
    pub generation: u32,
}

impl NeziaEventId {
    pub(crate) const INVALID: Self = Self {
        index: u32::MAX,
        generation: 0,
    };

    fn from_core(id: EventId) -> Self {
        Self {
            index: id.index,
            generation: id.generation,
        }
    }

    fn to_core(self) -> EventId {
        EventId {
            index: self.index,
            generation: self.generation,
        }
    }
}

/// アクションの種類 (`NeziaEventAction::kind`)。
pub const NEZIA_EVENT_ACTION_PLAY: u8 = 0;
pub const NEZIA_EVENT_ACTION_STOP: u8 = 1;
pub const NEZIA_EVENT_ACTION_PAUSE: u8 = 2;
pub const NEZIA_EVENT_ACTION_RESUME: u8 = 3;
pub const NEZIA_EVENT_ACTION_SEEK: u8 = 4;
pub const NEZIA_EVENT_ACTION_APPLY_SNAPSHOT: u8 = 5;
pub const NEZIA_EVENT_ACTION_NOTIFY: u8 = 6;
pub const NEZIA_EVENT_ACTION_POST_EVENT: u8 = 7;

/// `Stop` / `Pause` / `Resume` の範囲 (`NeziaEventAction::scope`)。
pub const NEZIA_ACTION_SCOPE_EMITTER: u8 = 0;
pub const NEZIA_ACTION_SCOPE_GLOBAL: u8 = 1;

/// Event のアクション 1 件 (`core::EventAction` の平らな ABI 表現)。
///
/// | kind | 使うフィールド |
/// |---|---|
/// | `PLAY` | `sound`, `delay` |
/// | `STOP` | `has_sound` + `sound`, `scope`, `fade`, `delay` |
/// | `PAUSE` / `RESUME` | `has_sound` + `sound`, `scope`, `delay` |
/// | `SEEK` | `sound`, `position` (秒), `delay` |
/// | `APPLY_SNAPSHOT` | `snapshot`, `fade`, `delay` |
/// | `NOTIFY` | `tag`, `delay` |
/// | `POST_EVENT` | `event`, `delay` |
///
/// `has_sound = 0` の `STOP` / `PAUSE` / `RESUME` は範囲内のすべてのボイスが対象。
/// 秒の値 (`delay` / `fade` / `position`) は 0 以上の有限値。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NeziaEventAction {
    pub kind: u8,
    pub scope: u8,
    pub has_sound: u8,
    pub _pad: u8,
    pub tag: u32,
    pub sound: NeziaSoundId,
    pub snapshot: NeziaSnapshotId,
    pub event: NeziaEventId,
    pub delay: f32,
    pub fade: f32,
    pub position: f32,
}

impl NeziaEventAction {
    /// core のアクションに直す。`kind` / `scope` が不正なら `None`。
    fn to_core(self) -> Option<EventAction> {
        let scope = match self.scope {
            NEZIA_ACTION_SCOPE_EMITTER => ActionScope::Emitter,
            NEZIA_ACTION_SCOPE_GLOBAL => ActionScope::Global,
            _ => return None,
        };
        let sound = self.sound.to_core();
        let opt_sound = (self.has_sound != 0).then_some(sound);
        let delay = self.delay;
        Some(match self.kind {
            NEZIA_EVENT_ACTION_PLAY => EventAction::Play { sound, delay },
            NEZIA_EVENT_ACTION_STOP => EventAction::Stop {
                sound: opt_sound,
                scope,
                fade: self.fade,
                delay,
            },
            NEZIA_EVENT_ACTION_PAUSE => EventAction::Pause {
                sound: opt_sound,
                scope,
                delay,
            },
            NEZIA_EVENT_ACTION_RESUME => EventAction::Resume {
                sound: opt_sound,
                scope,
                delay,
            },
            NEZIA_EVENT_ACTION_SEEK => EventAction::Seek {
                sound,
                position: self.position,
                delay,
            },
            NEZIA_EVENT_ACTION_APPLY_SNAPSHOT => EventAction::ApplySnapshot {
                snapshot: self.snapshot.to_core(),
                fade: self.fade,
                delay,
            },
            NEZIA_EVENT_ACTION_NOTIFY => EventAction::Notify {
                tag: self.tag,
                delay,
            },
            NEZIA_EVENT_ACTION_POST_EVENT => EventAction::PostEvent {
                event: self.event.to_core(),
                delay,
            },
            _ => return None,
        })
    }
}

/// Event を登録する。参照するサウンド・Snapshot・`POST_EVENT` の Event は先に登録しておくこと。
/// 不正な種類・範囲・秒の値、未登録の参照、入れ子が 4 段を超える場合は `INVALID`。
///
/// # 安全性
/// `actions` は `len` 要素分の有効領域を指すこと (`len = 0` なら NULL でもよい)。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_event_register(
    engine: *mut NeziaEngine,
    actions: *const NeziaEventAction,
    len: usize,
) -> NeziaEventId {
    guard_value(NeziaEventId::INVALID, || {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaEventId::INVALID;
        };
        let src: &[NeziaEventAction] = if len == 0 {
            &[]
        } else if actions.is_null() {
            return NeziaEventId::INVALID;
        } else {
            // SAFETY: 呼出側契約により len 要素分の有効領域。
            unsafe { slice::from_raw_parts(actions, len) }
        };
        let Some(core_actions) = src.iter().map(|a| a.to_core()).collect::<Option<Vec<_>>>() else {
            return NeziaEventId::INVALID;
        };
        engine
            .inner
            .register_event(&core_actions)
            .map(NeziaEventId::from_core)
            .unwrap_or(NeziaEventId::INVALID)
    })
}

/// Event の登録を解除する。実行中の Playing には影響しない。登録されていなければ `InvalidHandle`。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_event_unregister(
    engine: *mut NeziaEngine,
    event: NeziaEventId,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if engine.inner.unregister_event(event.to_core()) {
            NeziaResult::Ok
        } else {
            NeziaResult::InvalidHandle
        }
    })
}

/// エミッター上で Event を呼び、Playing のハンドルを返す (捨ててよい)。
/// 遅延は呼んだ時点の DSP 時刻から数える。エミッター・Event が無効、または Playing の上限なら `INVALID`。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_event_post(
    engine: *mut NeziaEngine,
    event: NeziaEventId,
    emitter: NeziaEmitterId,
) -> NeziaPlayingId {
    guard_value(NeziaPlayingId::INVALID, || {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaPlayingId::INVALID;
        };
        engine
            .inner
            .post_event(event.to_core(), emitter.to_core())
            .map(NeziaPlayingId::from_core)
            .unwrap_or(NeziaPlayingId::INVALID)
    })
}
