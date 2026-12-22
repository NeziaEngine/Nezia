//! Playing 単位の制御 (公開 API)。設計は `docs/design/core/event.md`。
//!
//! ゲームはボイスを直接扱わない。`play_sound` / `post_event` が返す Playing に対して
//! 音量・ピッチ・位置・一時停止などを指定し、その Playing のボイスすべてに効かせる。
//! 暗黙の Play (`play_sound`) の Playing はボイスが 1 つだけなので、0.2.x のボイス単位の
//! 制御と同じ結果になる。
//!
//! いずれも Playing が終わっていれば何もせず `false` を返す (ボイスがまだ予約中・
//! 途中で尽きた場合も、生きているボイスにだけ効く)。

use crate::bus::{SendId, SendPosition};
use crate::command::{Command, STOP_PLAYING_BATCH_MAX};
use crate::effect::EffectId;
use crate::entity::EntityId;
use crate::event::PlayingId;
use crate::spatial::{AttenuationCurveId, AttenuationModel};

use super::SoundEngine;

impl SoundEngine {
    /// Playing のボイスごとに `op` を呼ぶ。Playing が終わっていれば `false`、
    /// `op` が 1 つでも `false` を返せば `false`。
    fn each_voice(
        &mut self,
        playing: PlayingId,
        mut op: impl FnMut(&mut Self, EntityId) -> bool,
    ) -> bool {
        if !self.playings.is_live(playing) {
            return false;
        }
        let mut ok = true;
        let mut v = self.playings.first_voice(playing);
        while let Some(slot) = v {
            v = self.playings.voice_after(slot);
            if let Some(id) = self.source_slots.id_at(slot) {
                ok &= op(self, id);
            }
        }
        ok
    }

    /// Playing の最初のボイス (位置の取得・Send の作成に使う)。
    pub(super) fn first_voice_id(&self, playing: PlayingId) -> Option<EntityId> {
        self.source_slots.id_at(self.playings.first_voice(playing)?)
    }

    /// Playing のボイスの音量を設定する (Clip の音量を含めた最終値)。
    /// コマンドを使わず共有スロットへ直接書くので、反映は次のコールバック。
    #[must_use]
    pub fn set_playing_volume(&mut self, playing: PlayingId, volume: f32) -> bool {
        self.each_voice(playing, |e, id| e.set_source_volume(id, volume))
    }

    /// Playing のボイスのピッチを設定する (Clip のピッチを含めた最終値)。
    #[must_use]
    pub fn set_playing_pitch(&mut self, playing: PlayingId, pitch: f32) -> bool {
        self.each_voice(playing, |e, id| e.set_source_pitch(id, pitch))
    }

    /// Playing のボイスの再生位置を移す (バッファのフレーム単位)。
    #[must_use]
    pub fn seek_playing(&mut self, playing: PlayingId, frame_offset: f32) -> bool {
        self.each_voice(playing, |e, id| e.seek_source(id, frame_offset))
    }

    /// Playing を一時停止する。再生位置は保持される。
    #[must_use]
    pub fn pause_playing(&mut self, playing: PlayingId) -> bool {
        self.each_voice(playing, |e, id| e.pause_source(id))
    }

    /// 一時停止中の Playing を再開する。
    #[must_use]
    pub fn resume_playing(&mut self, playing: PlayingId) -> bool {
        self.each_voice(playing, |e, id| e.resume_source(id))
    }

    /// Playing のボイスのループを切り替える。
    #[must_use]
    pub fn set_playing_loop(&mut self, playing: PlayingId, looping: bool) -> bool {
        self.each_voice(playing, |e, id| e.set_source_loop(id, looping))
    }

    /// Playing のボイスの優先度 (Voice Virtualization 用、`0..=255`、高いほど優先) を設定する。
    #[must_use]
    pub fn set_playing_priority(&mut self, playing: PlayingId, priority: u8) -> bool {
        self.each_voice(playing, |e, id| e.set_source_priority(id, priority))
    }

    /// Playing のボイスの距離減衰を設定する。
    #[must_use]
    pub fn set_playing_spatial_params(
        &mut self,
        playing: PlayingId,
        model: AttenuationModel,
        min_distance: f32,
        max_distance: f32,
        rolloff: f32,
    ) -> bool {
        self.each_voice(playing, |e, id| {
            e.set_source_spatial_params(id, model, min_distance, max_distance, rolloff)
        })
    }

    /// Playing のボイスの 3D 処理を有効化・無効化する (共有スロットへ直接書く)。
    #[must_use]
    pub fn set_playing_spatial_enabled(&mut self, playing: PlayingId, enabled: bool) -> bool {
        self.each_voice(playing, |e, id| e.set_source_spatial_enabled(id, enabled))
    }

