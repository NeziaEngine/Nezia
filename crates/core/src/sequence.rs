//! Sequence Container の Continuous (子を続けて鳴らす)。設計は `docs/design/core/container.md`。
//!
//! 制御側が投稿時に子を平らなリストへ解決し、[`SequenceShared`] の自分のスロットへ書いてから
//! `Command::PlaySequence` を送る。サウンドスレッドは [`SequenceWorld`] に再生の状態を持ち、子が
//! 終わったフレームから次の子を鳴らす (処理は `audio_thread/sequence.rs`)。
//!
//! 1 回の再生はボイスのスロットを 2 つ使い、子ごとに交互に鳴らす。

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::emitter::OverrideRow;
use crate::entity::EntityId;
use crate::sound_object::{MAX_SEQUENCE_CHILDREN, SoundId};

/// 解決済みの子 (Clip) を 4 B に詰めたもの: 定義表の位置 20 bit + 世代の下位 12 bit。
/// 鳴り始めるまでに Clip が解除・再利用されていれば、世代が合わないので飛ばす。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChildRef(u32);

impl ChildRef {
    const SLOT_BITS: u32 = 20;

    /// 定義表の位置が 20 bit に収まらなければ `None`。
    pub(crate) fn new(clip: SoundId) -> Option<Self> {
        (clip.index < 1 << Self::SLOT_BITS)
            .then_some(Self(clip.index | clip.generation << Self::SLOT_BITS))
    }
    pub(crate) fn slot(self) -> u32 {
        self.0 & ((1 << Self::SLOT_BITS) - 1)
    }
    pub(crate) fn matches(self, generation: u32) -> bool {
        self.0 >> Self::SLOT_BITS == generation & (u32::MAX >> Self::SLOT_BITS)
    }
}

/// 解決済みの子のリスト (スロットごとに `MAX_SEQUENCE_CHILDREN` 件)。制御側が書き、
/// サウンドスレッドが読む。空いているスロットに書いてからコマンドを送るので、書き込みは
/// リングの同期で見える。
pub(crate) struct SequenceShared {
    children: Box<[AtomicU32]>,
}

impl SequenceShared {
    fn index(slot: u16, i: usize) -> usize {
        usize::from(slot) * MAX_SEQUENCE_CHILDREN + i
    }
    fn write(&self, slot: u16, i: usize, child: ChildRef) {
        self.children[Self::index(slot, i)].store(child.0, Ordering::Relaxed);
    }
    #[inline]
    pub(crate) fn child(&self, slot: u16, i: usize) -> ChildRef {
        ChildRef(self.children[Self::index(slot, i)].load(Ordering::Relaxed))
    }
    pub(crate) fn memory_bytes(&self) -> usize {
        crate::memory::boxed_slice_bytes(&self.children)
    }
}

/// 制御側: 同時に再生している Sequence のスロットの発行と回収。
pub(crate) struct SequenceSlots {
    shared: Arc<SequenceShared>,
    /// スロット → 1 つ目のボイスのスロット (`FREE` で空き)。
    primary: Box<[u32]>,
    live: usize,
    /// 2 つ目のボイスのビット (ボイスのスロット添字)。終わっても通知しない。
    companion: Vec<u64>,
}

const FREE: u32 = u32::MAX;

impl SequenceSlots {
    pub(crate) fn new(max_sequences: usize, max_sources: usize) -> Self {
        Self {
            shared: Arc::new(SequenceShared {
                children: (0..max_sequences * MAX_SEQUENCE_CHILDREN)
                    .map(|_| AtomicU32::new(0))
                    .collect(),
            }),
            primary: vec![FREE; max_sequences].into_boxed_slice(),
            live: 0,
            companion: vec![0; max_sources.div_ceil(64)],
        }
    }

    pub(crate) fn shared(&self) -> Arc<SequenceShared> {
        Arc::clone(&self.shared)
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        self.shared.memory_bytes()
            + crate::memory::boxed_slice_bytes(&self.primary)
            + crate::memory::vec_cap_bytes(&self.companion)
    }

    /// 空いているスロット。上限なら `None`。
    pub(crate) fn find_free(&self) -> Option<u16> {
        if self.live == self.primary.len() {
            return None;
        }
        self.primary
            .iter()
            .position(|&v| v == FREE)
            .map(|i| i as u16)
    }

    /// `find_free` のスロットを使い始める。`children` は `MAX_SEQUENCE_CHILDREN` 件以内。
    pub(crate) fn occupy(&mut self, slot: u16, voices: [EntityId; 2], children: &[ChildRef]) {
        for (i, &c) in children.iter().enumerate() {
            self.shared.write(slot, i, c);
        }
        self.primary[usize::from(slot)] = voices[0].index;
        self.live += 1;
        self.companion[voices[1].index as usize / 64] |= 1 << (voices[1].index % 64);
    }

