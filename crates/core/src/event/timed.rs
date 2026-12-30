//! 時刻付きアクションの表 (サウンドスレッド)。
//!
//! 遅延付きのアクションは、すべてサウンドスレッドが DSP フレームを指定して実行する
//! (制御スレッドのタイマーでは精度が落ちるため)。起動時に全件確保し、以後は確保しない。
//! コールバックごとに、そのコールバックの範囲に入った時刻のものを時刻順に取り出す。

use super::MAX_TIMED_ACTIONS;

/// サウンドスレッドで実行するアクション (サウンド・Snapshot はスロット番号に解決済み)。
/// `sound = u32::MAX` は「どのサウンドでもよい」。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum SoundAction {
    Stop {
        sound: u32,
        global: bool,
        fade_frames: u32,
    },
    Pause {
        sound: u32,
        global: bool,
    },
    Resume {
        sound: u32,
        global: bool,
    },
    /// `seconds` はボイスのバッファの時間軸 (サンプルレートはボイスごとに違う)。
    Seek {
        sound: u32,
        seconds: f32,
    },
    /// `snapshot` / `generation` は Snapshot の ID (完了の通知に載せる)。
    ApplySnapshot {
        snapshot: u32,
        generation: u32,
        fade_samples: u32,
    },
    /// `generation` は Playing の世代 (通知に載せる)。
    Notify {
        tag: u32,
        generation: u32,
    },
}

const _: () = assert!(std::mem::size_of::<SoundAction>() <= 16);

/// 時刻付きアクション 1 件。
#[derive(Debug, Clone, Copy)]
pub(crate) struct TimedAction {
    pub frame: u64,
    pub action: SoundAction,
    pub playing: u32,
    pub emitter: u32,
    /// 順序柵の番号 (`post_event` を呼んだ時点の停止番号)。
    pub fence: u32,
}

/// 時刻付きアクションの表 (SoA、固定長)。
pub(crate) struct TimedActionWorld {
    frame: Vec<u64>,
    action: Vec<SoundAction>,
    playing: Vec<u32>,
    emitter: Vec<u32>,
    fence: Vec<u32>,
    /// 登録順。同じ時刻のアクションを登録順に実行するために使う。
    seq: Vec<u32>,
    next_seq: u32,
    /// 取り出し用の作業領域 (`(frame, seq, アクション)`)。
    due: Vec<(u64, u32, TimedAction)>,
}

