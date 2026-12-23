//! サウンドスレッドからの通知を取り出し、内部処理 (スロット回収・Send 解放・
//! Playing の終了判定) を行ってから呼び出し側へ渡す。
//!
//! ゲームループの毎フレーム末尾で `poll_notifications()` を呼ぶ想定。順番は
//! 1. ボイス終了ビットセット (スロット番号順) → 2. 低頻度通知の小リング →
//! 3. ソース状態スナップショットの取り込み。設計は `docs/design/core/notification.md`。

use ringbuf::traits::Consumer;

use crate::entity::EntityId;
use crate::notification::Notification;

use super::SoundEngine;

impl SoundEngine {
    /// 通知を取り出して `f` に渡す。ゲームループの毎フレーム末尾で呼ぶ。
    /// 先頭で `update()` を呼ぶ (このフレームに積んだ再生などをサウンドスレッドへ送る)。
    ///
    /// 内部処理 (ボイスのスロット回収、ボイス起点 Send の解放、Playing の終了判定) は
    /// `f` の中身に関わらず必ず行う。`f` は呼び出したスレッドで同期的に実行されるので、
    /// 軽い処理に留めること。再生の終わりを知るには `EventEnded { playing }` を使う
    /// (Playing ID → 処理の振り分けは呼び出し側が持つ)。
    pub fn poll_notifications(&mut self, mut f: impl FnMut(Notification)) {
        // 同期モードの制御側: このフレームに積んだ要求を先に解決する (発音に失敗した Playing は
        // ボイスを持たないので、下の終了判定で `EventEnded` になる)。
        self.update();
        // 0. Playing の実行済み数を先に読む。サウンドスレッドは通知を積んでから実行済み数を
        //    増やすので、ここで見えた分の `UserNotify` は後段の小リングの取り出しで必ず届き、
        //    `EventEnded` がそれより先に届くことはない。
        let mut done = std::mem::take(&mut self.playing_done_scratch);
        self.playings.load_done(&mut done);

        // 1. ボイスの終了 (ビットセット)。end_state は Arc なので借用を分けて clone する。
        let end_state = std::sync::Arc::clone(&self.end_state);
        end_state.drain(|slot, reason| {
            let Some(voice) = self.source_slots.free_slot(slot) else {
                return;
            };
            self.release_source_sends(voice);
            // ボイスは必ず Playing から生まれる (play_sound / post_event)。
            if let Some(playing) = self.playings.voice_ended(slot) {
                f(Notification::VoiceEnded { playing, reason });
            }
        });

        // 1.5 解放されたエミッター (destroy 済みでボイスが尽きたもの) のスロットを回収する。
        let release = std::sync::Arc::clone(&self.emitter_release);
        release.drain(|slot| self.emitters.free_slot(slot));

        // 1.6 差し替えで不要になった古い Clip 定義表を解放する (猶予を過ぎたもの)。
        self.sound_objects.collect_garbage();

        // 2. 低頻度通知。メインで即時に出したもの (遅延なしの `Notify`) → 小リングの順。
        for n in self.pending_notifications.drain(..) {
            f(n);
        }
        while let Some(n) = self.notification_consumer.try_pop() {
            f(n);
        }

        // 2.5 終わった Playing (ボイスも遅延付きのアクションも片付いたもの)。原因 (ボイスの
        //     終了・Notify) より後に届ける。
        self.playings
            .collect_ended(&done, |playing| f(Notification::EventEnded { playing }));
        self.playing_done_scratch = done;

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
