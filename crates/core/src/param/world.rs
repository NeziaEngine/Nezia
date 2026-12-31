//! サウンドスレッド側: いまの値の列と、つなぎを持つボイスの列。
//!
//! 処理はコールバックごとに 3 回:
//! - [`ParamWorld::update_values`] — 値を目標へ近づける (値の数だけ)。
//! - [`ParamWorld::apply_buses`] — バスの音量とエフェクトのパラメータを求める (つなぎの数だけ)。
//! - [`ParamWorld::apply`] — つなぎを持つボイスの行だけを回し、音量・ピッチに掛ける。

use std::sync::Arc;

use super::shared::ReleaseBits;
use super::{
    BusParam, BusTarget, CurveTable, GameParamSource, GameParamTarget, MAX_BUS_PARAMS,
    MAX_PARAM_CURVES, ParamCommand, ParamLinks, ParamRule, ParamShared,
};
use crate::emitter::EmitterResults;

/// 使っていない上書きの行。
const NO_EMITTER: u32 = u32::MAX;
/// `override_param` の印: 外す途中 (全体の値に追いついたら終わる)。
const LEAVING: u16 = 1 << 15;
/// `override_param` の印: エミッターが破棄された (ボイスが尽きたら終わる)。
const ORPHAN: u16 = 1 << 14;
const PARAM_MASK: u16 = ORPHAN - 1;

/// 値の種類の上限 (`override_param` に印と一緒に入る範囲)。
pub(crate) const MAX_PARAMS: usize = PARAM_MASK as usize;

/// 固定長のビット列。
struct Bits(Box<[u64]>);

impl Bits {
    fn new(len: usize) -> Self {
        Self(vec![0; len.div_ceil(64)].into_boxed_slice())
    }

    #[inline]
    fn get(&self, i: usize) -> bool {
        self.0[i / 64] >> (i % 64) & 1 != 0
    }

    #[inline]
    fn put(&mut self, i: usize, on: bool) {
        let mask = 1 << (i % 64);
        if on {
            self.0[i / 64] |= mask;
        } else {
            self.0[i / 64] &= !mask;
        }
    }
}

/// ボイス 1 体に掛ける量。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ParamOutput {
    pub gain: f32,
    pub pitch: f32,
    /// こもりの量。カーブが無ければ `None`。
    pub low_pass: Option<f32>,
}

pub(crate) struct ParamWorld {
    shared: Arc<ParamShared>,
    curves: CurveTable,
    sample_rate: f32,
    max_params: usize,

    // ── 値の列 ──
    /// いまの値 (0〜1)。全体の値の後ろに上書きが続く。
    current: Box<[f32]>,
    /// 前のコールバックで、鳴っている音かバスのつなぎが使っていた値。使っていない値は追いかけずに目標へ
    /// 飛ばす (鳴り始めに、前の値からの変化が聞こえないように)。
    used: Bits,
    rules: Vec<ParamRule>,
    /// 上書きの行の、エミッターのスロットと値の種類 (+ 印)。
    override_emitter: Vec<u32>,
    override_param: Vec<u16>,

    // ── 返す途中の番号 ──
    retiring_params: Bits,
    retiring_curves: Bits,
    retiring: usize,

    // ── つなぎを持つボイス ──
    /// ボイス (dense 添字) がつなぎを持つか。行は端から探す。
    has_row: Bits,
    voices: Vec<u32>,
    links: Vec<ParamLinks>,
    max_voices: usize,
    overflow: u32,

    // ── バスのつなぎ ──
    /// つなぎの番号で引く。
    buses: Vec<Option<BusParam>>,
}