    /// ボイスが終わった。Sequence の 1 つ目ならスロットを空ける。2 つ目なら `true` を返す
    /// (ゲーム側から見えるボイスは 1 つなので、終わりを通知しない)。
    pub(crate) fn voice_ended(&mut self, voice: u32) -> bool {
        let (w, bit) = (voice as usize / 64, 1u64 << (voice % 64));
        if self.companion[w] & bit != 0 {
            self.companion[w] &= !bit;
            return true;
        }
        if self.live > 0
            && let Some(p) = self.primary.iter_mut().find(|p| **p == voice)
        {
            *p = FREE;
            self.live -= 1;
        }
        false
    }
}

/// 再生の前後のつなぎ方 (出力フレーム単位)。両方 0 ならすき間なくつなぐ。
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct JoinFrames {
    pub gap: u32,
    pub crossfade: u32,
}

/// サウンドスレッド: 1 回の再生の状態。毎コールバックで全部の値を使うので 1 件をまとめて置く。
#[derive(Debug, Clone, Copy)]
pub(crate) struct SequenceState {
    /// 交互に使うボイス。`[0]` がゲーム側から見えるボイス。
    pub voices: [EntityId; 2],
    /// 今の子を鳴らしているほう。
    pub current: u8,
    pub looping: bool,
    /// 子の数と、今の子の位置。
    pub len: u8,
    pub cursor: u8,
    pub emitter_slot: u32,
    pub volume_scale: f32,
    pub pitch_scale: f32,
    pub join: JoinFrames,
    /// 次の子までの無音の残り (フレーム)。
    pub gap_left: u32,
    /// クロスフェードの長さ (前の子のバッファのフレーム数)。`0.0` でフェード中でない。
    pub fade_src: f32,
    /// Playing の操作で変えた優先度・3D 設定。次の子にも効かせる (`apply_playing_overrides`)。
    pub overrides: OverrideRow,
}

/// 再生中の Sequence (サウンドスレッド)。スロットは制御側が発行する。
pub(crate) struct SequenceWorld {
    states: Box<[Option<SequenceState>]>,
    /// 再生中のスロット。
    active: Vec<u16>,
    pub(crate) shared: Arc<SequenceShared>,
}

impl SequenceWorld {
    pub(crate) fn new(max_sequences: usize, shared: Arc<SequenceShared>) -> Self {
        Self {
            states: vec![None; max_sequences].into_boxed_slice(),
            active: Vec::with_capacity(max_sequences),
            shared,
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        crate::memory::boxed_slice_bytes(&self.states) + crate::memory::vec_cap_bytes(&self.active)
    }

    pub(crate) fn active(&self) -> &[u16] {
        &self.active
    }

    pub(crate) fn insert(&mut self, slot: u16, state: SequenceState) {
        let s = &mut self.states[usize::from(slot)];
        if s.is_none() {
            self.active.push(slot);
        }
        *s = Some(state);
    }

    pub(crate) fn remove(&mut self, slot: u16) {
        self.states[usize::from(slot)] = None;
        self.active.retain(|&s| s != slot);
    }

    pub(crate) fn clear(&mut self) {
        for s in self.active.drain(..) {
            self.states[usize::from(s)] = None;
        }
    }

    pub(crate) fn get(&self, slot: u16) -> Option<&SequenceState> {
        self.states.get(usize::from(slot))?.as_ref()
    }

    pub(crate) fn get_mut(&mut self, slot: u16) -> Option<&mut SequenceState> {
        self.states.get_mut(usize::from(slot))?.as_mut()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn voice(index: u32) -> EntityId {
        EntityId {
            index,
            generation: 0,
        }
    }

    #[test]
    fn child_ref_detects_reused_clip() {
        let id = |index, generation| SoundId { index, generation };
        let c = ChildRef::new(id(77, 4095 + 3)).unwrap();
        assert_eq!(c.slot(), 77);
        assert!(c.matches(4095 + 3));
        assert!(!c.matches(4095 + 4));
        assert!(ChildRef::new(id(1 << 20, 0)).is_none());
    }

    #[test]
    fn slots_are_limited_and_reused_after_the_first_voice_ends() {
        let mut s = SequenceSlots::new(2, 128);
        for (slot, v) in [(0, [1, 70]), (1, [2, 71])] {
            assert_eq!(s.find_free(), Some(slot));
            s.occupy(slot, v.map(voice), &[]);
        }
        assert_eq!(s.find_free(), None);
        assert!(s.voice_ended(70), "2 つ目は通知しない");
        assert_eq!(s.find_free(), None);
        assert!(!s.voice_ended(1));
        assert_eq!(s.find_free(), Some(0));
        assert!(!s.voice_ended(70), "次に使うボイスには残らない");
    }
}
