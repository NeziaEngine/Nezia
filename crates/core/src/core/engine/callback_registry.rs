//! 再生終了コールバックの登録テーブル (ボイスのスロット index で引く)。
//!
//! ボイスのスロットはメインスレッドの `SourceSlotAllocator` が発行し、ボイスが終わって
//! `poll_notifications()` で回収されるまで再利用されない。そのため、コールバックは
//! **ボイスのスロット index をそのまま添字** にした固定長配列に置ける (トークンも
//! 世代管理も不要)。終了理由が `Finished` なら呼び、それ以外 (停止・StopAll・失敗) は
//! 呼ばずに破棄する。
//!
//! 0.3.x の Event 層 (event.md) でコールバックの振り分けは統合層へ移り、この表は
//! Playing 単位に置き換わる予定。

use std::ffi::c_void;

/// 1 スロットの中身。
pub(in crate::core) enum CallbackKind {
    /// 未使用。
    Empty,
    /// FFI 経由の関数ポインタ + 不透明 user data（alloc 不要）。
    Native {
        f: unsafe extern "C" fn(*mut c_void),
        /// `*mut c_void` を `Send` 安全に保つため `usize` で保持し、呼び出し直前に復元。
        /// 呼出側が「コールバック発火時まで `user_data` を有効に保つ」契約を守る前提。
        user_data: usize,
    },
    /// Rust API 経由の任意 closure（`dyn FnOnce` 仕様で `Box` は不可避）。
    Rust(Box<dyn FnOnce() + Send>),
}

impl CallbackKind {
    pub(in crate::core) fn native(
        f: unsafe extern "C" fn(*mut c_void),
        user_data: *mut c_void,
    ) -> Self {
        Self::Native {
            f,
            user_data: user_data as usize,
        }
    }

    /// コールバックを呼ぶ (Empty なら何もしない)。
    pub(in crate::core) fn invoke(self) {
        match self {
            CallbackKind::Native { f, user_data } => {
                // SAFETY: 呼出側契約により f / user_data は発火時まで有効。
                unsafe { f(user_data as *mut c_void) };
            }
            CallbackKind::Rust(closure) => closure(),
            CallbackKind::Empty => {}
        }
    }
}

pub(in crate::core) struct CallbackRegistry {
    slots: Vec<CallbackKind>,
}

impl CallbackRegistry {
    pub(super) fn with_capacity(max_sources: usize) -> Self {
        let mut slots = Vec::with_capacity(max_sources);
        slots.resize_with(max_sources, || CallbackKind::Empty);
        Self { slots }
    }

    /// 内部 `Vec` の確保ヒープ実バイト数 (`memory_stats` walker 用)。
    /// `Box<dyn FnOnce>` 個別の確保サイズは追跡不能なので、スロット分のみ計上する。
    pub(crate) fn memory_bytes(&self) -> usize {
        crate::memory::vec_cap_bytes(&self.slots)
    }

    /// ボイスのスロットにコールバックを置く (既存の中身は破棄)。
    pub(super) fn set(&mut self, slot: u32, kind: CallbackKind) {
        if let Some(s) = self.slots.get_mut(slot as usize) {
            *s = kind;
        }
    }

    /// ボイスのスロットからコールバックを取り出す (スロットは Empty になる)。
    pub(super) fn take(&mut self, slot: u32) -> CallbackKind {
        self.slots
            .get_mut(slot as usize)
            .map(|s| std::mem::replace(s, CallbackKind::Empty))
            .unwrap_or(CallbackKind::Empty)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn set_take_roundtrip() {
        let mut r = CallbackRegistry::with_capacity(4);
        let hits = Arc::new(AtomicU32::new(0));
        let h = Arc::clone(&hits);
        r.set(
            2,
            CallbackKind::Rust(Box::new(move || {
                h.fetch_add(1, Ordering::Relaxed);
            })),
        );
        r.take(2).invoke();
        r.take(2).invoke(); // 2 回目は Empty
        assert_eq!(hits.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn out_of_range_is_noop() {
        let mut r = CallbackRegistry::with_capacity(1);
        r.set(5, CallbackKind::Empty);
        assert!(matches!(r.take(5), CallbackKind::Empty));
    }
}
