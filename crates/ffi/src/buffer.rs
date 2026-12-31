//! オーディオバッファのロード・アンロード。

use std::slice;

use nezia_core::LoadOptions;

use crate::engine::NeziaEngine;
use crate::panic::{guard_buffer, guard_result};
use crate::types::{NeziaBufferId, NeziaLoadOptions, NeziaResult};

/// 既定のロードの設定を書き込む。
///
/// # 安全性
/// `out` は `NeziaLoadOptions` を 1 個書ける有効な領域を指すこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_load_options_default(out: *mut NeziaLoadOptions) -> NeziaResult {
    guard_result(|| {
        if out.is_null() {
            return NeziaResult::NullPointer;
        }
        // SAFETY: 呼出側契約により out は書き込み可能。
        unsafe { out.write(NeziaLoadOptions::from_core(LoadOptions::default())) };
        NeziaResult::Ok
    })
}

/// NULL なら既定の設定。未知の値があれば `None`。
///
/// # Safety
/// `options` は NULL か、有効な `NeziaLoadOptions` を指すこと。
pub(crate) unsafe fn load_options(options: *const NeziaLoadOptions) -> Option<LoadOptions> {
    // SAFETY: 呼出側契約による。
    match unsafe { options.as_ref() } {
        Some(o) => o.to_core(),
        None => Some(LoadOptions::default()),
    }
}

/// オーディオファイルを既定の設定でロードしてハンドルを返す。失敗時は `INVALID` を返す。
///
/// # 安全性
/// `nezia_buffer_load_ex` と同じ。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_buffer_load(
    engine: *mut NeziaEngine,
    path_ptr: *const u8,
    path_len: usize,
) -> NeziaBufferId {
    // SAFETY: 呼出側契約による。
    unsafe { nezia_buffer_load_ex(engine, path_ptr, path_len, std::ptr::null()) }
}

/// オーディオファイルをロードしてハンドルを返す。失敗時は `INVALID` を返す。
///
/// # 引数
/// - `path_ptr` / `path_len`: UTF-8 のファイルパス。NUL 終端は不要。
/// - `options`: NULL なら既定の設定。未知の値があれば失敗する。
///
/// # 安全性
/// `path_ptr` は `path_len` バイト読める有効な領域を、`options` は NULL か有効な領域を指すこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_buffer_load_ex(
    engine: *mut NeziaEngine,
    path_ptr: *const u8,
    path_len: usize,
    options: *const NeziaLoadOptions,
) -> NeziaBufferId {
    guard_buffer(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaBufferId::INVALID;
        };
        // SAFETY: 呼出側契約による。
        let Some(options) = (unsafe { load_options(options) }) else {
            return NeziaBufferId::INVALID;
        };
        if path_ptr.is_null() {
            return NeziaBufferId::INVALID;
        }
        // SAFETY: 呼出側契約により path_ptr は path_len バイトの有効領域。
        let bytes = unsafe { slice::from_raw_parts(path_ptr, path_len) };
        let Ok(path) = std::str::from_utf8(bytes) else {
            return NeziaBufferId::INVALID;
        };
        match engine.inner.load_with(path, options) {
            Ok(id) => NeziaBufferId::from_core(id),
            Err(_) => NeziaBufferId::INVALID,
        }
    })
}

/// メモリ上のエンコード済みバイト列を、既定の設定でロードする。失敗時は INVALID。
///
/// # 安全性
/// `nezia_buffer_load_from_memory_ex` と同じ。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_buffer_load_from_memory(
    engine: *mut NeziaEngine,
    bytes_ptr: *const u8,
    bytes_len: usize,
) -> NeziaBufferId {
    // SAFETY: 呼出側契約による。
    unsafe { nezia_buffer_load_from_memory_ex(engine, bytes_ptr, bytes_len, std::ptr::null()) }
}

