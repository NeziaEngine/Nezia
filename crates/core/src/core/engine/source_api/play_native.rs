//! FFI 用 alloc-free Native コールバック版 play API。
//!
//! コールバックは `Box<dyn FnOnce>` を作らず、関数ポインタと `user_data` を
//! ボイスのスロットに直接書き込む。FFI 越しに頻繁に発音されるシーン（ヒット音多用 等）で
//! ヒープアロケーションが発生しない。

use std::ffi::c_void;

use crate::buffer_pool::BufferId;
use crate::command::SpawnSpatialInit;
use crate::entity::EntityId;

use super::super::SoundEngine;
use super::super::callback_registry::CallbackKind;
use super::{NativeFinishFn, VoiceSpawn};

impl SoundEngine {
    /// マスターバスに C 関数コールバック付きで再生する（FFI 用、**alloc なし**）。
    ///
    /// # Safety
    /// `f` / `user_data` は `poll_notifications()` で発火 (または破棄) されるまで有効である必要がある。
    #[must_use]
    pub unsafe fn play_with_callback_native(
        &mut self,
        buffer: BufferId,
        vol: f32,
        pitch: f32,
        looping: bool,
        f: NativeFinishFn,
        user_data: *mut c_void,
    ) -> bool {
        let Some(index) = self.buffer_pool.resolve(buffer) else {
            return false;
        };
        self.spawn_voice(
            VoiceSpawn::new(index, vol, pitch, 0, looping),
            CallbackKind::native(f, user_data),
        )
        .is_some()
    }

    /// 指定バスに C 関数コールバック付きで再生する（FFI 用、**alloc なし**）。
    ///
    /// # Safety
    /// `f` / `user_data` は `poll_notifications()` で発火 (または破棄) されるまで有効である必要がある。
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn play_to_bus_with_callback_native(
        &mut self,
        buffer: BufferId,
        vol: f32,
        pitch: f32,
        bus: EntityId,
        looping: bool,
        f: NativeFinishFn,
        user_data: *mut c_void,
    ) -> bool {
        let Some(index) = self.buffer_pool.resolve(buffer) else {
            return false;
        };
        let Some(output_bus_dense) = self.bus_routing.resolve_dense(bus) else {
            return false;
        };
        self.spawn_voice(
            VoiceSpawn::new(index, vol, pitch, output_bus_dense, looping),
            CallbackKind::native(f, user_data),
        )
        .is_some()
    }

    /// 制御ハンドル付き + C 関数コールバック付きで再生する（FFI 用、**alloc なし**）。
    ///
    /// `priority` / `spatial_init` は spawn 時の一括初期化に使う
    /// (詳細は `SoundEngine::play_with_handle` の doc 参照)。
    ///
    /// # Safety
    /// `f` / `user_data` は `poll_notifications()` で発火 (または破棄) されるまで有効である必要がある。
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn play_with_handle_and_callback_native(
        &mut self,
        buffer: BufferId,
        vol: f32,
        pitch: f32,
        bus: EntityId,
        looping: bool,
        priority: u8,
        spatial_init: SpawnSpatialInit,
        f: NativeFinishFn,
        user_data: *mut c_void,
    ) -> Option<EntityId> {
        let index = self.buffer_pool.resolve(buffer)?;
        let output_bus_dense = self.bus_routing.resolve_dense(bus)?;
        self.spawn_voice(
            VoiceSpawn {
                priority,
                spatial_init,
                ..VoiceSpawn::new(index, vol, pitch, output_bus_dense, looping)
            },
            CallbackKind::native(f, user_data),
        )
    }
}