impl TimedActionWorld {
    pub(crate) fn new() -> Self {
        Self {
            frame: Vec::with_capacity(MAX_TIMED_ACTIONS),
            action: Vec::with_capacity(MAX_TIMED_ACTIONS),
            playing: Vec::with_capacity(MAX_TIMED_ACTIONS),
            emitter: Vec::with_capacity(MAX_TIMED_ACTIONS),
            fence: Vec::with_capacity(MAX_TIMED_ACTIONS),
            seq: Vec::with_capacity(MAX_TIMED_ACTIONS),
            next_seq: 0,
            due: Vec::with_capacity(MAX_TIMED_ACTIONS),
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        use crate::memory::vec_cap_bytes;
        vec_cap_bytes(&self.frame)
            + vec_cap_bytes(&self.action)
            + vec_cap_bytes(&self.playing)
            + vec_cap_bytes(&self.emitter)
            + vec_cap_bytes(&self.fence)
            + vec_cap_bytes(&self.seq)
            + vec_cap_bytes(&self.due)
    }

    pub(crate) fn len(&self) -> usize {
        self.frame.len()
    }

    /// 1 件積む。満杯なら `false` (確保はしない)。
    pub(crate) fn push(&mut self, a: TimedAction) -> bool {
        if self.frame.len() >= MAX_TIMED_ACTIONS {
            return false;
        }
        self.frame.push(a.frame);
        self.action.push(a.action);
        self.playing.push(a.playing);
        self.emitter.push(a.emitter);
        self.fence.push(a.fence);
        self.seq.push(self.next_seq);
        self.next_seq = self.next_seq.wrapping_add(1);
        true
    }

    fn remove(&mut self, i: usize) -> TimedAction {
        self.seq.swap_remove(i);
        TimedAction {
            frame: self.frame.swap_remove(i),
            action: self.action.swap_remove(i),
            playing: self.playing.swap_remove(i),
            emitter: self.emitter.swap_remove(i),
            fence: self.fence.swap_remove(i),
        }
    }

    /// `frame < until` のものを時刻順 (同時刻は登録順) に取り出して `f` に渡す。
    /// 取り出しは事前確保した作業領域で行い、確保はしない。
    pub(crate) fn drain_due(&mut self, until: u64, mut f: impl FnMut(TimedAction)) {
        self.due.clear();
        let mut w = 0;
        for r in 0..self.frame.len() {
            if self.frame[r] < until {
                self.due.push((
                    self.frame[r],
                    self.seq[r],
                    TimedAction {
                        frame: self.frame[r],
                        action: self.action[r],
                        playing: self.playing[r],
                        emitter: self.emitter[r],
                        fence: self.fence[r],
                    },
                ));
            } else {
                // 残すものを前に詰める (順序はどうでもよい)。
                self.frame[w] = self.frame[r];
                self.action[w] = self.action[r];
                self.playing[w] = self.playing[r];
                self.emitter[w] = self.emitter[r];
                self.fence[w] = self.fence[r];
                self.seq[w] = self.seq[r];
                w += 1;
            }
        }
        if self.due.is_empty() {
            return;
        }
        self.frame.truncate(w);
        self.action.truncate(w);
        self.playing.truncate(w);
        self.emitter.truncate(w);
        self.fence.truncate(w);
        self.seq.truncate(w);
        self.due.sort_unstable_by_key(|&(fr, seq, _)| (fr, seq));
        for &(_, _, a) in &self.due {
            f(a);
        }
        self.due.clear();
    }

    /// Playing `slot` のアクションをすべて捨てて `f` に渡す (テスト用。本番は `cancel_stopped`)。
    #[cfg(test)]
    pub(crate) fn cancel_playing(&mut self, slot: u32, mut f: impl FnMut(TimedAction)) {
        for i in (0..self.playing.len()).rev() {
            if self.playing[i] == slot {
                f(self.remove(i));
            }
        }
    }

    /// 直接経路の停止で取り出したビット (`playings` / `emitters`) に当たるアクションを捨てて
    /// `f` に渡す。どちらの停止も、その停止より前に呼ばれたもの (順序柵の番号が停止番号より前) だけ。
    pub(crate) fn cancel_stopped(
        &mut self,
        playings: &[u64],
        emitters: &[u64],
        playing_stop_seq: impl Fn(u32) -> u32,
        emitter_stop_seq: impl Fn(u32) -> u32,
        mut f: impl FnMut(TimedAction),
    ) {
        use crate::direct::{bit, seq_before};
        for i in (0..self.frame.len()).rev() {
            let (p, e) = (self.playing[i], self.emitter[i]);
            if (bit(playings, p) && seq_before(self.fence[i], playing_stop_seq(p)))
                || (bit(emitters, e) && seq_before(self.fence[i], emitter_stop_seq(e)))
            {
                f(self.remove(i));
            }
        }
    }

    /// エミッター `slot` で呼ばれたアクションをすべて捨てて `f` に渡す (エミッターの破棄)。
    pub(crate) fn cancel_emitter(&mut self, slot: u32, mut f: impl FnMut(TimedAction)) {
        for i in (0..self.emitter.len()).rev() {
            if self.emitter[i] == slot {
                f(self.remove(i));
            }
        }
    }

    /// すべて捨てる (`StopAll`)。
    pub(crate) fn clear(&mut self, mut f: impl FnMut(TimedAction)) {
        while !self.frame.is_empty() {
            f(self.remove(self.frame.len() - 1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notify(frame: u64, tag: u32, playing: u32) -> TimedAction {
        TimedAction {
            frame,
            action: SoundAction::Notify { tag, generation: 0 },
            playing,
            emitter: 0,
            fence: 0,
        }
    }

    fn tags(w: &mut TimedActionWorld, until: u64) -> Vec<u32> {
        let mut out = Vec::new();
        w.drain_due(until, |a| {
            if let SoundAction::Notify { tag, .. } = a.action {
                out.push(tag);
            }
        });
        out
    }

    #[test]
    fn drains_due_in_time_then_insertion_order() {
        let mut w = TimedActionWorld::new();
        assert!(w.push(notify(300, 3, 0)));
        assert!(w.push(notify(100, 1, 0)));
        assert!(w.push(notify(200, 2, 0)));
        assert!(w.push(notify(100, 10, 0)));
        assert!(w.push(notify(900, 9, 0)));
        assert_eq!(tags(&mut w, 301), vec![1, 10, 2, 3]);
        assert_eq!(w.len(), 1);
        assert!(tags(&mut w, 900).is_empty(), "until は含まない");
        assert_eq!(tags(&mut w, 901), vec![9]);
    }

    #[test]
    fn cancel_stopped_respects_fence() {
        let mut w = TimedActionWorld::new();
        let mut a = notify(10, 1, 0);
        a.emitter = 2;
        a.fence = 4; // 停止 (番号 5) より前に呼ばれた
        let mut b = a;
        b.fence = 5; // 停止の後に呼ばれた
        let mut c = notify(10, 3, 7); // Playing 7 のもの
        c.emitter = 9;
        let mut d = c;
        d.fence = 6; // 同じスロットを使い回した、停止 (番号 6) より後の Playing
        assert!(w.push(a) && w.push(b) && w.push(c) && w.push(d));
        let emitters = [1u64 << 2];
        let playings = [1u64 << 7];
        let mut gone = Vec::new();
        w.cancel_stopped(
            &playings,
            &emitters,
            |_| 6,
            |_| 5,
            |x| gone.push((x.playing, x.fence)),
        );
        gone.sort_unstable();
        assert_eq!(gone, vec![(0, 4), (7, 0)]);
        assert_eq!(w.len(), 2, "停止の後に呼ばれたアクションは残る");
    }

    #[test]
    fn full_table_rejects_and_cancel_removes_one_playing() {
        let mut w = TimedActionWorld::new();
        for i in 0..MAX_TIMED_ACTIONS {
            assert!(w.push(notify(10, i as u32, (i % 2) as u32)));
        }
        assert!(!w.push(notify(10, 0, 0)), "満杯");
        let mut n = 0;
        w.cancel_playing(1, |a| {
            assert_eq!(a.playing, 1);
            n += 1;
        });
        assert_eq!(n, MAX_TIMED_ACTIONS / 2);
        assert_eq!(w.len(), MAX_TIMED_ACTIONS / 2);
        let mut m = 0;
        w.clear(|_| m += 1);
        assert_eq!(m, MAX_TIMED_ACTIONS / 2);
        assert_eq!(w.len(), 0);
    }
}
