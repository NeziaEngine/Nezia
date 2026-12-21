//! ボイス (1 回の発音) の公開 API。
//!
//! 発音は `play_sound` (`sound_object_api`) だけが行う。ここには発音の共通部分 (`spawn_with`) と、
//! 鳴っているボイスのライブ制御 ([`control`]: stop_all / set_source_* / seek / pause / resume /
//! stop / set_source_loop / set_source_priority) を置く。

mod control;

use std::ffi::c_void;

use crate::command::Command;
use crate::entity::EntityId;

use super::SoundEngine;
use super::callback_registry::CallbackKind;

impl SoundEngine {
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
/// `play_sound_native` で受け取る型。`extern "C"` のため
/// クロージャキャプチャはできず、`user_data` を経由して呼出側のコンテキストを伝える。
pub type NativeFinishFn = unsafe extern "C" fn(user_data: *mut c_void);
