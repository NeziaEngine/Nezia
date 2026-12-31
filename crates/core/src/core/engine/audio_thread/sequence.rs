//! Sequence Container (Continuous) の再生。設計は `docs/design/core/container.md`。
//!
//! 子が終わったフレームをミックスの結果から知り、**同じコールバックのそのフレームから** 次の子を
//! 鳴らす。長さから終わりの時刻を計算しないので、再生中にピッチが変わっても継ぎ目はずれない。
//!
//! ボイスの行は 2 つを交互に使う。出番を待つ行は `SourceState::Scheduled` + `START_PARKED` で、
//! 次の子は始める瞬間に読み込む (ループやエミッターの設定の変更が、次の子から効く)。

use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::audio::AudioBuffer;
use crate::command::{Command, SpawnSpatialInit};
use crate::effect::{EffectHost, VoiceEffectPool};
use crate::emitter::{OV_CURVE, OV_DOPPLER, OV_LOOP, OV_PRIORITY, OV_SPATIAL, OverrideRow};
use crate::entity::EntityId;
use crate::notification::EndReason;
use crate::sequence::{JoinFrames, SequenceState};
use crate::sound_object::{
    CHAIN_NONE, CLIP_FLAG_LOOP, CLIP_KIND_CLIP, ClipDef, SoundId, model_to_u8,
};
use crate::source::{
    MixCtx, MixOutcome, START_PARKED, SequenceTag, SourceComponent, SourceMixingSystem,
    SourceState, VoiceEnd, advance_of, mix_voice, report,
};
use crate::spatial::{AttenuationCurve, SpatialSystem};

use super::AudioThread;
use super::command::try_spawn_source;
use super::effect::{attach_clip_chain, release_voice_effects};

/// クロスフェードのゲインを更新する間隔 (フレーム)。
const FADE_STEP: usize = 32;
/// 1 コールバックでつなぐ回数の上限。極端に短い子が並んでも処理時間が伸び続けないようにする
/// (残りは次のコールバックで続ける)。
const MAX_JOINS_PER_CALLBACK: usize = 32;

/// `Command::PlaySequence` の中身。
#[derive(Debug, Clone, Copy)]
pub(super) struct PlaySequence {
    pub voices: [EntityId; 2],
    pub slot: u16,
    pub len: u8,
    pub looping: bool,
    pub join: JoinFrames,
    pub emitter_slot: u32,
    pub start_dsp_frame: u64,
    pub volume_scale: f32,
    pub pitch_scale: f32,
    pub playing: u32,
    pub sound_slot: u32,
    pub fence: u32,
}

/// 次に鳴らす子。
struct NextChild {
    index: u8,
    /// 最後の子から先頭へ戻った。
    wrapped: bool,
    clip: SoundId,
    /// エミッターと Playing の上書きを当てた定義。
    def: ClipDef,
    curve_index: u32,
}

/// コールバック 1 回分の、処理中に変わらない値。
struct Block<'a> {
    clock: u64,
    frames: u64,
    /// ミックスするフレーム数 (`frames` をバスのバッファ長で切ったもの)。
    limit: usize,
    buffers: &'a [Option<Arc<AudioBuffer>>],
    curves: &'a [Option<Arc<AttenuationCurve>>],
}

impl AudioThread {
    // ── コマンド ────────────────────────────────────────────────

