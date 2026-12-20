//! サウンドスレッドからの通知を取り出し、内部処理 (スロット回収・Send 解放・
//! 再生終了コールバック) を行ってから呼び出し側へ渡す。
//!
//! ゲームループの毎フレーム末尾で `poll_notifications()` を呼ぶ想定。順番は
//! 1. ボイス終了ビットセット (スロット番号順) → 2. 低頻度通知の小リング →
//! 3. ソース状態スナップショットの取り込み。設計は `docs/design/core/notification.md`。

use ringbuf::traits::Consumer;

use crate::entity::EntityId;
use crate::notification::{EndReason, Notification};

use super::SoundEngine;

impl SoundEngine {
    /// 通知を取り出して `f` に渡す。ゲームループの毎フレーム末尾で呼ぶ。
    ///
    /// 内部処理 (ボイスのスロット回収、Source 起点 Send の解放、`play_*_with_callback` で
    /// 登録したコールバックの発火) は `f` の中身に関わらず必ず行う。コールバックは
    /// 終了理由が [`EndReason::Finished`] のときだけ呼ばれ、それ以外は呼ばれずに破棄される。
    /// `f` とコールバックは呼び出したスレッドで同期的に実行されるので、軽い処理に留めること。
    pub fn poll_notifications(&mut self, mut f: impl FnMut(Notification)) {
        // 1. ボイスの終了 (ビットセット)。end_state は Arc なので借用を分けて clone する。
        let end_state = std::sync::Arc::clone(&self.end_state);
        end_state.drain(|slot, reason| {
            let Some(voice) = self.source_slots.free_slot(slot) else {
                return;
            };
            self.release_source_sends(voice);
            let callback = self.callbacks.take(slot);
            if reason == EndReason::Finished {
                callback.invoke();
            }
            f(Notification::VoiceEnded { voice, reason });
        });

        // 1.5 解放されたエミッター (destroy 済みでボイスが尽きたもの) のスロットを回収する。
        let release = std::sync::Arc::clone(&self.emitter_release);
        release.drain(|slot| self.emitters.free_slot(slot));

        // 1.6 差し替えで不要になった古い Clip 定義表を解放する (猶予を過ぎたもの)。
        self.sound_objects.collect_garbage();

        // 2. 低頻度通知 (小リング)。
        while let Some(n) = self.notification_consumer.try_pop() {
            f(n);
        }

        // 3. ソース状態スナップショットを取り込む（AoS → SoA への詰め替え）。
        if self.source_snapshots_output.update() {
            let snapshots = self.source_snapshots_output.output_buffer_mut();
            self.source_state_cache.refill_from(snapshots);
        }
    }

    /// 終了したボイス起点の Send ハンドルを解放する (Wwise / FMOD 互換の
    /// per-event aux send 自動 cleanup 規約)。audio thread 側は
    /// `SourceWorld::despawn_by_dense_index` で send_lookup を既にクリア済み。
    /// Send を持っていたボイスだけ `source_sends` を走査する。
    fn release_source_sends(&mut self, voice: EntityId) {
        let i = voice.index as usize;
        let Some(word) = self.source_has_sends.get_mut(i / 64) else {
            return;
        };
        let bit = 1u64 << (i % 64);
        if *word & bit == 0 {
            return;
        }
        *word &= !bit;
        for slot in 0..self.source_sends.len() {
            if let Some((send_id, src)) = self.source_sends[slot]
                && src == voice
            {
                self.source_sends[slot] = None;
                self.send_slots.free(send_id);
            }
        }
    }
}
