//! 制御側: 値の種類・カーブ・エミッターの上書きの登録簿。

use std::sync::Arc;

use ringbuf::traits::Producer;

use super::curve::CurveRegistry;
use super::{
    BusParam, BusTarget, ClipParam, CurveTable, GameParamBindingId, GameParamCurveId, GameParamDef,
    GameParamId, GameParamSource, GameParamTarget, MAX_BUS_PARAMS, NO_LINKS, ParamCommand,
    ParamLink, ParamLinks, ParamRule, ParamShared, ParamWorld,
};
use crate::config::EngineConfig;
use crate::dictionary::LogicalId;

const NONE: u16 = u16::MAX;

struct Slot {
    generation: u32,
    live: bool,
    source: GameParamSource,
    /// `name` が有効か (`Option` にすると 1 件 4 B 増える)。
    named: bool,
    name: u32,
    /// この値を使う Clip とバスのつなぎの数。
    refs: u32,
    min: f32,
    inv_range: f32,
}

/// 上書きの行。エミッターごとに `next` でつなぐ (空きの行も同じ列でつなぐ)。
#[derive(Clone, Copy)]
struct Override {
    param: u16,
    next: u16,
}

/// バスのつなぎの枠。
struct BusSlot {
    generation: u32,
    bus: Option<BusParam>,
}

pub(crate) struct ParamHost {
    max_params: usize,
    max_overrides: usize,
    max_voices: usize,
    max_sources: usize,
    max_emitters: usize,
    sample_rate: f32,
    install: ringbuf::HeapProd<Box<ParamWorld>>,
    curve_table: CurveTable,
    curves: CurveRegistry,
    /// 返し始めるカーブ。64 本ぶんのビットごとにまとめ、`take_retiring_curves` で送る。
    retiring_curves: Vec<(u16, u64)>,
    /// 最初の登録で確保する。
    shared: Option<Arc<ParamShared>>,
    world_bytes: usize,
    slots: Vec<Slot>,
    free_params: Vec<u16>,
    /// エミッター → 最初の上書き。
    heads: Box<[u16]>,
    overrides: Vec<Override>,
    free_override: u16,
    bus_slots: Vec<BusSlot>,
}

