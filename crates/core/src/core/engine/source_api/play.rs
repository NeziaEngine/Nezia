//! 基本 Source 再生 API (Rust クロージャ版、即時発音)。
//!
//! すべて `spawn_voice` (ボイスのスロットをメインスレッドで発行して `SpawnSource` を送る)
//! を通る。`bool` を返す版は発音の可否だけを返し、ハンドルは返さない。

use crate::buffer_pool::BufferId;
use crate::command::SpawnSpatialInit;
use crate::entity::EntityId;

use super::super::SoundEngine;
use super::super::callback_registry::CallbackKind;
use super::VoiceSpawn;

impl SoundEngine {
    /// ボイスをマスターバスに再生する（fire-and-forget）。
    #[must_use]
    pub fn play(&mut self, buffer: BufferId, vol: f32, pitch: f32, looping: bool) -> bool {
        let Some(index) = self.buffer_pool.resolve(buffer) else {
            return false;
        };
        self.spawn_voice(
            VoiceSpawn::new(index, vol, pitch, 0, looping),
            CallbackKind::Empty,
        )
        .is_some()
    }

    /// ボイスをマスターバスにコールバック付きで再生する。
    ///
    /// 再生が自然終了したとき、次の `poll_notifications()` で `callback` が呼ばれる。
    /// 停止・発音失敗の場合は呼ばれない。
    #[must_use]
    pub fn play_with_callback(
        &mut self,
        buffer: BufferId,
        vol: f32,
        pitch: f32,
        looping: bool,
        callback: impl FnOnce() + Send + 'static,
    ) -> bool {
        let Some(index) = self.buffer_pool.resolve(buffer) else {
            return false;
        };
        self.spawn_voice(
            VoiceSpawn::new(index, vol, pitch, 0, looping),
            CallbackKind::Rust(Box::new(callback)),
        )
        .is_some()
    }

    /// ボイスを指定バスに再生する（fire-and-forget）。
    #[must_use]
    pub fn play_to_bus(
        &mut self,
        buffer: BufferId,
        vol: f32,
        pitch: f32,
        bus: EntityId,
        looping: bool,
    ) -> bool {
        let Some(index) = self.buffer_pool.resolve(buffer) else {
            return false;
        };
        let Some(output_bus_dense) = self.bus_routing.resolve_dense(bus) else {
            return false;
        };
        self.spawn_voice(
            VoiceSpawn::new(index, vol, pitch, output_bus_dense, looping),
            CallbackKind::Empty,
        )
        .is_some()
    }

    /// ボイスを指定バスにコールバック付きで再生する。
    ///
    /// 再生が自然終了したとき、次の `poll_notifications()` で `callback` が呼ばれる。
    #[must_use]
    pub fn play_to_bus_with_callback(
        &mut self,
        buffer: BufferId,
        vol: f32,
        pitch: f32,
        bus: EntityId,
        looping: bool,
        callback: impl FnOnce() + Send + 'static,
    ) -> bool {
        let Some(index) = self.buffer_pool.resolve(buffer) else {
            return false;
        };
        let Some(output_bus_dense) = self.bus_routing.resolve_dense(bus) else {
            return false;
        };
        self.spawn_voice(
            VoiceSpawn::new(index, vol, pitch, output_bus_dense, looping),
            CallbackKind::Rust(Box::new(callback)),
        )
        .is_some()
    }

    /// 再生を開始し、制御用ハンドル（EntityId）を返す。
    ///
    /// Source は 1 回の発音インスタンスを表す。バッファ末尾到達 (`looping=false`) または
    /// `stop_source()` で終わり、その時点で EntityId は無効化される。
    /// 再生し直したい場合は再度この関数を呼んで新しい EntityId を取り直す。
    ///
    /// `priority` は Voice Virtualization 用 (0..=255、高いほど優先、既定 128)。
    /// `spatial_init` で 2D / 3D を選ぶ (2D は `SpawnSpatialInit::NONE`)。
    /// すべての初期化は `Command::SpawnSource` 1 件に同梱して送る。
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn play_with_handle(
        &mut self,
        buffer: BufferId,
        vol: f32,
        pitch: f32,
        bus: EntityId,
        looping: bool,
        priority: u8,
        spatial_init: SpawnSpatialInit,
    ) -> Option<EntityId> {
        let index = self.buffer_pool.resolve(buffer)?;
        let output_bus_dense = self.bus_routing.resolve_dense(bus)?;
        self.spawn_voice(
            VoiceSpawn {
                priority,
                spatial_init,
                ..VoiceSpawn::new(index, vol, pitch, output_bus_dense, looping)
            },
            CallbackKind::Empty,
        )
    }

    /// 再生を開始し、自然終了時にコールバックを呼ぶ版。EntityId を返す。
    ///
    /// `looping = true` の場合は自然終了しないため、`stop_source()` などで終わらせると
    /// コールバックは呼ばれずに破棄される。
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn play_with_handle_and_callback(
        &mut self,
        buffer: BufferId,
        vol: f32,
        pitch: f32,
        bus: EntityId,
        looping: bool,
        priority: u8,
        spatial_init: SpawnSpatialInit,
        callback: impl FnOnce() + Send + 'static,
    ) -> Option<EntityId> {
        let index = self.buffer_pool.resolve(buffer)?;
        let output_bus_dense = self.bus_routing.resolve_dense(bus)?;
        self.spawn_voice(
            VoiceSpawn {
                priority,
                spatial_init,
                ..VoiceSpawn::new(index, vol, pitch, output_bus_dense, looping)
            },
            CallbackKind::Rust(Box::new(callback)),
        )
    }
}
