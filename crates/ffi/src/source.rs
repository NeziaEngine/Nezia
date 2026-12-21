//! 鳴っているボイス (Source) の制御・空間パラメータ・バッチ更新。発音は `nezia_sound_play`。

use std::slice;

use crate::engine::NeziaEngine;
use crate::panic::{guard_result, guard_value};
use crate::types::{NeziaAttenuationModel, NeziaEntityId, NeziaResult};

const _: () = {
    use core::mem::{align_of, size_of};

    // `NeziaEntityId` と `core::EntityId` のレイアウト一致を保証する。
    // batch query API（`nezia_source_batch_is_alive` 等）が `&[NeziaEntityId]` を
    // `&[core::EntityId]` にゼロコピー cast するために必要。
    assert!(
        size_of::<NeziaEntityId>() == size_of::<nezia_core::EntityId>(),
        "NeziaEntityId と core::EntityId のサイズが一致しない"
    );
    assert!(
        align_of::<NeziaEntityId>() == align_of::<nezia_core::EntityId>(),
        "NeziaEntityId と core::EntityId のアラインが一致しない"
    );
    assert!(size_of::<NeziaEntityId>() == 8);
};

/// 既存ソースのループフラグを動的に変更する。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_source_set_loop(
    engine: *mut NeziaEngine,
    source: NeziaEntityId,
    looping: u8,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if engine.inner.set_source_loop(source.to_core(), looping != 0) {
            NeziaResult::Ok
        } else {
            NeziaResult::QueueFull
        }
    })
}

/// Voice Virtualization 用優先度を設定する (Wwise / CRI ADX2 互換)。
///
/// 0..255、**高いほど高優先**。既定 128 (中央値)。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_source_set_priority(
    engine: *mut NeziaEngine,
    source: NeziaEntityId,
    priority: u8,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if engine.inner.set_source_priority(source.to_core(), priority) {
            NeziaResult::Ok
        } else {
            NeziaResult::QueueFull
        }
    })
}

/// ソースが現在 SourceWorld に存在するか確認する。
///
/// 1 = 存在、0 = 不在 / generation 不一致 / NULL ポインタ。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_source_is_alive(
    engine: *mut NeziaEngine,
    source: NeziaEntityId,
) -> u8 {
    guard_value(0, || {
        let Some(engine) = (unsafe { engine.as_ref() }) else {
            return 0;
        };
        engine.inner.is_source_alive(source.to_core()) as u8
    })
}

/// 複数ソースの生存を一括判定する。
///
/// `out_alive_ptr[i]` には `ids_ptr[i]` が現在の最新スナップショットに存在し
/// generation も一致する場合 `1`、それ以外は `0` が書き込まれる。
/// 内部は単発 `nezia_source_is_alive` 呼び出しの繰り返しを 1 回の P/Invoke に
/// 集約しつつ、メインスレッド側のスキャンも 1 ループで処理する（FFI 越境の
/// オーバーヘッドが N 倍 → 1 倍）。
///
/// # 安全性
/// - `ids_ptr` は `len` 要素分の有効領域を指すこと。
/// - `out_alive_ptr` は `len` 要素分の書き込み可能領域を指すこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_source_batch_is_alive(
    engine: *mut NeziaEngine,
    ids_ptr: *const NeziaEntityId,
    len: usize,
    out_alive_ptr: *mut u8,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_ref() }) else {
            return NeziaResult::NullPointer;
        };
        if len == 0 {
            return NeziaResult::Ok;
        }
        if ids_ptr.is_null() || out_alive_ptr.is_null() {
            return NeziaResult::NullPointer;
        }
        // SAFETY: 呼出側契約 + NeziaEntityId と core::EntityId の repr(C) レイアウト一致。
        let ids: &[nezia_core::EntityId] =
            unsafe { slice::from_raw_parts(ids_ptr.cast::<nezia_core::EntityId>(), len) };
        let out: &mut [u8] = unsafe { slice::from_raw_parts_mut(out_alive_ptr, len) };
        engine.inner.batch_is_source_alive(ids, out);
        NeziaResult::Ok
    })
}