impl ParamWorld {
    pub(super) fn new(
        shared: Arc<ParamShared>,
        curves: CurveTable,
        max_params: usize,
        max_overrides: usize,
        max_voices: usize,
        max_sources: usize,
        sample_rate: f32,
    ) -> Self {
        let max_voices = max_voices.min(max_sources);
        Self {
            shared,
            curves,
            sample_rate,
            max_params,
            current: vec![0.0; max_params + max_overrides].into_boxed_slice(),
            used: Bits::new(max_params + max_overrides),
            rules: Vec::with_capacity(max_params),
            override_emitter: Vec::with_capacity(max_overrides),
            override_param: Vec::with_capacity(max_overrides),
            retiring_params: Bits::new(max_params),
            retiring_curves: Bits::new(MAX_PARAM_CURVES),
            retiring: 0,
            has_row: Bits::new(max_sources),
            voices: Vec::with_capacity(max_voices),
            links: Vec::with_capacity(max_voices),
            max_voices,
            overflow: 0,
            buses: Vec::with_capacity(MAX_BUS_PARAMS),
        }
    }

    pub(super) fn memory_bytes(&self) -> usize {
        use crate::memory::{boxed_slice_bytes, vec_cap_bytes};
        std::mem::size_of::<Self>()
            + boxed_slice_bytes(&self.current)
            + boxed_slice_bytes(&self.used.0)
            + vec_cap_bytes(&self.rules)
            + vec_cap_bytes(&self.override_emitter)
            + vec_cap_bytes(&self.override_param)
            + boxed_slice_bytes(&self.retiring_params.0)
            + boxed_slice_bytes(&self.retiring_curves.0)
            + boxed_slice_bytes(&self.has_row.0)
            + vec_cap_bytes(&self.voices)
            + vec_cap_bytes(&self.links)
            + vec_cap_bytes(&self.buses)
    }

    // ── コマンド ────────────────────────────────────────────────

    /// `emitters` はボイス (dense 添字) → エミッターのスロット。
    pub(crate) fn command(&mut self, cmd: ParamCommand, emitters: &[u32]) {
        match cmd {
            ParamCommand::Install { index, rule } => {
                let i = usize::from(index);
                // 番号は制御側が端から使うので、足りないのは末尾の 1 つだけ。
                if i == self.rules.len() {
                    self.rules.push(rule);
                } else {
                    self.rules[i] = rule;
                }
                self.current[i] = self.shared.target(i);
                self.used.put(i, false);
            }
            ParamCommand::RetireParam { index } => {
                self.retiring_params.put(index.into(), true);
                self.retiring += 1;
            }
            ParamCommand::RetireCurve { index } => {
                self.retiring_curves.put(index.into(), true);
                self.retiring += 1;
            }
            ParamCommand::Attach {
                value,
                emitter_slot,
                param,
            } => self.attach_override(value, emitter_slot, param, emitters),
            ParamCommand::Detach { value } => {
                let row = usize::from(value) - self.max_params;
                // 種類の解除で先に返した行には何もしない。
                if self
                    .override_emitter
                    .get(row)
                    .is_some_and(|&e| e != NO_EMITTER)
                {
                    self.override_param[row] |= LEAVING;
                }
            }
            ParamCommand::BindBus { index, bus } => {
                let i = usize::from(index);
                // 値の種類と同じく、足りないのは末尾の 1 つだけ。
                if i == self.buses.len() {
                    self.buses.push(Some(bus));
                } else {
                    self.buses[i] = Some(bus);
                }
            }
            ParamCommand::UnbindBus { index } => self.buses[usize::from(index)] = None,
        }
    }

    fn attach_override(&mut self, value: u16, emitter: u32, param: u16, emitters: &[u32]) {
        let row = usize::from(value) - self.max_params;
        if self.override_emitter.len() <= row {
            // 起動時に確保した範囲で伸ばす (再確保しない)。
            self.override_emitter.resize(row + 1, NO_EMITTER);
            self.override_param.resize(row + 1, 0);
        }
        // 外す途中の行があれば、その値から続ける。
        let leaving = self.find_override(emitter, param);
        let before = leaving.unwrap_or(param);
        self.override_emitter[row] = emitter;
        self.override_param[row] = param;
        let v = usize::from(value);
        self.current[v] = self.current[usize::from(before)];
        // 鳴っている音が使っていれば、いまの値から追いかける。
        let sounding = self.relink(emitter, before, value, emitters);
        self.used.put(v, sounding);
        if let Some(old) = leaving {
            self.free_override(old);
        }
    }

