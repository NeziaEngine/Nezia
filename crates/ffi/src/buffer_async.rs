//! 非同期ロード。結果は通知 `BUFFER_LOADED` / `LOAD_FAILED` で届く。
//!
//! 設計は `docs/design/core/async-load.md`。

use std::path::PathBuf;
use std::slice;

use nezia_core::{LoadId, LoadSource, Notification};

use crate::buffer::load_options;
use crate::engine::NeziaEngine;
use crate::panic::{guard_result, guard_value};
use crate::types::{NeziaLoadOptions, NeziaNotification, NeziaResult};

/// 呼出側が貸している配列。
struct Borrowed<T> {
    ptr: *const T,
    len: usize,
}

// SAFETY: 読むだけで、結果の通知が届くまで領域が有効で書き換えられないことを、呼出側が保証する。
unsafe impl<T: Sync> Send for Borrowed<T> {}
// SAFETY: 同上。
unsafe impl<T: Sync> Sync for Borrowed<T> {}

impl<T> AsRef<[T]> for Borrowed<T> {
    fn as_ref(&self) -> &[T] {
        // SAFETY: 呼出側契約により `ptr` は `len` 要素の有効領域 (NULL と 0 は作る前に弾く)。
        unsafe { slice::from_raw_parts(self.ptr, self.len) }
    }
}

/// ロードを始める。失敗なら 0。
///
/// # Safety
/// `engine` は NULL か有効なエンジン、`options` は NULL か有効な `NeziaLoadOptions` を指すこと。
unsafe fn start(
    engine: *mut NeziaEngine,
    source: LoadSource,
    options: *const NeziaLoadOptions,
) -> u32 {
    // SAFETY: 呼出側契約による。
    let (Some(engine), Some(options)) =
        (unsafe { engine.as_mut() }, unsafe { load_options(options) })
    else {
        return 0;
    };
    engine
        .inner
        .load_async(source, options)
        .map_or(0, |id| id.0)
}

/// オーディオファイルを非同期にロードする。戻り値はロードの ID (0 なら始められなかった)。
///
/// 0 以外なら、結果が通知 `BUFFER_LOADED` か `LOAD_FAILED` で必ず 1 回届く。パスはコピーする。
///
/// # 安全性
/// `nezia_buffer_load_ex` と同じ。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_buffer_load_async(
    engine: *mut NeziaEngine,
    path_ptr: *const u8,
    path_len: usize,
    options: *const NeziaLoadOptions,
) -> u32 {
    guard_value(0, || {
        if path_ptr.is_null() {
            return 0;
        }
        // SAFETY: 呼出側契約により path_ptr は path_len バイトの有効領域。
        let bytes = unsafe { slice::from_raw_parts(path_ptr, path_len) };
        let Ok(path) = std::str::from_utf8(bytes) else {
            return 0;
        };
        // SAFETY: 呼出側契約による。
        unsafe { start(engine, LoadSource::File(PathBuf::from(path)), options) }
    })
}

/// メモリ上のエンコード済みバイト列 (`NZAD` を含む) を非同期にロードする。戻り値は
/// `nezia_buffer_load_async` と同じ。
///
/// # 安全性
/// バイト列はコピーしない。`bytes_ptr` の `bytes_len` バイトは、このロードの結果の通知が届くか、
/// `nezia_load_wait` が結果を返すか、`nezia_engine_free` から戻るまで、解放も書き換えもしないこと。
/// 戻り値が 0 なら、すぐに解放してよい。`options` は NULL か有効な領域を指すこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_buffer_load_from_memory_async(
    engine: *mut NeziaEngine,
    bytes_ptr: *const u8,
    bytes_len: usize,
    options: *const NeziaLoadOptions,
) -> u32 {
    guard_value(0, || {
        if bytes_ptr.is_null() || bytes_len == 0 {
            return 0;
        }
        let bytes = Borrowed {
            ptr: bytes_ptr,
            len: bytes_len,
        };
        // SAFETY: 呼出側契約による。
        unsafe { start(engine, LoadSource::Bytes(Box::new(bytes)), options) }
    })
}

/// デコード済みの、インターリーブの f32 PCM を非同期にロードする。戻り値は
/// `nezia_buffer_load_async` と同じ。
///
/// # 安全性
/// `nezia_buffer_load_from_memory_async` と同じ (`samples_len` は要素数で、`channels` の倍数)。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_buffer_load_from_pcm_async(
    engine: *mut NeziaEngine,
    samples_ptr: *const f32,
    samples_len: usize,
    channels: u16,
    sample_rate: u32,
    options: *const NeziaLoadOptions,
) -> u32 {
    guard_value(0, || {
        if samples_ptr.is_null() || samples_len == 0 || channels == 0 || sample_rate == 0 {
            return 0;
        }
        let samples = Borrowed {
            ptr: samples_ptr,
            len: samples_len,
        };
        let source = LoadSource::Pcm {
            samples: Box::new(samples),
            channels,
            sample_rate,
        };
        // SAFETY: 呼出側契約による。
        unsafe { start(engine, source, options) }
    })
}

/// 非同期ロードが終わるまで待ち、結果を `out` に書く (中身は、このロードの通知と同じ)。
/// ロード中の音をすぐ鳴らすときに使う。
///
/// 順番待ちなら、ほかのロードを待たずにこの場でロードする。待った場合も、通知は後から届く。
/// ロードに失敗していても戻り値は `Ok` で、`out` の `kind` が `LOAD_FAILED` になる。
/// 結果の通知を受け取った後や、知らない ID なら `InvalidHandle`。
///
/// # 安全性
/// `out` は書き込み可能な `NeziaNotification` を指すこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_load_wait(
    engine: *mut NeziaEngine,
    load: u32,
    out: *mut NeziaNotification,
) -> NeziaResult {
    guard_result(|| {
        // SAFETY: 呼出側契約による。
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if out.is_null() {
            return NeziaResult::NullPointer;
        }
        // 配列に入りきらず、まだ渡していない通知の中にあるかもしれない。
        let pending = engine
            .pending
            .iter()
            .find(|n| n.is_load_result() && n.c == load)
            .copied();
        let load = LoadId(load);
        let result = pending.or_else(|| {
            let n = match engine.inner.wait_load(load)? {
                Ok(buffer) => Notification::BufferLoaded { load, buffer },
                Err(reason) => Notification::LoadFailed { load, reason },
            };
            Some(NeziaNotification::from_core(n))
        });
        let Some(result) = result else {
            return NeziaResult::InvalidHandle;
        };
        // SAFETY: 呼出側契約により `out` は書き込み可能。
        unsafe { out.write(result) };
        NeziaResult::Ok
    })
}

/// 非同期ロードをやめる。もう終わっているか、知らない ID なら `InvalidHandle`。
///
/// `Ok` でも、入れ違いで終わって `BUFFER_LOADED` が届くことがある (要らなければ
/// `nezia_buffer_unload` する)。元データは、結果の通知が届くまで解放しないこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_load_cancel(engine: *mut NeziaEngine, load: u32) -> NeziaResult {
    guard_result(|| {
        // SAFETY: 呼出側契約による。
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if engine.inner.cancel_load(LoadId(load)) {
            NeziaResult::Ok
        } else {
            NeziaResult::InvalidHandle
        }
    })
}