    /// 再生を始める。ボイスの行を 2 つ作り、1 つ目に最初の子を読み込む。
    /// 鳴らせる子が 1 つも無ければ (制御側の解決の後に解放された) 発音の失敗で終える。
    pub(super) fn start_sequence(&mut self, p: PlaySequence, buffers: &[Option<Arc<AudioBuffer>>]) {
        let mut st = SequenceState {
            voices: p.voices,
            current: 0,
            looping: p.looping,
            len: p.len,
            cursor: 0,
            emitter_slot: p.emitter_slot,
            volume_scale: p.volume_scale,
            pitch_scale: p.pitch_scale,
            join: p.join,
            gap_left: 0,
            fade_src: 0.0,
            overrides: OverrideRow::NONE,
        };
        // エミッターのループの上書きは、子ではなく Sequence 全体のループに効かせる
        // (子に効かせると、最初の子から進まなくなる)。
        let ov = self.emitter_overrides.get(p.emitter_slot);
        if ov.mask & OV_LOOP != 0 {
            st.looping = ov.looping;
        }
        let Some(first) = self.next_child(p.slot, &st, buffers, true) else {
            self.metrics
                .dropped_play_calls
                .fetch_add(1, Ordering::Relaxed);
            for v in p.voices {
                self.end_state.mark(v.index, EndReason::Failed);
            }
            return;
        };
        for (voice, start_dsp_frame, sequence) in [
            (p.voices[0], p.start_dsp_frame, SequenceTag::current(p.slot)),
            (p.voices[1], START_PARKED, SequenceTag::hidden(p.slot)),
        ] {
            try_spawn_source(
                &mut self.source_world,
                &mut self.spatial_world,
                &mut self.emitter_world,
                &self.emitter_shared,
                p.emitter_slot,
                &self.end_state,
                &self.metrics,
                voice,
                SourceComponent {
                    start_dsp_frame,
                    playing: p.playing,
                    sound: p.sound_slot,
                    fence: p.fence,
                    sequence,
                    ..SourceComponent::default()
                },
                SpawnSpatialInit::DISABLED,
            );
        }
        if let Some(row) = self.source_world.resolve(p.voices[0]) {
            st.cursor = first.index;
            self.load_child(&st, row, &first);
        }
        self.sequences.insert(p.slot, st);
    }

    /// Sequence のボイスへの操作を、Sequence 全体への操作に読み替える。
    ///
    /// Playing の操作は 2 つのボイスの両方に届く。ここで `None` を返したものは処理済み。
    pub(super) fn redirect_sequence_command(&mut self, mut cmd: Command) -> Option<Command> {
        // ほとんどのコールバックでは Sequence が無い。
        if self.sequences.active().is_empty() {
            return Some(cmd);
        }
        match &mut cmd {
            Command::SetSourceLoop { id, looping } => {
                let Some(slot) = self.sequence_of(*id) else {
                    return Some(cmd);
                };
                let looping = *looping;
                if let Some(st) = self.sequences.get_mut(slot) {
                    st.looping = looping;
                }
                // ループを切ったら、ループする子 (イントロ → ループの BGM など) も今の回で抜ける。
                // 有効にするのは Sequence 全体のループで、子には触らない。
                return if looping { None } else { Some(cmd) };
            }
            Command::SeekSource { id, .. } => {
                let slot = self.sequence_of(*id);
                if slot.is_some() && self.current_voice(*id) != *id {
                    return None;
                }
            }
            Command::SetSourcePriority { id, priority } => {
                let priority = *priority;
                self.record_override(*id, |o| {
                    o.mask |= OV_PRIORITY;
                    o.priority = priority;
                });
            }
            Command::SetSourceSpatialParams {
                id,
                model,
                min_distance,
                max_distance,
                rolloff,
            } => {
                let (model, min, max, roll) = (*model, *min_distance, *max_distance, *rolloff);
                self.record_override(*id, |o| {
                    o.mask |= OV_SPATIAL;
                    o.model = model_to_u8(model);
                    o.min_distance = min;
                    o.max_distance = max;
                    o.rolloff = roll;
                });
            }
            Command::SetSourceDopplerLevel { id, level } => {
                let level = *level;
                self.record_override(*id, |o| {
                    o.mask |= OV_DOPPLER;
                    o.doppler_level = level;
                });
            }
            Command::SetSourceAttenuationCurve { id, curve_index } => {
                let curve_index = *curve_index;
                self.record_override(*id, |o| {
                    o.mask |= OV_CURVE;
                    o.curve_index = curve_index;
                });
            }
            // Send とエフェクトは今の子に付け、次の子へ持ち越す (`start_next`)。
            Command::AddSourceSend { src_entity, .. } => {
                *src_entity = self.current_voice(*src_entity);
            }
            Command::SpawnEffect {
                target: EffectHost::Source(id),
                ..
            } => *id = self.current_voice(*id),
            _ => {}
        }
        Some(cmd)
    }

