//! Switch Group: 値によって鳴らす音を変えるための値の置き場。設計は `docs/design/core/container.md`。
//!
//! Group ごとに **全体の値** を 1 つ持ち、エミッターごとに最大 [`MAX_EMITTER_SWITCHES`] 件まで
//! 上書きできる (Wwise の State と Switch を 1 つにまとめたもの)。
//!
//! 値の変更は再生と同じ要求の列を通り、呼んだ順に反映される。上書きの枠の割り当てだけは、
//! 上限を呼び出し時に返せるようゲーム側で行う ([`SwitchWorld::reserve`])。

use crate::emitter::EmitterId;

/// エミッター 1 つが上書きできる Group の数。
pub const MAX_EMITTER_SWITCHES: usize = 4;

/// Switch Group のハンドル。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SwitchGroupId {
    pub index: u32,
    pub generation: u32,
}

/// 空いている上書きの枠。
const NO_GROUP: u16 = u16::MAX;

#[derive(Debug, Clone, Copy)]
struct Group {
    generation: u32,
    /// 全体の値。
    value: u16,
    live: bool,
}

type Row<T> = [T; MAX_EMITTER_SWITCHES];
const EMPTY_KEYS: Row<u16> = [NO_GROUP; MAX_EMITTER_SWITCHES];
const EMPTY_VALUES: Row<(u16, u16)> = [(NO_GROUP, 0); MAX_EMITTER_SWITCHES];

pub(crate) struct SwitchWorld {
    groups: Vec<Group>,
    free_list: Vec<u32>,
    /// ゲーム側: エミッターの各枠を使っている Group。初めて上書きしたときに伸ばす。
    reserved: Vec<Row<u16>>,
    /// 制御側: 各枠の (Group, 値)。要求を処理した時点で書く。
    values: Vec<Row<(u16, u16)>>,
}

