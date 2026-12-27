//! Sound Dictionary (名前 → Event / サウンドオブジェクト)。設計は `docs/design/core/dictionary.md`。
//!
//! 名前は論理 ID (FNV-1a 32bit、ASCII は小文字にそろえる) で渡す。ハッシュは呼び出し側の言語で
//! 計算する (文字列を境界で渡さない)。共通のテストベクタは `testdata/logical_id_vectors.tsv`。

use core::slice;

use nezia_core::{EventId, LogicalId, NamedObject, RegisterNamesError, SoundId};

use crate::engine::NeziaEngine;
use crate::panic::{guard_result, guard_value};
use crate::types::{NeziaEmitterId, NeziaPlayingId, NeziaResult};

/// 名前が指す対象の種類 (`NeziaNameEntry::kind`)。
pub const NEZIA_NAMED_EVENT: u32 = 0;
pub const NEZIA_NAMED_SOUND: u32 = 1;

/// 名前 1 件。`index` / `generation` は `kind` に応じて `NeziaEventId` / `NeziaSoundId` の値。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeziaNameEntry {
    /// 論理 ID (名前のハッシュ)。
    pub name: u32,
    pub kind: u32,
    pub index: u32,
    pub generation: u32,
}

impl NeziaNameEntry {
    fn to_core(self) -> Option<(LogicalId, NamedObject)> {
        let (index, generation) = (self.index, self.generation);
        let object = match self.kind {
            NEZIA_NAMED_EVENT => NamedObject::Event(EventId { index, generation }),
            NEZIA_NAMED_SOUND => NamedObject::Sound(SoundId { index, generation }),
            _ => return None,
        };
        Some((LogicalId(self.name), object))
    }
}

/// 名前をまとめて登録する。アセットの読み込み単位で 1 回呼ぶこと。1 件でも失敗すれば何も登録しない。
///
/// - 名前の重複・ハッシュの衝突、`kind` が不正: `InvalidArgument`
/// - 対象が登録されていない: `InvalidHandle`
///
/// どちらの場合も、原因の論理 ID を `out_failed` に書く (NULL なら書かない)。
/// 対象の登録を解除すると名前も使えなくなり、別の対象に付け直せる。
///
/// # 安全性
/// `entries` は `count` 要素分の有効領域 (`count = 0` なら NULL 可)、`out_failed` は NULL か
/// 書き込み可能な領域を指すこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_names_register(
    engine: *mut NeziaEngine,
    entries: *const NeziaNameEntry,
    count: usize,
    out_failed: *mut u32,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if count == 0 {
            return NeziaResult::Ok;
        }
        if entries.is_null() {
            return NeziaResult::NullPointer;
        }
        let fail = |name: u32, result| {
            // SAFETY: 呼出側契約により NULL か書き込み可能な領域。
            if let Some(out) = unsafe { out_failed.as_mut() } {
                *out = name;
            }
            result
        };
        // SAFETY: 呼出側契約により count 要素分の有効領域。
        let entries = unsafe { slice::from_raw_parts(entries, count) };
        let mut names = Vec::with_capacity(count);
        for e in entries {
            match e.to_core() {
                Some(n) => names.push(n),
                None => return fail(e.name, NeziaResult::InvalidArgument),
            }
        }
        match engine.inner.register_names(&names) {
            Ok(()) => NeziaResult::Ok,
            Err(RegisterNamesError::Conflict(id)) => fail(id.0, NeziaResult::InvalidArgument),
            Err(RegisterNamesError::InvalidTarget(id)) => fail(id.0, NeziaResult::InvalidHandle),
        }
    })
}

/// 名前 (論理 ID) で呼ぶ。Event ならその Event を、サウンドならその再生を行い、Playing を返す。
///
/// 名前が登録されていなければ、その Playing に `EVENT_FAILED` (`reason = 1`) が届き、続けて
/// `EVENT_ENDED` で終わる。エミッターが無効、または Playing の上限なら `INVALID`。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_event_post_by_name(
    engine: *mut NeziaEngine,
    name: u32,
    emitter: NeziaEmitterId,
) -> NeziaPlayingId {
    guard_value(NeziaPlayingId::INVALID, || {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaPlayingId::INVALID;
        };
        engine
            .inner
            .post_event_by_name(LogicalId(name), emitter.to_core())
            .map(NeziaPlayingId::from_core)
            .unwrap_or(NeziaPlayingId::INVALID)
    })
}