    fn sequence_of(&self, voice: EntityId) -> Option<u16> {
        let row = self.source_world.resolve(voice)?;
        self.source_world.sequence_at(row).slot()
    }

    /// Sequence のボイスなら、今の子を鳴らしているほうのボイス。それ以外はそのまま。
    fn current_voice(&self, voice: EntityId) -> EntityId {
        self.sequence_of(voice)
            .and_then(|s| self.sequences.get(s))
            .map_or(voice, |st| st.voices[usize::from(st.current)])
    }

    fn record_override(&mut self, voice: EntityId, write: impl FnOnce(&mut OverrideRow)) {
        if let Some(st) = self
            .sequence_of(voice)
            .and_then(|s| self.sequences.get_mut(s))
        {
            write(&mut st.overrides);
        }
    }

    // ── ミックス ────────────────────────────────────────────────

    /// 再生中の Sequence をすべて 1 コールバック分進める。`SourceMixingSystem::update` の直後
    /// (予約の開始位置・空間ゲイン・仮想化が決まった後) に呼ぶ。
    pub(super) fn run_sequences(
        &mut self,
        clock: u64,
        frames: u64,
        buffers: &[Option<Arc<AudioBuffer>>],
        curves: &[Option<Arc<AttenuationCurve>>],
    ) {
        let block = Block {
            clock,
            frames,
            limit: (frames as usize)
                .min(crate::bus::MAX_MIX_BUFFER_SIZE / self.device_channels.max(1)),
            buffers,
            curves,
        };
        // 終わったものを取り除くので後ろから走査する (前の要素の位置は変わらない)。
        for k in (0..self.sequences.active().len()).rev() {
            let slot = self.sequences.active()[k];
            let Some(mut st) = self.sequences.get(slot).copied() else {
                continue;
            };
            match self.run_sequence(slot, &mut st, &block) {
                None => {
                    if let Some(s) = self.sequences.get_mut(slot) {
                        *s = st;
                    }
                }
                Some(end) => {
                    for v in st.voices {
                        if let Some(row) = self.source_world.resolve(v) {
                            self.source_world.set_state_at(row, end);
                        }
                    }
                    self.sequences.remove(slot);
                }
            }
        }
    }

