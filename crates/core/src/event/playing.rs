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
    /// Playing の最初のボイスのスロット (`NONE` で無し)。ボイスは `next_voice` でつなぐ。
    head: Box<[u32]>,
    /// ボイスのスロット → 同じ Playing の次のボイスのスロット (`NONE` で終わり)。
    next_voice: Box<[u32]>,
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
            head: vec![NONE; max_playing].into_boxed_slice(),
            next_voice: vec![NONE; max_sources].into_boxed_slice(),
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
            + boxed_slice_bytes(&self.head)
            + boxed_slice_bytes(&self.next_voice)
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
        self.head[i] = NONE;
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
        let (p, v) = (playing as usize, voice as usize);
        if v >= self.voice_playing.len() || p >= self.head.len() {
            return;
        }
        self.voice_playing[v] = playing;
        self.next_voice[v] = self.head[p];
        self.head[p] = voice;
        self.voices[p] = self.voices[p].saturating_add(1);
    }

    #[cfg(test)]
    /// 生きている Playing のボイスのスロットを `f` に渡す (Playing が終わっていれば何もしない)。
    pub(crate) fn for_each_voice(&self, id: PlayingId, mut f: impl FnMut(u32)) {
        if !self.is_live(id) {
            return;
        }
        let mut v = self.head[id.index as usize];
        while v != NONE {
            f(v);
            v = self.next_voice[v as usize];
        }
    }

    /// 同じ Playing の、`voice` の次のボイスのスロット。
    pub(crate) fn voice_after(&self, voice: u32) -> Option<u32> {
        let v = *self.next_voice.get(voice as usize)?;
        (v != NONE).then_some(v)
    }

    /// 生きている Playing の最初のボイスのスロット (ボイスが無ければ `None`)。
    /// 暗黙の Play (`play_sound`) の Playing はボイスが 1 つだけ。
    pub(crate) fn first_voice(&self, id: PlayingId) -> Option<u32> {
        if !self.is_live(id) {
            return None;
        }
        let v = self.head[id.index as usize];
        (v != NONE).then_some(v)
    }

    /// 何も起きていない Playing をその場で返す (発音に失敗した `play_sound` 用)。
    /// 通知は出さない。ボイスか送ったアクションがあれば何もしない。
    pub(crate) fn release_unused(&mut self, id: PlayingId) {
        let i = id.index as usize;
        if !self.is_live(id) || self.voices[i] != 0 || self.sent[i] != 0 {
            return;
        }
        if let Some(k) = self.active.iter().rposition(|&p| p == id.index) {
            self.active.swap_remove(k);
        }
        self.live[i] = false;
        self.generation[i] = self.generation[i].wrapping_add(1);
        self.free_list.push(id.index);
    }

    /// 時刻付きアクションをサウンドスレッドへ送った。
    pub(crate) fn add_sent(&mut self, playing: u32) {
        self.sent[playing as usize] = self.sent[playing as usize].saturating_add(1);
    }

    /// ボイスが終わった (ボイスのスロットを Playing から外す)。ボイスを生んだ Playing を返す
    /// (Playing はまだ生きている。終わるのは `collect_ended` で)。
    pub(crate) fn voice_ended(&mut self, voice: u32) -> Option<PlayingId> {
        let v = self.voice_playing.get_mut(voice as usize)?;
        let p = std::mem::replace(v, NONE);
        if p == NONE {
            return None;
        }
        let id = PlayingId {
            index: p,
            generation: self.generation[p as usize],
        };
        let pi = p as usize;
        self.voices[pi] = self.voices[pi].saturating_sub(1);
        // 一覧から外す (1 つの Playing のボイスは少ないので先頭からたどる)。
        let next = std::mem::replace(&mut self.next_voice[voice as usize], NONE);
        if self.head[pi] == voice {
            self.head[pi] = next;
            return Some(id);
        }
        let mut cur = self.head[pi];
        while cur != NONE {
            let n = self.next_voice[cur as usize];
            if n == voice {
                self.next_voice[cur as usize] = next;
                break;
            }
            cur = n;
        }
        Some(id)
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

    fn voices(w: &PlayingWorld, p: PlayingId) -> Vec<u32> {
        let mut out = Vec::new();
        w.for_each_voice(p, |v| out.push(v));
        out.sort_unstable();
        out
    }

    #[test]
    fn tracks_voices_of_each_playing() {
        let mut w = PlayingWorld::new(4, 8);
        let p = w.alloc().unwrap();
        let q = w.alloc().unwrap();
        w.add_voice(p.index, 1);
        w.add_voice(q.index, 2);
        w.add_voice(p.index, 3);
        w.add_voice(p.index, 5);
        assert_eq!(voices(&w, p), vec![1, 3, 5]);
        assert_eq!(voices(&w, q), vec![2]);

        w.voice_ended(3); // 中ほど
        assert_eq!(voices(&w, p), vec![1, 5]);
        w.voice_ended(5); // 先頭 (後から足したものが先頭)
        assert_eq!(voices(&w, p), vec![1]);
        assert_eq!(w.first_voice(p), Some(1));
        w.voice_ended(1);
        assert_eq!(w.first_voice(p), None);
        assert_eq!(voices(&w, q), vec![2]);
    }

    #[test]
    fn release_unused_frees_without_notification() {
        let mut w = PlayingWorld::new(1, 8);
        let p = w.alloc().unwrap();
        w.release_unused(p);
        assert!(!w.is_live(p));
        assert!(ended(&mut w).is_empty());
        assert!(w.alloc().is_some(), "スロットが戻っている");
    }

    #[test]
    fn capacity_limit() {
        let mut w = PlayingWorld::new(2, 8);
        assert!(w.alloc().is_some());
        assert!(w.alloc().is_some());
        assert!(w.alloc().is_none());
    }
}
