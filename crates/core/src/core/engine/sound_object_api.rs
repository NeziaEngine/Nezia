//! サウンドオブジェクト (Clip / Random Container) の公開 API。
//! 設計は `docs/design/core/sound-object.md`。
//!
//! Clip は「鳴り方」(音量・ピッチ・ループ・優先度・バス・3D・エフェクトと Send の雛形) を
//! 持つ定義で、登録時にサウンドスレッドと共有する定義表へ書かれる。再生 (`play_sound`) が送るのは
//! 「どのエミッターで、どの Clip を鳴らすか」のコマンド 1 件だけ。

use std::ffi::c_void;

use crate::command::Command;
use crate::emitter::EmitterId;
use crate::entity::EntityId;
use crate::sound_object::{ClipParams, ClipSendTarget, SoundId};
use crate::source::PLAYING_NONE;
use crate::spatial::CURVE_INDEX_NONE;

use super::SoundEngine;
use super::callback_registry::CallbackKind;
use super::source_api::NativeFinishFn;

impl SoundEngine {
    /// Clip を登録する。バッファ・出力バス・Send の送り先バスが無効なら `None`。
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
        let valid: Vec<bool> = params
            .iter()
            .map(|p| {
                let bus_ok = |b: EntityId| self.bus_routing.resolve_dense(b).is_some();
                self.buffer_pool.resolve(p.buffer).is_some()
                    && p.output_bus.is_none_or(bus_ok)
                    && p.sends.iter().flatten().all(|s| match s.target {
                        ClipSendTarget::Bus(b) => bus_ok(b),
                        ClipSendTarget::CompressorSidechain(c) => {
                            self.compressor_owners.contains_key(&c)
                        }
                    })
            })
            .collect();
        let ok: Vec<ClipParams> = params
            .iter()
            .zip(&valid)
            .filter(|(_, v)| **v)
            .map(|(p, _)| *p)
            .collect();
        let master = self.master_bus();
        let mut ids = self.sound_objects.register_clips(&ok, master).into_iter();
        valid
            .into_iter()
            .map(|v| if v { ids.next() } else { None })
            .collect()
    }

    /// Random Container を登録する。子は 1 個以上で、すべて登録済みであること
    /// (子は親より先に登録する決まりなので、構造上循環しない)。
    #[must_use]
    pub fn register_random(&mut self, children: &[SoundId]) -> Option<SoundId> {
        self.sound_objects.register_random(children)
    }

    /// 登録を解除する。鳴っている音には影響しない (発音時に必要な値はボイスへ写してある)。
    /// 解除後の ID と、解除前に送ったが未処理の再生は失敗する。
    pub fn unregister_sound(&mut self, id: SoundId) -> bool {
        self.sound_objects.unregister(id)
    }

    /// エミッター上でサウンドオブジェクトを再生する (即時・コールバックなし)。
    /// Container は子を 1 つ選ぶ。エミッター・サウンド・バッファが無効なら `None`。
    #[must_use]
    pub fn play_sound(
        &mut self,
        sound: SoundId,
        emitter: EmitterId,
        volume_scale: f32,
        pitch_scale: f32,
    ) -> Option<EntityId> {
        self.play_sound_at_frame(sound, emitter, 0, volume_scale, pitch_scale)
    }

    /// 絶対 DSP frame (`dsp_time_samples()` と同じ時計) を指定して予約再生する (サンプル精度)。
    /// `start_dsp_frame = 0` または過去の時刻なら即時再生。「N 秒後」は `dsp_frame_after` で作る。
    /// 予約中のボイスは `stop_source` で取り消せる。
    #[must_use]
    pub fn play_sound_at_frame(
        &mut self,
        sound: SoundId,
        emitter: EmitterId,
        start_dsp_frame: u64,
        volume_scale: f32,
        pitch_scale: f32,
    ) -> Option<EntityId> {
        // SAFETY: コールバックを渡さないので user_data は使われない。
        unsafe {
            self.play_sound_native(
                sound,
                emitter,
                start_dsp_frame,
                volume_scale,
                pitch_scale,
                None,
                std::ptr::null_mut(),
            )
        }
    }

    /// エミッター上でサウンドオブジェクトを再生する (FFI 用、**alloc なし**)。
    /// `start_dsp_frame = 0` で即時再生、`f` が `Some` なら自然終了時にコールバックを呼ぶ。
    ///
    /// # Safety
    /// `f` / `user_data` は `poll_notifications()` で発火 (または破棄) されるまで有効である必要がある。
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn play_sound_native(
        &mut self,
        sound: SoundId,
        emitter: EmitterId,
        start_dsp_frame: u64,
        volume_scale: f32,
        pitch_scale: f32,
        f: Option<NativeFinishFn>,
        user_data: *mut c_void,
    ) -> Option<EntityId> {
        let callback = match f {
            Some(f) => CallbackKind::native(f, user_data),
            None => CallbackKind::Empty,
        };
        self.spawn_sound(
            sound,
            emitter,
            start_dsp_frame,
            volume_scale,
            pitch_scale,
            callback,
            PLAYING_NONE,
        )
    }

    /// 再生の共通本体 (`play_sound*` と Event の `Play`)。`playing` はボイスを生んだ
    /// Playing のスロット (`PLAYING_NONE` で無し)。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_sound(
        &mut self,
        sound: SoundId,
        emitter: EmitterId,
        start_dsp_frame: u64,
        volume_scale: f32,
        pitch_scale: f32,
        callback: CallbackKind,
        playing: u32,
    ) -> Option<EntityId> {
        if !self.emitters.is_live(emitter) {
            return None;
        }
        let clip = self.sound_objects.resolve(sound)?;
        // バッファが解放済みなら鳴らさない (定義表の buffer index は登録時のもの)。
        self.buffer_pool.resolve(clip.buffer)?;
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
        self.spawn_with(
            clip.volume * volume_scale,
            clip.pitch * pitch_scale,
            spatial,
            callback,
            |id| Command::PlaySound {
                id,
                emitter_slot: emitter.index,
                clip_slot: clip.slot,
                clip_generation: clip.generation,
                curve_index,
                volume_scale,
                pitch_scale,
                start_dsp_frame,
                playing,
                sound_slot: sound.index,
            },
        )
    }
}
