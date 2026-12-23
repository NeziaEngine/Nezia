//! サウンドスレッドからの通知を取り出し、内部処理 (スロット回収・Send 解放・
//! Playing の終了判定) を行ってから呼び出し側へ渡す。
//!
//! ゲームループの毎フレーム末尾で `poll_notifications()` を呼ぶ想定。順番は
//! 0. 制御側で出した通知 (`EventStarted` など) → 1. ボイス終了ビットセット (スロット番号順) →
//! 2. 低頻度通知の小リング → 2.5 `EventEnded` → 3. ソース状態スナップショットの取り込み。
//! 設計は `docs/design/core/notification.md`。

use ringbuf::traits::Consumer;

use crate::entity::EntityId;
use crate::notification::{Notification, NotificationKind};

use super::EngineCore;

impl EngineCore {
    /// 制御側の 1 回分の処理 (`update()` + 通知の処理)。処理した通知は `outbox` に積み、
    /// ゲーム側が [`SoundEngine::poll_notifications`](crate::SoundEngine::poll_notifications)
    /// で取り出す。同期モードではその中で、非同期モードでは制御スレッドが呼ぶ。
    ///
    /// 内部処理 (ボイスのスロット回収、ボイス起点 Send の解放、Playing の終了判定) はここで行う。
    pub(crate) fn pump(&mut self) {
        // 積まれた要求を先に解決する (発音に失敗した Playing は
        // ボイスを持たないので、下の終了判定で `EventEnded` になる)。
        self.update();
        // 0. Playing の実行済み数を先に読む。サウンドスレッドは通知を積んでから実行済み数を
        //    増やすので、ここで見えた分の `UserNotify` は後段の小リングの取り出しで必ず届き、
        //    `EventEnded` がそれより先に届くことはない。
        let mut done = std::mem::take(&mut self.playing_done_scratch);
        self.playings.load_done(&mut done);
        let mask = self.notify_mask.load();

        // 0.5 制御側で出した通知 (`EventStarted` / `PlayFailed` / `ContainerPicked` /
        //     遅延なしの `UserNotify`)。そのボイスの終了より先に届ける。
        self.outbox.append(&mut self.pending_notifications);
        if !self.device_lost_reported && self.device_lost.load(std::sync::atomic::Ordering::Relaxed)
        {
            self.device_lost_reported = true;
            if crate::notification::wants(mask, &Notification::DeviceLost) {
                self.outbox.push(Notification::DeviceLost);
            }
        }

        // 1. ボイスの終了 (ビットセット)。end_state は Arc なので借用を分けて clone する。
        let end_state = std::sync::Arc::clone(&self.end_state);
        end_state.drain(|slot, reason| {
            let Some(voice) = self.source_slots.free_slot(slot) else {
                return;
            };
            self.release_source_sends(voice);
            // ボイスは必ず Playing から生まれる (play_sound / post_event)。
            if let Some(playing) = self.playings.voice_ended(slot) {
                self.outbox
                    .push(Notification::VoiceEnded { playing, reason });
            }
        });

        // 1.5 解放されたエミッター (destroy 済みでボイスが尽きたもの) のスロットを回収する。
        let release = std::sync::Arc::clone(&self.emitter_release);
        release.drain(|slot| self.emitters.free_slot(slot));

        // 1.6 差し替えで不要になった古い Clip 定義表を解放する (猶予を過ぎたもの)。
        self.sound_objects.collect_garbage();

        // 2. サウンドスレッドからの低頻度通知 (小リング)。積んだ後に購読をやめた分はここで捨てる。
        while let Some(n) = self.notification_consumer.try_pop() {
            if crate::notification::wants(mask, &n) {
                self.outbox.push(n);
            }
        }

        // 2.5 終わった Playing (ボイスも遅延付きのアクションも片付いたもの)。原因 (ボイスの
        //     終了・Notify) より後に届ける。
        self.playings.collect_ended(&done, |playing| {
            self.outbox.push(Notification::EventEnded { playing });
        });
        self.playing_done_scratch = done;

        // 3. ソース状態スナップショットを取り込む（AoS → SoA への詰め替え）。
        if self.source_snapshots_output.update() {
            let snapshots = self.source_snapshots_output.output_buffer_mut();
            self.source_state_cache.refill_from(snapshots);
        }
    }

    /// 通知の種類ごとの購読を切り替える。購読していない種類は、サウンドスレッドでも
    /// 制御側でも積まずに捨てる (以後に起きたものから効く)。
    ///
    /// `VoiceEnded` と `EventEnded` は後始末に要るので常に届き、`false` を渡しても変わらない
    /// (戻り値 `false`)。既定では `ContainerPicked` 以外を購読している。
    pub fn set_notification_enabled(&mut self, kind: NotificationKind, enabled: bool) -> bool {
        if !enabled && kind.is_always_on() {
            return false;
        }
        self.notify_mask.set(kind, enabled);
        true
    }

    /// その種類の通知を購読しているか。
    #[must_use]
    pub fn is_notification_enabled(&self, kind: NotificationKind) -> bool {
        kind.is_always_on() || self.notify_mask.load() & kind.bit() != 0
    }

    /// 処理済みの通知を `out` (空であること) と入れ替えて取り出す (確保は互いに再利用する)。
    pub(crate) fn take_notifications(&mut self, out: &mut Vec<Notification>) {
        std::mem::swap(&mut self.outbox, out);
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