    /// エミッターのボイスのつなぎを、値 `from` から `to` へ張り替える。
    fn relink(&mut self, emitter: u32, from: u16, to: u16, emitters: &[u32]) -> bool {
        let mut any = false;
        for (&voice, links) in self.voices.iter().zip(&mut self.links) {
            if emitters[voice as usize] != emitter {
                continue;
            }
            for l in links.iter_mut().filter(|l| l.value == from) {
                l.value = to;
                any = true;
            }
        }
        any
    }

    /// エミッターが使う上書き (値の番号)。
    fn find_override(&self, emitter: u32, param: u16) -> Option<u16> {
        self.override_emitter
            .iter()
            .zip(&self.override_param)
            .position(|(&e, &p)| e == emitter && p & PARAM_MASK == param)
            .map(|row| (self.max_params + row) as u16)
    }

    fn free_override(&mut self, value: u16) {
        let row = usize::from(value) - self.max_params;
        self.override_emitter[row] = NO_EMITTER;
        self.used.put(value.into(), false);
        self.shared.released_overrides.mark(row as u16);
    }

    /// エミッターが破棄された。鳴っている音があれば、尽きるまで上書きを残す。
    pub(crate) fn emitter_released(&mut self, slot: u32, sounding: bool) {
        for row in 0..self.override_emitter.len() {
            if self.override_emitter[row] == slot {
                if sounding {
                    self.override_param[row] |= ORPHAN;
                } else {
                    self.free_override((self.max_params + row) as u16);
                }
            }
        }
    }

    /// 破棄されたエミッターのうち、音が尽きたものの上書きを返す。
    ///
    /// コマンドの処理より前に呼ぶ。後にすると、同じスロットを使い回した新しいエミッターの音が、
    /// 前の持ち主の値を拾う。
    pub(crate) fn free_orphans(&mut self, is_sounding: impl Fn(u32) -> bool) {
        for row in 0..self.override_emitter.len() {
            let e = self.override_emitter[row];
            if e != NO_EMITTER && self.override_param[row] & ORPHAN != 0 && !is_sounding(e) {
                self.free_override((self.max_params + row) as u16);
            }
        }
    }

    // ── ボイス ──────────────────────────────────────────────────

    /// ボイスにつなぎを付ける。付けられなければ `false` (カーブなしで鳴る)。
    pub(crate) fn attach_voice(&mut self, dense: usize, emitter: u32, clip: &ParamLinks) -> bool {
        self.detach_voice(dense);
        if self.voices.len() >= self.max_voices {
            self.count_overflow();
            return false;
        }
        let mut links = *clip;
        for l in links.iter_mut().filter(|l| !l.is_none()) {
            if let Some(v) = self.find_override(emitter, l.value) {
                l.value = v;
            }
        }
        self.has_row.put(dense, true);
        self.voices.push(dense as u32);
        self.links.push(links);
        true
    }

    pub(crate) fn count_overflow(&mut self) {
        self.overflow = self.overflow.saturating_add(1);
    }

    /// 上限を超えてつなぎを付けられなかった回数。読むと 0 に戻る。
    pub(crate) fn take_overflow(&mut self) -> u32 {
        std::mem::take(&mut self.overflow)
    }

    #[inline]
    fn row_of(&self, dense: usize) -> Option<usize> {
        if !self.has_row.get(dense) {
            return None;
        }
        self.voices.iter().position(|&v| v as usize == dense)
    }

    pub(crate) fn detach_voice(&mut self, dense: usize) {
        if let Some(row) = self.row_of(dense) {
            self.has_row.put(dense, false);
            self.voices.swap_remove(row);
            self.links.swap_remove(row);
        }
    }

