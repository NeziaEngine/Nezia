//! サウンドスレッドの処理中に、メモリの確保・解放をしていないことの検査 (テストだけ)。
//!
//! 単体テストの `AudioThread::process` はすべてこの検査を通る。確保・解放があれば、その場所を
//! 示して panic する。

use std::alloc::{GlobalAlloc, Layout, System};
use std::backtrace::Backtrace;
use std::cell::{Cell, RefCell};
use std::mem::ManuallyDrop;

thread_local! {
    // どちらも const で初期化し、Drop も持たせない。アロケータの中で触っても、スレッドローカルの
    // 初期化や後始末の登録が動かないようにするため。
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    static FOUND: RefCell<ManuallyDrop<Vec<Found>>> =
        const { RefCell::new(ManuallyDrop::new(Vec::new())) };
}

/// 確保・解放 1 件。場所の解析は遅いので、報告するときに行う。
struct Found {
    what: &'static str,
    bytes: usize,
    trace: Backtrace,
}

struct CheckedAllocator;

#[global_allocator]
static ALLOCATOR: CheckedAllocator = CheckedAllocator;

// SAFETY: 確保と解放はすべて `System` にそのまま任せる。
unsafe impl GlobalAlloc for CheckedAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        check("確保", layout.size());
        // SAFETY: 呼び出し側の契約をそのまま引き継ぐ。
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        check("確保", layout.size());
        // SAFETY: 同上。
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        check("再確保", new_size);
        // SAFETY: 同上。
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        check("解放", layout.size());
        // SAFETY: 同上。
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn check(what: &'static str, bytes: usize) {
    // スレッドの終了中は thread_local に触れないことがある。
    if !ACTIVE.try_with(|a| a.replace(false)).unwrap_or(false) {
        return;
    }
    // ここから先の確保は数えない。同じ種類は 1 回だけ記録する。
    FOUND.with_borrow_mut(|found| {
        if found.len() < 64 && !found.iter().any(|f| f.what == what && f.bytes == bytes) {
            let trace = Backtrace::force_capture();
            found.push(Found { what, bytes, trace });
        }
    });
    ACTIVE.set(true);
}

/// バックトレースから、このクレートの行だけを残す。
fn own_frames(trace: &str) -> String {
    let lines: Vec<&str> = trace.lines().map(str::trim).collect();
    lines
        .windows(2)
        .filter(|w| w[1].starts_with("at ") && !w[1].contains("rt_check.rs"))
        .filter(|w| w[1].contains("crates/core/src/") || w[1].starts_with("at ./src/"))
        .take(6)
        .map(|w| format!("    {} {}\n", w[0], w[1]))
        .collect()
}

/// 生きている間、このスレッドの確保・解放を記録し、終わりに 1 件でもあれば panic する。
pub(crate) struct NoAllocGuard;

impl NoAllocGuard {
    pub(crate) fn new() -> Self {
        ACTIVE.set(true);
        Self
    }
}

impl Drop for NoAllocGuard {
    fn drop(&mut self) {
        ACTIVE.set(false);
        let found = FOUND.with_borrow_mut(|f| std::mem::take(&mut **f));
        if found.is_empty() || std::thread::panicking() {
            return;
        }
        let list: String = found
            .iter()
            .map(|f| {
                format!(
                    "{} {} バイト\n{}",
                    f.what,
                    f.bytes,
                    own_frames(&f.trace.to_string())
                )
            })
            .collect();
        panic!("サウンドスレッドの処理中にメモリを確保・解放した:\n{list}");
    }
}
