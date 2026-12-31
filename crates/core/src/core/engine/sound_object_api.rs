//! サウンドオブジェクト (Clip / Random Container) の公開 API。
//! 設計は `docs/design/core/sound-object.md`。
//!
//! Clip は「鳴り方」(音量・ピッチ・ループ・優先度・バス・3D・エフェクトと Send の雛形) を
//! 持つ定義で、登録時にサウンドスレッドと共有する定義表へ書かれる。再生 (`play_sound`) が送るのは
//! 「どのエミッターで、どの Clip を鳴らすか」のコマンド 1 件だけ。

use crate::command::Command;
use crate::emitter::EmitterId;
use crate::entity::EntityId;
use crate::event::PlayingId;
use crate::notification::{Notification, NotificationKind, PlayFailReason};
use crate::param::ParamLinks;
use crate::sequence::{ChildRef, JoinFrames};
use crate::sound_object::{
    ClipParams, ClipSendTarget, Resolved, ResolvedClip, SequenceJoin, SequenceParams, SoundId,
};
use crate::spatial::CURVE_INDEX_NONE;
use crate::switch::SwitchGroupId;

use super::EngineCore;

impl EngineCore {
    /// Clip を登録する。バッファ・出力バス・Send の送り先バス・ゲームパラメータのつなぎが
    /// 無効なら `None`。
    #[must_use]
    pub fn register_clip(&mut self, params: &ClipParams) -> Option<SoundId> {
        self.register_clips(std::slice::from_ref(params))
            .into_iter()
            .next()
            .flatten()
    }

    /// Clip をまとめて登録する (定義表の公開は 1 回)。入力と同じ順で、無効な要素は `None`。
    /// アセットの読み込み単位でまとめて呼ぶと、表の差し替えが 1 回で済む。
    pub fn register_clips(&mut self, params: &[ClipParams]) -> Vec<Option<SoundId>> {
        let valid: Vec<Option<(ClipParams, ParamLinks)>> = params
            .iter()
            .map(|p| {
                let bus_ok = |b: EntityId| self.bus_routing.resolve_dense(b).is_some();
                let ok = self.buffer_pool.resolve(p.buffer).is_some()
                    && p.output_bus.is_none_or(bus_ok)
                    && p.sends.iter().flatten().all(|s| match s.target {
                        ClipSendTarget::Bus(b) => bus_ok(b),
                        ClipSendTarget::CompressorSidechain(c) => self.compressor_bus(c).is_some(),
                    });
                ok.then(|| self.params.resolve_links(&p.params))
                    .flatten()
                    .map(|links| (*p, links))
            })
            .collect();
        let ok: Vec<_> = valid.iter().flatten().copied().collect();
        for (_, links) in &ok {
            self.params.retain_links(links);
        }
        let master = self.master_bus();
        let mut ids = self.sound_objects.register_clips(&ok, master).into_iter();
        valid
            .into_iter()
            .map(|v| v.and_then(|_| ids.next()))
            .collect()
    }

    /// Random Container を登録する。子は 1 個以上で、すべて登録済みであること
    /// (子は親より先に登録する決まりなので、構造上循環しない)。
    #[must_use]
    pub fn register_random(&mut self, children: &[SoundId]) -> Option<SoundId> {
        self.sound_objects.register_random(children)
    }

    #[must_use]
    pub fn register_switch(
        &mut self,
        group: SwitchGroupId,
        cases: &[(u16, SoundId)],
        default: Option<SoundId>,
    ) -> Option<SoundId> {
        if !self.switches.is_live(group) {
            return None;
        }
        self.sound_objects.register_switch(group, cases, default)
    }

    #[must_use]
    pub fn register_sequence_step(&mut self, children: &[SoundId]) -> Option<SoundId> {
        self.sound_objects.register_sequence_step(children)
    }

    #[must_use]
    pub fn register_sequence_continuous(
        &mut self,
        children: &[SoundId],
        params: &SequenceParams,
    ) -> Option<SoundId> {
        self.sound_objects
            .register_sequence_continuous(children, *params)
    }