    /// 1 つの Sequence を進める。終わったら、ボイスの最後の状態 (`Finished` / `Stopped`) を返す。
    fn run_sequence(
        &mut self,
        slot: u16,
        st: &mut SequenceState,
        block: &Block<'_>,
    ) -> Option<SourceState> {
        let (Some(a), Some(b)) = (
            self.source_world.resolve(st.voices[0]),
            self.source_world.resolve(st.voices[1]),
        ) else {
            return Some(SourceState::Stopped);
        };
        let rows = [a, b];
        let cur = rows[usize::from(st.current)];
        // 停止は対象のボイスを直接 `Stopped` にすることがある (一時停止中・エミッターの破棄)。
        if rows
            .iter()
            .any(|&r| self.source_world.states()[r] == SourceState::Stopped)
        {
            return Some(SourceState::Stopped);
        }
        if self.source_world.states()[cur] != SourceState::Playing {
            // 予約の開始前か、一時停止中。鳴らせる子がもう無ければ、再開を待たずに終わる。
            let playable = self
                .source_world
                .audio_buffer_at(cur)
                .get(block.buffers)
                .is_some()
                || self.next_child(slot, st, block.buffers, false).is_some();
            return (!playable).then_some(SourceState::Finished);
        }
        let stop = SourceMixingSystem::stop_at(&self.source_world, cur, block.clock, block.frames);
        if stop.done_before {
            return Some(SourceState::Stopped);
        }
        let limit = block.limit.min(stop.frame_limit);
        // 予約の開始位置 (最初の子の、発音したコールバックだけ 0 以外)。
        let mut pos = self.start_offset_scratch.get(cur).copied().unwrap_or(0) as usize;
        let mut joins = 0;
        while pos < limit && joins < MAX_JOINS_PER_CALLBACK {
            let cur = rows[usize::from(st.current)];
            let other = rows[1 - usize::from(st.current)];

            // 子の間の無音。
            if st.gap_left > 0 {
                if self.seeked_back(cur, block.buffers) {
                    st.gap_left = 0;
                    self.source_world
                        .set_sequence_tag(cur, SequenceTag::current(slot));
                    continue;
                }
                let n = (st.gap_left as usize).min(limit - pos);
                st.gap_left -= n as u32;
                pos += n;
                if st.gap_left == 0 {
                    joins += 1;
                    if !self.start_next(slot, st, rows, 0.0, 0.0, block) {
                        return Some(SourceState::Finished);
                    }
                }
                continue;
            }

            let end = if st.fade_src > 0.0 {
                // クロスフェード中: 前の子 (`other`) の残りの割合からゲインを決めるので、
                // 途中でピッチが変わっても、前の子は必ずバッファの終わりで 0 になる。
                let left = self.remaining(other, block.buffers).unwrap_or(0.0);
                // 前の子が終わるところで区切る (次のクロスフェードがすぐ始まることがある)。
                let adv = self.advance(other, block.buffers);
                let to_end = adv.map_or(0, |adv| (left / adv).ceil() as usize);
                let to = limit.min(pos + FADE_STEP.min(to_end.max(1)));
                // 区間の終わりのゲイン (途中は直線でつながる)。
                let left_at_end = left - adv.unwrap_or(0.0) * (to - pos) as f32;
                let out_power = (left_at_end / st.fade_src).clamp(0.0, 1.0);
                let faded = self
                    .mix(other, pos, to, stop.gain * out_power.sqrt(), a, block)
                    .end
                    .is_some();
                let end = self
                    .mix(cur, pos, to, stop.gain * (1.0 - out_power).sqrt(), a, block)
                    .end;
                if faded || end.is_some() {
                    st.fade_src = 0.0;
                    self.park(slot, other);
                }
                if end.is_none() {
                    pos = to;
                }
                end
            } else {
                let fade = self.plan_crossfade(slot, st, cur, limit - pos, block);
                let to = fade.map_or(limit, |(at, _)| pos + at);
                let end = self.mix(cur, pos, to, stop.gain, a, block).end;
                if end.is_none() {
                    pos = to;
                    if let Some((_, src)) = fade {
                        joins += 1;
                        if !self.start_next(slot, st, rows, 0.0, src, block) {
                            return Some(SourceState::Finished);
                        }
                    }
                }
                end
            };

            // 今の子が終わった: 終わったフレームから次へ。
            if let Some(VoiceEnd { frame, overshoot }) = end {
                pos = frame;
                self.rewind_stream(cur, block.buffers);
                if self.next_child(slot, st, block.buffers, false).is_none() {
                    return Some(SourceState::Finished);
                }
                if st.join.gap > 0 {
                    st.gap_left = st.join.gap;
                    self.source_world
                        .set_sequence_tag(cur, SequenceTag::gap(slot));
                } else {
                    joins += 1;
                    if !self.start_next(slot, st, rows, overshoot, 0.0, block) {
                        return Some(SourceState::Finished);
                    }
                }
            }
        }
        stop.done_after.then_some(SourceState::Stopped)
    }

    /// 1 行を `[from, to)` にミックスする。結果はゲーム側から見えるボイス (`report_row`) に付ける。
    fn mix(
        &mut self,
        row: usize,
        from: usize,
        to: usize,
        gain: f32,
        report_row: usize,
        block: &Block<'_>,
    ) -> MixOutcome {
        let mut ctx = MixCtx {
            spatial: &mut self.spatial_world,
            effect_world: &mut self.effect_world,
            effect_worlds: &mut self.effect_worlds,
            mono_scratch: &mut self.mono_scratch,
            adpcm: &mut self.adpcm,
            batch: None,
            bus_mix_buffer: self.bus_world.mix_buffer_mut(),
            bus_stride: crate::bus::MAX_MIX_BUFFER_SIZE,
            device_channels: self.device_channels,
            device_sample_rate: self.device_sample_rate,
            buffers: block.buffers,
        };
        let out = mix_voice(&mut self.source_world, &mut ctx, row, from, to, gain);
        if out.mixed {
            report(&mut self.mix_report, report_row, out.wraps);
        }
        out
    }

