//! Playing 単位の制御 (公開 API)。設計は `docs/design/core/event.md`。
//!
//! ゲームはボイスを直接扱わない。`play_sound` / `post_event` が返す Playing に対して
//! 音量・ピッチ・位置・一時停止などを指定し、その Playing のボイスすべてに効かせる。
//! 暗黙の Play (`play_sound`) の Playing はボイスが 1 つだけなので、0.2.x のボイス単位の
//! 制御と同じ結果になる。
//!
//! 操作はその場では当てず、要求として積んで `update()` で当てる (`control.rs`)。同じフレームの
//! `play_sound` の直後に呼んでも、ボイスが出来てから当たる。Playing が終わっていれば `false`
//! (ボイスが途中で尽きた場合も、生きているボイスにだけ効く)。

use crate::bus::{SendId, SendPosition};
use crate::effect::EffectId;
use crate::entity::EntityId;
use crate::event::PlayingId;
use crate::spatial::{AttenuationCurveId, AttenuationModel};

use super::EngineCore;
use super::control::PlayingOp;

impl EngineCore {
    /// Playing のボイスごとに `op` を呼ぶ (制御側の解決で使う)。Playing が終わっていれば何もしない。
    pub(super) fn each_voice(
        &mut self,
        playing: PlayingId,
        mut op: impl FnMut(&mut Self, EntityId),
    ) {
        let mut v = self.playings.first_voice(playing);
        while let Some(slot) = v {
            v = self.playings.voice_after(slot);
            if let Some(id) = self.source_slots.id_at(slot) {
                op(self, id);
            }
        }
    }

    /// Playing の最初のボイス (位置の取得・Send の作成に使う)。
    pub(super) fn first_voice_id(&self, playing: PlayingId) -> Option<EntityId> {
        self.source_slots.id_at(self.playings.first_voice(playing)?)
    }

    /// Playing のボイスの音量を設定する (Clip の音量を含めた最終値)。
    #[must_use]
    pub fn set_playing_volume(&mut self, playing: PlayingId, volume: f32) -> bool {
        self.queue_playing(playing, PlayingOp::Volume(volume))
    }

    /// Playing のボイスのピッチを設定する (Clip のピッチを含めた最終値)。
    #[must_use]
    pub fn set_playing_pitch(&mut self, playing: PlayingId, pitch: f32) -> bool {
        self.queue_playing(playing, PlayingOp::Pitch(pitch))
    }

    /// Playing のボイスの再生位置を移す (バッファのフレーム単位)。
    #[must_use]
    pub fn seek_playing(&mut self, playing: PlayingId, frame_offset: f32) -> bool {
        self.queue_playing(playing, PlayingOp::Seek(frame_offset))
    }

    /// Playing のボイスのループを切り替える。
    #[must_use]
    pub fn set_playing_loop(&mut self, playing: PlayingId, looping: bool) -> bool {
        self.queue_playing(playing, PlayingOp::Loop(looping))
    }

    /// Playing のボイスの優先度 (Voice Virtualization 用、`0..=255`、高いほど優先) を設定する。
    #[must_use]
    pub fn set_playing_priority(&mut self, playing: PlayingId, priority: u8) -> bool {
        self.queue_playing(playing, PlayingOp::Priority(priority))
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
        self.queue_playing(
            playing,
            PlayingOp::SpatialParams {
                model,
                min_distance,
                max_distance,
                rolloff,
            },
        )
    }

    /// Playing のボイスの 3D 処理を有効化・無効化する。
    #[must_use]
    pub fn set_playing_spatial_enabled(&mut self, playing: PlayingId, enabled: bool) -> bool {
        self.queue_playing(playing, PlayingOp::SpatialEnabled(enabled))
    }

    /// Playing のボイスの Doppler レベル `[0.0, 1.0]` を設定する。
    #[must_use]
    pub fn set_playing_doppler_level(&mut self, playing: PlayingId, level: f32) -> bool {
        self.queue_playing(playing, PlayingOp::DopplerLevel(level))
    }

    /// Playing のボイスに Custom Attenuation Curve を割り当てる (`None` で外す)。
    /// `model = AttenuationModel::Custom` を併せて設定する (`set_playing_spatial_params`)。
    /// 無効なカーブは `false`。
    #[must_use]
    pub fn set_playing_attenuation_curve(
        &mut self,
        playing: PlayingId,
        curve: Option<AttenuationCurveId>,
    ) -> bool {
        if curve.is_some_and(|c| self.curve_registry.resolve(c).is_none()) {
            return false;
        }
        self.queue_playing(playing, PlayingOp::AttenuationCurve(curve))
    }

    /// Playing の再生位置 (バッファのフレーム単位、最初のボイス) を、`poll_notifications()` で
    /// 取り込んだ最新の状態から返す。ボイスがまだ取り込まれていない (直前の再生) か、
    /// 終わっていれば `None`。
    #[must_use]
    pub fn playing_position(&self, playing: PlayingId) -> Option<f32> {
        // Sequence は 2 つのボイスを交互に使い、状態には今の子を鳴らしているほうだけが載る。
        let mut voice = self.playings.first_voice(playing);
        while let Some(slot) = voice {
            if let Some(i) = self
                .source_slots
                .id_at(slot)
                .and_then(|id| self.source_state_cache.find(id))
            {
                return Some(self.source_state_cache.sample_offsets[i]);
            }
            voice = self.playings.voice_after(slot);
        }
        None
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
    /// Playing が終わっている、`dst` が無効、プールが尽きたなら `None`。
    ///
    /// ID はその場で返し、付けるのは `update()` (同じフレームの `play_sound` の直後でよい)。
    /// そのときボイスが無ければ (発音に失敗した) 付けずに ID を返却する。ID への
    /// `set_send_gain` / `remove_send` は付ける前から受け付ける。
    pub fn add_playing_send(
        &mut self,
        playing: PlayingId,
        dst: EntityId,
        position: SendPosition,
        gain: f32,
    ) -> Option<SendId> {
        if !self.playings.is_live(playing) {
            return None;
        }
        self.bus_routing.resolve_dense(dst)?;
        let id = self.send_slots.alloc()?;
        self.reserve_source_send(id);
        self.queue_playing(
            playing,
            PlayingOp::Send {
                id,
                dst,
                position,
                gain,
            },
        );
        Some(id)
    }

    /// Playing 起点の Compressor sidechain Send を作る (`add_playing_send` と同じく最初のボイスに付く)。
    pub fn add_playing_send_to_compressor(
        &mut self,
        playing: PlayingId,
        compressor: EffectId,
        position: SendPosition,
        gain: f32,
    ) -> Option<SendId> {
        if !self.playings.is_live(playing) {
            return None;
        }
        self.compressor_owners.get(&compressor)?;
        let id = self.send_slots.alloc()?;
        self.reserve_source_send(id);
        self.queue_playing(
            playing,
            PlayingOp::SendToCompressor {
                id,
                compressor,
                position,
                gain,
            },
        );
        Some(id)
    }
}