    /// ボイスが swap-remove で消えた。末尾のボイス `last` が `dense` に移る。
    pub(crate) fn swap_remove_voice(&mut self, dense: usize, last: usize) {
        self.detach_voice(dense);
        if dense != last
            && let Some(row) = self.row_of(last)
        {
            self.voices[row] = dense as u32;
            self.has_row.put(last, false);
            self.has_row.put(dense, true);
        }
    }

    // ── 値の更新 ────────────────────────────────────────────────

    /// 値を目標へ 1 コールバック分近づける。コマンドの処理の後に呼ぶ。
    pub(crate) fn update_values(&mut self, frames: u64, emitters: &[u32]) {
        if frames == 0 {
            return;
        }
        let dt = frames as f32 / self.sample_rate;
        for (i, rule) in self.rules.iter().enumerate() {
            let target = self.shared.target(i);
            self.current[i] = match rule.source {
                GameParamSource::Game if self.used.get(i) => {
                    approach(self.current[i], target, rule, dt)
                }
                _ => target,
            };
        }
        for row in 0..self.override_emitter.len() {
            let emitter = self.override_emitter[row];
            if emitter == NO_EMITTER {
                continue;
            }
            let v = self.max_params + row;
            let param = self.override_param[row] & PARAM_MASK;
            let used = self.used.get(v);
            let leaving = self.override_param[row] & LEAVING != 0;
            let target = if leaving {
                self.current[usize::from(param)]
            } else {
                self.shared.target(v)
            };
            self.current[v] = if used {
                approach(self.current[v], target, &self.rules[usize::from(param)], dt)
            } else {
                target
            };
            if leaving && self.current[v] == target {
                self.relink(emitter, v as u16, param, emitters);
                self.free_override(v as u16);
            }
        }
        self.used.0.fill(0);
        for l in self.links.iter().flatten().filter(|l| !l.is_none()) {
            self.used.put(l.value.into(), true);
        }
        for b in self.buses.iter().flatten() {
            self.used.put(b.link.value.into(), true);
        }
        if self.retiring > 0 {
            self.retire();
        }
    }

    /// 返す途中の番号のうち、鳴っている音が使い終わったものを返す。
    fn retire(&mut self) {
        // 使っているものを消して、残りを返す。
        let mut curves_left = 0;
        for w in 0..self.retiring_curves.0.len() {
            let mut m = self.retiring_curves.0[w];
            if m == 0 {
                continue;
            }
            let in_word = self
                .links
                .iter()
                .flatten()
                .filter(|l| !l.is_none() && usize::from(l.curve) / 64 == w)
                .fold(0, |acc, l| acc | 1u64 << (l.curve % 64));
            let done = m & !in_word;
            self.retiring_curves.0[w] = m & in_word;
            curves_left += (m & in_word).count_ones() as usize;
            m = done;
            mark_all(&self.shared.released_curves, w, m);
        }
        let mut params_left = 0;
        for p in 0..self.rules.len() {
            if !self.retiring_params.get(p) {
                continue;
            }
            let is_mine = |row: usize| {
                self.override_emitter[row] != NO_EMITTER
                    && usize::from(self.override_param[row] & PARAM_MASK) == p
            };
            let busy = self.used.get(p)
                || (0..self.override_emitter.len())
                    .any(|row| is_mine(row) && self.used.get(self.max_params + row));
            if busy {
                params_left += 1;
                continue;
            }
            for row in 0..self.override_emitter.len() {
                if self.override_emitter[row] != NO_EMITTER
                    && usize::from(self.override_param[row] & PARAM_MASK) == p
                {
                    self.free_override((self.max_params + row) as u16);
                }
            }
            self.retiring_params.put(p, false);
            // 上書きを返した後に立てる (`ParamHost::collect` の読む順と対)。
            self.shared.released_params.mark(p as u16);
        }
        self.retiring = curves_left + params_left;
    }

    // ── 適用 ────────────────────────────────────────────────────

    /// バスのつなぎを 1 つでも付けたことがあるか。
    pub(crate) fn has_buses(&self) -> bool {
        !self.buses.is_empty()
    }

