//! Source 関連の公開 API。play 系統別にサブモジュールへ分割。
//!
//! - [`play`] — 基本 Rust API: play / play_with_callback / play_to_bus(_with_callback) /
//!   play_with_handle(_and_callback) (Rust クロージャ版、Box 経由)
//! - [`play_native`] — FFI 用 alloc-free 版: `*_with_callback_native` 3 種
//!   (関数ポインタ + user_data を固定スロット書き込み)
//! - [`play_scheduled`] — 予約再生 (Phase 3-4 PlayScheduled): `_in(seconds)` /
//!   `_at_frame(u64)` 形式の各バリエーション
//! - [`control`] — ライブ制御: stop_all / set_source_* / seek / pause / resume /
//!   stop / set_source_loop / set_source_priority

mod control;
mod play;
mod play_native;
mod play_scheduled;

use std::ffi::c_void;

use crate::command::{Command, SpawnSpatialInit};
use crate::entity::EntityId;

use super::SoundEngine;
use super::callback_registry::CallbackKind;

/// 1 ボイスを発音するためのパラメータ (バッファ・バスは解決済み)。
pub(in crate::core::engine) struct VoiceSpawn {
    pub audio_buffer_index: u32,
    pub vol: f32,
    pub pitch: f32,
    pub output_bus_dense: u32,
    pub looping: bool,
    pub start_dsp_frame: u64,
    pub priority: u8,
    pub spatial_init: SpawnSpatialInit,
    /// ボイスが属するエミッターのスロット (既定はグローバル)。呼び出し側で生存確認済みのこと。
    pub emitter_slot: u32,
}

impl VoiceSpawn {
    /// 2D・即時・優先度 128 の既定値で作る。
    pub(in crate::core::engine) fn new(
        audio_buffer_index: u32,
        vol: f32,
        pitch: f32,
        output_bus_dense: u32,
        looping: bool,
    ) -> Self {
        Self {
            audio_buffer_index,
            vol,
            pitch,
            output_bus_dense,
            looping,
            start_dsp_frame: 0,
            priority: 128,
            spatial_init: SpawnSpatialInit::NONE,
            emitter_slot: crate::emitter::GLOBAL_EMITTER_SLOT,
        }
    }
}

impl SoundEngine {
    /// すべての再生 API の共通本体。ボイスのスロットを発行し、ライブパラメータを
    /// priming し、コールバックをスロットに置いてから `SpawnSource` を送る。
    ///
    /// スロット上限 (`max_sources`) なら `dropped_play_calls` を数えて `None`。
    /// コマンド送信に失敗した場合はスロットとコールバックを巻き戻して `None`。
    pub(in crate::core::engine) fn spawn_voice(
        &mut self,
        v: VoiceSpawn,
        callback: CallbackKind,
    ) -> Option<EntityId> {
        self.spawn_with(v.vol, v.pitch, v.spatial_init.enabled, callback, |id| {
            Command::SpawnSource {
                id,
                audio_buffer_index: v.audio_buffer_index,
                vol: v.vol,
                pitch: v.pitch,
                output_bus_dense: v.output_bus_dense,
                looping: v.looping,
                start_dsp_frame: v.start_dsp_frame,
                priority: v.priority,
                spatial_init: v.spatial_init,
                emitter_slot: v.emitter_slot,
            }
        })
    }

    /// 発音の共通部分: ボイスのスロットを発行し、ライブパラメータを priming し、
    /// コールバックをスロットに置いてから `make(id)` のコマンドを送る。
    /// スロット上限なら `dropped_play_calls` を数えて `None`、送信失敗なら巻き戻して `None`。
    pub(in crate::core::engine) fn spawn_with(
        &mut self,
        vol: f32,
        pitch: f32,
        spatial: bool,
        callback: CallbackKind,
        make: impl FnOnce(EntityId) -> Command,
    ) -> Option<EntityId> {
        let Some(id) = self.source_slots.alloc() else {
            self.metrics
                .dropped_play_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return None;
        };
        // ライブパラメータスロットを priming（古い値・古い generation を上書き）。
        // audio thread は毎コールバックこの値を読むので、最終的な音量・ピッチを書く。
        self.live_params.prime(id, vol, pitch);
        if spatial {
            self.live_params.store_spatial_enabled(id, true);
        }
        self.callbacks.set(id.index, callback);
        if !self.try_send_command(make(id)) {
            let _ = self.callbacks.take(id.index);
            self.source_slots.free(id);
            return None;
        }
        Some(id)
    }
}

/// FFI 用の C 関数ポインタコールバック型。
///
/// `play_*_with_callback_native` 系で受け取る型。`extern "C"` のため
/// クロージャキャプチャはできず、`user_data` を経由して呼出側のコンテキストを伝える。
pub type NativeFinishFn = unsafe extern "C" fn(user_data: *mut c_void);
