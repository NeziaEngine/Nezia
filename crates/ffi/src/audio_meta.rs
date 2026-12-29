//! オーディオメタデータの先読みと、インポート時の圧縮。
//!
//! `SoundEngine` インスタンス無しで呼べる、Editor / Importer 向けの API。

use std::slice;

use crate::panic::guard_result;
use crate::types::{NeziaAudioMetadata, NeziaBytes, NeziaResult, adpcm_layer};

/// メモリ上のバイト列からオーディオメタデータのみを取得する（フルデコードしない）。
///
/// `NeziaAudioImporter` が ScriptedImporter で `.wav` 等を読み込む際、
/// sample rate / channels / total frames を取得するために使う。
/// `out_metadata` には成功時にメタデータが書き込まれる。
///
/// # 安全性
/// - `bytes_ptr` は `bytes_len` バイト読める有効な領域を指すこと。
/// - `out_metadata` は `NeziaAudioMetadata` を 1 個書ける有効な領域を指すこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_audio_peek_metadata(
    bytes_ptr: *const u8,
    bytes_len: usize,
    out_metadata: *mut NeziaAudioMetadata,
) -> NeziaResult {
    guard_result(|| {
        if out_metadata.is_null() {
            return NeziaResult::NullPointer;
        }
        if bytes_len == 0 || bytes_ptr.is_null() {
            return NeziaResult::NullPointer;
        }
        // SAFETY: 呼出側契約により bytes_ptr は bytes_len バイトの有効領域。
        let bytes = unsafe { slice::from_raw_parts(bytes_ptr, bytes_len) };
        let meta = match nezia_core::peek_metadata(bytes) {
            Ok(m) => m,
            Err(_) => return NeziaResult::DecodeError,
        };
        // SAFETY: 呼出側契約により out_metadata は書き込み可能。
        unsafe {
            out_metadata.write(NeziaAudioMetadata {
                sample_rate: meta.sample_rate,
                channels: meta.channels,
                _pad: 0,
                total_frames: meta.total_frames,
            });
        }
        NeziaResult::Ok
    })
}

/// エンコード済みのバイト列を、層つき ADPCM (`NZAD`) に圧縮する。
///
/// 結果は `nezia_buffer_load_from_memory` にそのまま渡せる。入力が `NZAD` なら、`max_layer`
/// (`NEZIA_ADPCM_LAYER_*`) より上の層を取り除く。デコードできない入力と 9 チャンネル以上は
/// `DecodeError`、未知の層は `InvalidArgument`。
/// 成功したら `out_bytes` を、使い終わった後に `nezia_bytes_free` へ渡すこと。
///
/// # 安全性
/// - `bytes_ptr` は `bytes_len` バイト読める有効な領域を指すこと。
/// - `out_bytes` は `NeziaBytes` を 1 個書ける有効な領域を指すこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_audio_encode_adpcm(
    bytes_ptr: *const u8,
    bytes_len: usize,
    max_layer: u32,
    out_bytes: *mut NeziaBytes,
) -> NeziaResult {
    guard_result(|| {
        if out_bytes.is_null() || bytes_len == 0 || bytes_ptr.is_null() {
            return NeziaResult::NullPointer;
        }
        let Some(layer) = adpcm_layer(max_layer) else {
            return NeziaResult::InvalidArgument;
        };
        // SAFETY: 呼出側契約により bytes_ptr は bytes_len バイトの有効領域。
        let bytes = unsafe { slice::from_raw_parts(bytes_ptr, bytes_len) };
        let Ok(encoded) = nezia_core::encode_adpcm(bytes, layer) else {
            return NeziaResult::DecodeError;
        };
        let encoded = Box::leak(encoded.into_boxed_slice());
        // SAFETY: 呼出側契約により out_bytes は書き込み可能。
        unsafe {
            out_bytes.write(NeziaBytes {
                ptr: encoded.as_mut_ptr(),
                len: encoded.len(),
            });
        }
        NeziaResult::Ok
    })
}

/// NEZIA が確保したバイト列を解放する。`ptr` が NULL なら何もしない。
///
/// # 安全性
/// `bytes` は NEZIA の関数が書き込んだ値のままで、まだ解放していないこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_bytes_free(bytes: NeziaBytes) {
    if bytes.ptr.is_null() {
        return;
    }
    // SAFETY: 呼出側契約により、`Box<[u8]>` を `Box::leak` した領域そのもの。
    drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(bytes.ptr, bytes.len)) });
}