impl ParamHost {
    pub(crate) fn new(
        config: &EngineConfig,
        sample_rate: f32,
        install: ringbuf::HeapProd<Box<ParamWorld>>,
    ) -> Self {
        let (curves, curve_table) = CurveRegistry::new();
        Self {
            max_params: config.max_game_params,
            max_overrides: config.max_param_overrides,
            max_voices: config.max_param_voices,
            max_sources: config.max_sources,
            max_emitters: config.max_emitters,
            sample_rate,
            install,
            curve_table,
            curves,
            retiring_curves: Vec::new(),
            shared: None,
            world_bytes: 0,
            slots: Vec::new(),
            free_params: Vec::new(),
            heads: Box::default(),
            overrides: Vec::new(),
            free_override: NONE,
            bus_slots: Vec::new(),
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        use crate::memory::{boxed_slice_bytes, vec_cap_bytes};
        self.curves.memory_bytes()
            + vec_cap_bytes(&self.retiring_curves)
            + self.world_bytes
            + self.shared.as_ref().map_or(0, |s| s.memory_bytes())
            + vec_cap_bytes(&self.slots)
            + vec_cap_bytes(&self.free_params)
            + boxed_slice_bytes(&self.heads)
            + vec_cap_bytes(&self.overrides)
            + vec_cap_bytes(&self.bus_slots)
    }

    /// 上限から決まる量をすべて確保し、サウンドスレッドへ渡す。2 回目からは何もしない。
    pub(crate) fn ensure_allocated(&mut self) {
        if self.shared.is_some() || self.max_params == 0 {
            return;
        }
        let shared = Arc::new(ParamShared::new(self.max_params, self.max_overrides));
        let world = Box::new(ParamWorld::new(
            Arc::clone(&shared),
            Arc::clone(&self.curve_table),
            self.max_params,
            self.max_overrides,
            self.max_voices,
            self.max_sources,
            self.sample_rate,
        ));
        self.world_bytes = world.memory_bytes();
        // 渡すのは 1 回だけなので、必ず空いている。
        let _ = self.install.try_push(world);
        self.slots.reserve_exact(self.max_params);
        self.free_params.reserve_exact(self.max_params);
        self.heads = vec![NONE; self.max_emitters].into_boxed_slice();
        self.overrides = (0..self.max_overrides)
            .map(|i| Override {
                param: NONE,
                next: if i + 1 < self.max_overrides {
                    (i + 1) as u16
                } else {
                    NONE
                },
            })
            .collect();
        self.free_override = if self.max_overrides > 0 { 0 } else { NONE };
        self.bus_slots.reserve_exact(MAX_BUS_PARAMS);
        self.shared = Some(shared);
    }

    // ── 値の種類 ────────────────────────────────────────────────

    pub(crate) fn register(&mut self, def: &GameParamDef) -> Option<(GameParamId, ParamCommand)> {
        let taken = def.name.is_some_and(|n| self.find(n).is_some());
        if !def.is_valid() || taken || self.max_params == 0 {
            return None;
        }
        self.ensure_allocated();
        let shared = self.shared.as_ref()?;
        let inv_range = 1.0 / (def.max - def.min);
        let slot = Slot {
            generation: 0,
            live: true,
            source: def.source,
            named: def.name.is_some(),
            name: def.name.map_or(0, |n| n.0),
            refs: 0,
            min: def.min,
            inv_range,
        };
        let index = match self.free_params.pop() {
            Some(i) => {
                let s = &mut self.slots[usize::from(i)];
                *s = Slot {
                    generation: s.generation,
                    ..slot
                };
                i
            }
            None if self.slots.len() < self.max_params => {
                self.slots.push(slot);
                (self.slots.len() - 1) as u16
            }
            None => return None,
        };
        let s = &self.slots[usize::from(index)];
        shared.set_target(index, s.normalize(def.default));
        let speed = |t: f32| if t > 0.0 { 1.0 / t } else { f32::INFINITY };
        let (a, b) = match def.source {
            GameParamSource::Game => (speed(def.rise_seconds), speed(def.fall_seconds)),
            GameParamSource::Distance | GameParamSource::Direction => (def.min, inv_range),
        };
        let rule = ParamRule {
            source: def.source,
            a,
            b,
        };
        let id = GameParamId {
            index: u32::from(index),
            generation: s.generation,
        };
        Some((id, ParamCommand::Install { index, rule }))
    }

    /// 登録を解除する。使う Clip が残っていれば、番号を返すのはそれらの解除の後になる。
    pub(crate) fn unregister(&mut self, id: GameParamId) -> Option<Option<ParamCommand>> {
        let index = self.resolve(id)?;
        let s = &mut self.slots[usize::from(index)];
        s.live = false;
        s.generation = s.generation.wrapping_add(1);
        Some((s.refs == 0).then_some(ParamCommand::RetireParam { index }))
    }

    /// 名前から引く。件数が少ないので、登録簿を端から探す。
    pub(crate) fn find(&self, name: LogicalId) -> Option<GameParamId> {
        let found = |s: &Slot| s.live && s.named && s.name == name.0;
        let index = self.slots.iter().position(found)?;
        Some(GameParamId {
            index: index as u32,
            generation: self.slots[index].generation,
        })
    }

    fn resolve(&self, id: GameParamId) -> Option<u16> {
        self.slots
            .get(id.index as usize)
            .filter(|s| s.live && s.generation == id.generation)
            .map(|_| id.index as u16)
    }

    /// 書ける (自動の値でない) 種類と、0〜1 に直した値。
    fn writable(&self, id: GameParamId, value: f32) -> Option<(u16, f32)> {
        let index = self.resolve(id)?;
        let s = &self.slots[usize::from(index)];
        (s.source == GameParamSource::Game && !value.is_nan()).then(|| (index, s.normalize(value)))
    }

    pub(crate) fn set_global(&self, id: GameParamId, value: f32) -> bool {
        let Some((index, t)) = self.writable(id, value) else {
            return false;
        };
        let Some(shared) = &self.shared else {
            return false;
        };
        shared.set_target(index, t);
        true
    }

    // ── エミッターの上書き ──────────────────────────────────────

    /// エミッターの値を書く。初めてなら行を割り当て、送るコマンドを返す。
    /// 値の種類が無効・上書きの上限なら `Err`。
    pub(crate) fn set_override(
        &mut self,
        emitter_slot: u32,
        id: GameParamId,
        value: f32,
    ) -> Result<Option<ParamCommand>, ()> {
        let (param, t) = self.writable(id, value).ok_or(())?;
        let shared = self.shared.as_ref().ok_or(())?;
        let head = &mut self.heads[emitter_slot as usize];
        let mut row = *head;
        while row != NONE {
            let o = self.overrides[usize::from(row)];
            if o.param == param {
                shared.set_target(self.max_params as u16 + row, t);
                return Ok(None);
            }
            row = o.next;
        }
        let row = self.free_override;
        if row == NONE {
            return Err(());
        }
        let o = &mut self.overrides[usize::from(row)];
        self.free_override = o.next;
        *o = Override { param, next: *head };
        *head = row;
        let value = self.max_params as u16 + row;
        shared.set_target(value, t);
        Ok(Some(ParamCommand::Attach {
            value,
            emitter_slot,
            param,
        }))
    }

    /// エミッターの上書きを外す。上書きしていなければ `None`。
    pub(crate) fn clear_override(
        &mut self,
        emitter_slot: u32,
        id: GameParamId,
    ) -> Option<ParamCommand> {
        let param = self.resolve(id)?;
        let row = self.unlink(emitter_slot, |_, o| o.param == param)?;
        Some(ParamCommand::Detach {
            value: self.max_params as u16 + row,
        })
    }

    /// エミッターの列から、条件に合う最初の行を抜く。空きに戻すのは返却ビットが届いてから。
    fn unlink(&mut self, emitter_slot: u32, found: impl Fn(u16, Override) -> bool) -> Option<u16> {
        let mut prev = NONE;
        let mut row = *self.heads.get(emitter_slot as usize)?;
        while row != NONE {
            let o = self.overrides[usize::from(row)];
            if found(row, o) {
                match prev {
                    NONE => self.heads[emitter_slot as usize] = o.next,
                    p => self.overrides[usize::from(p)].next = o.next,
                }
                self.overrides[usize::from(row)].param = NONE;
                return Some(row);
            }
            prev = row;
            row = o.next;
        }
        None
    }

    /// エミッターの破棄。行はボイスが尽きるまで鳴っている音が使うので、つながりだけを切る
    /// (サウンドスレッドは `ReleaseEmitter` で知る)。
    pub(crate) fn emitter_destroyed(&mut self, emitter_slot: u32) {
        while self.unlink(emitter_slot, |_, _| true).is_some() {}
    }

    // ── カーブ ──────────────────────────────────────────────────

    pub(crate) fn create_curve(
        &mut self,
        target: GameParamTarget,
        points: &[f32],
    ) -> Option<GameParamCurveId> {
        if self.max_params == 0 {
            return None;
        }
        self.curves
            .create(super::curve::ParamCurve::new(target, points)?)
    }

    /// 無効な ID なら `false`。
    pub(crate) fn destroy_curve(&mut self, id: GameParamCurveId) -> bool {
        let Some(unused) = self.curves.destroy(id) else {
            return false;
        };
        if unused {
            self.retire_curve(id.index as u16);
        }
        true
    }

    /// 番号を返す手続きを始める。一式が無い (値を 1 つも登録していない) なら、使う音も無いので
    /// すぐ空ける。
    fn retire_curve(&mut self, index: u16) {
        if self.shared.is_none() {
            self.curves.free(&[index]);
            return;
        }
        let (word, bit) = (index / 64, 1 << (index % 64));
        // 続けて返す番号は近いことが多いので、後ろから探す (多くても 64 件)。
        match self
            .retiring_curves
            .iter_mut()
            .rev()
            .find(|(w, _)| *w == word)
        {
            Some((_, mask)) => *mask |= bit,
            None => self.retiring_curves.push((word, bit)),
        }
    }

    /// 返し始めるカーブを取り出す。そのカーブを使う再生やつなぎの解除を、すべて送った後に送ること
    /// (先に届くと、これから鳴る音のカーブの番号が使い回される)。
    pub(crate) fn take_retiring_curves(&mut self) -> impl Iterator<Item = ParamCommand> + use<> {
        std::mem::take(&mut self.retiring_curves)
            .into_iter()
            .map(|(word, mask)| ParamCommand::RetireCurves { word, mask })
    }

    // ── Clip のつなぎ ───────────────────────────────────────────

    /// Clip のつなぎを番号に解決する。無効なものがあれば `None`。
    pub(crate) fn resolve_links(&self, params: &[Option<ClipParam>]) -> Option<ParamLinks> {
        let mut links = NO_LINKS;
        for (link, p) in links.iter_mut().zip(params.iter().flatten()) {
            *link = ParamLink {
                value: self.resolve(p.param)?,
                curve: self
                    .curves
                    .resolve_for(p.curve, |t| t != GameParamTarget::EffectParam)?,
            };
        }
        Some(links)
    }

    pub(crate) fn retain_links(&mut self, links: &[ParamLink]) {
        for l in links.iter().filter(|l| !l.is_none()) {
            self.slots[usize::from(l.value)].refs += 1;
            self.curves.retain(l.curve);
        }
    }

    /// Clip・バスのつなぎの解除。使うものがなくなった、解除済みの値とカーブを返し始める。
    pub(crate) fn release_links(
        &mut self,
        links: &[ParamLink],
        mut send: impl FnMut(ParamCommand),
    ) {
        for l in links.iter().filter(|l| !l.is_none()) {
            let s = &mut self.slots[usize::from(l.value)];
            s.refs -= 1;
            if s.refs == 0 && !s.live {
                send(ParamCommand::RetireParam { index: l.value });
            }
            if self.curves.release(l.curve) {
                self.retire_curve(l.curve);
            }
        }
    }

    // ── バスのつなぎ ────────────────────────────────────────────

    /// バスの音量か、エフェクトのパラメータにつなぐ。値・カーブが無効、カーブの種類が違う、
    /// 上限、またはそのパラメータにつなぎがあれば `None`。
    pub(crate) fn bind_bus(
        &mut self,
        target: BusTarget,
        param: GameParamId,
        curve: GameParamCurveId,
    ) -> Option<(GameParamBindingId, ParamCommand)> {
        let want = match target {
            BusTarget::Gain(_) => GameParamTarget::Volume,
            BusTarget::Effect { .. } => GameParamTarget::EffectParam,
        };
        let link = ParamLink {
            value: self.resolve(param)?,
            curve: self.curves.resolve_for(curve, |t| t == want)?,
        };
        let taken = |s: &BusSlot| s.bus.is_some_and(|b| b.target == target);
        if want == GameParamTarget::EffectParam && self.bus_slots.iter().any(taken) {
            return None;
        }
        let i = match self.bus_slots.iter().position(|s| s.bus.is_none()) {
            Some(i) => i,
            None if self.bus_slots.len() < MAX_BUS_PARAMS => {
                self.bus_slots.push(BusSlot {
                    generation: 0,
                    bus: None,
                });
                self.bus_slots.len() - 1
            }
            None => return None,
        };
        self.retain_links(&[link]);
        let bus = BusParam { target, link };
        let slot = &mut self.bus_slots[i];
        slot.bus = Some(bus);
        let id = GameParamBindingId {
            index: i as u32,
            generation: slot.generation,
        };
        let index = i as u16;
        Some((id, ParamCommand::BindBus { index, bus }))
    }

    /// つなぎを外す。無効な ID なら `false`。
    pub(crate) fn unbind_bus(
        &mut self,
        id: GameParamBindingId,
        send: impl FnMut(ParamCommand),
    ) -> bool {
        let i = id.index as usize;
        let valid = self
            .bus_slots
            .get(i)
            .is_some_and(|s| s.generation == id.generation);
        valid && self.unbind_slot(i, send)
    }

    /// `gone` に当たるつなぎをすべて外す (バス・エフェクトの削除の直前に呼ぶ)。
    pub(crate) fn unbind_targets(
        &mut self,
        gone: impl Fn(BusTarget) -> bool,
        mut send: impl FnMut(ParamCommand),
    ) {
        for i in 0..self.bus_slots.len() {
            if self.bus_slots[i].bus.is_some_and(|b| gone(b.target)) {
                self.unbind_slot(i, &mut send);
            }
        }
    }

    /// 外すコマンドは、値を返すコマンドより先に送る (サウンドスレッドが返却済みの番号を
    /// 使わない)。番号は送った順に付け外しされるので、すぐ使い回してよい。
    fn unbind_slot(&mut self, i: usize, mut send: impl FnMut(ParamCommand)) -> bool {
        let slot = &mut self.bus_slots[i];
        let Some(bus) = slot.bus.take() else {
            return false;
        };
        slot.generation = slot.generation.wrapping_add(1);
        send(ParamCommand::UnbindBus { index: i as u16 });
        self.release_links(&[bus.link], send);
        true
    }

    // ── 回収 ────────────────────────────────────────────────────

    /// サウンドスレッドが使い終わった番号を空ける (`pump()` から毎回呼ぶ)。
    pub(crate) fn collect(&mut self) {
        self.curves.collect_garbage();
        let Some(shared) = self.shared.clone() else {
            return;
        };
        // サウンドスレッドは、種類より先にその上書きを返す。種類を先に読めば、読めた種類の
        // 上書きはこの後に必ず読める (逆だと、解除した種類の行がエミッターの列に残る)。
        let mut params = Vec::new();
        shared.released_params.drain(|i| params.push(i));
        shared.released_overrides.drain(|row| {
            if self.overrides[usize::from(row)].param != NONE {
                // 種類の解除で返ってきた行。まだエミッターの列につながっている。
                for e in 0..self.heads.len() as u32 {
                    if self.unlink(e, |r, _| r == row).is_some() {
                        break;
                    }
                }
            }
            self.overrides[usize::from(row)].next = self.free_override;
            self.free_override = row;
        });
        self.free_params.extend(params);
        let mut curves = Vec::new();
        shared.released_curves.drain(|i| curves.push(i));
        self.curves.free(&curves);
    }
}

impl Slot {
    fn normalize(&self, value: f32) -> f32 {
        ((value - self.min) * self.inv_range).clamp(0.0, 1.0)
    }
}
