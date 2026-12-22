//! 直接経路 (ゲームスレッド → サウンドスレッド) の停止・一時停止と順序柵。
//! 設計は `docs/design/core/threading.md` の「直接経路」「順序柵」。
//!
//! 停止・一時停止は解決 (Event の展開など) が要らないので、コマンドリングを通さず共有の
//! atomic に書き、サウンドスレッドがコマンドを取り込んだ直後に読む。リングを使わないので
//! 満杯で落ちることがなく、何度呼んでも 1 回にまとまる。
//!
//! - **停止**: 対象 (エミッター / Playing) ごとの「停止要求ビット + 停止番号 + フェード長」。
//!   サウンドスレッドはビットを `swap(0)` で取り出す。
//! - **一時停止**: 対象ごとの「一時停止中」ビット (状態) と「書き換え」ビット。書き換えられた
//!   対象だけ、そのときの状態をボイスに当てる。
//! - **順序柵**: 再生 (コマンドリング経由) と停止 (直接) は経路が違うので届く順が逆転しうる。
//!   ゲームスレッドは停止を呼ぶたびに **停止番号** を 1 増やし、再生・遅延アクションにはその時点の
//!   番号を刻む。ボイス (またはアクション) の番号が対象の停止番号より **小さい** ときだけ、
//!   その停止の対象になる (= 停止より前に呼ばれた再生)。停止より後に呼ばれた再生は
//!   番号が停止番号以上なので止められない。番号は停止のときだけ増えるので、`u32` が一周する
//!   (21 億回の停止) ことは実用上ない。比較は一周に備えて wrapping で行う。

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// `a` が `b` より前の番号か (wrapping 比較)。
#[inline]
pub(crate) fn seq_before(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

/// 対象 1 種類 (エミッター / Playing) ぶんの停止・一時停止の共有状態。
pub(crate) struct DirectTargets {
    stop_bits: Box<[AtomicU64]>,
    stop_seq: Box<[AtomicU32]>,
    stop_fade: Box<[AtomicU32]>,
    paused: Box<[AtomicU64]>,
    pause_dirty: Box<[AtomicU64]>,
}

fn atomics64(n: usize) -> Box<[AtomicU64]> {
    (0..n).map(|_| AtomicU64::new(0)).collect()
}

fn atomics32(n: usize) -> Box<[AtomicU32]> {
    (0..n).map(|_| AtomicU32::new(0)).collect()
}

impl DirectTargets {
    fn new(capacity: usize) -> Self {
        let words = capacity.div_ceil(64);
        Self {
            stop_bits: atomics64(words),
            stop_seq: atomics32(capacity),
            stop_fade: atomics32(capacity),
            paused: atomics64(words),
            pause_dirty: atomics64(words),
        }
    }

    fn memory_bytes(&self) -> usize {
        use crate::memory::boxed_slice_bytes;
        boxed_slice_bytes(&self.stop_bits)
            + boxed_slice_bytes(&self.stop_seq)
            + boxed_slice_bytes(&self.stop_fade)
            + boxed_slice_bytes(&self.paused)
            + boxed_slice_bytes(&self.pause_dirty)
    }

    /// 単語数 (ビットセットの長さ)。
    pub(crate) fn words(&self) -> usize {
        self.stop_bits.len()
    }

    // ── ゲームスレッド ───────────────────────────────────────────

    /// 停止を要求する。番号とフェードを先に書いてからビットを立てる (Release)。
    pub(crate) fn request_stop(&self, slot: u32, seq: u32, fade_frames: u32) {
        let i = slot as usize;
        if i >= self.stop_seq.len() {
            return;
        }
        self.stop_fade[i].store(fade_frames, Ordering::Relaxed);
        self.stop_seq[i].store(seq, Ordering::Release);
        self.stop_bits[i / 64].fetch_or(1 << (i % 64), Ordering::Release);
    }

    /// 一時停止状態を書き換える (同じ状態でも書き換えビットは立てる: Event の `Pause` で
    /// 止まったボイスを `resume` で戻せるように)。
    pub(crate) fn set_paused(&self, slot: u32, paused: bool) {
        let i = slot as usize;
        if i / 64 >= self.paused.len() {
            return;
        }
        let bit = 1u64 << (i % 64);
        if paused {
            self.paused[i / 64].fetch_or(bit, Ordering::Release);
        } else {
            self.paused[i / 64].fetch_and(!bit, Ordering::Release);
        }
        self.pause_dirty[i / 64].fetch_or(bit, Ordering::Release);
    }

    /// スロットを新しい持ち主に渡す前に、一時停止状態を消す (書き換えビットは立てない)。
    /// 停止番号は消さない (古い番号は新しい再生の番号以下なので害がない)。
    pub(crate) fn reset_paused(&self, slot: u32) {
        let i = slot as usize;
        if i / 64 < self.paused.len() {
            self.paused[i / 64].fetch_and(!(1u64 << (i % 64)), Ordering::Release);
        }
    }

    // ── サウンドスレッド ─────────────────────────────────────────

    /// 停止番号 (順序柵の比較用)。
    #[inline]
    pub(crate) fn stop_seq(&self, slot: u32) -> u32 {
        self.stop_seq
            .get(slot as usize)
            .map_or(0, |s| s.load(Ordering::Acquire))
    }

    #[inline]
    pub(crate) fn stop_fade(&self, slot: u32) -> u32 {
        self.stop_fade
            .get(slot as usize)
            .map_or(0, |s| s.load(Ordering::Relaxed))
    }

    #[inline]
    pub(crate) fn is_paused(&self, slot: u32) -> bool {
        let i = slot as usize;
        self.paused
            .get(i / 64)
            .is_some_and(|w| w.load(Ordering::Acquire) & (1 << (i % 64)) != 0)
    }

    /// 停止要求のビットを取り出して `out` (単語数ぶん確保済み) に書く。1 つでもあれば `true`。
    pub(crate) fn take_stops(&self, out: &mut [u64]) -> bool {
        take(&self.stop_bits, out)
    }

    /// 一時停止の書き換えビットを取り出して `out` に書く。1 つでもあれば `true`。
    pub(crate) fn take_pause_dirty(&self, out: &mut [u64]) -> bool {
        take(&self.pause_dirty, out)
    }
}

fn take(bits: &[AtomicU64], out: &mut [u64]) -> bool {
    let mut any = 0;
    for (w, o) in bits.iter().zip(out.iter_mut()) {
        // 立っていない単語は swap しない (書き込みを減らす)。
        *o = if w.load(Ordering::Relaxed) == 0 {
            0
        } else {
            w.swap(0, Ordering::Acquire)
        };
        any |= *o;
    }
    any != 0
}

/// `bits` の `slot` ビットが立っているか。
#[inline]
pub(crate) fn bit(bits: &[u64], slot: u32) -> bool {
    let i = slot as usize;
    bits.get(i / 64).is_some_and(|w| w & (1 << (i % 64)) != 0)
}

/// 直接経路の共有状態 (エミッター用と Playing 用)。
pub(crate) struct DirectPath {
    pub(crate) emitters: DirectTargets,
    pub(crate) playings: DirectTargets,
}

impl DirectPath {
    pub(crate) fn new(max_emitters: usize, max_playing: usize) -> Self {
        Self {
            emitters: DirectTargets::new(max_emitters),
            playings: DirectTargets::new(max_playing),
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        self.emitters.memory_bytes() + self.playings.memory_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seq_before_handles_wrap() {
        assert!(seq_before(1, 2));
        assert!(
            !seq_before(2, 2),
            "同じ番号は前ではない (停止の後に呼んだ再生)"
        );
        assert!(!seq_before(3, 2));
        assert!(seq_before(u32::MAX, 1), "一周しても前後を保つ");
        assert!(!seq_before(1, u32::MAX));
    }

    #[test]
    fn stops_are_taken_once_with_latest_seq_and_fade() {
        let t = DirectTargets::new(130);
        t.request_stop(3, 5, 100);
        t.request_stop(3, 6, 200); // 同じフレームの 2 回目は 1 回にまとまり、後の値が勝つ
        t.request_stop(129, 7, 0);
        let mut out = vec![0; t.words()];
        assert!(t.take_stops(&mut out));
        assert!(bit(&out, 3) && bit(&out, 129) && !bit(&out, 4));
        assert_eq!((t.stop_seq(3), t.stop_fade(3)), (6, 200));
        assert!(!t.take_stops(&mut out), "取り出したら消える");
    }

    #[test]
    fn pause_state_and_dirty_bits() {
        let t = DirectTargets::new(64);
        t.set_paused(10, true);
        assert!(t.is_paused(10));
        let mut out = vec![0; t.words()];
        assert!(t.take_pause_dirty(&mut out) && bit(&out, 10));
        // 状態が同じでも書き換えビットは立つ (Event の Pause を resume で戻せるように)。
        t.set_paused(11, false);
        assert!(t.take_pause_dirty(&mut out) && bit(&out, 11));
        t.reset_paused(10);
        assert!(!t.is_paused(10));
        assert!(!t.take_pause_dirty(&mut out), "reset は書き換えにしない");
    }
}
