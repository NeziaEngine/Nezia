//! ボイスのエフェクト (Clip の雛形から作るもの) の ID プール。サウンドスレッドが持つ。
//!
//! メインスレッドが発行する `EffectId` は `[0, MAX_EFFECTS)`。こちらは
//! `[MAX_EFFECTS, MAX_EFFECTS + MAX_VOICE_EFFECTS)` を使うので両者は衝突しない。
//! 起動時に全件を確保し、発音・終了の経路では確保も解放もしない。

use super::{EffectId, MAX_EFFECTS, MAX_VOICE_EFFECTS};

pub(crate) struct VoiceEffectPool {
    free: Vec<u32>,
    generation: Vec<u32>,
}

impl VoiceEffectPool {
    pub(crate) fn new() -> Self {
        Self {
            // 小さい番号から使う (pop が末尾から取るので逆順に積む)。
            free: (0..MAX_VOICE_EFFECTS as u32).rev().collect(),
            generation: vec![0; MAX_VOICE_EFFECTS],
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        use crate::memory::vec_cap_bytes;
        vec_cap_bytes(&self.free) + vec_cap_bytes(&self.generation)
    }

    /// このプールが発行した ID か (メインスレッドが追加したエフェクトと見分ける)。
    #[inline]
    pub(crate) fn owns(id: EffectId) -> bool {
        (id.index as usize) >= MAX_EFFECTS
    }

    pub(crate) fn alloc(&mut self) -> Option<EffectId> {
        let i = self.free.pop()?;
        Some(EffectId {
            index: MAX_EFFECTS as u32 + i,
            generation: self.generation[i as usize],
        })
    }

    pub(crate) fn free(&mut self, id: EffectId) {
        let Some(i) = (id.index as usize).checked_sub(MAX_EFFECTS) else {
            return;
        };
        if self.generation.get(i) != Some(&id.generation) {
            return;
        }
        self.generation[i] = self.generation[i].wrapping_add(1);
        // free の容量は全件ぶん確保済みなので、ここで再確保は起きない。
        self.free.push(i as u32);
    }

    #[cfg(test)]
    pub(crate) fn available(&self) -> usize {
        self.free.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_do_not_overlap_main_range_and_recycle_with_new_generation() {
        let mut p = VoiceEffectPool::new();
        let a = p.alloc().unwrap();
        assert_eq!(a.index as usize, MAX_EFFECTS);
        assert!(VoiceEffectPool::owns(a));
        p.free(a);
        p.free(a); // 二重解放は無視
        assert_eq!(p.available(), MAX_VOICE_EFFECTS);
        let b = p.alloc().unwrap();
        assert_eq!(b.index, a.index);
        assert_ne!(b.generation, a.generation);
        for _ in 1..MAX_VOICE_EFFECTS {
            assert!(p.alloc().is_some());
        }
        assert!(p.alloc().is_none(), "尽きたら None");
    }
}
