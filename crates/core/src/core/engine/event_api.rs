//! Event 層の公開 API (Event の登録・`post_event`・Playing の停止)。設計は `docs/design/core/event.md`。
//!
//! `post_event` は Playing を発行して要求を積むだけで、Event の展開 (入れ子の `PostEvent` も
//! 再帰的に) は制御側の `update()` が行う (`control.rs`)。遅延は `post_event` を呼んだ時点の
//! DSP 時刻からの絶対フレームに確定してからサウンドスレッドへ送る。Playing の終了判定は
//! `poll_notifications` が行う。

use crate::command::Command;
use crate::emitter::EmitterId;
use crate::event::{ActionDef, EventAction, EventId, PlayingId, SoundAction};

use super::SoundEngine;

/// `ActionDef` の `SoundId` を、サウンドスレッドのスロット番号に直す (`ANY_SOUND` は `u32::MAX`)。
#[inline]
fn slot(sound: crate::sound_object::SoundId) -> u32 {
    sound.index
}

impl SoundEngine {
    /// Event を登録する。参照するサウンドオブジェクト・Snapshot・`PostEvent` の Event は
    /// 先に登録されていること。秒の値 (遅延・フェード・位置) が負や非有限、入れ子が
    /// [`MAX_EVENT_DEPTH`](crate::MAX_EVENT_DEPTH) 段を超える場合は `None`。
    #[must_use]
    pub fn register_event(&mut self, actions: &[EventAction]) -> Option<EventId> {
        let sounds = &self.sound_objects;
        let snapshots = &self.snapshot_registry;
        self.events.register(
            actions,
            |s| sounds.is_live(s),
            |s| snapshots.resolve(s).is_some(),
        )
    }

    /// Event の登録を解除する。実行中の Playing には影響しない。
    pub fn unregister_event(&mut self, id: EventId) -> bool {
        self.events.unregister(id)
    }

    /// エミッター上で Event を呼ぶ。Playing のハンドルを返す (捨ててよい)。
    ///
    /// アクションは `update()` で展開する。遅延は、この呼び出し時点の DSP 時刻からの
    /// 絶対フレームに確定するので、展開やサウンドスレッドの処理までの待ちに関係なく
    /// 「呼んだ時刻から N 秒後」になる。`Play` の先で Container が選ぶ子は展開時に決まる。
    ///
    /// エミッター・Event が無効、または Playing の上限 (`EngineConfig::max_playing`) なら `None`。
    /// 個々のアクションの失敗 (ボイス上限など) は Playing 全体の失敗にはしない。
    #[must_use]
    pub fn post_event(&mut self, event: EventId, emitter: EmitterId) -> Option<PlayingId> {
        if !self.emitters.is_live(emitter) || self.events.get(event).is_none() {
            return None;
        }
        let playing = self.alloc_playing()?;
        let now = self.dsp_time_samples();
        self.control.frame.push(super::control::Request::Post {
            playing,
            event,
            emitter,
            now,
            fence: self.fence,
        });
        Some(playing)
    }

    /// Playing がまだ終わっていなければ `true`。
    #[must_use]
    pub fn is_playing_alive(&self, playing: PlayingId) -> bool {
        self.playings.is_live(playing)
    }

    /// 秒をデバイスのフレーム数にする (負・非有限は 0、`u32` で飽和)。
    pub(super) fn seconds_to_frames(&self, seconds: f32) -> u32 {
        if !(seconds.is_finite() && seconds > 0.0) {
            return 0;
        }
        (f64::from(seconds) * f64::from(self.device_sample_rate)).min(f64::from(u32::MAX)) as u32
    }

    /// Event を展開する (制御側)。`base_delay` は呼び出し元の `PostEvent` までの遅延の合計 (秒)、
    /// `fence` は `post_event` を呼んだ時点の順序柵の番号。
    /// 入れ子の深さは登録時に `MAX_EVENT_DEPTH` 以内と確かめてあるので、再帰は有限。
    pub(super) fn expand_event(
        &mut self,
        event: EventId,
        emitter: EmitterId,
        playing: PlayingId,
        now: u64,
        base_delay: f32,
        fence: u32,
    ) {
        let Some(len) = self.events.get(event).map(|(a, _)| a.len()) else {
            return;
        };
        for i in 0..len {
            // 展開中に表が変わることはないが、借用を切るため 1 件ずつ写す。
            let Some((action, delay)) = self.events.get(event).map(|(a, d)| (a[i], d[i])) else {
                return;
            };
            let delay = base_delay + delay;
            let frame = if delay > 0.0 {
                now.saturating_add(u64::from(self.seconds_to_frames(delay)))
                    .max(1)
            } else {
                0
            };
            let sound_action = match action {
                ActionDef::Play { sound } => {
                    if let Some(voice) =
                        self.spawn_sound(sound, emitter, frame, 1.0, 1.0, playing.index, fence)
                    {
                        self.playings.add_voice(playing.index, voice.index);
                    }
                    continue;
                }
                ActionDef::PostEvent { event: child } => {
                    self.expand_event(child, emitter, playing, now, delay, fence);
                    continue;
                }
                ActionDef::Notify { tag } if frame == 0 => {
                    self.pending_notifications
                        .push(crate::notification::Notification::UserNotify { playing, tag });
                    continue;
                }
                ActionDef::Notify { tag } => SoundAction::Notify {
                    tag,
                    generation: playing.generation,
                },
                ActionDef::Stop {
                    sound,
                    global,
                    fade,
                } => SoundAction::Stop {
                    sound: slot(sound),
                    global,
                    fade_frames: self.seconds_to_frames(fade),
                },
                ActionDef::Pause { sound, global } => SoundAction::Pause {
                    sound: slot(sound),
                    global,
                },
                ActionDef::Resume { sound, global } => SoundAction::Resume {
                    sound: slot(sound),
                    global,
                },
                ActionDef::Seek { sound, position } => SoundAction::Seek {
                    sound: slot(sound),
                    seconds: position,
                },
                ActionDef::ApplySnapshot { snapshot, fade } => {
                    let Some(index) = self.snapshot_registry.resolve(snapshot) else {
                        continue;
                    };
                    SoundAction::ApplySnapshot {
                        snapshot: index,
                        fade_samples: u64::from(self.seconds_to_frames(fade)),
                    }
                }
            };
            self.emit(Command::EventAction {
                frame,
                playing,
                emitter_slot: emitter.index,
                action: sound_action,
                fence,
            });
            self.playings.add_sent(playing.index);
        }
    }
}
