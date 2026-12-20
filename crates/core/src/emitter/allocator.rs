//! メインスレッド側のエミッター ID の発行・回収。

use super::{EmitterId, GLOBAL_EMITTER_SLOT};

/// エミッターのスロットを発行・回収する。
///
/// スロットは `destroy` した時点ではまだ返らない。サウンドスレッドが「そのエミッターの
/// ボイスがすべて終わった」ことを解放ビットで知らせてから `free_slot` で返す
/// (フェード中のボイスが残っているうちに同じスロットが再利用されて、音の位置が飛ぶのを防ぐ)。
pub(crate) struct EmitterAllocator {
    generation: Box<[u32]>,
    in_use: Box<[bool]>,
    /// `destroy` 済みで解放待ち。新しい再生・姿勢更新は受け付けない。
    destroyed: Box<[bool]>,
    /// Source Override の 3D 有無 (0 = 上書きなし / 1 = 2D / 2 = 3D)。ボイスのライブ
    /// パラメータを発音時に priming するためメイン側にも持つ (上書きの本体はサウンドスレッド)。
    spatial_override: Box<[u8]>,
    free_list: Vec<u32>,
    next_index: u32,
}

impl EmitterAllocator {
    pub(crate) fn with_capacity(max_emitters: usize) -> Self {
        let mut in_use = vec![false; max_emitters].into_boxed_slice();
        // グローバルエミッターは常に使用中。
        in_use[GLOBAL_EMITTER_SLOT as usize] = true;
        Self {
            generation: vec![0; max_emitters].into_boxed_slice(),
            in_use,
            destroyed: vec![false; max_emitters].into_boxed_slice(),
            spatial_override: vec![0; max_emitters].into_boxed_slice(),
            free_list: Vec::with_capacity(max_emitters),
            next_index: GLOBAL_EMITTER_SLOT + 1,
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        crate::memory::boxed_slice_bytes(&self.generation)
            + crate::memory::boxed_slice_bytes(&self.in_use)
            + crate::memory::boxed_slice_bytes(&self.destroyed)
            + crate::memory::boxed_slice_bytes(&self.spatial_override)
            + crate::memory::vec_cap_bytes(&self.free_list)
    }

    pub(crate) fn global(&self) -> EmitterId {
        EmitterId {
            index: GLOBAL_EMITTER_SLOT,
            generation: self.generation[GLOBAL_EMITTER_SLOT as usize],
        }
    }

    /// 新しいエミッターを確保する。上限なら `None`。
    pub(crate) fn alloc(&mut self) -> Option<EmitterId> {
        let index = if let Some(i) = self.free_list.pop() {
            i
        } else if (self.next_index as usize) < self.generation.len() {
            let i = self.next_index;
            self.next_index += 1;
            i
        } else {
            return None;
        };
        self.in_use[index as usize] = true;
        self.spatial_override[index as usize] = 0;
        Some(EmitterId {
            index,
            generation: self.generation[index as usize],
        })
    }

    /// 再生・姿勢更新を受け付ける状態か (使用中・世代一致・未 destroy)。
    #[inline]
    pub(crate) fn is_live(&self, id: EmitterId) -> bool {
        let i = id.index as usize;
        i < self.generation.len()
            && self.in_use[i]
            && !self.destroyed[i]
            && self.generation[i] == id.generation
    }

    /// Source Override の 3D 有無を記録する (`None` で上書きなし)。
    pub(crate) fn set_spatial_override(&mut self, slot: u32, spatial: Option<bool>) {
        if let Some(v) = self.spatial_override.get_mut(slot as usize) {
            *v = match spatial {
                None => 0,
                Some(false) => 1,
                Some(true) => 2,
            };
        }
    }

    /// Source Override で 3D 有無が上書きされていればその値。
    #[inline]
    pub(crate) fn spatial_override(&self, slot: u32) -> Option<bool> {
        match self.spatial_override.get(slot as usize) {
            Some(1) => Some(false),
            Some(2) => Some(true),
            _ => None,
        }
    }

    /// destroy 済みにする。グローバルエミッター・無効な ID は `false`。
    pub(crate) fn destroy(&mut self, id: EmitterId) -> bool {
        if id.index == GLOBAL_EMITTER_SLOT || !self.is_live(id) {
            return false;
        }
        self.destroyed[id.index as usize] = true;
        true
    }

    /// サウンドスレッドの解放通知を受けてスロットを返す。
    pub(crate) fn free_slot(&mut self, index: u32) {
        let i = index as usize;
        if index == GLOBAL_EMITTER_SLOT || i >= self.generation.len() || !self.in_use[i] {
            return;
        }
        self.generation[i] = self.generation[i].wrapping_add(1);
        self.in_use[i] = false;
        self.destroyed[i] = false;
        self.free_list.push(index);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_is_live_and_not_destroyable() {
        let mut a = EmitterAllocator::with_capacity(4);
        let g = a.global();
        assert!(a.is_live(g));
        assert!(!a.destroy(g));
    }

    #[test]
    fn destroyed_is_not_live_until_freed_then_generation_bumps() {
        let mut a = EmitterAllocator::with_capacity(4);
        let e = a.alloc().unwrap();
        assert!(a.destroy(e));
        assert!(!a.is_live(e));
        // 解放前は同じスロットを再利用しない。
        let other = a.alloc().unwrap();
        assert_ne!(other.index, e.index);
        a.free_slot(e.index);
        let reused = a.alloc().unwrap();
        assert_eq!(reused.index, e.index);
        assert_eq!(reused.generation, e.generation + 1);
        assert!(!a.is_live(e));
    }

    #[test]
    fn spatial_override_is_cleared_on_reuse() {
        let mut a = EmitterAllocator::with_capacity(4);
        let e = a.alloc().unwrap();
        assert_eq!(a.spatial_override(e.index), None);
        a.set_spatial_override(e.index, Some(false));
        assert_eq!(a.spatial_override(e.index), Some(false));
        assert!(a.destroy(e));
        a.free_slot(e.index);
        let r = a.alloc().unwrap();
        assert_eq!(r.index, e.index);
        assert_eq!(a.spatial_override(r.index), None);
    }

    #[test]
    fn capacity_includes_global() {
        let mut a = EmitterAllocator::with_capacity(3);
        assert!(a.alloc().is_some());
        assert!(a.alloc().is_some());
        assert!(a.alloc().is_none());
    }
}
