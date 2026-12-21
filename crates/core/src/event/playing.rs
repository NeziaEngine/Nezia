//! 実行中の Event (Playing) の表 (メインスレッド、同期モードでは制御スレッドの代わり)。
//!
//! Playing ごとに「生きているボイス数」と「サウンドスレッドへ送った時刻付きアクション数」を
//! 数える。サウンドスレッドは時刻付きアクションを実行 (または破棄) するたびに共有カウンタ
//! `done` を 1 増やす。ボイス数が 0 で、送った数と `done` が一致した Playing が終わる。
//!
//! スロットは終わるまで再利用しないので、サウンドスレッド側は Playing をスロット番号だけで
//! 区別すればよい (世代は通知に載せるときだけ使う)。

use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};

use super::PlayingId;

/// サウンドスレッドと共有する、Playing ごとの「実行済みの時刻付きアクション数」。
pub(crate) struct PlayingShared {
    done: Box<[AtomicU16]>,
}

impl PlayingShared {
    /// サウンドスレッド: 時刻付きアクションを 1 件片付けた (実行・破棄どちらも)。
    #[inline]
    pub(crate) fn mark_done(&self, slot: u32) {
        if let Some(d) = self.done.get(slot as usize) {
            d.fetch_add(1, Ordering::Release);
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        crate::memory::boxed_slice_bytes(&self.done)
    }
}

/// 実行中の Event の表 (SoA、固定長)。
pub(crate) struct PlayingWorld {
    generation: Box<[u32]>,
    /// 生きているか。
    live: Box<[bool]>,
    /// 生きているボイス数。
    voices: Box<[u16]>,
    /// サウンドスレッドへ送った時刻付きアクション数 (`shared.done` と比べる)。
    sent: Box<[u16]>,
    free_list: Vec<u32>,
    next: u32,
    /// 生きている Playing のスロット (終了判定はここだけ走査する)。
    active: Vec<u32>,
    /// ボイスのスロット → そのボイスを生んだ Playing のスロット (`NONE` で無し)。
    voice_playing: Box<[u32]>,
    shared: Arc<PlayingShared>,
}

const NONE: u32 = u32::MAX;

impl PlayingWorld {
    pub(crate) fn new(max_playing: usize, max_sources: usize) -> Self {
        Self {
            generation: vec![0; max_playing].into_boxed_slice(),
            live: vec![false; max_playing].into_boxed_slice(),
            voices: vec![0; max_playing].into_boxed_slice(),
            sent: vec![0; max_playing].into_boxed_slice(),
            free_list: Vec::with_capacity(max_playing),
            next: 0,
            active: Vec::with_capacity(max_playing),
            voice_playing: vec![NONE; max_sources].into_boxed_slice(),
            shared: Arc::new(PlayingShared {
                done: (0..max_playing).map(|_| AtomicU16::new(0)).collect(),
            }),
        }
    }

    pub(crate) fn shared(&self) -> Arc<PlayingShared> {
        Arc::clone(&self.shared)
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        use crate::memory::{boxed_slice_bytes, vec_cap_bytes};
        boxed_slice_bytes(&self.generation)
            + boxed_slice_bytes(&self.live)
            + boxed_slice_bytes(&self.voices)
            + boxed_slice_bytes(&self.sent)
            + vec_cap_bytes(&self.free_list)
            + vec_cap_bytes(&self.active)
            + boxed_slice_bytes(&self.voice_playing)
            + self.shared.memory_bytes()
    }

    /// Playing を 1 件発行する。上限なら `None`。
    pub(crate) fn alloc(&mut self) -> Option<PlayingId> {
        let index = match self.free_list.pop() {
            Some(i) => i,
            None if (self.next as usize) < self.live.len() => {
                self.next += 1;
                self.next - 1
            }
            None => return None,
        };
        let i = index as usize;
        self.live[i] = true;
        self.voices[i] = 0;
        self.sent[i] = 0;
        // 前の持ち主の時刻付きアクションはすべて片付いている (片付くまで終わらないため)。
        self.shared.done[i].store(0, Ordering::Relaxed);
        self.active.push(index);
        Some(PlayingId {
            index,
            generation: self.generation[i],
        })
    }