/// メモリ上のエンコード済みバイト列からロードする。失敗時は INVALID。
///
/// 統合層からの主要ロード経路。`NeziaAudioClip` のデータや Addressables /
/// `UnityWebRequest` で取得した byte 配列をそのまま渡す。フォーマットは symphonia が
/// マジックバイトから自動判別する。圧縮済みの `NZAD` も渡せる。
/// `options` が NULL なら既定の設定。未知の値があれば失敗する。
///
/// # 安全性
/// `bytes_ptr` は `bytes_len` バイト読める有効な領域を、`options` は NULL か有効な領域を指すこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_buffer_load_from_memory_ex(
    engine: *mut NeziaEngine,
    bytes_ptr: *const u8,
    bytes_len: usize,
    options: *const NeziaLoadOptions,
) -> NeziaBufferId {
    guard_buffer(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaBufferId::INVALID;
        };
        // SAFETY: 呼出側契約による。
        let Some(options) = (unsafe { load_options(options) }) else {
            return NeziaBufferId::INVALID;
        };
        if bytes_len == 0 || bytes_ptr.is_null() {
            return NeziaBufferId::INVALID;
        }
        // SAFETY: 呼出側契約により bytes_ptr は bytes_len バイトの有効領域。
        let bytes = unsafe { slice::from_raw_parts(bytes_ptr, bytes_len) };
        match engine.inner.load_from_memory_with(bytes, options) {
            Ok(id) => NeziaBufferId::from_core(id),
            Err(_) => NeziaBufferId::INVALID,
        }
    })
}

/// 既にデコード済みの PCM サンプル列を、既定の設定でロードする。失敗時は INVALID。
///
/// # 安全性
/// `nezia_buffer_load_from_pcm_ex` と同じ。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_buffer_load_from_pcm(
    engine: *mut NeziaEngine,
    samples_ptr: *const f32,
    samples_len: usize,
    channels: u16,
    sample_rate: u32,
) -> NeziaBufferId {
    // SAFETY: 呼出側契約による。
    unsafe {
        nezia_buffer_load_from_pcm_ex(
            engine,
            samples_ptr,
            samples_len,
            channels,
            sample_rate,
            std::ptr::null(),
        )
    }
}

/// 既にデコード済みの PCM サンプル列からロードする。失敗時は INVALID。
///
/// Unity 標準 `AudioClip.GetData()` 結果を渡す移行期間用ブリッジ。
/// `samples_ptr` はインターリーブ形式の f32 PCM（ステレオなら `[L0, R0, L1, R1, ...]`）。
/// `options` が NULL なら既定の設定。未知の値があれば失敗する。
///
/// # 安全性
/// `samples_ptr` は `samples_len` 要素分の有効領域を、`options` は NULL か有効な領域を指すこと。
/// `samples_len` は `channels` の倍数であること（呼出側責任）。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_buffer_load_from_pcm_ex(
    engine: *mut NeziaEngine,
    samples_ptr: *const f32,
    samples_len: usize,
    channels: u16,
    sample_rate: u32,
    options: *const NeziaLoadOptions,
) -> NeziaBufferId {
    guard_buffer(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaBufferId::INVALID;
        };
        // SAFETY: 呼出側契約による。
        let Some(options) = (unsafe { load_options(options) }) else {
            return NeziaBufferId::INVALID;
        };
        if channels == 0 || sample_rate == 0 {
            return NeziaBufferId::INVALID;
        }
        let samples = if samples_len == 0 {
            &[]
        } else if samples_ptr.is_null() {
            return NeziaBufferId::INVALID;
        } else {
            // SAFETY: 呼出側契約により samples_ptr は samples_len 要素分の有効領域。
            // 呼出側の配列を直接読んで i16 に量子化する (f32 の中間コピーを作らない)。
            unsafe { slice::from_raw_parts(samples_ptr, samples_len) }
        };
        NeziaBufferId::from_core(engine.inner.load_from_pcm_with(
            samples,
            channels,
            sample_rate,
            options,
        ))
    })
}

/// バッファをアンロードする。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_buffer_unload(
    engine: *mut NeziaEngine,
    buffer: NeziaBufferId,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if engine.inner.unload(buffer.to_core()) {
            NeziaResult::Ok
        } else {
            NeziaResult::InvalidHandle
        }
    })
}