    /// 登録を解除する。鳴っている音には影響しない (発音時に必要な値はボイスへ写してある)。
    /// 解除後の ID と、解除前に送ったが未処理の再生は失敗する。
    pub fn unregister_sound(&mut self, id: SoundId) -> bool {
        let links = self.sound_objects.clip_links(id);
        if !self.sound_objects.unregister(id) {
            return false;
        }
        self.release_param_links(&links);
        true
    }

    /// エミッター上でサウンドオブジェクトを再生する (即時)。「`Play` 1 つだけの Event」
    /// (暗黙の Play) として Event と同じ経路を通り、Playing のハンドルを返す。
    /// エミッター・サウンドが無効、Playing の上限なら `None`。
    ///
    /// 発音 (Container の子の選択・ボイスの発行) は `update()` で行う。そこで失敗した場合
    /// (バッファが解放済み・ボイスの上限) は、Playing がボイスを持たないまま
    /// 次の `poll_notifications()` で `EventEnded` になる。
    /// 終わりは `Notification::EventEnded { playing }` で届く。
    #[must_use]
    pub fn play_sound(
        &mut self,
        sound: SoundId,
        emitter: EmitterId,
        volume_scale: f32,
        pitch_scale: f32,
    ) -> Option<PlayingId> {
        self.play_sound_at_frame(sound, emitter, 0, volume_scale, pitch_scale)
    }

    /// 絶対 DSP frame (`dsp_time_samples()` と同じ時計) を指定して予約再生する (サンプル精度)。
    /// `start_dsp_frame = 0` または過去の時刻なら即時再生。「N 秒後」は `dsp_frame_after` で作る。
    /// 予約中の再生は `stop_playing` で取り消せる。
    #[must_use]
    pub fn play_sound_at_frame(
        &mut self,
        sound: SoundId,
        emitter: EmitterId,
        start_dsp_frame: u64,
        volume_scale: f32,
        pitch_scale: f32,
    ) -> Option<PlayingId> {
        if !self.emitters.is_live(emitter) || !self.sound_objects.is_live(sound) {
            return None;
        }
        let Some(playing) = self.alloc_playing() else {
            // Playing の上限もボイスの上限と同じく「鳴らせなかった再生」として数える。
            self.metrics
                .dropped_play_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return None;
        };
        self.control.frame.push(super::control::Request::Play {
            playing,
            sound,
            emitter,
            start_dsp_frame,
            volume_scale,
            pitch_scale,
            fence: self.fence,
        });
        Some(playing)
    }

