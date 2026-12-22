//! Playing (`nezia_sound_play` / `nezia_event_post` 1 回分の再生) の制御・空間パラメータ・
//! 状態の取得。ゲームはボイスを直接扱わず、Playing に対して指定する (その Playing の
//! ボイスすべてに効く。`nezia_sound_play` の Playing はボイスが 1 つ)。
//!
//! 戻り値の決まり (制御系):
//! - `Ok`: 送れた
//! - `InvalidHandle`: Playing が終わっている (ID が古い)
//! - `QueueFull`: コマンドキューが満杯で送れなかった
//! - `NullPointer`: `engine` が NULL

use std::slice;

use crate::engine::NeziaEngine;
use crate::panic::{guard_result, guard_value};
use crate::types::{NeziaAttenuationModel, NeziaPlayingId, NeziaResult};

const _: () = {
    use core::mem::{align_of, size_of};
    // batch API が `&[NeziaPlayingId]` を `&[core::PlayingId]` にゼロコピーで読み替えるため。
    assert!(size_of::<NeziaPlayingId>() == size_of::<nezia_core::PlayingId>());
    assert!(align_of::<NeziaPlayingId>() == align_of::<nezia_core::PlayingId>());
    assert!(size_of::<NeziaPlayingId>() == 8);
};

/// Playing への操作を 1 つ行い、結果を `NeziaResult` にする。
pub(crate) fn playing_op(
    engine: *mut NeziaEngine,
    playing: NeziaPlayingId,
    op: impl FnOnce(&mut nezia_core::SoundEngine, nezia_core::PlayingId) -> bool,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        let p = playing.to_core();
        if !engine.inner.is_playing_alive(p) {
            return NeziaResult::InvalidHandle;
        }
        if op(&mut engine.inner, p) {
            NeziaResult::Ok
        } else {
            NeziaResult::QueueFull
        }
    })
}

/// Playing を止める。`fade_seconds` かけてフェードアウトし、まだ実行していない遅延付きの
/// アクションを捨てる (0 で即時)。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_playing_stop(
    engine: *mut NeziaEngine,
    playing: NeziaPlayingId,
    fade_seconds: f32,
) -> NeziaResult {
    playing_op(engine, playing, |e, p| e.stop_playing(p, fade_seconds))
}

/// Playing がまだ終わっていなければ 1 (ボイスも遅延付きのアクションも残っていない Playing は、
/// `nezia_engine_poll_notifications` で `EVENT_ENDED` を出した時点で 0 になる)。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_playing_is_alive(
    engine: *mut NeziaEngine,
    playing: NeziaPlayingId,
) -> u8 {
    guard_value(0, || {
        let Some(engine) = (unsafe { engine.as_ref() }) else {
            return 0;
        };
        u8::from(engine.inner.is_playing_alive(playing.to_core()))
    })
}

/// 複数の Playing の生存を一括判定する (`out_alive_ptr[i]` に 1 / 0)。
///
/// # 安全性
/// `ids_ptr` / `out_alive_ptr` は `len` 要素分の有効領域を指すこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_playing_batch_is_alive(
    engine: *mut NeziaEngine,
    ids_ptr: *const NeziaPlayingId,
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
        // SAFETY: 呼出側契約 + NeziaPlayingId と core::PlayingId の repr(C) レイアウト一致。
        let ids = unsafe { slice::from_raw_parts(ids_ptr.cast::<nezia_core::PlayingId>(), len) };
        let out = unsafe { slice::from_raw_parts_mut(out_alive_ptr, len) };
        engine.inner.batch_is_playing_alive(ids, out);
        NeziaResult::Ok
    })
}

/// Playing の再生位置 (バッファのフレーム単位、最初のボイス) を取得する。
/// `nezia_engine_poll_notifications` で取り込んだ状態を返すので、数ミリ秒遅れる。
/// 再生直後でまだ取り込まれていない、または終わっていれば `InvalidHandle`。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_playing_get_position(
    engine: *mut NeziaEngine,
    playing: NeziaPlayingId,
    out_frames: *mut f32,
) -> NeziaResult {
    guard_result(|| {
        if out_frames.is_null() {
            return NeziaResult::NullPointer;
        }
        let Some(engine) = (unsafe { engine.as_ref() }) else {
            return NeziaResult::NullPointer;
        };
        match engine.inner.playing_position(playing.to_core()) {
            Some(frames) => {
                // SAFETY: out_frames は呼出側契約により書き込み可能。
                unsafe { out_frames.write(frames) };
                NeziaResult::Ok
            }
            None => NeziaResult::InvalidHandle,
        }
    })
}

/// 複数の Playing の再生位置を一括取得する。取れなければ `out_positions_ptr[i] = NaN` /
/// `out_alive_ptr[i] = 0`。`out_alive_ptr` は NULL でもよい。
///
/// # 安全性
/// `ids_ptr` / `out_positions_ptr` は `len` 要素分、`out_alive_ptr` は NULL か `len` 要素分の
/// 有効領域を指すこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_playing_batch_get_positions(
    engine: *mut NeziaEngine,
    ids_ptr: *const NeziaPlayingId,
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
        // SAFETY: 呼出側契約 + NeziaPlayingId と core::PlayingId の repr(C) レイアウト一致。
        let ids = unsafe { slice::from_raw_parts(ids_ptr.cast::<nezia_core::PlayingId>(), len) };
        let out_pos = unsafe { slice::from_raw_parts_mut(out_positions_ptr, len) };
        let mut empty: [u8; 0] = [];
        let out_alive: &mut [u8] = if out_alive_ptr.is_null() {
            &mut empty
        } else {
            unsafe { slice::from_raw_parts_mut(out_alive_ptr, len) }
        };
        engine
            .inner
            .batch_playing_positions(ids, out_pos, out_alive);
        NeziaResult::Ok
    })
}

