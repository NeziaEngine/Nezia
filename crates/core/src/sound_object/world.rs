//! メインスレッド側のサウンドオブジェクト登録簿 (Clip / Random Container)。

use crate::buffer_pool::BufferId;
use crate::entity::EntityId;
use crate::spatial::AttenuationCurveId;

use super::table::ClipTable;
use super::{ClipDef, ClipParams, SoundId};

/// Container を辿る深さの上限 (登録順の制約で循環は起きないが、念のため打ち切る)。
const MAX_DEPTH: usize = 16;

#[derive(Clone, Copy)]
enum Kind {
    Free,
    /// メイン側にも音量・ピッチ・3D 有無を持つ。ボイスのライブパラメータ (atomic) を
    /// 発音時に priming する必要があるため (サウンドスレッドは毎コールバックそちらを読む)。
    Clip {
        buffer: BufferId,
        curve: Option<AttenuationCurveId>,
        volume: f32,
        pitch: f32,
        spatial: bool,
    },
    Random {
        start: u32,
        len: u32,
        last: u32,
        rng: u64,
    },
}

#[derive(Clone, Copy)]
struct Slot {
    generation: u32,
    kind: Kind,
}

/// 再生のために解決した Clip。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ResolvedClip {
    /// 定義表の位置 (= Clip の `SoundId.index`)。
    pub slot: u32,
    pub generation: u32,
    pub buffer: BufferId,
    pub curve: Option<AttenuationCurveId>,
    pub volume: f32,
    pub pitch: f32,
    pub spatial: bool,
}

/// サウンドオブジェクトの登録簿。Clip の定義はサウンドスレッドと共有する表にも書く。
pub(crate) struct SoundObjectWorld {
    slots: Vec<Slot>,
    free_list: Vec<u32>,
    /// Container の子を全件並べた平らな配列 (各 Container は範囲だけを持つ)。
    children: Vec<SoundId>,
    table: ClipTable,
    seed: u64,
}

impl SoundObjectWorld {
    pub(crate) fn new(table: ClipTable) -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15);
        Self {
            slots: Vec::new(),
            free_list: Vec::new(),
            children: Vec::new(),
            table,
            seed,
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        use crate::memory::vec_cap_bytes;
        vec_cap_bytes(&self.slots)
            + vec_cap_bytes(&self.free_list)
            + vec_cap_bytes(&self.children)
            + self.table.memory_bytes()
    }

    /// 猶予を過ぎた古い定義表を解放する (メインスレッドの poll で呼ぶ)。
    pub(crate) fn collect_garbage(&mut self) {
        self.table.collect_garbage();
    }

    fn alloc(&mut self) -> u32 {
        if let Some(i) = self.free_list.pop() {
            i
        } else {
            self.slots.push(Slot {
                generation: 0,
                kind: Kind::Free,
            });
            (self.slots.len() - 1) as u32
        }
    }

    fn is_live(&self, id: SoundId) -> bool {
        self.slots
            .get(id.index as usize)
            .is_some_and(|s| s.generation == id.generation && !matches!(s.kind, Kind::Free))
    }

    /// Clip をまとめて登録する (定義表の公開は 1 回)。`master` は出力バス未指定時の既定。
    pub(crate) fn register_clips(
        &mut self,
        params: &[ClipParams],
        master: EntityId,
    ) -> Vec<SoundId> {
        let mut ids = Vec::with_capacity(params.len());
        let mut defs = Vec::with_capacity(params.len());
        for p in params {
            let index = self.alloc();
            let generation = self.slots[index as usize].generation;
            self.slots[index as usize].kind = Kind::Clip {
                buffer: p.buffer,
                curve: p.spatial.and_then(|s| s.curve),
                volume: p.volume,
                pitch: p.pitch,
                spatial: p.spatial.is_some(),
            };
            defs.push((index, ClipDef::from_params(p, generation, master)));
            ids.push(SoundId { index, generation });
        }
        self.table.set_many(defs);
        ids
    }

    /// Random Container を登録する。子は 1 個以上、すべて登録済みであること。
    pub(crate) fn register_random(&mut self, children: &[SoundId]) -> Option<SoundId> {
        if children.is_empty() || !children.iter().all(|&c| self.is_live(c)) {
            return None;
        }
        let start = self.children.len() as u32;
        self.children.extend_from_slice(children);
        let index = self.alloc();
        let generation = self.slots[index as usize].generation;
        self.seed = self
            .seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let rng = (self.seed ^ u64::from(index)).max(1);
        self.slots[index as usize].kind = Kind::Random {
            start,
            len: children.len() as u32,
            last: u32::MAX,
            rng,
        };
        Some(SoundId { index, generation })
    }

    /// 登録を解除する。解除後の ID・解除前に送った再生は失敗する (世代が進むため)。
    pub(crate) fn unregister(&mut self, id: SoundId) -> bool {
        if !self.is_live(id) {
            return false;
        }
        let i = id.index as usize;
        let was_clip = matches!(self.slots[i].kind, Kind::Clip { .. });
        self.slots[i].generation = self.slots[i].generation.wrapping_add(1);
        self.slots[i].kind = Kind::Free;
        self.free_list.push(id.index);
        if was_clip {
            // 表側も世代を進めて空にする (送信済みの古い再生コマンドを弾く)。
            self.table.set_many([(
                id.index,
                ClipDef {
                    generation: self.slots[i].generation,
                    ..ClipDef::EMPTY
                },
            )]);
        }
        true
    }

    /// 再生のために Clip まで解決する (Container は子を選ぶ)。無効なら `None`。
    pub(crate) fn resolve(&mut self, id: SoundId) -> Option<ResolvedClip> {
        let mut cur = id;
        for _ in 0..MAX_DEPTH {
            if !self.is_live(cur) {
                return None;
            }
            let i = cur.index as usize;
            match self.slots[i].kind {
                Kind::Free => return None,
                Kind::Clip {
                    buffer,
                    curve,
                    volume,
                    pitch,
                    spatial,
                } => {
                    return Some(ResolvedClip {
                        slot: cur.index,
                        generation: cur.generation,
                        buffer,
                        curve,
                        volume,
                        pitch,
                        spatial,
                    });
                }
                Kind::Random {
                    start,
                    len,
                    last,
                    rng,
                } => {
                    let (pick, rng) = pick_avoid_last(len, last, rng);
                    self.slots[i].kind = Kind::Random {
                        start,
                        len,
                        last: pick,
                        rng,
                    };
                    cur = self.children[(start + pick) as usize];
                }
            }
        }
        None
    }
}