/// 現在のソース再生位置（フレーム単位）を取得する。
///
/// 取得タイミングはサウンドスレッドからスナップショットされた共有状態に依存し、
/// 厳密には数ミリ秒の遅延がある。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_source_get_position(
    engine: *mut NeziaEngine,
    source: NeziaEntityId,
    out_frames: *mut f32,
) -> NeziaResult {
    guard_result(|| {
        if out_frames.is_null() {
            return NeziaResult::NullPointer;
        }
        let Some(engine) = (unsafe { engine.as_ref() }) else {
            return NeziaResult::NullPointer;
        };
        match engine.inner.source_position(source.to_core()) {
            Some(frames) => {
                // SAFETY: out_frames は呼出側契約により書き込み可能。
                unsafe { out_frames.write(frames) };
                NeziaResult::Ok
            }
            None => NeziaResult::InvalidHandle,
        }
    })
}

/// 複数ソースの再生位置を一括取得する。
///
/// alive でないソースは `out_positions_ptr[i] = NaN` / `out_alive_ptr[i] = 0`。
/// `out_alive_ptr` を不要なら NULL を渡してもよい（その場合 alive 判定は
/// `out_positions_ptr[i]` が NaN かで代替できる）。
///
/// # 安全性
/// - `ids_ptr` は `len` 要素分の有効領域を指すこと。
/// - `out_positions_ptr` は `len` 要素分の書き込み可能領域を指すこと。
/// - `out_alive_ptr` は NULL か、`len` 要素分の書き込み可能領域を指すこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_source_batch_get_positions(
    engine: *mut NeziaEngine,
    ids_ptr: *const NeziaEntityId,
    len: usize,
    out_positions_ptr: *mut f32,
    out_alive_ptr: *mut u8,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_ref() }) else {
            return NeziaResult::NullPointer;
        };
        if len == 0 {
            return NeziaResult::Ok;
        }
        if ids_ptr.is_null() || out_positions_ptr.is_null() {
            return NeziaResult::NullPointer;
        }
        // SAFETY: 呼出側契約 + NeziaEntityId と core::EntityId の repr(C) レイアウト一致。
        let ids: &[nezia_core::EntityId] =
            unsafe { slice::from_raw_parts(ids_ptr.cast::<nezia_core::EntityId>(), len) };
        let out_pos: &mut [f32] = unsafe { slice::from_raw_parts_mut(out_positions_ptr, len) };
        // out_alive は NULL 許容。
        let mut empty: [u8; 0] = [];
        let out_alive: &mut [u8] = if out_alive_ptr.is_null() {
            &mut empty
        } else {
            unsafe { slice::from_raw_parts_mut(out_alive_ptr, len) }
        };
        engine.inner.batch_source_positions(ids, out_pos, out_alive);
        NeziaResult::Ok
    })
}

/// ソースの距離減衰パラメータを設定する（初期化・変更時のみ）。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_source_set_spatial_params(
    engine: *mut NeziaEngine,
    source: NeziaEntityId,
    model: NeziaAttenuationModel,
    min_distance: f32,
    max_distance: f32,
    rolloff: f32,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if engine.inner.set_source_spatial_params(
            source.to_core(),
            model.to_core(),
            min_distance,
            max_distance,
            rolloff,
        ) {
            NeziaResult::Ok
        } else {
            NeziaResult::QueueFull
        }
    })
}

/// ソースの空間演算を有効化・無効化する。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_source_set_spatial_enabled(
    engine: *mut NeziaEngine,
    source: NeziaEntityId,
    enabled: u8,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if engine
            .inner
            .set_source_spatial_enabled(source.to_core(), enabled != 0)
        {
            NeziaResult::Ok
        } else {
            NeziaResult::QueueFull
        }
    })
}

// ── ライブソース制御 ──

/// 既存ソースの音量を設定する（spawn 後の動的変更）。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_source_set_volume(
    engine: *mut NeziaEngine,
    source: NeziaEntityId,
    volume: f32,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if engine.inner.set_source_volume(source.to_core(), volume) {
            NeziaResult::Ok
        } else {
            NeziaResult::QueueFull
        }
    })
}

