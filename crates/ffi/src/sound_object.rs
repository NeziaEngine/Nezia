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
use nezia_core::{ClipParams, ClipSpatial, SoundId};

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
}

impl NeziaClipParams {
    fn to_core(self) -> ClipParams {
        ClipParams {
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
        }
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
        let core_params: Vec<ClipParams> = input.iter().map(|p| p.to_core()).collect();
        let ids = engine.inner.register_clips(&core_params);
        let mut ok = 0;
        for (o, id) in out.iter_mut().zip(ids) {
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
