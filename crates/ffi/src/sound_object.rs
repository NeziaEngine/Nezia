//! サウンドオブジェクト (Clip / Random Container) の登録と再生。
//! 設計は `docs/design/core/sound-object.md`。

use core::ffi::c_void;
use core::slice;

use crate::attenuation_curve::NeziaAttenuationCurveId;
use crate::engine::NeziaEngine;
use crate::panic::{guard_result, guard_value};
use crate::types::{
    NeziaAttenuationModel, NeziaBufferId, NeziaEmitterId, NeziaEntityId, NeziaFinishCallback,
    NeziaResult,
};
use nezia_core::{
    ClipEffect, ClipParams, ClipSend, ClipSendTarget, ClipSpatial, MAX_CLIP_EFFECTS,
    MAX_CLIP_SENDS, SendPosition, SoundId,
};

/// サウンドオブジェクトのハンドル (`core::SoundId` の ABI ミラー)。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeziaSoundId {
    pub index: u32,
    pub generation: u32,
}

impl NeziaSoundId {
    pub(crate) const INVALID: Self = Self {
        index: u32::MAX,
        generation: 0,
    };

    fn from_core(id: SoundId) -> Self {
        Self {
            index: id.index,
            generation: id.generation,
        }
    }

    fn to_core(self) -> SoundId {
        SoundId {
            index: self.index,
            generation: self.generation,
        }
    }
}

/// `NeziaClipEffect::kind` の値。
pub const NEZIA_CLIP_EFFECT_LPF: u8 = 0;
pub const NEZIA_CLIP_EFFECT_HPF: u8 = 1;
pub const NEZIA_CLIP_EFFECT_PEAKING_EQ: u8 = 2;

/// Clip のエフェクトの雛形 (`core::ClipEffect` の ABI 版)。ボイスの Pre-Spatial チェーンに入る。
///
/// | kind | p0 | p1 | p2 |
/// |---|---|---|---|
/// | `NEZIA_CLIP_EFFECT_LPF` / `_HPF` | cutoff Hz | Q | (未使用) |
/// | `NEZIA_CLIP_EFFECT_PEAKING_EQ` | center Hz | Q | gain dB |
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct NeziaClipEffect {
    pub kind: u8,
    pub _pad: [u8; 3],
    pub p0: f32,
    pub p1: f32,
    pub p2: f32,
}

impl NeziaClipEffect {
    fn to_core(self) -> Option<ClipEffect> {
        Some(match self.kind {
            NEZIA_CLIP_EFFECT_LPF => ClipEffect::Lpf {
                cutoff_hz: self.p0,
                q: self.p1,
            },
            NEZIA_CLIP_EFFECT_HPF => ClipEffect::Hpf {
                cutoff_hz: self.p0,
                q: self.p1,
            },
            NEZIA_CLIP_EFFECT_PEAKING_EQ => ClipEffect::PeakingEq {
                center_hz: self.p0,
                q: self.p1,
                gain_db: self.p2,
            },
            _ => return None,
        })
    }
}

/// `NeziaClipSend::target_kind` の値。
pub const NEZIA_CLIP_SEND_TO_BUS: u8 = 0;
/// `target` は Compressor のエフェクト ID (`NeziaEffectId` と同じ index / generation)。
pub const NEZIA_CLIP_SEND_TO_COMPRESSOR_SIDECHAIN: u8 = 1;

/// Clip の Send の雛形 (`core::ClipSend` の ABI 版)。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NeziaClipSend {
    /// 送り先。`target_kind` に応じてバスの ID か Compressor のエフェクト ID。
    pub target: NeziaEntityId,
    pub gain: f32,
    /// 0 = Pre-Fader / 1 = Post-Fader。
    pub position: u8,
    /// `NEZIA_CLIP_SEND_TO_BUS` / `NEZIA_CLIP_SEND_TO_COMPRESSOR_SIDECHAIN`。
    pub target_kind: u8,
    pub _pad: [u8; 2],
}

impl NeziaClipSend {
    fn to_core(self) -> Option<ClipSend> {
        let id = self.target.to_core();
        Some(ClipSend {
            target: match self.target_kind {
                NEZIA_CLIP_SEND_TO_BUS => ClipSendTarget::Bus(id),
                NEZIA_CLIP_SEND_TO_COMPRESSOR_SIDECHAIN => ClipSendTarget::CompressorSidechain(id),
                _ => return None,
            },
            gain: self.gain,
            position: SendPosition::from_u8(self.position)?,
        })
    }
}