/// 既存ソースのピッチを設定する。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_source_set_pitch(
    engine: *mut NeziaEngine,
    source: NeziaEntityId,
    pitch: f32,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if engine.inner.set_source_pitch(source.to_core(), pitch) {
            NeziaResult::Ok
        } else {
            NeziaResult::QueueFull
        }
    })
}

/// ソースの再生位置（フレーム単位）をシークする。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_source_seek(
    engine: *mut NeziaEngine,
    source: NeziaEntityId,
    frame_offset: f32,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if engine.inner.seek_source(source.to_core(), frame_offset) {
            NeziaResult::Ok
        } else {
            NeziaResult::QueueFull
        }
    })
}

/// ソースを一時停止する。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_source_pause(
    engine: *mut NeziaEngine,
    source: NeziaEntityId,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if engine.inner.pause_source(source.to_core()) {
            NeziaResult::Ok
        } else {
            NeziaResult::QueueFull
        }
    })
}

/// 一時停止中のソースを再開する。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_source_resume(
    engine: *mut NeziaEngine,
    source: NeziaEntityId,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if engine.inner.resume_source(source.to_core()) {
            NeziaResult::Ok
        } else {
            NeziaResult::QueueFull
        }
    })
}

/// ソースを停止する（次の audio callback で despawn）。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_source_stop(
    engine: *mut NeziaEngine,
    source: NeziaEntityId,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if engine.inner.stop_source(source.to_core()) {
            NeziaResult::Ok
        } else {
            NeziaResult::QueueFull
        }
    })
}

/// 複数ソースを一括停止する（ステージ終端などの bulk stop 用）。
///
/// `nezia_source_stop` を N 回呼ぶと SPSC コマンドリングが詰まりやすい
/// (容量 128) ため、`ids` を 1 コマンドあたり最大 `STOP_SOURCE_BATCH_MAX` (= 32) に
/// 詰めて送る。例: 256 voice → 8 コマンドに圧縮。
///
/// `out_processed` には実際に enqueue された ID 件数が書き込まれる
/// (NULL 可)。`out_processed < ids_len` のときはリング満杯で残りが送れて
/// いないため、呼び出し側は次フレームに残りを再送するか
/// `nezia_engine_stop_all` の利用を検討する。
///
/// 戻り値:
/// - `Ok`        : `ids_len` 件すべて enqueue 成功
/// - `QueueFull` : 一部または全件が enqueue できなかった
/// - `NullPointer`: `engine` が null、または `ids_len > 0` で `ids_ptr` が null
///
/// # 安全性
/// `ids_ptr` は `ids_len` 要素分の有効領域を指すこと。
/// `out_processed` は NULL または有効な書き込み可能領域を指すこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_source_stop_many(
    engine: *mut NeziaEngine,
    ids_ptr: *const NeziaEntityId,
    ids_len: usize,
    out_processed: *mut usize,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            if !out_processed.is_null() {
                // SAFETY: 呼出側契約により書き込み可能。
                unsafe { *out_processed = 0 };
            }
            return NeziaResult::NullPointer;
        };
        if ids_len == 0 {
            if !out_processed.is_null() {
                // SAFETY: 呼出側契約により書き込み可能。
                unsafe { *out_processed = 0 };
            }
            return NeziaResult::Ok;
        }
        if ids_ptr.is_null() {
            if !out_processed.is_null() {
                // SAFETY: 呼出側契約により書き込み可能。
                unsafe { *out_processed = 0 };
            }
            return NeziaResult::NullPointer;
        }
        // SAFETY:
        // - `ids_ptr` は呼出側契約により `ids_len` 要素分の有効領域。
        // - `NeziaEntityId` と `core::EntityId` は上の const アサーションで
        //   レイアウト一致を保証しているため、要素ごとの再解釈はトリビアルに安全。
        let ids: &[nezia_core::EntityId] =
            unsafe { slice::from_raw_parts(ids_ptr.cast::<nezia_core::EntityId>(), ids_len) };
        let processed = engine.inner.stop_source_many(ids);
        if !out_processed.is_null() {
            // SAFETY: 呼出側契約により書き込み可能。
            unsafe { *out_processed = processed };
        }
        if processed == ids_len {
            NeziaResult::Ok
        } else {
            NeziaResult::QueueFull
        }
    })
}
