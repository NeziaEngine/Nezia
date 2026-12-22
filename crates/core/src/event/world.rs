//! Event の定義の登録簿 (メインスレッド)。
//!
//! 見出し (アクション配列の範囲 + 入れ子の深さ、8 B) と、全 Event のアクションを並べた
//! 平らな配列 (1 件 16 B + 遅延 4 B) で持つ。解除時は配列を詰め直す (登録・解除は
//! ロード単位の低頻度操作なので、再生時の参照の速さとメモリを優先する)。

use crate::snapshot::SnapshotId;
use crate::sound_object::SoundId;

use super::{ActionScope, EventAction, EventId, MAX_EVENT_DEPTH};

/// 「どのサウンドでもよい」を表す `SoundId` (`Stop` などの `sound: None`)。
pub(crate) const ANY_SOUND: SoundId = SoundId {
    index: u32::MAX,
    generation: u32::MAX,
};

/// 登録済みのアクション (16 B)。遅延は別の配列に持つ。秒の値は登録時に検査済み。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ActionDef {
    Play {
        sound: SoundId,
    },
    Stop {
        sound: SoundId,
        global: bool,
        fade: f32,
    },
    Pause {
        sound: SoundId,
        global: bool,
    },
    Resume {
        sound: SoundId,
        global: bool,
    },
    Seek {
        sound: SoundId,
        position: f32,
    },
    ApplySnapshot {
        snapshot: SnapshotId,
        fade: f32,
    },
    Notify {
        tag: u32,
    },
    PostEvent {
        event: EventId,
    },
}

const _: () = assert!(std::mem::size_of::<ActionDef>() <= 16);

/// Event の見出し (8 B)。
#[derive(Debug, Clone, Copy)]
struct Header {
    start: u32,
    len: u16,
    depth: u8,
    live: bool,
}

#[derive(Debug, Clone, Copy)]
struct Slot {
    generation: u32,
    header: Header,
}

/// Event の登録簿。
pub(crate) struct EventWorld {
    slots: Vec<Slot>,
    free_list: Vec<u32>,
    actions: Vec<ActionDef>,
    /// `actions` と同じ並びの遅延 (秒)。
    delays: Vec<f32>,
}

/// 秒の値として使えるか (0 以上の有限値)。
fn valid_seconds(v: f32) -> bool {
    v.is_finite() && v >= 0.0
}