impl SwitchWorld {
    pub(crate) fn new() -> Self {
        Self {
            groups: Vec::new(),
            free_list: Vec::new(),
            reserved: Vec::new(),
            values: Vec::new(),
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        use crate::memory::vec_cap_bytes;
        vec_cap_bytes(&self.groups)
            + vec_cap_bytes(&self.free_list)
            + vec_cap_bytes(&self.reserved)
            + vec_cap_bytes(&self.values)
    }

    pub(crate) fn register(&mut self, value: u16) -> Option<SwitchGroupId> {
        if let Some(index) = self.free_list.pop() {
            let g = &mut self.groups[index as usize];
            g.value = value;
            g.live = true;
            return Some(SwitchGroupId {
                index,
                generation: g.generation,
            });
        }
        let index = self.groups.len() as u32;
        if index >= u32::from(NO_GROUP) {
            return None;
        }
        self.groups.push(Group {
            generation: 0,
            value,
            live: true,
        });
        Some(SwitchGroupId {
            index,
            generation: 0,
        })
    }

    pub(crate) fn unregister(&mut self, id: SwitchGroupId) -> bool {
        if !self.is_live(id) {
            return false;
        }
        let g = &mut self.groups[id.index as usize];
        g.live = false;
        g.generation = g.generation.wrapping_add(1);
        self.free_list.push(id.index);
        // 番号が再利用されたとき、前の Group の上書きが効かないようにする。
        let key = id.index as u16;
        for k in self.reserved.iter_mut().flatten().filter(|k| **k == key) {
            *k = NO_GROUP;
        }
        for v in self.values.iter_mut().flatten().filter(|v| v.0 == key) {
            v.0 = NO_GROUP;
        }
        true
    }

    pub(crate) fn is_live(&self, id: SwitchGroupId) -> bool {
        self.groups
            .get(id.index as usize)
            .is_some_and(|g| g.live && g.generation == id.generation)
    }

    // ── ゲーム側 (呼び出し時) ───────────────────────────────────

    /// 上書きの枠を割り当てる (既に使っていれば同じ枠)。埋まっていれば `None`。
    pub(crate) fn reserve(&mut self, emitter: EmitterId, group: SwitchGroupId) -> Option<u8> {
        let e = emitter.index as usize;
        if self.reserved.len() <= e {
            self.reserved.resize(e + 1, EMPTY_KEYS);
        }
        let key = group.index as u16;
        let row = &mut self.reserved[e];
        let slot = row
            .iter()
            .position(|&k| k == key)
            .or_else(|| row.iter().position(|&k| k == NO_GROUP))?;
        row[slot] = key;
        Some(slot as u8)
    }

    /// 上書きの枠を返す。上書きしていなければ `None`。
    pub(crate) fn release(&mut self, emitter: EmitterId, group: SwitchGroupId) -> Option<u8> {
        let row = self.reserved.get_mut(emitter.index as usize)?;
        let slot = row.iter().position(|&k| k == group.index as u16)?;
        row[slot] = NO_GROUP;
        Some(slot as u8)
    }

    /// エミッターの枠をすべて返す (破棄時)。使っていた枠があれば `true`。
    pub(crate) fn release_all(&mut self, emitter: EmitterId) -> bool {
        self.reserved
            .get_mut(emitter.index as usize)
            .is_some_and(|row| std::mem::replace(row, EMPTY_KEYS) != EMPTY_KEYS)
    }

    // ── 制御側 (`update()`) ─────────────────────────────────────

    pub(crate) fn set_global(&mut self, group: SwitchGroupId, value: u16) {
        if self.is_live(group) {
            self.groups[group.index as usize].value = value;
        }
    }

    /// 上書きを書く (`value = None` で外す)。Group が既に解除されていれば何もしない。
    pub(crate) fn set_override(
        &mut self,
        emitter_slot: u32,
        slot: u8,
        group: SwitchGroupId,
        value: Option<u16>,
    ) {
        if !self.is_live(group) {
            return;
        }
        let e = emitter_slot as usize;
        if self.values.len() <= e {
            self.values.resize(e + 1, EMPTY_VALUES);
        }
        self.values[e][slot as usize] = match value {
            Some(v) => (group.index as u16, v),
            None => (NO_GROUP, 0),
        };
    }

    pub(crate) fn clear_overrides(&mut self, emitter_slot: u32) {
        if let Some(row) = self.values.get_mut(emitter_slot as usize) {
            *row = EMPTY_VALUES;
        }
    }

    /// エミッターから見た値 (上書きがあればそれ、なければ全体の値)。Group が無効なら `None`。
    pub(crate) fn value(&self, group: SwitchGroupId, emitter_slot: u32) -> Option<u16> {
        if !self.is_live(group) {
            return None;
        }
        let key = group.index as u16;
        self.values
            .get(emitter_slot as usize)
            .and_then(|row| row.iter().find(|(k, _)| *k == key))
            .map(|&(_, v)| v)
            .or(Some(self.groups[group.index as usize].value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn em(index: u32) -> EmitterId {
        EmitterId {
            index,
            generation: 0,
        }
    }

    fn set(w: &mut SwitchWorld, e: EmitterId, g: SwitchGroupId, v: u16) -> bool {
        let Some(slot) = w.reserve(e, g) else {
            return false;
        };
        w.set_override(e.index, slot, g, Some(v));
        true
    }

    #[test]
    fn override_wins_over_global() {
        let mut w = SwitchWorld::new();
        let g = w.register(1).unwrap();
        assert_eq!(w.value(g, 3), Some(1));
        assert!(set(&mut w, em(3), g, 7));
        w.set_global(g, 2);
        assert_eq!(w.value(g, 3), Some(7));
        assert_eq!(w.value(g, 4), Some(2));
        let slot = w.release(em(3), g).unwrap();
        w.set_override(3, slot, g, None);
        assert_eq!(w.value(g, 3), Some(2));
        assert_eq!(w.release(em(3), g), None);
    }

    #[test]
    fn a_fifth_override_is_rejected() {
        let mut w = SwitchWorld::new();
        let g: Vec<_> = (0..5).map(|_| w.register(0).unwrap()).collect();
        for &g in &g[..4] {
            assert!(set(&mut w, em(1), g, 5));
        }
        assert!(!set(&mut w, em(1), g[4], 5));
        assert!(
            set(&mut w, em(1), g[0], 6),
            "使用中の Group は書き換えられる"
        );
        assert_eq!(w.value(g[0], 1), Some(6));
        w.release(em(1), g[0]).unwrap();
        assert!(set(&mut w, em(1), g[4], 9));
        assert_eq!(w.value(g[4], 1), Some(9));
        assert_eq!(w.value(g[0], 1), Some(0));
    }

    #[test]
    fn a_reused_group_starts_clean() {
        let mut w = SwitchWorld::new();
        let old = w.register(0).unwrap();
        assert!(set(&mut w, em(1), old, 5));
        assert!(w.unregister(old));
        assert!(!w.unregister(old));
        let new = w.register(3).unwrap();
        assert_eq!(new.index, old.index);
        assert_eq!(w.value(old, 1), None);
        assert_eq!(w.value(new, 1), Some(3));
        // 解除前に積まれた変更は、新しい Group に効かない。
        w.set_global(old, 9);
        w.set_override(1, 0, old, Some(9));
        assert_eq!(w.value(new, 1), Some(3));
    }
}
