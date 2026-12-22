//! ボイス (1 回の発音) の公開 API。
//!
//! 発音は `play_sound` (`sound_object_api`) だけが行う。ここには発音の共通部分 (`spawn_with`) と、
//! 鳴っているボイスのライブ制御 ([`control`]: stop_all / set_source_* / seek /
//! set_source_loop / set_source_priority) を置く。停止・一時停止は直接経路 (`direct_api`)。

mod control;

use crate::command::Command;
use crate::entity::EntityId;

use super::SoundEngine;

impl SoundEngine {
    /// 発音の共通部分: ボイスのスロットを発行し、ライブパラメータを priming し、
    /// `make(id)` のコマンドを送る。
    /// スロット上限なら `dropped_play_calls` を数えて `None`、送信失敗なら巻き戻して `None`。
    pub(in crate::core::engine) fn spawn_with(
        &mut self,
        vol: f32,
        pitch: f32,
        spatial: bool,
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
        if !self.try_send_command(make(id)) {
            self.source_slots.free(id);
            return None;
        }
        Some(id)
    }
}
