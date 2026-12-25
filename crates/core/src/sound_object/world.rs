//! メインスレッド側のサウンドオブジェクト登録簿 (Clip / Random / Switch / Sequence)。

use crate::buffer_pool::BufferId;
use crate::entity::EntityId;
use crate::spatial::AttenuationCurveId;
use crate::switch::SwitchGroupId;

use super::table::{ChainTable, ClipTable};
use super::{CHAIN_NONE, ChainDef, ClipDef, ClipParams, SoundId};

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
        /// エフェクト / Send の雛形の位置。無ければ `CHAIN_NONE`。
        chain: u32,
    },
    Random {
        start: u32,
        len: u32,
        last: u32,
        rng: u64,
    },
    /// 子は `cases` 件 + (あれば) 既定の子 1 件。値は `case_values` の `start` から `cases` 件。
    Switch {
        group: SwitchGroupId,
        start: u32,
        cases: u32,
        has_default: bool,
    },
    /// 呼ぶたびに次の子を 1 つ鳴らす。`next` は次に鳴らす位置。
    SequenceStep {
        start: u32,
        len: u32,
        next: u32,
    },
}

impl Kind {
    /// `children` の中の範囲 (開始位置と長さ)。
    fn children_mut(&mut self) -> Option<(&mut u32, u32)> {
        match self {
            Self::Random { start, len, .. } | Self::SequenceStep { start, len, .. } => {
                Some((start, *len))
            }
            Self::Switch {
                start,
                cases,
                has_default,
                ..
            } => Some((start, *cases + u32::from(*has_default))),
            Self::Free | Self::Clip { .. } => None,
        }
    }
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

/// 再生するサウンドの解決の結果。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Resolved {
    Clip(ResolvedClip),
    /// Switch の値に当てはまる子も既定の子も無い (何も鳴らさないのが正しい)。
    Silent,
    /// 登録が解除されている。
    Unavailable,
}

/// サウンドオブジェクトの登録簿。Clip の定義はサウンドスレッドと共有する表にも書く。
pub(crate) struct SoundObjectWorld {
    slots: Vec<Slot>,
    free_list: Vec<u32>,
    /// Container の子を全件並べた平らな配列 (各 Container は範囲だけを持つ)。
    children: Vec<SoundId>,
    /// `children` と同じ並びの Switch の値 (Switch 以外と既定の子の位置は使わない)。
    case_values: Vec<u16>,
    table: ClipTable,
    /// エフェクト / Send の雛形の表と、その空き件。
    chains: ChainTable,
    chain_free: Vec<u32>,
    chain_len: u32,
    seed: u64,
}

