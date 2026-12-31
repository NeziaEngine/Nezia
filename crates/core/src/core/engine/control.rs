//! 制御側 (`update()`) とフレーム単位コマンドバッファ。設計は `docs/design/core/threading.md`。
//!
//! ゲーム側の API は解決 (Event の展開・Container の子選択・ボイスの発行) をその場で行わず、
//! 要求 ([`Request`]) を手元の `Vec` に積むだけにする。`update()` が積まれた順に解決し、
//! サウンドスレッドへのコマンドリングに流す。リングが満杯なら残りを手元に持ち越し、次の
//! `update()` で続きから送る (順番を保ったまま、落とさない)。
//!
//! 同期モード (9a-2) では `update()` をゲームスレッドが呼ぶ (`poll_notifications()` の先頭でも
//! 呼ぶ)。非同期モード (9a-3) では NEZIA の制御スレッドが同じ処理を回す。
//!
//! - **ID はゲーム側で即座に発行**する (Playing・エフェクト・Send)。解決に失敗した Playing は
//!   ボイスも遅延アクションも持たないので、次の `poll_notifications()` で `EventEnded` になる。
//! - **Playing への操作** (音量・ピッチ・位置・Send・エフェクトなど) も要求として積む。
//!   同じフレームの「再生 → 音量の設定」で、設定がボイスより先に届いて失われることがない。
//! - 停止・一時停止は直接経路 (`direct_api`) で、ここを通らない。順序は順序柵で守る。

use std::collections::VecDeque;

use crate::bus::{SendId, SendPosition};
use crate::command::{Command, SendDestination};
use crate::dictionary::{LogicalId, NamedObject};
use crate::effect::{EffectHost, EffectId, EffectKind, EffectPosition};
use crate::emitter::EmitterId;
use crate::entity::EntityId;
use crate::event::{EventFailReason, EventId, PlayingId};
use crate::notification::Notification;
use crate::sound_object::SoundId;
use crate::spatial::{AttenuationCurveId, AttenuationModel};
use crate::switch::SwitchGroupId;

use super::EngineCore;

/// ゲーム側が積む要求。`update()` が積まれた順に解決する。
#[derive(Debug, Clone, Copy)]
pub(crate) enum Request {
    /// 解決の要らないコマンド (バス・エフェクト・Send など)。そのままリングへ送る。
    /// 中身は `ControlQueue::commands` に同じ順で入っている (`Command` は大きいので、
    /// 要求の列を小さく保つため別の列に置く)。
    Command,
    /// 暗黙の Play (`play_sound*`)。
    Play {
        playing: PlayingId,
        sound: SoundId,
        emitter: EmitterId,
        start_dsp_frame: u64,
        volume_scale: f32,
        pitch_scale: f32,
        fence: u32,
    },
    /// `post_event`。遅延の基準 (`now`) は呼んだ時点の DSP 時刻。
    Post {
        playing: PlayingId,
        event: EventId,
        emitter: EmitterId,
        now: u64,
        fence: u32,
    },
    /// `post_event_by_name`。名前は `update()` で引く。
    PostName {
        playing: PlayingId,
        name: LogicalId,
        emitter: EmitterId,
        now: u64,
        fence: u32,
    },
    /// Switch Group の全体の値。
    Switch { group: SwitchGroupId, value: u16 },
    /// Switch Group のエミッターごとの上書き (`None` で外す)。`slot` はゲーム側で割り当て済みの枠。
    EmitterSwitch {
        emitter_slot: u32,
        slot: u8,
        group: SwitchGroupId,
        value: Option<u16>,
    },
    /// エミッターの上書きをすべて外す (エミッターの破棄)。
    ClearEmitterSwitches { emitter_slot: u32 },
    /// Playing のボイスへの操作。
    Playing { playing: PlayingId, op: PlayingOp },
}

/// Playing のボイスへの操作 (`playing_api`)。
#[derive(Debug, Clone, Copy)]
pub(crate) enum PlayingOp {
    Volume(f32),
    Pitch(f32),
    Seek(f32),
    Loop(bool),
    Priority(u8),
    SpatialParams {
        model: AttenuationModel,
        min_distance: f32,
        max_distance: f32,
        rolloff: f32,
    },
    SpatialEnabled(bool),
    DopplerLevel(f32),
    AttenuationCurve(Option<AttenuationCurveId>),
    /// 最初のボイスに Send を付ける (ID はゲーム側で発行済み)。
    Send {
        id: SendId,
        dst: EntityId,
        position: SendPosition,
        gain: f32,
    },
    /// 最初のボイスに Compressor sidechain Send を付ける。
    SendToCompressor {
        id: SendId,
        compressor: EffectId,
        position: SendPosition,
        gain: f32,
    },
    /// 最初のボイスにエフェクトを付ける (ID はゲーム側で発行済み)。
    Effect {
        id: EffectId,
        kind: EffectKind,
        algo: u8,
        position: EffectPosition,
    },
}