    /// Playing のボイスの Doppler レベル `[0.0, 1.0]` を設定する。
    #[must_use]
    pub fn set_playing_doppler_level(&mut self, playing: PlayingId, level: f32) -> bool {
        self.each_voice(playing, |e, id| e.set_source_doppler_level(id, level))
    }

    /// Playing のボイスに Custom Attenuation Curve を割り当てる (`None` で外す)。
    /// `model = AttenuationModel::Custom` を併せて設定する (`set_playing_spatial_params`)。
    #[must_use]
    pub fn set_playing_attenuation_curve(
        &mut self,
        playing: PlayingId,
        curve: Option<AttenuationCurveId>,
    ) -> bool {
        self.each_voice(playing, |e, id| e.set_source_attenuation_curve(id, curve))
    }

    /// 複数の Playing を `fade_seconds` かけて止める。1 コマンドに最大
    /// `STOP_PLAYING_BATCH_MAX` 件まとめて送る (`stop_playing` を N 回呼ぶとコマンドリングが
    /// 詰まるため。ステージ終端の一括停止など)。
    ///
    /// 戻り値は処理した件数 (終わっていた Playing も数える)。`playings.len()` 未満なら
    /// 残りはリング満杯で送れていない (`EngineMetrics::command_queue_full` が増える)。
    #[must_use]
    pub fn stop_playing_many(&mut self, playings: &[PlayingId], fade_seconds: f32) -> usize {
        let fade_frames = self.seconds_to_frames(fade_seconds);
        let mut done = 0;
        for chunk in playings.chunks(STOP_PLAYING_BATCH_MAX) {
            let mut slots = [0u32; STOP_PLAYING_BATCH_MAX];
            let mut count = 0;
            for p in chunk {
                if self.playings.is_live(*p) {
                    slots[count] = p.index;
                    count += 1;
                }
            }
            if count > 0
                && !self.try_send_command(Command::StopPlayingMany {
                    slots,
                    count: count as u8,
                    fade_frames,
                })
            {
                break;
            }
            done += chunk.len();
        }
        done
    }

    /// Playing の再生位置 (バッファのフレーム単位、最初のボイス) を、`poll_notifications()` で
    /// 取り込んだ最新の状態から返す。ボイスがまだ取り込まれていない (直前の再生) か、
    /// 終わっていれば `None`。
    #[must_use]
    pub fn playing_position(&self, playing: PlayingId) -> Option<f32> {
        let voice = self.first_voice_id(playing)?;
        self.source_state_cache
            .find(voice)
            .map(|i| self.source_state_cache.sample_offsets[i])
    }

    /// 複数の Playing の生存を一括で判定する (`out_alive[i]` に 1 / 0)。
    pub fn batch_is_playing_alive(&self, playings: &[PlayingId], out_alive: &mut [u8]) {
        for (p, out) in playings.iter().zip(out_alive.iter_mut()) {
            *out = u8::from(self.playings.is_live(*p));
        }
    }

    /// 複数の Playing の再生位置を一括で取得する (`playing_position` と同じ値)。
    /// 取れなければ `out_positions[i] = NaN`。`out_alive` は不要なら空でよい
    /// (`out_alive[i]` には位置が取れたら 1)。
    pub fn batch_playing_positions(
        &self,
        playings: &[PlayingId],
        out_positions: &mut [f32],
        out_alive: &mut [u8],
    ) {
        for (i, (p, out)) in playings.iter().zip(out_positions.iter_mut()).enumerate() {
            let pos = self.playing_position(*p);
            *out = pos.unwrap_or(f32::NAN);
            if let Some(a) = out_alive.get_mut(i) {
                *a = u8::from(pos.is_some());
            }
        }
    }

    /// Playing 起点の Send (User-Defined Aux Send) を作る。Send は Playing の最初のボイスに
    /// 付き、そのボイスが終わると自動で解放される (暗黙の Play の Playing はボイスが 1 つ)。
    /// Playing が終わっている、`dst` が無効、プールが尽きた、コマンドリングが満杯なら `None`。
    pub fn add_playing_send(
        &mut self,
        playing: PlayingId,
        dst: EntityId,
        position: SendPosition,
        gain: f32,
    ) -> Option<SendId> {
        let voice = self.first_voice_id(playing)?;
        self.add_source_send(voice, dst, position, gain)
    }

    /// Playing 起点の Compressor sidechain Send を作る (`add_playing_send` と同じく最初のボイスに付く)。
    pub fn add_playing_send_to_compressor(
        &mut self,
        playing: PlayingId,
        compressor: EffectId,
        position: SendPosition,
        gain: f32,
    ) -> Option<SendId> {
        let voice = self.first_voice_id(playing)?;
        self.add_source_send_to_compressor(voice, compressor, position, gain)
    }
}