impl SoundObjectWorld {
    pub(crate) fn new(table: ClipTable, chains: ChainTable) -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15);
        Self {
            slots: Vec::new(),
            free_list: Vec::new(),
            children: Vec::new(),
            case_values: Vec::new(),
            table,
            chains,
            chain_free: Vec::new(),
            chain_len: 0,
            seed,
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        use crate::memory::vec_cap_bytes;
        vec_cap_bytes(&self.slots)
            + vec_cap_bytes(&self.free_list)
            + vec_cap_bytes(&self.children)
            + vec_cap_bytes(&self.case_values)
            + vec_cap_bytes(&self.chain_free)
            + self.table.memory_bytes()
            + self.chains.memory_bytes()
    }

    /// 猶予を過ぎた古い定義表を解放する (メインスレッドの poll で呼ぶ)。
    pub(crate) fn collect_garbage(&mut self) {
        self.table.collect_garbage();
        self.chains.collect_garbage();
    }

    fn alloc_chain(&mut self) -> u32 {
        self.chain_free.pop().unwrap_or_else(|| {
            self.chain_len += 1;
            self.chain_len - 1
        })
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

    pub(crate) fn is_live(&self, id: SoundId) -> bool {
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
        let mut chains = Vec::new();
        for p in params {
            let index = self.alloc();
            let generation = self.slots[index as usize].generation;
            let id = SoundId { index, generation };
            let chain = if p.has_chain() {
                let c = self.alloc_chain();
                chains.push((
                    c,
                    ChainDef {
                        owner: id,
                        effects: p.effects,
                        sends: p.sends,
                    },
                ));
                c
            } else {
                CHAIN_NONE
            };
            self.slots[index as usize].kind = Kind::Clip {
                buffer: p.buffer,
                curve: p.spatial.and_then(|s| s.curve),
                volume: p.volume,
                pitch: p.pitch,
                spatial: p.spatial.is_some(),
                chain,
            };
            defs.push((index, ClipDef::from_params(p, generation, master, chain)));
            ids.push(id);
        }
        // 雛形を先に公開する (Clip の定義が見えた時点で雛形も読めるように)。
        if !chains.is_empty() {
            self.chains.set_many(chains);
        }
        self.table.set_many(defs);
        ids
    }

    /// Random Container を登録する。子は 1 個以上、すべて登録済みであること。
    pub(crate) fn register_random(&mut self, children: &[SoundId]) -> Option<SoundId> {
        if children.is_empty() || !children.iter().all(|&c| self.is_live(c)) {
            return None;
        }
        let start = self.push_children(children.iter().map(|&c| (0, c)));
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

    /// Switch Container を登録する。`cases` は (値, 子) で、同じ値は 1 つまで。子は 1 個以上
    /// (既定の子を含む)、すべて登録済みであること。
    pub(crate) fn register_switch(
        &mut self,
        group: SwitchGroupId,
        cases: &[(u16, SoundId)],
        default: Option<SoundId>,
    ) -> Option<SoundId> {
        let mut values: Vec<u16> = cases.iter().map(|c| c.0).collect();
        values.sort_unstable();
        if (cases.is_empty() && default.is_none())
            || values.windows(2).any(|w| w[0] == w[1])
            || !cases.iter().all(|c| self.is_live(c.1))
            || !default.is_none_or(|d| self.is_live(d))
        {
            return None;
        }
        let start = self.push_children(cases.iter().copied().chain(default.map(|d| (0, d))));
        Some(self.insert(Kind::Switch {
            group,
            start,
            cases: cases.len() as u32,
            has_default: default.is_some(),
        }))
    }

    /// Sequence Container (Step) を登録する。子は 1 個以上、すべて登録済みであること。
    pub(crate) fn register_sequence_step(&mut self, children: &[SoundId]) -> Option<SoundId> {
        if children.is_empty() || !children.iter().all(|&c| self.is_live(c)) {
            return None;
        }
        let start = self.push_children(children.iter().map(|&c| (0, c)));
        Some(self.insert(Kind::SequenceStep {
            start,
            len: children.len() as u32,
            next: 0,
        }))
    }

    fn push_children(&mut self, children: impl Iterator<Item = (u16, SoundId)>) -> u32 {
        let start = self.children.len() as u32;
        for (value, child) in children {
            self.children.push(child);
            self.case_values.push(value);
        }
        start
    }

    /// Container の子を配列から取り除いて詰める (解除時。登録・解除はロード単位の低頻度の操作)。
    fn remove_children(&mut self, start: u32, len: u32) {
        let range = start as usize..(start + len) as usize;
        self.children.drain(range.clone());
        self.case_values.drain(range);
        for s in &mut self.slots {
            if let Some((other, _)) = s.kind.children_mut()
                && *other > start
            {
                *other -= len;
            }
        }
    }

    fn insert(&mut self, kind: Kind) -> SoundId {
        let index = self.alloc();
        let slot = &mut self.slots[index as usize];
        slot.kind = kind;
        SoundId {
            index,
            generation: slot.generation,
        }
    }

    /// 登録を解除する。解除後の ID・解除前に送った再生は失敗する (世代が進むため)。
    pub(crate) fn unregister(&mut self, id: SoundId) -> bool {
        if !self.is_live(id) {
            return false;
        }
        let i = id.index as usize;
        let was_clip = matches!(self.slots[i].kind, Kind::Clip { .. });
        if let Kind::Clip { chain, .. } = self.slots[i].kind
            && chain != CHAIN_NONE
        {
            // 表の件は消さずに再利用へ回す (持ち主の照合で古い読み出しを弾く)。
            self.chain_free.push(chain);
        }
        let children = self.slots[i].kind.children_mut().map(|(s, len)| (*s, len));
        self.slots[i].generation = self.slots[i].generation.wrapping_add(1);
        self.slots[i].kind = Kind::Free;
        if let Some((start, len)) = children {
            self.remove_children(start, len);
        }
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
    #[cfg(test)]
    pub(crate) fn resolve(&mut self, id: SoundId) -> Option<ResolvedClip> {
        match self.resolve_with(id, |_| None, |_| {}) {
            Resolved::Clip(c) => Some(c),
            _ => None,
        }
    }

    /// 再生のために Clip まで解決する。`switch_value` は Switch Group の今の値 (Group が無効なら
    /// `None` で、既定の子を選ぶ)。Container が子を選ぶたびに、外側から順に
    /// `on_pick(子の位置)` を呼ぶ (`ContainerPicked` の通知用)。
    pub(crate) fn resolve_with(
        &mut self,
        id: SoundId,
        switch_value: impl Fn(SwitchGroupId) -> Option<u16>,
        mut on_pick: impl FnMut(u32),
    ) -> Resolved {
        let mut cur = id;
        for _ in 0..MAX_DEPTH {
            if !self.is_live(cur) {
                return Resolved::Unavailable;
            }
            let i = cur.index as usize;
            match self.slots[i].kind {
                Kind::Free => return Resolved::Unavailable,
                Kind::Clip {
                    buffer,
                    curve,
                    volume,
                    pitch,
                    spatial,
                    ..
                } => {
                    return Resolved::Clip(ResolvedClip {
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
                    on_pick(pick);
                    cur = self.children[(start + pick) as usize];
                }
                Kind::Switch {
                    group,
                    start,
                    cases,
                    has_default,
                } => {
                    let values = &self.case_values[start as usize..(start + cases) as usize];
                    let hit = switch_value(group)
                        .and_then(|v| values.iter().position(|&c| c == v))
                        .map(|p| p as u32);
                    let Some(pick) = hit.or(has_default.then_some(cases)) else {
                        return Resolved::Silent;
                    };
                    on_pick(pick);
                    cur = self.children[(start + pick) as usize];
                }
                Kind::SequenceStep { start, len, next } => {
                    self.slots[i].kind = Kind::SequenceStep {
                        start,
                        len,
                        next: (next + 1) % len,
                    };
                    on_pick(next);
                    cur = self.children[(start + next) as usize];
                }
            }
        }
        Resolved::Unavailable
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

    fn world() -> (SoundObjectWorld, super::super::ChunkTableReader<ClipDef>) {
        let (table, reader) = ClipTable::new();
        let (chains, _) = ChainTable::new();
        (SoundObjectWorld::new(table, chains), reader)
    }

    #[test]
    fn chain_slot_is_used_only_with_templates_and_recycled() {
        let (table, clips) = ClipTable::new();
        let (chains, chain_reader) = ChainTable::new();
        let mut w = SoundObjectWorld::new(table, chains);
        let plain = w.register_clips(&[ClipParams::new(buf(1))], MASTER)[0];
        assert_eq!(clips.get(plain.index).unwrap().chain, CHAIN_NONE);

        let mut p = ClipParams::new(buf(2));
        assert!(p.add_effect(super::super::ClipEffect::Lpf {
            cutoff_hz: 800.0,
            q: 0.7
        }));
        let a = w.register_clips(&[p], MASTER)[0];
        let c = clips.get(a.index).unwrap().chain;
        assert_eq!(c, 0);
        let def = chain_reader.get(c).unwrap();
        assert_eq!(def.owner, a);
        assert!(def.effects[0].is_some() && def.effects[1].is_none());

        // 解除すると雛形の件は再利用され、新しい持ち主が書かれる。
        assert!(w.unregister(a));
        let b = w.register_clips(&[p], MASTER)[0];
        assert_eq!(clips.get(b.index).unwrap().chain, c);
        assert_eq!(chain_reader.get(c).unwrap().owner, b);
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
    fn sequence_step_advances_and_wraps() {
        let (mut w, _) = world();
        let c = w.register_clips(&[1, 2, 3].map(|i| ClipParams::new(buf(i))), MASTER);
        assert!(w.register_sequence_step(&[]).is_none());
        let seq = w.register_sequence_step(&c).unwrap();
        let got: Vec<u32> = (0..5)
            .map(|_| w.resolve(seq).unwrap().buffer.index)
            .collect();
        assert_eq!(got, [1, 2, 3, 1, 2]);
    }

    #[test]
    fn switch_picks_by_value_then_default_then_silence() {
        let (mut w, _) = world();
        let c = w.register_clips(&[1, 2, 3].map(|i| ClipParams::new(buf(i))), MASTER);
        let g = SwitchGroupId {
            index: 0,
            generation: 0,
        };
        assert!(w.register_switch(g, &[], None).is_none());
        assert!(
            w.register_switch(g, &[(5, c[0]), (5, c[1])], None)
                .is_none()
        );
        let with = w
            .register_switch(g, &[(5, c[0]), (9, c[1])], Some(c[2]))
            .unwrap();
        let without = w.register_switch(g, &[(5, c[0])], None).unwrap();
        let mut run = |id, value: Option<u16>| {
            let mut picked = None;
            let r = w.resolve_with(id, |_| value, |i| picked = Some(i));
            let buffer = match r {
                Resolved::Clip(c) => c.buffer.index,
                Resolved::Silent => 0,
                Resolved::Unavailable => 99,
            };
            (buffer, picked)
        };
        assert_eq!(run(with, Some(5)), (1, Some(0)));
        assert_eq!(run(with, Some(9)), (2, Some(1)));
        assert_eq!(run(with, Some(6)), (3, Some(2)));
        assert_eq!(run(with, None), (3, Some(2)));
        assert_eq!(run(without, Some(5)), (1, Some(0)));
        assert_eq!(run(without, Some(6)), (0, None));
    }

    #[test]
    fn unregistering_a_container_compacts_children() {
        let (mut w, _) = world();
        let c = w.register_clips(&[1, 2, 3].map(|i| ClipParams::new(buf(i))), MASTER);
        let g = SwitchGroupId {
            index: 0,
            generation: 0,
        };
        let a = w.register_random(&c).unwrap();
        let s = w.register_switch(g, &[(7, c[1])], Some(c[2])).unwrap();
        let q = w.register_sequence_step(&[c[2], c[0]]).unwrap();
        assert!(w.unregister(a));
        assert_eq!(w.children.len(), 4);
        assert_eq!(w.case_values.len(), 4);
        let Resolved::Clip(hit) = w.resolve_with(s, |_| Some(7), |_| {}) else {
            panic!()
        };
        assert_eq!(hit.buffer, buf(2));
        assert_eq!(w.resolve(s).unwrap().buffer, buf(3));
        assert_eq!(w.resolve(q).unwrap().buffer, buf(3));
        assert_eq!(w.resolve(q).unwrap().buffer, buf(1));
        assert!(w.unregister(q) && w.unregister(s));
        assert!(w.children.is_empty());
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