/// フレーム単位コマンドバッファと、リングへ送り切れなかったコマンドの持ち越し。
pub(crate) struct ControlQueue {
    /// ゲーム側が積む要求 (`update()` で空にし、確保は次のフレームで再利用する)。
    pub(super) frame: Vec<Request>,
    /// `Request::Command` の中身 (積まれた順)。
    pub(super) commands: Vec<Command>,
    /// リングが満杯で送れなかった解決済みコマンド (次の `update()` で先に送る)。
    pub(super) backlog: VecDeque<Command>,
}

impl ControlQueue {
    pub(super) fn new() -> Self {
        Self {
            frame: Vec::with_capacity(256),
            commands: Vec::new(),
            backlog: VecDeque::new(),
        }
    }

    pub(super) fn memory_bytes(&self) -> usize {
        self.frame.capacity() * std::mem::size_of::<Request>()
            + self.commands.capacity() * std::mem::size_of::<Command>()
            + self.backlog.capacity() * std::mem::size_of::<Command>()
    }
}

impl EngineCore {
    // ── ゲーム側 ────────────────────────────────────────────────

    /// 解決の要らないコマンドを積む (`update()` でリングへ送る)。満杯で失敗することはない。
    #[inline]
    pub(super) fn queue_command(&mut self, cmd: Command) -> bool {
        self.control.frame.push(Request::Command);
        self.control.commands.push(cmd);
        true
    }

    /// 制御側で出す通知を積む (購読されていなければ捨てる)。次の `pump()` で、ボイスの終了より
    /// 先に `outbox` へ移す。
    pub(super) fn notify(&mut self, n: Notification) {
        if crate::notification::wants(self.notify_mask.load(), &n) {
            self.pending_notifications.push(n);
        }
    }

    /// Playing への操作を積む。Playing が終わっていれば `false`。
    pub(super) fn queue_playing(&mut self, playing: PlayingId, op: PlayingOp) -> bool {
        if !self.playings.is_live(playing) {
            return false;
        }
        self.control.frame.push(Request::Playing { playing, op });
        true
    }

    /// 積んだ要求の数 (まだ `update()` で解決していないもの)。
    #[must_use]
    pub fn pending_requests(&self) -> usize {
        self.control.frame.len()
    }

    /// サウンドスレッドへまだ送っていないものがあるか (未解決の要求、リングが満杯で持ち越した
    /// コマンド)。非同期モードの `poll_notifications()` が制御スレッドを起こすかの判断に使う。
    pub(super) fn has_unsent(&self) -> bool {
        !self.control.frame.is_empty() || !self.control.backlog.is_empty()
    }

    // ── 制御側 ──────────────────────────────────────────────────

    /// 制御側の処理: 積まれた要求を順に解決し、サウンドスレッドへ送る。
    ///
    /// 同期モードではゲームスレッドが毎フレーム呼ぶ (`poll_notifications()` も先頭で呼ぶので、
    /// フレームの終わりに `poll_notifications()` を呼んでいれば別に呼ばなくてよい)。
    /// 再生はここで初めてサウンドスレッドへ送られる。
    pub(crate) fn update(&mut self) {
        // 1. 前回送り切れなかった分を先に送る (順番を保つ)。
        self.flush_backlog();
        // 2. 積まれた要求を解決する。解決中に新しい要求は積まれない (解決は `emit` で直接送る)。
        let mut frame = std::mem::take(&mut self.control.frame);
        let mut commands = std::mem::take(&mut self.control.commands);
        let mut next_command = commands.drain(..);
        for req in frame.drain(..) {
            match req {
                Request::Command => {
                    if let Some(cmd) = next_command.next() {
                        self.emit(cmd);
                    }
                }
                req => self.resolve(req),
            }
        }
        drop(next_command);
        self.control.frame = frame;
        self.control.commands = commands;
        // 3. 使い終わったカーブを返す。この前に積まれた再生とつなぎの解除を、すべて送った後にする。
        for cmd in self.params.take_retiring_curves() {
            self.emit(Command::Param(cmd));
        }
    }

    fn resolve(&mut self, req: Request) {
        match req {
            // 中身は別の列にあり、`update()` が順に送る。
            Request::Command => {}
            Request::Play {
                playing,
                sound,
                emitter,
                start_dsp_frame,
                volume_scale,
                pitch_scale,
                fence,
            } => {
                self.notify(Notification::EventStarted { playing });
                self.spawn_sound(
                    sound,
                    emitter,
                    start_dsp_frame,
                    volume_scale,
                    pitch_scale,
                    playing,
                    fence,
                );
            }
            Request::Post {
                playing,
                event,
                emitter,
                now,
                fence,
            } => {
                self.notify(Notification::EventStarted { playing });
                self.expand_event(event, emitter, playing, now, 0.0, fence);
            }
            // 名前を引けたら、Event / 暗黙の Play と同じ要求として解決する。
            Request::PostName {
                playing,
                name,
                emitter,
                now,
                fence,
            } => match self.find_name(name) {
                Some(NamedObject::Event(event)) => self.resolve(Request::Post {
                    playing,
                    event,
                    emitter,
                    now,
                    fence,
                }),
                Some(NamedObject::Sound(sound)) => self.resolve(Request::Play {
                    playing,
                    sound,
                    emitter,
                    start_dsp_frame: 0,
                    volume_scale: 1.0,
                    pitch_scale: 1.0,
                    fence,
                }),
                None => {
                    self.notify(Notification::EventStarted { playing });
                    self.notify(Notification::EventFailed {
                        playing,
                        reason: EventFailReason::UnknownId,
                    });
                }
            },
            Request::Switch { group, value } => self.switches.set_global(group, value),
            Request::EmitterSwitch {
                emitter_slot,
                slot,
                group,
                value,
            } => self.switches.set_override(emitter_slot, slot, group, value),
            Request::ClearEmitterSwitches { emitter_slot } => {
                self.switches.clear_overrides(emitter_slot);
            }
            Request::Playing { playing, op } => self.apply_playing_op(playing, op),
        }
    }