    /// 静的バッファの行の、終わりまでの残り (バッファのフレーム数)。
    fn remaining(&self, row: usize, buffers: &[Option<Arc<AudioBuffer>>]) -> Option<f32> {
        let b = self.source_world.audio_buffer_at(row).get(buffers)?;
        (!b.is_streaming())
            .then(|| (b.frame_count() as f64 - self.source_world.sample_offsets()[row]) as f32)
    }

    /// 行が 1 出力フレームで進むバッファのフレーム数 (正のときだけ)。
    fn advance(&self, row: usize, buffers: &[Option<Arc<AudioBuffer>>]) -> Option<f32> {
        let b = self.source_world.audio_buffer_at(row).get(buffers)?;
        let adv = advance_of(
            &self.source_world,
            &self.spatial_world,
            row,
            b,
            self.device_sample_rate,
        );
        (adv > 0.0).then_some(adv)
    }

    /// 無音を待っている間に、再生位置が終わりより前へ動かされたか (Seek)。
    fn seeked_back(&self, row: usize, buffers: &[Option<Arc<AudioBuffer>>]) -> bool {
        self.remaining(row, buffers).is_some_and(|left| left > 0.0)
    }

    /// 終わったストリーミングの子を先頭へ戻しておく (次に鳴らすときのため)。
    fn rewind_stream(&self, row: usize, buffers: &[Option<Arc<AudioBuffer>>]) {
        if let Some(s) = self
            .source_world
            .audio_buffer_at(row)
            .get(buffers)
            .and_then(|b| b.streaming_state())
        {
            s.rewind.store(true, Ordering::Release);
        }
    }

    /// クロスフェードを `window` フレーム以内に始めるなら、(始めるまでのフレーム数, 前の子の
    /// バッファで数えた長さ)。
    fn plan_crossfade(
        &self,
        slot: u16,
        st: &SequenceState,
        cur: usize,
        window: usize,
        block: &Block<'_>,
    ) -> Option<(usize, f32)> {
        if st.join.crossfade == 0 || self.source_world.looping_at(cur) {
            return None;
        }
        let left = self.remaining(cur, block.buffers)?;
        let buf = self.source_world.audio_buffer_at(cur).get(block.buffers)?;
        let adv = self.advance(cur, block.buffers)?;
        if left <= 0.0 {
            return None;
        }
        let want = st.join.crossfade as f32;
        // まだ先なら、次の子を調べずに済ませる。
        if left > (want + window as f32) * adv {
            return None;
        }
        let next = self.next_child(slot, st, block.buffers, false)?;
        let next_buf = next.def.buffer.get(block.buffers)?;
        if next_buf.is_streaming() {
            return None;
        }
        // 重ねるのは、どちらの子も長さの半分まで (3 つの子が同時に重ならないように)。
        let next_id = st.voices[1 - usize::from(st.current)];
        let next_pitch = self
            .live_params
            .load_pitch(next_id)
            .unwrap_or(next.def.pitch * st.pitch_scale);
        let next_adv = next_pitch
            * self.spatial_world.doppler_pitches[cur]
            * (next_buf.sample_rate as f32 / self.device_sample_rate);
        let half = |frames: usize, adv: f32| 0.5 * frames as f32 / adv.max(1e-6);
        let fade = want
            .min(half(buf.frame_count(), adv))
            .min(half(next_buf.frame_count(), next_adv));
        let src = (fade * adv).min(left);
        let at = ((left - src) / adv).ceil() as usize;
        (at <= window && src > 0.0).then_some((at, src))
    }

    // ── 子の読み込み ────────────────────────────────────────────