/// Playing の距離減衰パラメータを設定する。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_playing_set_spatial_params(
    engine: *mut NeziaEngine,
    playing: NeziaPlayingId,
    model: NeziaAttenuationModel,
    min_distance: f32,
    max_distance: f32,
    rolloff: f32,
) -> NeziaResult {
    playing_op(engine, playing, |e, p| {
        e.set_playing_spatial_params(p, model.to_core(), min_distance, max_distance, rolloff)
    })
}

/// Playing の 3D 処理を有効化・無効化する。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_playing_set_spatial_enabled(
    engine: *mut NeziaEngine,
    playing: NeziaPlayingId,
    enabled: u8,
) -> NeziaResult {
    playing_op(engine, playing, |e, p| {
        e.set_playing_spatial_enabled(p, enabled != 0)
    })
}

/// Playing の Doppler レベル `[0.0, 1.0]` を設定する。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_playing_set_doppler_level(
    engine: *mut NeziaEngine,
    playing: NeziaPlayingId,
    level: f32,
) -> NeziaResult {
    playing_op(engine, playing, |e, p| {
        e.set_playing_doppler_level(p, level)
    })
}

/// Playing の音量を設定する (Clip の音量を含めた最終値)。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_playing_set_volume(
    engine: *mut NeziaEngine,
    playing: NeziaPlayingId,
    volume: f32,
) -> NeziaResult {
    playing_op(engine, playing, |e, p| e.set_playing_volume(p, volume))
}

/// Playing のピッチを設定する (Clip のピッチを含めた最終値)。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_playing_set_pitch(
    engine: *mut NeziaEngine,
    playing: NeziaPlayingId,
    pitch: f32,
) -> NeziaResult {
    playing_op(engine, playing, |e, p| e.set_playing_pitch(p, pitch))
}

/// Playing のループを切り替える。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_playing_set_loop(
    engine: *mut NeziaEngine,
    playing: NeziaPlayingId,
    looping: u8,
) -> NeziaResult {
    playing_op(engine, playing, |e, p| e.set_playing_loop(p, looping != 0))
}

/// Voice Virtualization 用の優先度を設定する (0..255、**高いほど優先**、既定 128)。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_playing_set_priority(
    engine: *mut NeziaEngine,
    playing: NeziaPlayingId,
    priority: u8,
) -> NeziaResult {
    playing_op(engine, playing, |e, p| e.set_playing_priority(p, priority))
}

/// Playing の再生位置を移す (バッファのフレーム単位)。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_playing_seek(
    engine: *mut NeziaEngine,
    playing: NeziaPlayingId,
    frame_offset: f32,
) -> NeziaResult {
    playing_op(engine, playing, |e, p| e.seek_playing(p, frame_offset))
}

/// Playing を一時停止する。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_playing_pause(
    engine: *mut NeziaEngine,
    playing: NeziaPlayingId,
) -> NeziaResult {
    playing_op(engine, playing, |e, p| e.pause_playing(p))
}

/// 一時停止中の Playing を再開する。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_playing_resume(
    engine: *mut NeziaEngine,
    playing: NeziaPlayingId,
) -> NeziaResult {
    playing_op(engine, playing, |e, p| e.resume_playing(p))
}

/// 複数の Playing を一括で止める (ステージ終端などの一括停止用)。
///
/// `nezia_playing_stop` を N 回呼ぶとコマンドリング (容量 128) が詰まりやすいため、
/// 1 コマンドに最大 64 件まとめて送る。`out_processed` (NULL 可) には処理した件数
/// (終わっていた Playing も数える) を書く。`ids_len` 未満なら残りはリング満杯で送れていない。
///
/// 戻り値: 全件処理で `Ok`、一部でも送れなければ `QueueFull`、`engine` が NULL /
/// `ids_len > 0` で `ids_ptr` が NULL なら `NullPointer`。
///
/// # 安全性
/// `ids_ptr` は `ids_len` 要素分、`out_processed` は NULL か書き込み可能な領域を指すこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_playing_stop_many(
    engine: *mut NeziaEngine,
    ids_ptr: *const NeziaPlayingId,
    ids_len: usize,
    fade_seconds: f32,
    out_processed: *mut usize,
) -> NeziaResult {
    guard_result(|| {
        let write = |n: usize| {
            if !out_processed.is_null() {
                // SAFETY: 呼出側契約により書き込み可能。
                unsafe { *out_processed = n };
            }
        };
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            write(0);
            return NeziaResult::NullPointer;
        };
        if ids_len == 0 {
            write(0);
            return NeziaResult::Ok;
        }
        if ids_ptr.is_null() {
            write(0);
            return NeziaResult::NullPointer;
        }
        // SAFETY: 呼出側契約 + NeziaPlayingId と core::PlayingId の repr(C) レイアウト一致。
        let ids =
            unsafe { slice::from_raw_parts(ids_ptr.cast::<nezia_core::PlayingId>(), ids_len) };
        let processed = engine.inner.stop_playing_many(ids, fade_seconds);
        write(processed);
        if processed == ids_len {
            NeziaResult::Ok
        } else {
            NeziaResult::QueueFull
        }
    })
}
