//! サウンドスレッドからの通知を取り出し、内部処理 (スロット回収・Send 解放・
//! Playing の終了判定) を行ってから呼び出し側へ渡す。
//!
//! ゲームループの毎フレーム末尾で `poll_notifications()` を呼ぶ想定。順番は
//! 0. 制御側で出した通知 (`EventStarted` など) → 1. ボイス終了ビットセット (スロット番号順) →
//! 2. 低頻度通知の小リング → 2.5 `EventEnded` → 3. ソース状態スナップショットの取り込み。
//! 設計は `docs/design/core/notification.md`。

use ringbuf::traits::Consumer;

use crate::entity::EntityId;
use crate::event::PlayingId;
use crate::notification::{Notification, NotificationKind, VoiceStateShared};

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
        //    終わったボイスの鳴り始め・ループ回数は、`VoiceEnded` より先に出し切る。
        let end_state = std::sync::Arc::clone(&self.end_state);
        let voice_state = std::sync::Arc::clone(&self.voice_state);
        end_state.drain(|slot, reason| {
            let Some(voice) = self.source_slots.free_slot(slot) else {
                return;
            };
            self.release_source_sends(voice);
            let started = self.voice_tracking.take_started(&voice_state, slot);
            let loops = self.voice_tracking.take_loops(&voice_state, slot);
            self.voice_tracking.forget_virtual(slot);
            let companion = self.sequence_slots.voice_ended(slot);
            // ボイスは必ず Playing から生まれる (play_sound / post_event)。
            // Sequence の 2 つ目のボイスは、Playing から外すだけで通知しない。
            if let Some(playing) = self.playings.voice_ended(slot)
                && !companion
            {
                if started {
                    self.push_wanted(mask, Notification::VoiceStarted { playing });
                }
                if loops != 0 {
                    self.push_wanted(
                        mask,
                        Notification::LoopWrapped {
                            playing,
                            count: loops,
                        },
                    );
                }
                self.outbox
                    .push(Notification::VoiceEnded { playing, reason });
            }
        });

        // 1.2 生きているボイスの状態の変化 (鳴り始め・仮想化 / 復帰・ループ回数)。
        self.diff_voice_state(mask);

        // 1.5 解放されたエミッター (destroy 済みでボイスが尽きたもの) のスロットを回収する。
        let release = std::sync::Arc::clone(&self.emitter_release);
        release.drain(|slot| self.emitters.free_slot(slot));

        // 1.6 差し替えで不要になった古い表 (Clip の定義・音源・カーブ・Snapshot) のうち、
        //     サウンドスレッドが読み終わったものを解放する。
        self.sound_objects.collect_garbage();
        self.buffer_pool.collect_garbage();
        self.curve_registry.collect_garbage();
        self.snapshot_registry.collect_garbage();
        self.params.collect();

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

    /// 購読されていれば `outbox` に積む。
    #[inline]
    fn push_wanted(&mut self, mask: u64, n: Notification) {
        if crate::notification::wants(mask, &n) {
            self.outbox.push(n);
        }
    }

    /// 生きているボイスの状態の変化を通知にする (`pump()` の中、ボイスの終了の後)。
    fn diff_voice_state(&mut self, mask: u64) {
        let voice_state = std::sync::Arc::clone(&self.voice_state);
        let want_started = mask & NotificationKind::VoiceStarted.bit() != 0;
        let want_virtual = crate::notification::NotificationMask::wants_virtual(mask);
        // 鳴り始め: 立ちっぱなしのビットを取り出す (購読していなくても空にしておく)。
        for w in 0..voice_state.words() {
            let bits = voice_state.started[w].swap(0, std::sync::atomic::Ordering::Acquire);
            let fresh = self.voice_tracking.mark_started(w, bits);
            if want_started {
                self.each_playing(w, fresh, |playing| Notification::VoiceStarted { playing });
            }
        }
        // 仮想化 / 復帰: 前回の値と比べる。終わったボイス (Playing に結び付いていない
        // スロット) は前回の値を 0 にして通知しない。
        for w in 0..voice_state.words() {
            let now = voice_state.virtual_bits[w].load(std::sync::atomic::Ordering::Acquire);
            let prev = self.voice_tracking.virtual_prev[w];
            let mut changed = now ^ prev;
            let mut next = prev;
            while changed != 0 {
                let b = changed.trailing_zeros();
                changed &= changed - 1;
                let bit = 1u64 << b;
                let slot = (w * 64) as u32 + b;
                let Some(playing) = self.playings.playing_of_voice(slot) else {
                    next &= !bit;
                    continue;
                };
                next ^= bit;
                if want_virtual {
                    let n = if now & bit != 0 {
                        Notification::VoiceVirtualized { playing }
                    } else {
                        Notification::VoiceRestored { playing }
                    };
                    self.push_wanted(mask, n);
                }
            }
            self.voice_tracking.virtual_prev[w] = next;
        }
        // ループ回数: 購読したときに確保した領域と、前回の値を比べる。
        if mask & NotificationKind::LoopWrapped.bit() != 0 {
            let loops = voice_state.ensure_loops();
            self.voice_tracking.ensure_loop_prev(loops);
            for (slot, counter) in loops.iter().enumerate() {
                let now = counter.load(std::sync::atomic::Ordering::Relaxed);
                let prev = std::mem::replace(&mut self.voice_tracking.loop_prev[slot], now);
                let count = now.wrapping_sub(prev);
                if count != 0
                    && let Some(playing) = self.playings.playing_of_voice(slot as u32)
                {
                    self.outbox.push(Notification::LoopWrapped {
                        playing,
                        count: u32::from(count),
                    });
                }
            }
        }
    }

    /// 語 `w` のビット `bits` の各ボイスについて、Playing があれば `make(playing)` を積む。
    fn each_playing(&mut self, w: usize, mut bits: u64, make: impl Fn(PlayingId) -> Notification) {
        while bits != 0 {
            let b = bits.trailing_zeros();
            bits &= bits - 1;
            if let Some(playing) = self.playings.playing_of_voice((w * 64) as u32 + b) {
                self.outbox.push(make(playing));
            }
        }
    }

    /// 通知の種類ごとの購読を切り替える。購読していない種類は、サウンドスレッドでも
    /// 制御側でも積まずに捨てる (以後に起きたものから効く)。
    ///
    /// `VoiceEnded` / `EventEnded` / `BufferLoaded` / `LoadFailed` は後始末に要るので常に届き、`false` を渡しても変わらない
    /// (戻り値 `false`)。既定では頻度の高いもの (`ContainerPicked` / `VoiceStarted` /
    /// `VoiceVirtualized` / `VoiceRestored` / `LoopWrapped`) 以外を購読している。
    /// `LoopWrapped` は初めて購読したときにボイスごとの回数の領域を確保する。
    pub fn set_notification_enabled(&mut self, kind: NotificationKind, enabled: bool) -> bool {
        if !enabled && kind.is_always_on() {
            return false;
        }
        if enabled && kind == NotificationKind::LoopWrapped {
            // ループ回数を数える領域は、購読したときに確保する (サウンドスレッドは確保後から数える)。
            let voice_state = std::sync::Arc::clone(&self.voice_state);
            self.voice_tracking
                .ensure_loop_prev(voice_state.ensure_loops());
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

/// ボイスの状態の差分を取るための、制御側の基準値 (スロット添字)。
pub(crate) struct VoiceTracking {
    /// 鳴り始めを通知済み (または見た) ボイスのビット。ボイスが終わったら消す。
    started: Vec<u64>,
    /// 前回の仮想化のビット。
    pub(super) virtual_prev: Vec<u64>,
    /// 前回のループ回数 (ループ回数を購読したときに確保)。
    pub(super) loop_prev: Vec<u16>,
}

impl VoiceTracking {
    pub(crate) fn new(words: usize) -> Self {
        Self {
            started: vec![0; words],
            virtual_prev: vec![0; words],
            loop_prev: Vec::new(),
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        (self.started.capacity() + self.virtual_prev.capacity()) * std::mem::size_of::<u64>()
            + self.loop_prev.capacity() * std::mem::size_of::<u16>()
    }

    /// 語 `w` の鳴り始めのビットを記録し、初めて見たものを返す。
    fn mark_started(&mut self, w: usize, bits: u64) -> u64 {
        let Some(seen) = self.started.get_mut(w) else {
            return 0;
        };
        let fresh = bits & !*seen;
        *seen |= bits;
        fresh
    }

    /// 終わったボイス: 共有の鳴り始めのビットを消し、まだ通知していない鳴り始めがあったかを返す。
    /// (サウンドスレッドは終了を記録する前に鳴り始めを書くので、終了が見えたときには見える。)
    fn take_started(&mut self, shared: &VoiceStateShared, slot: u32) -> bool {
        let (w, bit) = ((slot / 64) as usize, 1u64 << (slot % 64));
        let (Some(shared_word), Some(seen)) = (shared.started.get(w), self.started.get_mut(w))
        else {
            return false;
        };
        let pending = shared_word.fetch_and(!bit, std::sync::atomic::Ordering::Acquire) & bit != 0;
        let fresh = pending && *seen & bit == 0;
        *seen &= !bit;
        fresh
    }

    /// 終わったボイス: 前回の poll から増えたループ回数を返し、基準をそろえる
    /// (スロットの回数は通算なので、次にこのスロットを使うボイスはここから数える)。
    fn take_loops(&mut self, shared: &VoiceStateShared, slot: u32) -> u32 {
        let (Some(loops), Some(prev)) = (shared.loops.get(), self.loop_prev.get_mut(slot as usize))
        else {
            return 0;
        };
        let Some(now) = loops.get(slot as usize) else {
            return 0;
        };
        let now = now.load(std::sync::atomic::Ordering::Relaxed);
        u32::from(now.wrapping_sub(std::mem::replace(prev, now)))
    }

    /// 終わったボイス: 仮想化の基準を 0 にする (サウンドスレッドが次に公開する値と合わせる)。
    fn forget_virtual(&mut self, slot: u32) {
        if let Some(w) = self.virtual_prev.get_mut((slot / 64) as usize) {
            *w &= !(1u64 << (slot % 64));
        }
    }

    /// ループ回数の基準を確保する (購読したとき、1 回だけ)。今の値から数える。
    fn ensure_loop_prev(&mut self, loops: &[std::sync::atomic::AtomicU16]) {
        if self.loop_prev.is_empty() {
            self.loop_prev = loops
                .iter()
                .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
                .collect();
        }
    }
}