/// xorshift64 + avoid-last (子が 2 個以上なら直前と同じものを続けて選ばない)。
fn pick_avoid_last(len: u32, last: u32, mut rng: u64) -> (u32, u64) {
    if len <= 1 {
        return (0, rng);
    }
    loop {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        let pick = (rng % u64::from(len)) as u32;
        if pick != last {
            return (pick, rng);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world() -> (SoundObjectWorld, super::super::ClipTableReader) {
        let (table, reader) = ClipTable::new();
        (SoundObjectWorld::new(table), reader)
    }

    fn buf(i: u32) -> BufferId {
        BufferId {
            index: i,
            generation: 0,
        }
    }

    const MASTER: EntityId = EntityId {
        index: 0,
        generation: 0,
    };

    #[test]
    fn clip_registers_into_shared_table() {
        let (mut w, r) = world();
        let mut p = ClipParams::new(buf(5));
        p.volume = 0.5;
        p.looping = true;
        let id = w.register_clips(&[p], MASTER)[0];
        let def = r.get(id.index).unwrap();
        assert_eq!(def.generation, id.generation);
        assert_eq!(def.buffer_index, 5);
        assert_eq!(def.volume, 0.5);
        assert!(def.looping());
        assert_eq!(w.resolve(id).unwrap().buffer, buf(5));
    }

    #[test]
    fn unregister_bumps_generation_and_invalidates() {
        let (mut w, r) = world();
        let id = w.register_clips(&[ClipParams::new(buf(1))], MASTER)[0];
        assert!(w.unregister(id));
        assert!(w.resolve(id).is_none());
        assert_ne!(r.get(id.index).unwrap().generation, id.generation);
        // 再利用されたスロットは新しい世代。
        let id2 = w.register_clips(&[ClipParams::new(buf(2))], MASTER)[0];
        assert_eq!(id2.index, id.index);
        assert_ne!(id2.generation, id.generation);
    }

    #[test]
    fn random_requires_registered_children_and_avoids_last() {
        let (mut w, _) = world();
        let a = w.register_clips(&[ClipParams::new(buf(1)), ClipParams::new(buf(2))], MASTER);
        assert!(w.register_random(&[]).is_none());
        let stale = SoundId {
            index: 99,
            generation: 0,
        };
        assert!(w.register_random(&[a[0], stale]).is_none());
        let rnd = w.register_random(&a).unwrap();
        let mut prev = None;
        for _ in 0..50 {
            let c = w.resolve(rnd).unwrap().buffer;
            assert_ne!(Some(c), prev, "avoid-last");
            prev = Some(c);
        }
    }

    #[test]
    fn nested_random_resolves_to_clip() {
        let (mut w, _) = world();
        let clips = w.register_clips(&[ClipParams::new(buf(7))], MASTER);
        let inner = w.register_random(&clips).unwrap();
        let outer = w.register_random(&[inner]).unwrap();
        assert_eq!(w.resolve(outer).unwrap().buffer, buf(7));
    }
}