    /// 今の子の次に鳴らす子 (`first` なら最初の子)。Clip が解除された子・バッファが解放された子は
    /// 飛ばす。もう無ければ `None`。
    fn next_child(
        &self,
        slot: u16,
        st: &SequenceState,
        buffers: &[Option<Arc<AudioBuffer>>],
        first: bool,
    ) -> Option<NextChild> {
        let len = usize::from(st.len);
        let start = if first { 0 } else { usize::from(st.cursor) + 1 };
        let end = if first || !st.looping {
            len
        } else {
            start + len
        };
        (start..end).find_map(|i| {
            let index = i % len;
            let child = self.sequences.shared.child(slot, index);
            let mut def = self
                .sound_objects
                .clips
                .get(child.slot())
                .filter(|d| d.kind == CLIP_KIND_CLIP && child.matches(d.generation))?;
            let buf = def.buffer.get(buffers)?;
            if !buf.is_streaming() && buf.frame_count() == 0 {
                return None;
            }
            let own_loop = def.flags & CLIP_FLAG_LOOP;
            let mut curve_index = def.curve.index;
            self.emitter_overrides
                .get(st.emitter_slot)
                .apply(&mut def, &mut curve_index);
            def.flags = def.flags & !CLIP_FLAG_LOOP | own_loop;
            apply_playing_overrides(&st.overrides, &mut def, &mut curve_index);
            Some(NextChild {
                index: index as u8,
                wrapped: i >= len,
                clip: SoundId {
                    index: child.slot(),
                    generation: def.generation,
                },
                def,
                curve_index,
            })
        })
    }

    /// 次の子を、待っている行で始める。`lead` は進めておく出力フレーム数 (1 未満)。`fade_src > 0` なら
    /// 今の行を残してクロスフェードに入り、そうでなければ今の行を待たせる。
    /// 次の子がもう無ければ `false`。
    fn start_next(
        &mut self,
        slot: u16,
        st: &mut SequenceState,
        rows: [usize; 2],
        lead: f32,
        fade_src: f32,
        block: &Block<'_>,
    ) -> bool {
        let Some(child) = self.next_child(slot, st, block.buffers, false) else {
            return false;
        };
        let from = rows[usize::from(st.current)];
        let to = rows[1 - usize::from(st.current)];
        st.current = 1 - st.current;
        st.cursor = child.index;
        st.fade_src = fade_src;
        self.load_child(st, to, &child);
        if fade_src > 0.0
            && let Some(id) = self.source_world.entity_at_dense(to)
        {
            self.source_world.gains.start_silent(id);
        }
        SpatialSystem::compute_gain_at(
            &mut self.spatial_world,
            self.source_world.vols(),
            to,
            block.curves,
            &self.emitter_results,
        );
        if lead > 0.0
            && self.remaining(to, block.buffers).is_some()
            && let Some(adv) = self.advance(to, block.buffers)
        {
            self.source_world
                .write_sample_offset(to, (lead * adv).into());
        }
        // 仮想化は次のコールバックで決め直す。それまでは今の子と同じ扱いにする。
        let is_virtual = self.source_world.is_virtuals()[from];
        self.source_world.is_virtuals_mut()[to] = is_virtual;
        self.source_world.set_state_at(to, SourceState::Playing);
        self.source_world
            .set_sequence_tag(to, SequenceTag::current(slot));
        if child.wrapped {
            report(&mut self.mix_report, rows[0], 1);
        }
        // ゲーム側が付けた Send とエフェクトは、今の子に付いて回る。
        self.source_world.move_identified_sends(from, to);
        self.move_added_effects(from, to);
        if fade_src > 0.0 {
            self.source_world
                .set_sequence_tag(from, SequenceTag::hidden(slot));
        } else {
            self.park(slot, from);
        }
        true
    }

    /// 行を次の出番まで待たせる。雛形から作ったエフェクトと Send、コーン、ゲームパラメータの
    /// つなぎはここで返す。
    fn park(&mut self, slot: u16, row: usize) {
        self.clear_templates(row);
        self.source_world.park(row);
        self.spatial_world.detach_params(row);
        self.spatial_world.set_cone(row, None);
        self.source_world
            .set_sequence_tag(row, SequenceTag::hidden(slot));
    }

