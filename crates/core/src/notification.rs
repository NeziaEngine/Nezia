//! エンジンからの通知 (Notification)。
//!
//! 設計は `docs/design/core/notification.md`。
//!
//! - **ボイスの終了** はリングではなく [`VoiceEndState`] (終了ビットセット + ボイスごとの
//!   終了理由) で共有する。サウンドスレッドは `fetch_or` でビットを立てるだけで、
//!   メインスレッドが `poll_notifications()` で `swap(0)` して取り出す。ボイスのスロットは
//!   メインスレッドが回収するまで再利用されないため、**終了は原理的に取りこぼさない**。
//! - 低頻度でペイロードを運ぶもの (`StreamingUnderrun` / `CaptureOverflow`) だけ
//!   小さい SPSC リング ([`NOTIFICATION_RING_CAPACITY`]) で送る。

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use crate::buffer_pool::BufferId;
use crate::event::{EventFailReason, PlayingId};

/// サウンドスレッド → メインスレッドの小リングの容量 (低頻度の通知専用)。
pub(crate) const NOTIFICATION_RING_CAPACITY: usize = 512;

/// ボイスが終わった理由。
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// バッファ末尾まで再生して自然終了した (参照バッファが無くなった場合も含む)。
    Finished = 0,
    /// `stop_playing` や Event の `Stop` などで停止された。
    Stopped = 1,
    /// `stop_all` で停止された。
    StopAll = 2,
    /// 発音できなかった (ボイス上限など)。
    Failed = 3,
}

impl EndReason {
    #[inline]
    fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Finished,
            1 => Self::Stopped,
            2 => Self::StopAll,
            _ => Self::Failed,
        }
    }
}

/// エンジンからの通知。`Copy`・16 B 以内 (FFI で一括コピーするため)。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Notification {
    /// Playing のボイスが 1 つ終わった (自然終了 / 停止 / StopAll / 発音失敗)。
    /// 暗黙の Play (`play_sound`) の Playing はボイスが 1 つなので、終わり方の理由はここで分かる。
    VoiceEnded {
        playing: PlayingId,
        reason: EndReason,
    },
    /// ストリーミングバッファでサウンドスレッドが必要量を読み出せなかった。
    /// 短時間 (1〜2 callback) なら自然解消。連続発火時はワーカが追いついていない。
    StreamingUnderrun { buffer: BufferId },
    /// マスター出力キャプチャのリングが満杯でサンプルがドロップされた。
    /// `dropped_samples` は今回のコールバックで捨てたインターリーブサンプル数。
    CaptureOverflow { dropped_samples: u32 },
    /// Event の Playing が終わった (ボイスも遅延付きのアクションもすべて片付いた)。
    /// 同じ poll の中では、その Playing のボイスの `VoiceEnded` / `UserNotify` より後に届く。
    EventEnded { playing: PlayingId },
    /// Event の `Notify` アクションが実行された。
    UserNotify { playing: PlayingId, tag: u32 },
    /// Event のアクションを実行できなかった。
    EventFailed {
        playing: PlayingId,
        reason: EventFailReason,
    },
}

const _: () = assert!(std::mem::size_of::<Notification>() <= 16);

/// ボイス終了の共有状態 (サウンドスレッドが書き、メインスレッドが読む)。
///
/// スロット index は `EntityId.index` (メインスレッドの `SourceSlotAllocator` が
/// `[0, max_sources)` で発行する)。
pub(crate) struct VoiceEndState {
    bits: Box<[AtomicU64]>,
    reasons: Box<[AtomicU8]>,
}

impl VoiceEndState {
    pub(crate) fn new(max_sources: usize) -> Self {
        let words = max_sources.div_ceil(64).max(1);
        Self {
            bits: (0..words).map(|_| AtomicU64::new(0)).collect(),
            reasons: (0..max_sources).map(|_| AtomicU8::new(0)).collect(),
        }
    }

    /// サウンドスレッド: ボイスの終了を記録する。理由を書いてからビットを立てる。
    #[inline]
    pub(crate) fn mark(&self, slot: u32, reason: EndReason) {
        let i = slot as usize;
        let (Some(r), Some(w)) = (self.reasons.get(i), self.bits.get(i / 64)) else {
            return;
        };
        r.store(reason as u8, Ordering::Relaxed);
        w.fetch_or(1u64 << (i % 64), Ordering::Release);
    }

    /// メインスレッド: 終了したスロットを取り出して `f(slot, reason)` を呼ぶ (スロット番号順)。
    pub(crate) fn drain(&self, mut f: impl FnMut(u32, EndReason)) {
        for (w, word) in self.bits.iter().enumerate() {
            let mut m = word.swap(0, Ordering::Acquire);
            while m != 0 {
                let b = m.trailing_zeros();
                m &= m - 1;
                let slot = (w * 64) as u32 + b;
                let reason =
                    EndReason::from_u8(self.reasons[slot as usize].load(Ordering::Relaxed));
                f(slot, reason);
            }
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        self.bits.len() * std::mem::size_of::<AtomicU64>()
            + self.reasons.len() * std::mem::size_of::<AtomicU8>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_returns_marked_slots_in_order_once() {
        let s = VoiceEndState::new(200);
        s.mark(130, EndReason::Stopped);
        s.mark(3, EndReason::Finished);
        s.mark(64, EndReason::Failed);
        let mut got = Vec::new();
        s.drain(|slot, r| got.push((slot, r)));
        assert_eq!(
            got,
            vec![
                (3, EndReason::Finished),
                (64, EndReason::Failed),
                (130, EndReason::Stopped)
            ]
        );
        let mut again = 0;
        s.drain(|_, _| again += 1);
        assert_eq!(again, 0);
    }

    #[test]
    fn out_of_range_slot_is_ignored() {
        let s = VoiceEndState::new(10);
        s.mark(10_000, EndReason::Finished);
        let mut n = 0;
        s.drain(|_, _| n += 1);
        assert_eq!(n, 0);
    }
}