    /// バスの全つなぎについて `f(つなぎ先, カーブの値)` を呼ぶ。
    pub(crate) fn apply_buses(&self, mut f: impl FnMut(BusTarget, f32)) {
        let curves = self.curves.load();
        for b in self.buses.iter().flatten() {
            if let Some(curve) = curves
                .get(usize::from(b.link.curve))
                .and_then(Option::as_ref)
            {
                f(
                    b.target,
                    curve.sample(self.current[usize::from(b.link.value)]),
                );
            }
        }
    }

    /// つなぎを持つ全ボイスについて `f(ボイス, 掛ける量)` を呼ぶ。
    pub(crate) fn apply(
        &self,
        emitters: &[u32],
        spatial: &[bool],
        results: &EmitterResults,
        mut f: impl FnMut(usize, ParamOutput),
    ) {
        if self.voices.is_empty() {
            return;
        }
        let curves = self.curves.load();
        for (&voice, links) in self.voices.iter().zip(&self.links) {
            let i = voice as usize;
            let slot = emitters[i] as usize;
            f(i, self.output(&curves, links, slot, spatial[i], results));
        }
    }

    /// ボイス 1 体分 (Sequence がコールバックの途中で次の子を始めるとき)。
    pub(crate) fn output_of(
        &self,
        dense: usize,
        emitter: u32,
        spatial: bool,
        results: &EmitterResults,
    ) -> Option<ParamOutput> {
        let links = &self.links[self.row_of(dense)?];
        let curves = self.curves.load();
        Some(self.output(&curves, links, emitter as usize, spatial, results))
    }

    #[inline]
    fn output(
        &self,
        curves: &[Option<Arc<super::curve::ParamCurve>>],
        links: &ParamLinks,
        slot: usize,
        spatial: bool,
        results: &EmitterResults,
    ) -> ParamOutput {
        let mut out = ParamOutput {
            gain: 1.0,
            pitch: 1.0,
            low_pass: None,
        };
        for l in links.iter().take_while(|l| !l.is_none()) {
            let Some(curve) = curves.get(usize::from(l.curve)).and_then(Option::as_ref) else {
                continue;
            };
            let v = usize::from(l.value);
            let t = match self.rules.get(v) {
                Some(r) if spatial && r.source == GameParamSource::Distance => {
                    (results.dist[slot] - r.a) * r.b
                }
                Some(r) if spatial && r.source == GameParamSource::Direction => {
                    let deg = results.cos_facing[slot]
                        .clamp(-1.0, 1.0)
                        .acos()
                        .to_degrees();
                    (deg - r.a) * r.b
                }
                _ => self.current[v],
            };
            let y = curve.sample(t);
            match curve.target {
                GameParamTarget::Volume => out.gain *= y,
                GameParamTarget::Pitch => out.pitch *= y,
                GameParamTarget::LowPass => out.low_pass = Some(out.low_pass.unwrap_or(0.0) + y),
                // Clip には付かない (`ParamHost::resolve_links`)。
                GameParamTarget::EffectParam => {}
            }
        }
        out
    }

    /// つなぎにローパスのカーブがあるか。
    pub(crate) fn has_low_pass(&self, links: &ParamLinks) -> bool {
        let curves = self.curves.load();
        links.iter().any(|l| {
            curves
                .get(usize::from(l.curve))
                .and_then(Option::as_ref)
                .is_some_and(|c| c.target == GameParamTarget::LowPass)
        })
    }

    #[cfg(test)]
    pub(crate) fn voice_count(&self) -> usize {
        self.voices.len()
    }
}

/// `rule` の速さで `target` へ近づける。
#[inline]
fn approach(current: f32, target: f32, rule: &ParamRule, dt: f32) -> f32 {
    if target > current {
        (current + rule.a * dt).min(target)
    } else {
        (current - rule.b * dt).max(target)
    }
}

fn mark_all(bits: &ReleaseBits, word: usize, mut m: u64) {
    while m != 0 {
        bits.mark((word * 64) as u16 + m.trailing_zeros() as u16);
        m &= m - 1;
    }
}