    fn clear_templates(&mut self, row: usize) {
        release_voice_effects(
            self.source_world.pre_chain_slice(row),
            &mut self.effect_world,
            &mut self.effect_worlds,
            &mut self.voice_effects,
        );
        self.source_world
            .retain_pre_effects(row, |id| !VoiceEffectPool::owns(id));
        self.source_world.clear_template_sends(row);
    }

    fn move_added_effects(&mut self, from: usize, to: usize) {
        let mut i = 0;
        while let Some(&id) = self.source_world.pre_chain_slice(from).get(i) {
            // 移し先が満杯なら残す (雛形のエフェクトと合わせて 4 段まで)。
            if VoiceEffectPool::owns(id) || self.source_world.push_pre_effect(to, id).is_none() {
                i += 1;
                continue;
            }
            self.source_world.remove_pre_effect(from, id);
        }
    }

    /// 行に子の鳴り方を書く (再生状態と停止の予定には触らない)。
    fn load_child(&mut self, st: &SequenceState, row: usize, child: &NextChild) {
        let def = &child.def;
        let Some(id) = self.source_world.entity_at_dense(row) else {
            return;
        };
        self.clear_templates(row);
        self.source_world.gains.forget(id);
        // Playing の音量・ピッチ・3D の有無を設定していれば、子の値より優先する。
        let live = &self.live_params;
        let vol = live.load_volume(id).unwrap_or(def.volume * st.volume_scale);
        let pitch = live.load_pitch(id).unwrap_or(def.pitch * st.pitch_scale);
        let spatial = live.load_spatial_enabled(id).unwrap_or(def.spatial());
        // バスが消えていればマスターへ流す。
        let bus = self.bus_world.resolve(def.output_bus).unwrap_or(0) as u32;
        self.source_world.load_child(
            row,
            vol,
            pitch,
            def.buffer,
            bus,
            def.looping(),
            def.priority,
            def.min_layer(),
        );
        self.spatial_world.set_params(
            row,
            def.attenuation_model(),
            def.min_distance,
            def.max_distance,
            def.rolloff,
        );
        self.spatial_world.set_doppler_level(row, def.doppler_level);
        self.spatial_world.set_curve_index(row, child.curve_index);
        self.spatial_world.set_enabled(row, spatial);
        self.spatial_world.detach_params(row);
        self.spatial_world.set_cone(row, def.cone());
        if def.chain == CHAIN_NONE {
            return;
        }
        // 持ち主が違えば (件が再利用された直後) 使わない。
        if let Some(chain) = self
            .sound_objects
            .chains
            .get(def.chain)
            .filter(|c| c.owner == child.clip)
        {
            if !chain.params[0].is_none() {
                self.spatial_world.attach_params(row, &chain.params);
            }
            attach_clip_chain(
                &chain,
                row,
                &self.bus_world,
                &mut self.source_world,
                &mut self.effect_world,
                &mut self.effect_worlds,
                &mut self.voice_effects,
                &self.metrics,
            );
            // コールバックの途中で作ったエフェクトの係数を、鳴らす前に計算する。
            self.effect_worlds.flush_dirty(self.device_sample_rate);
        }
    }
}

/// Playing の操作で変えた値 (優先度・距離減衰・Doppler・カーブ) を、次の子の定義にも当てる。
/// エミッターの上書きと違い、3D の有無は含まない (`live_params` で別に持つ)。
fn apply_playing_overrides(o: &OverrideRow, def: &mut ClipDef, curve_index: &mut u32) {
    if o.mask & OV_PRIORITY != 0 {
        def.priority = o.priority;
    }
    if o.mask & OV_SPATIAL != 0 {
        def.model = o.model;
        def.min_distance = o.min_distance;
        def.max_distance = o.max_distance;
        def.rolloff = o.rolloff;
    }
    if o.mask & OV_DOPPLER != 0 {
        def.doppler_level = o.doppler_level;
    }
    if o.mask & OV_CURVE != 0 {
        *curve_index = o.curve_index;
    }
}