impl EventWorld {
    pub(crate) fn new() -> Self {
        Self {
            slots: Vec::new(),
            free_list: Vec::new(),
            actions: Vec::new(),
            delays: Vec::new(),
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        use crate::memory::vec_cap_bytes;
        vec_cap_bytes(&self.slots)
            + vec_cap_bytes(&self.free_list)
            + vec_cap_bytes(&self.actions)
            + vec_cap_bytes(&self.delays)
    }

    fn header(&self, id: EventId) -> Option<Header> {
        self.slots
            .get(id.index as usize)
            .filter(|s| s.generation == id.generation && s.header.live)
            .map(|s| s.header)
    }

    /// 登録済みの Event のアクションと遅延。
    pub(crate) fn get(&self, id: EventId) -> Option<(&[ActionDef], &[f32])> {
        let h = self.header(id)?;
        let r = h.start as usize..h.start as usize + h.len as usize;
        Some((&self.actions[r.clone()], &self.delays[r]))
    }

    /// Event を登録する。参照先 (サウンド・Snapshot・`PostEvent` の Event) は先に登録されて
    /// いること (`sound_ok` / `snapshot_ok` で確かめる)。秒の値が不正、入れ子が
    /// `MAX_EVENT_DEPTH` を超える、アクションが `u16::MAX` 件を超える場合は `None`。
    pub(crate) fn register(
        &mut self,
        actions: &[EventAction],
        sound_ok: impl Fn(SoundId) -> bool,
        snapshot_ok: impl Fn(SnapshotId) -> bool,
    ) -> Option<EventId> {
        let len = u16::try_from(actions.len()).ok()?;
        let mut depth = 1u8;
        let mut defs = Vec::with_capacity(actions.len());
        let opt = |s: Option<SoundId>| s.unwrap_or(ANY_SOUND);
        let opt_ok = |s: Option<SoundId>| s.is_none_or(&sound_ok);
        for a in actions {
            if !valid_seconds(a.delay()) {
                return None;
            }
            let def = match *a {
                EventAction::Play { sound, .. } => {
                    if !sound_ok(sound) {
                        return None;
                    }
                    ActionDef::Play { sound }
                }
                EventAction::Stop {
                    sound, scope, fade, ..
                } => {
                    if !opt_ok(sound) || !valid_seconds(fade) {
                        return None;
                    }
                    ActionDef::Stop {
                        sound: opt(sound),
                        global: scope == ActionScope::Global,
                        fade,
                    }
                }
                EventAction::Pause { sound, scope, .. } => {
                    if !opt_ok(sound) {
                        return None;
                    }
                    ActionDef::Pause {
                        sound: opt(sound),
                        global: scope == ActionScope::Global,
                    }
                }
                EventAction::Resume { sound, scope, .. } => {
                    if !opt_ok(sound) {
                        return None;
                    }
                    ActionDef::Resume {
                        sound: opt(sound),
                        global: scope == ActionScope::Global,
                    }
                }
                EventAction::Seek {
                    sound, position, ..
                } => {
                    if !sound_ok(sound) || !valid_seconds(position) {
                        return None;
                    }
                    ActionDef::Seek { sound, position }
                }
                EventAction::ApplySnapshot { snapshot, fade, .. } => {
                    if !snapshot_ok(snapshot) || !valid_seconds(fade) {
                        return None;
                    }
                    ActionDef::ApplySnapshot { snapshot, fade }
                }
                EventAction::Notify { tag, .. } => ActionDef::Notify { tag },
                EventAction::PostEvent { event, .. } => {
                    // 呼ぶ Event は先に登録済み = 自分より浅い。循環は構造上起きない。
                    let child = self.header(event)?;
                    depth = depth.max(child.depth + 1);
                    ActionDef::PostEvent { event }
                }
            };
            defs.push(def);
        }
        if depth > MAX_EVENT_DEPTH {
            return None;
        }

        let start = u32::try_from(self.actions.len()).ok()?;
        self.actions.extend_from_slice(&defs);
        self.delays.extend(actions.iter().map(EventAction::delay));
        let header = Header {
            start,
            len,
            depth,
            live: true,
        };
        let index = match self.free_list.pop() {
            Some(i) => {
                self.slots[i as usize].header = header;
                i
            }
            None => {
                self.slots.push(Slot {
                    generation: 0,
                    header,
                });
                (self.slots.len() - 1) as u32
            }
        };
        Some(EventId {
            index,
            generation: self.slots[index as usize].generation,
        })
    }

    /// 登録を解除する。実行中の Playing には影響しない (展開は `post_event` 時に済んでいる)。
    /// この Event を `PostEvent` で呼ぶ Event は、以後その呼び出しを飛ばす。
    pub(crate) fn unregister(&mut self, id: EventId) -> bool {
        let Some(h) = self.header(id) else {
            return false;
        };
        let (start, len) = (h.start as usize, h.len as usize);
        self.actions.drain(start..start + len);
        self.delays.drain(start..start + len);
        for s in &mut self.slots {
            if s.header.live && s.header.start as usize > start {
                s.header.start -= len as u32;
            }
        }
        let slot = &mut self.slots[id.index as usize];
        slot.header.live = false;
        slot.generation = slot.generation.wrapping_add(1);
        self.free_list.push(id.index);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sound(i: u32) -> SoundId {
        SoundId {
            index: i,
            generation: 0,
        }
    }

    fn reg(w: &mut EventWorld, a: &[EventAction]) -> Option<EventId> {
        w.register(a, |s| s.index < 10, |_| true)
    }

    #[test]
    fn register_get_and_unregister_compacts() {
        let mut w = EventWorld::new();
        let a = reg(
            &mut w,
            &[
                EventAction::Play {
                    sound: sound(1),
                    delay: 0.0,
                },
                EventAction::Notify { tag: 7, delay: 0.5 },
            ],
        )
        .unwrap();
        let b = reg(&mut w, &[EventAction::Notify { tag: 9, delay: 0.0 }]).unwrap();
        assert_eq!(w.get(a).unwrap().0.len(), 2);
        assert_eq!(w.get(a).unwrap().1, &[0.0, 0.5]);

        assert!(w.unregister(a));
        assert!(!w.unregister(a));
        assert!(w.get(a).is_none());
        // b は前に詰められても同じ中身を指す。
        assert_eq!(w.get(b).unwrap().0, &[ActionDef::Notify { tag: 9 }]);

        // 再利用したスロットは世代が変わる。
        let c = reg(&mut w, &[]).unwrap();
        assert_eq!(c.index, a.index);
        assert_ne!(c.generation, a.generation);
    }

    #[test]
    fn rejects_bad_references_and_values() {
        let mut w = EventWorld::new();
        let play = |s, delay| EventAction::Play { sound: s, delay };
        assert!(
            reg(&mut w, &[play(sound(99), 0.0)]).is_none(),
            "未登録のサウンド"
        );
        assert!(reg(&mut w, &[play(sound(1), -1.0)]).is_none(), "負の遅延");
        assert!(reg(&mut w, &[play(sound(1), f32::NAN)]).is_none(), "NaN");
        let missing = EventId {
            index: 5,
            generation: 0,
        };
        assert!(
            reg(
                &mut w,
                &[EventAction::PostEvent {
                    event: missing,
                    delay: 0.0
                }]
            )
            .is_none(),
            "未登録の Event"
        );
    }

    #[test]
    fn nesting_deeper_than_limit_is_rejected() {
        let mut w = EventWorld::new();
        let mut prev = reg(&mut w, &[EventAction::Notify { tag: 0, delay: 0.0 }]).unwrap();
        for _ in 1..MAX_EVENT_DEPTH {
            prev = reg(
                &mut w,
                &[EventAction::PostEvent {
                    event: prev,
                    delay: 0.0,
                }],
            )
            .expect("上限以内");
        }
        assert!(
            reg(
                &mut w,
                &[EventAction::PostEvent {
                    event: prev,
                    delay: 0.0
                }]
            )
            .is_none(),
            "5 段目は拒否"
        );
    }
}