    /// 解決済みのコマンドをリングへ送る。満杯 (または持ち越しがある) なら持ち越しに回す。
    pub(super) fn emit(&mut self, cmd: Command) {
        use ringbuf::traits::Producer;
        if self.control.backlog.is_empty() {
            if let Err(cmd) = self.command_producer.try_push(cmd) {
                self.metrics
                    .command_queue_full
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.control.backlog.push_back(cmd);
            }
        } else {
            self.control.backlog.push_back(cmd);
        }
    }

    fn flush_backlog(&mut self) {
        use ringbuf::traits::Producer;
        while let Some(cmd) = self.control.backlog.pop_front() {
            if let Err(cmd) = self.command_producer.try_push(cmd) {
                self.control.backlog.push_front(cmd);
                self.metrics
                    .command_queue_full
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return;
            }
        }
    }

    fn apply_playing_op(&mut self, playing: PlayingId, op: PlayingOp) {
        match op {
            PlayingOp::Send {
                id,
                dst,
                position,
                gain,
            } => {
                let target = self.bus_routing.resolve_dense(dst);
                let voice = self.first_voice_id(playing).filter(|_| target.is_some());
                let dense = target.unwrap_or(0);
                self.attach_source_send(id, voice, SendDestination::Bus { dense }, position, gain);
            }
            PlayingOp::SendToCompressor {
                id,
                compressor,
                position,
                gain,
            } => {
                let voice = self
                    .first_voice_id(playing)
                    .filter(|_| self.compressor_bus(compressor).is_some());
                self.attach_source_send(
                    id,
                    voice,
                    SendDestination::CompressorSidechain { effect: compressor },
                    position,
                    gain,
                );
            }
            PlayingOp::Effect {
                id,
                kind,
                algo,
                position,
            } => match self.first_voice_id(playing) {
                Some(voice) => self.emit(Command::SpawnEffect {
                    id,
                    target: EffectHost::Source(voice),
                    kind,
                    algo,
                    position,
                }),
                // ボイスが無い (発音に失敗した・もう終わった): 発行した ID を返す。
                // 既に `remove_effect` で返していれば世代が違うので何もしない。
                None => self.effect_slots.free(id),
            },
            op => {
                self.each_voice(playing, |e, id| match op {
                    PlayingOp::Volume(v) => e.live_params.store_volume(id, v),
                    PlayingOp::Pitch(p) => e.live_params.store_pitch(id, p),
                    PlayingOp::SpatialEnabled(on) => e.live_params.store_spatial_enabled(id, on),
                    PlayingOp::Seek(frame_offset) => {
                        e.emit(Command::SeekSource { id, frame_offset })
                    }
                    PlayingOp::Loop(looping) => e.emit(Command::SetSourceLoop { id, looping }),
                    PlayingOp::Priority(priority) => {
                        e.emit(Command::SetSourcePriority { id, priority })
                    }
                    PlayingOp::SpatialParams {
                        model,
                        min_distance,
                        max_distance,
                        rolloff,
                    } => e.emit(Command::SetSourceSpatialParams {
                        id,
                        model,
                        min_distance,
                        max_distance,
                        rolloff,
                    }),
                    PlayingOp::DopplerLevel(level) => {
                        e.emit(Command::SetSourceDopplerLevel { id, level })
                    }
                    PlayingOp::AttenuationCurve(curve) => {
                        let curve_index = match curve {
                            Some(c) => match e.curve_registry.resolve(c) {
                                Some(i) => i,
                                None => return,
                            },
                            None => crate::spatial::CURVE_INDEX_NONE,
                        };
                        e.emit(Command::SetSourceAttenuationCurve { id, curve_index });
                    }
                    PlayingOp::Send { .. }
                    | PlayingOp::SendToCompressor { .. }
                    | PlayingOp::Effect { .. } => {}
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_stay_small() {
        // `Command` (大きい) は別の列に置くので、要求の列は小さいまま。
        assert!(
            std::mem::size_of::<Request>() <= 48,
            "{}",
            std::mem::size_of::<Request>()
        );
        assert!(std::mem::size_of::<Command>() > std::mem::size_of::<Request>());
    }
}