/// Clip の定義 (`core::ClipParams` の ABI 版)。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NeziaClipParams {
    pub buffer: NeziaBufferId,
    pub volume: f32,
    pub pitch: f32,
    /// 0 = ループしない / 1 = ループ。
    pub looping: u8,
    /// Voice Virtualization 用優先度 (0..=255、高いほど優先)。
    pub priority: u8,
    /// 0 = マスターへ出力 (`output_bus` は無視) / 1 = `output_bus` へ出力。
    pub has_output_bus: u8,
    /// 0 = 2D (以下の 3D 設定は無視) / 1 = 3D。
    pub spatial: u8,
    pub output_bus: NeziaEntityId,
    pub model: NeziaAttenuationModel,
    pub min_distance: f32,
    pub max_distance: f32,
    pub rolloff: f32,
    pub doppler_level: f32,
    /// `model = Custom` のときのカーブ。未指定は `index = u32::MAX`。
    pub curve: NeziaAttenuationCurveId,
    /// `effects` の有効件数 (0..=4)。
    pub effect_count: u8,
    /// `sends` の有効件数 (0..=4)。
    pub send_count: u8,
    pub _pad: [u8; 2],
    pub effects: [NeziaClipEffect; MAX_CLIP_EFFECTS],
    pub sends: [NeziaClipSend; MAX_CLIP_SENDS],
}

impl NeziaClipParams {
    /// 件数・種類・タップ位置が不正なら `None` (その Clip は登録しない)。
    fn to_core(self) -> Option<ClipParams> {
        let (ne, ns) = (self.effect_count as usize, self.send_count as usize);
        if ne > MAX_CLIP_EFFECTS || ns > MAX_CLIP_SENDS {
            return None;
        }
        let mut effects = [None; MAX_CLIP_EFFECTS];
        for (d, s) in effects.iter_mut().zip(&self.effects[..ne]) {
            *d = Some(s.to_core()?);
        }
        let mut sends = [None; MAX_CLIP_SENDS];
        for (d, s) in sends.iter_mut().zip(&self.sends[..ns]) {
            *d = Some(s.to_core()?);
        }
        Some(ClipParams {
            buffer: self.buffer.to_core(),
            volume: self.volume,
            pitch: self.pitch,
            looping: self.looping != 0,
            priority: self.priority,
            output_bus: (self.has_output_bus != 0).then(|| self.output_bus.to_core()),
            spatial: (self.spatial != 0).then(|| ClipSpatial {
                model: self.model.to_core(),
                min_distance: self.min_distance,
                max_distance: self.max_distance,
                rolloff: self.rolloff,
                doppler_level: self.doppler_level,
                curve: (!self.curve.is_invalid()).then(|| self.curve.to_core()),
            }),
            effects,
            sends,
        })
    }
}

/// Clip をまとめて登録する。`out_ids[i]` に `params[i]` の ID (無効な要素は INVALID) を書く。
/// 戻り値は登録できた件数 (`engine` が NULL なら -1)。定義表の公開は 1 回。
///
/// # 安全性
/// `params` は `count` 要素分の有効領域、`out_ids` は `count` 要素分の書き込み可能領域を指すこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_sound_register_clips(
    engine: *mut NeziaEngine,
    params: *const NeziaClipParams,
    out_ids: *mut NeziaSoundId,
    count: usize,
) -> i32 {
    guard_value(-1, || {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return -1;
        };
        if count == 0 {
            return 0;
        }
        if params.is_null() || out_ids.is_null() {
            return -1;
        }
        // SAFETY: 呼出側契約により params / out_ids は count 要素分の有効領域。
        let input = unsafe { slice::from_raw_parts(params, count) };
        let out = unsafe { slice::from_raw_parts_mut(out_ids, count) };
        let converted: Vec<Option<ClipParams>> = input.iter().map(|p| p.to_core()).collect();
        let core_params: Vec<ClipParams> = converted.iter().flatten().copied().collect();
        let mut ids = engine.inner.register_clips(&core_params).into_iter();
        let mut ok = 0;
        for (o, c) in out.iter_mut().zip(&converted) {
            let id = if c.is_some() {
                ids.next().flatten()
            } else {
                None
            };
            *o = match id {
                Some(id) => {
                    ok += 1;
                    NeziaSoundId::from_core(id)
                }
                None => NeziaSoundId::INVALID,
            };
        }
        ok
    })
}

/// Random Container を登録する。子は 1 個以上で、すべて登録済みであること。失敗時は INVALID。
///
/// # 安全性
/// `children` は `count` 要素分の有効領域を指すこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_sound_register_random(
    engine: *mut NeziaEngine,
    children: *const NeziaSoundId,
    count: usize,
) -> NeziaSoundId {
    guard_value(NeziaSoundId::INVALID, || {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaSoundId::INVALID;
        };
        if children.is_null() || count == 0 {
            return NeziaSoundId::INVALID;
        }
        // SAFETY: 呼出側契約により children は count 要素分の有効領域。
        let ids: Vec<SoundId> = unsafe { slice::from_raw_parts(children, count) }
            .iter()
            .map(|c| c.to_core())
            .collect();
        engine
            .inner
            .register_random(&ids)
            .map(NeziaSoundId::from_core)
            .unwrap_or(NeziaSoundId::INVALID)
    })
}