    /// 生きている Playing なら `true`。
    pub(crate) fn is_live(&self, id: PlayingId) -> bool {
        let i = id.index as usize;
        self.live.get(i).copied().unwrap_or(false) && self.generation[i] == id.generation
    }

    /// `voice` (ボイスのスロット) を Playing に結び付ける。
    pub(crate) fn add_voice(&mut self, playing: u32, voice: u32) {
        if let Some(v) = self.voice_playing.get_mut(voice as usize) {
            *v = playing;
            self.voices[playing as usize] = self.voices[playing as usize].saturating_add(1);
        }
    }

    /// 時刻付きアクションをサウンドスレッドへ送った。
    pub(crate) fn add_sent(&mut self, playing: u32) {
        self.sent[playing as usize] = self.sent[playing as usize].saturating_add(1);
    }

    /// ボイスが終わった (ボイスのスロットを Playing から外す)。
    pub(crate) fn voice_ended(&mut self, voice: u32) {
        let Some(v) = self.voice_playing.get_mut(voice as usize) else {
            return;
        };
        let p = std::mem::replace(v, NONE);
        if p != NONE {
            self.voices[p as usize] = self.voices[p as usize].saturating_sub(1);
        }
    }

    /// 実行済み数を読み取る (終了判定の前に、サウンドスレッドからの通知を取り出すより先に呼ぶ)。
    /// `done[i]` の値は `out[i]` に書く。
    pub(crate) fn load_done(&self, out: &mut Vec<u16>) {
        out.clear();
        out.extend(
            self.active
                .iter()
                .map(|&p| self.shared.done[p as usize].load(Ordering::Acquire)),
        );
    }

    /// 終わった Playing を回収して `f` に渡す。`done` は `load_done` で読んだ値
    /// (`active` と同じ並び)。
    pub(crate) fn collect_ended(&mut self, done: &[u16], mut f: impl FnMut(PlayingId)) {
        // swap_remove で並びが崩れるので、後ろから走査する。
        for k in (0..self.active.len().min(done.len())).rev() {
            let p = self.active[k] as usize;
            if self.voices[p] == 0 && done[k] >= self.sent[p] {
                let id = PlayingId {
                    index: p as u32,
                    generation: self.generation[p],
                };
                self.live[p] = false;
                self.generation[p] = self.generation[p].wrapping_add(1);
                self.free_list.push(p as u32);
                self.active.swap_remove(k);
                f(id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ended(w: &mut PlayingWorld) -> Vec<PlayingId> {
        let mut done = Vec::new();
        w.load_done(&mut done);
        let mut out = Vec::new();
        w.collect_ended(&done, |p| out.push(p));
        out
    }

    #[test]
    fn ends_when_voices_and_timed_actions_are_done() {
        let mut w = PlayingWorld::new(4, 8);
        let p = w.alloc().unwrap();
        w.add_voice(p.index, 3);
        w.add_sent(p.index);
        assert!(ended(&mut w).is_empty(), "ボイスが残っている");

        w.voice_ended(3);
        assert!(ended(&mut w).is_empty(), "時刻付きアクションが未実行");

        w.shared().mark_done(p.index);
        assert_eq!(ended(&mut w), vec![p]);
        assert!(!w.is_live(p));

        // 再利用したスロットは世代が変わり、カウンタは 0 から。
        let q = w.alloc().unwrap();
        assert_eq!(q.index, p.index);
        assert_ne!(q.generation, p.generation);
        assert_eq!(ended(&mut w), vec![q], "何もしない Playing はすぐ終わる");
    }

    #[test]
    fn capacity_limit() {
        let mut w = PlayingWorld::new(2, 8);
        assert!(w.alloc().is_some());
        assert!(w.alloc().is_some());
        assert!(w.alloc().is_none());
    }
}