    /// 再生の共通本体 (制御側。`play_sound*` と Event の `Play` の解決)。`playing` はボイスを
    /// 生む Playing、`fence` は再生を呼んだ時点の順序柵の番号。
    ///
    /// ボイスを作れたら Playing に結び付ける。作れなければ `PlayFailed` を、Container が子を選べば
    /// `ContainerPicked` を通知する。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_sound(
        &mut self,
        sound: SoundId,
        emitter: EmitterId,
        start_dsp_frame: u64,
        volume_scale: f32,
        pitch_scale: f32,
        playing: PlayingId,
        fence: u32,
    ) {
        // エミッターの生存は要求を積んだとき (`play_sound` / `post_event`) に確かめてある。
        // ここで見直さないのは、同じフレームの「再生 → `destroy_emitter(id, false)`」
        // (撃ちっぱなし) を鳴らすため。スロットは `ReleaseEmitter` (再生より後に送る) で
        // ボイスが尽きるまで再利用されない。
        let picks = self.notify_mask.load() & NotificationKind::ContainerPicked.bit() != 0;
        let pending = &mut self.pending_notifications;
        let switches = &self.switches;
        let resolved = self.sound_objects.resolve_with(
            sound,
            |group| switches.value(group, emitter.index),
            |index| {
                if picks {
                    pending.push(Notification::ContainerPicked { playing, index });
                }
            },
        );
        let clip = match resolved {
            Resolved::Clip(clip) => clip,
            // Switch に当てはまる子が無い: そう作られているので失敗ではない。
            Resolved::Silent => return,
            Resolved::Sequence(params) => {
                let args = PlayArgs {
                    sound,
                    emitter,
                    start_dsp_frame,
                    volume_scale,
                    pitch_scale,
                    playing,
                    fence,
                };
                if let Err(reason) = self.spawn_sequence(params, &args) {
                    self.notify(Notification::PlayFailed { playing, reason });
                }
                return;
            }
            Resolved::Unavailable => {
                self.notify(Notification::PlayFailed {
                    playing,
                    reason: PlayFailReason::SoundUnavailable,
                });
                return;
            }
        };
        // バッファが解放済みなら鳴らさない (定義表の buffer index は登録時のもの)。
        if self.buffer_pool.resolve(clip.buffer).is_none() {
            self.notify(Notification::PlayFailed {
                playing,
                reason: PlayFailReason::BufferUnloaded,
            });
            return;
        }
        let curve_index = clip
            .curve
            .and_then(|c| self.curve_registry.resolve(c))
            .unwrap_or(CURVE_INDEX_NONE);
        // 3D 有無はエミッターの Source Override を優先する (ライブパラメータの priming 用。
        // その他の上書きはサウンドスレッドが発音時に適用する)。
        let spatial = self
            .emitters
            .spatial_override(emitter.index)
            .unwrap_or(clip.spatial);
        let voice = self.spawn_with(
            clip.volume * volume_scale,
            clip.pitch * pitch_scale,
            spatial,
            |id| Command::PlaySound {
                id,
                emitter_slot: emitter.index,
                clip_slot: clip.slot,
                clip_generation: clip.generation,
                curve_index,
                volume_scale,
                pitch_scale,
                start_dsp_frame,
                playing: playing.index,
                sound_slot: sound.index,
                fence,
            },
        );
        match voice {
            Some(voice) => self.playings.add_voice(playing.index, voice.index),
            None => self.notify(Notification::PlayFailed {
                playing,
                reason: PlayFailReason::VoiceLimit,
            }),
        }
    }

    /// Sequence (Continuous) の再生: 子のリストを共有領域へ書き、ボイスを 2 つ発行して送る。
    fn spawn_sequence(
        &mut self,
        params: SequenceParams,
        args: &PlayArgs,
    ) -> Result<(), PlayFailReason> {
        let playable = |c: &ResolvedClip| self.buffer_pool.resolve(c.buffer).is_some();
        let children: Vec<ChildRef> = self
            .sound_objects
            .sequence_children()
            .iter()
            .filter(|c| playable(c))
            .filter_map(|c| {
                ChildRef::new(SoundId {
                    index: c.slot,
                    generation: c.generation,
                })
            })
            .collect();
        if children.is_empty() {
            return Err(PlayFailReason::BufferUnloaded);
        }
        let voices = self.sequence_slots.find_free().and_then(|slot| {
            let a = self.source_slots.alloc()?;
            let Some(b) = self.source_slots.alloc() else {
                self.source_slots.free(a);
                return None;
            };
            Some((slot, [a, b]))
        });
        let Some((slot, voices)) = voices else {
            self.metrics
                .dropped_play_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Err(PlayFailReason::VoiceLimit);
        };
        self.sequence_slots.occupy(slot, voices, &children);
        // 先頭のボイスを、ゲーム側から見えるボイス (`voices[0]`) にする。
        for v in voices.iter().rev() {
            self.live_params.unset(*v);
            self.playings.add_voice(args.playing.index, v.index);
        }
        let join = match params.join {
            SequenceJoin::Gap(s) => JoinFrames {
                gap: self.seconds_to_frames(s),
                crossfade: 0,
            },
            SequenceJoin::Crossfade(s) => JoinFrames {
                gap: 0,
                crossfade: self.seconds_to_frames(s),
            },
        };
        self.emit(Command::PlaySequence {
            voices,
            slot,
            len: children.len() as u8,
            looping: params.looping,
            join,
            emitter_slot: args.emitter.index,
            volume_scale: args.volume_scale,
            pitch_scale: args.pitch_scale,
            start_dsp_frame: args.start_dsp_frame,
            playing: args.playing.index,
            sound_slot: args.sound.index,
            fence: args.fence,
        });
        Ok(())
    }
}

/// `spawn_sound` の引数の写し。
struct PlayArgs {
    sound: SoundId,
    emitter: EmitterId,
    start_dsp_frame: u64,
    volume_scale: f32,
    pitch_scale: f32,
    playing: PlayingId,
    fence: u32,
}