/// 登録を解除する。鳴っている音には影響しない。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_sound_unregister(
    engine: *mut NeziaEngine,
    sound: NeziaSoundId,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if engine.inner.unregister_sound(sound.to_core()) {
            NeziaResult::Ok
        } else {
            NeziaResult::InvalidHandle
        }
    })
}

/// エミッター上でサウンドオブジェクトを再生し、ボイスのハンドルを返す。失敗時は INVALID。
///
/// 鳴り方 (音量・ピッチ・ループ・優先度・バス・3D) は Clip の定義に従い、
/// `volume_scale` / `pitch_scale` を掛ける。`start_dsp_frame = 0` で即時再生。
/// `callback` が `Some` なら自然終了時に `nezia_engine_poll_notifications()` 経由で 1 度だけ呼ばれる。
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn nezia_sound_play(
    engine: *mut NeziaEngine,
    sound: NeziaSoundId,
    emitter: NeziaEmitterId,
    start_dsp_frame: u64,
    volume_scale: f32,
    pitch_scale: f32,
    callback: NeziaFinishCallback,
    user_data: *mut c_void,
) -> NeziaEntityId {
    guard_value(NeziaEntityId::INVALID, || {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaEntityId::INVALID;
        };
        // SAFETY: 呼出側契約により callback / user_data は発火時まで有効。
        unsafe {
            engine.inner.play_sound_native(
                sound.to_core(),
                emitter.to_core(),
                start_dsp_frame,
                volume_scale,
                pitch_scale,
                callback,
                user_data,
            )
        }
        .map(NeziaEntityId::from_core)
        .unwrap_or(NeziaEntityId::INVALID)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> NeziaClipParams {
        let send = NeziaClipSend {
            target: NeziaEntityId {
                index: 1,
                generation: 0,
            },
            gain: 0.5,
            position: 1,
            target_kind: NEZIA_CLIP_SEND_TO_BUS,
            _pad: [0; 2],
        };
        NeziaClipParams {
            buffer: NeziaBufferId {
                index: 0,
                generation: 0,
            },
            volume: 1.0,
            pitch: 1.0,
            looping: 0,
            priority: 128,
            has_output_bus: 0,
            spatial: 0,
            output_bus: NeziaEntityId {
                index: 0,
                generation: 0,
            },
            model: NeziaAttenuationModel::None,
            min_distance: 1.0,
            max_distance: 500.0,
            rolloff: 1.0,
            doppler_level: 1.0,
            curve: NeziaAttenuationCurveId {
                index: u32::MAX,
                generation: 0,
            },
            effect_count: 0,
            send_count: 0,
            _pad: [0; 2],
            effects: [NeziaClipEffect::default(); MAX_CLIP_EFFECTS],
            sends: [send; MAX_CLIP_SENDS],
        }
    }

    #[test]
    fn chain_converts_only_counted_entries() {
        let mut p = params();
        p.effect_count = 1;
        p.effects[0] = NeziaClipEffect {
            kind: NEZIA_CLIP_EFFECT_PEAKING_EQ,
            _pad: [0; 3],
            p0: 1000.0,
            p1: 2.0,
            p2: -6.0,
        };
        p.send_count = 1;
        let c = p.to_core().expect("valid");
        assert_eq!(
            c.effects[0],
            Some(ClipEffect::PeakingEq {
                center_hz: 1000.0,
                q: 2.0,
                gain_db: -6.0
            })
        );
        assert!(c.effects[1].is_none());
        assert_eq!(c.sends[0].unwrap().position, SendPosition::Post);
        assert!(c.sends[1].is_none());
    }

    #[test]
    fn invalid_chain_is_rejected() {
        let mut p = params();
        p.effect_count = 1;
        p.effects[0].kind = 9;
        assert!(p.to_core().is_none(), "未知の種類");

        let mut p = params();
        p.send_count = 1;
        p.sends[0].position = 7;
        assert!(p.to_core().is_none(), "不正なタップ位置");

        let mut p = params();
        p.send_count = 1;
        p.sends[0].target_kind = 9;
        assert!(p.to_core().is_none(), "未知の送り先種別");

        let mut p = params();
        p.effect_count = MAX_CLIP_EFFECTS as u8 + 1;
        assert!(p.to_core().is_none(), "件数超過");
    }
}
