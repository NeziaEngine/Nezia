//! Event 層の公開 API (Event の登録・`post_event`・Playing の停止)。設計は `docs/design/core/event.md`。
//!
//! 0.3.x の制御スレッド (9a) が入るまでは同期モードで動く: `post_event` がその場で Event を
//! 展開し (入れ子の `PostEvent` も再帰的に)、遅延は呼んだ時点の DSP 時刻からの絶対フレームに
//! 確定してからサウンドスレッドへ送る。Playing の終了判定は `poll_notifications` が行う。

use crate::command::Command;
use crate::emitter::EmitterId;
use crate::event::{ActionDef, EventAction, EventId, PlayingId, SoundAction};

use super::SoundEngine;
use super::callback_registry::CallbackKind;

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
    /// アクションはこの呼び出しの中で展開する。遅延は、この呼び出し時点の DSP 時刻からの
    /// 絶対フレームに確定するので、サウンドスレッドが処理するまでの待ちに関係なく
    /// 「呼んだ時刻から N 秒後」になる。`Play` の先で Container が選ぶ子も、ここで決まる。
    ///
    /// エミッター・Event が無効、または Playing の上限 (`EngineConfig::max_playing`) なら `None`。
    /// 個々のアクションの失敗 (ボイス上限など) は Playing 全体の失敗にはしない。
    #[must_use]
    pub fn post_event(&mut self, event: EventId, emitter: EmitterId) -> Option<PlayingId> {
        if !self.emitters.is_live(emitter) || self.events.get(event).is_none() {
            return None;
        }
        let playing = self.playings.alloc()?;
        let now = self.dsp_time_samples();
        self.expand_event(event, emitter, playing, now, 0.0);
        Some(playing)
    }

    /// Playing を止める。そのボイスを `fade_seconds` かけてフェードアウトし、まだ実行して
    /// いない遅延付きのアクションを捨てる。Playing が終わっていれば `false`。
    pub fn stop_playing(&mut self, playing: PlayingId, fade_seconds: f32) -> bool {
        if !self.playings.is_live(playing) {
            return false;
        }
        let fade_frames = self.seconds_to_frames(fade_seconds);
        self.try_send_command(Command::StopPlaying {
            playing: playing.index,
            fade_frames,
        })
    }

    /// Playing がまだ終わっていなければ `true`。
    #[must_use]
    pub fn is_playing_alive(&self, playing: PlayingId) -> bool {
        self.playings.is_live(playing)
    }

    /// 秒をデバイスのフレーム数にする (負・非有限は 0、`u32` で飽和)。
    fn seconds_to_frames(&self, seconds: f32) -> u32 {
        if !(seconds.is_finite() && seconds > 0.0) {
            return 0;
        }
        (f64::from(seconds) * f64::from(self.device_sample_rate)).min(f64::from(u32::MAX)) as u32
    }

    /// Event を展開する。`base_delay` は呼び出し元の `PostEvent` までの遅延の合計 (秒)。
    /// 入れ子の深さは登録時に `MAX_EVENT_DEPTH` 以内と確かめてあるので、再帰は有限。
    fn expand_event(
        &mut self,
        event: EventId,
        emitter: EmitterId,
        playing: PlayingId,
        now: u64,
        base_delay: f32,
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
                    if let Some(voice) = self.spawn_sound(
                        sound,
                        emitter,
                        frame,
                        1.0,
                        1.0,
                        CallbackKind::Empty,
                        playing.index,
                    ) {
                        self.playings.add_voice(playing.index, voice.index);
                    }
                    continue;
                }
                ActionDef::PostEvent { event: child } => {
                    self.expand_event(child, emitter, playing, now, delay);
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
            if self.try_send_command(Command::EventAction {
                frame,
                playing,
                emitter_slot: emitter.index,
                action: sound_action,
            }) {
                self.playings.add_sent(playing.index);
            }
        }
    }
}
