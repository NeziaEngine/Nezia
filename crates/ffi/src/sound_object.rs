//! サウンドオブジェクト (Clip / Random Container) の登録と再生。
//! 設計は `docs/design/core/sound-object.md`。

use core::slice;

use crate::attenuation_curve::NeziaAttenuationCurveId;
use crate::engine::NeziaEngine;
use crate::game_param::NeziaClipGameParam;
use crate::panic::{guard_result, guard_value};
use crate::types::{
    NeziaAttenuationModel, NeziaBufferId, NeziaEmitterId, NeziaEntityId, NeziaPlayingId,
    NeziaResult, adpcm_layer,
};
use nezia_core::{
    ClipCone, ClipEffect, ClipParams, ClipSend, ClipSendTarget, ClipSpatial, MAX_CLIP_EFFECTS,
    MAX_CLIP_PARAMS, MAX_CLIP_SENDS, SendPosition, SequenceJoin, SequenceParams, SoundId,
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

    pub(crate) fn from_core(id: SoundId) -> Self {
        Self {
            index: id.index,
            generation: id.generation,
        }
    }

    pub(crate) fn to_core(self) -> SoundId {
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
    /// この Clip のエフェクトの雛形の位置 (`nezia_sound_register_clips` の `effects` 配列の添字)。
    pub effect_start: u32,
    /// この Clip の Send の雛形の位置 (同 `sends` 配列の添字)。
    pub send_start: u32,
    /// エフェクトの雛形の件数 (0..=4)。
    pub effect_count: u8,
    /// Send の雛形の件数 (0..=4)。
    pub send_count: u8,
    /// 0 = サウンドコーンなし (以下の `cone_*` は無視) / 1 = あり。3D のときだけ有効。
    pub has_cone: u8,
    /// 層つき ADPCM のバッファで、音が小さくても使う層 (`NEZIA_ADPCM_LAYER_*`、既定 0 = Base)。
    pub min_layer: u8,
    /// コーンの内角 (度、0..=360。軸をまたいだ全体の角度)。この内側は満額で鳴る。
    pub cone_inner_angle: f32,
    /// コーンの外角 (度、0..=360)。この外側は `cone_outer_gain` / `cone_outer_lpf` がそのまま効く。
    pub cone_outer_angle: f32,
    /// 外側の音量 (0.0..=1.0)。
    pub cone_outer_gain: f32,
    /// 外側のこもり (0.0..=1.0)。0 より大きいと、ステレオの素材はモノラルにして鳴らす。
    pub cone_outer_lpf: f32,
    /// この Clip のゲームパラメータのつなぎの位置 (同 `game_params` 配列の添字)。
    pub param_start: u32,
    /// ゲームパラメータのつなぎの件数 (0..=4)。
    pub param_count: u8,
    pub _pad: [u8; 3],
}

impl NeziaClipParams {
    /// 範囲・件数・種類・タップ位置が不正なら `None` (その Clip は登録しない)。
    /// `all_effects` / `all_sends` / `all_params` は呼出側が渡した雛形の配列全体。
    fn to_core(
        self,
        all_effects: &[NeziaClipEffect],
        all_sends: &[NeziaClipSend],
        all_params: &[NeziaClipGameParam],
    ) -> Option<ClipParams> {
        let (ne, ns) = (self.effect_count as usize, self.send_count as usize);
        let np = self.param_count as usize;
        if ne > MAX_CLIP_EFFECTS || ns > MAX_CLIP_SENDS || np > MAX_CLIP_PARAMS {
            return None;
        }
        let range = |start: u32, n: usize, len: usize| {
            let start = start as usize;
            (n == 0 || start.checked_add(n).is_some_and(|end| end <= len)).then_some(start)
        };
        let es = range(self.effect_start, ne, all_effects.len())?;
        let ss = range(self.send_start, ns, all_sends.len())?;
        let ps = range(self.param_start, np, all_params.len())?;
        let mut effects = [None; MAX_CLIP_EFFECTS];
        for (i, d) in effects.iter_mut().take(ne).enumerate() {
            *d = Some(all_effects[es + i].to_core()?);
        }
        let mut sends = [None; MAX_CLIP_SENDS];
        for (i, d) in sends.iter_mut().take(ns).enumerate() {
            *d = Some(all_sends[ss + i].to_core()?);
        }
        let mut params = [None; MAX_CLIP_PARAMS];
        for (i, d) in params.iter_mut().take(np).enumerate() {
            *d = Some(all_params[ps + i].to_core());
        }
        Some(ClipParams {
            buffer: self.buffer.to_core(),
            volume: self.volume,
            pitch: self.pitch,
            looping: self.looping != 0,
            priority: self.priority,
            min_layer: adpcm_layer(u32::from(self.min_layer))?,
            output_bus: (self.has_output_bus != 0).then(|| self.output_bus.to_core()),
            spatial: (self.spatial != 0).then(|| ClipSpatial {
                model: self.model.to_core(),
                min_distance: self.min_distance,
                max_distance: self.max_distance,
                rolloff: self.rolloff,
                doppler_level: self.doppler_level,
                curve: (!self.curve.is_invalid()).then(|| self.curve.to_core()),
                cone: (self.has_cone != 0).then_some(ClipCone {
                    inner_angle: self.cone_inner_angle,
                    outer_angle: self.cone_outer_angle,
                    outer_gain: self.cone_outer_gain,
                    outer_lpf: self.cone_outer_lpf,
                }),
            }),
            effects,
            sends,
            params,
        })
    }
}

/// Clip をまとめて登録する。`out_ids[i]` に `params[i]` の ID (無効な要素は INVALID) を書く。
/// 戻り値は登録できた件数 (`engine` が NULL なら -1)。定義表の公開は 1 回。
///
/// エフェクト / Send の雛形とゲームパラメータのつなぎは、全 Clip ぶんを 1 本ずつの配列
/// (`effects` / `sends` / `game_params`) に並べ、各 Clip は `effect_start` / `effect_count`
/// (`send_*` / `param_*` も同様) でその範囲を指す。無ければ配列は NULL・長さ 0 でよい。
///
/// # 安全性
/// `params` / `out_ids` は `count` 要素分、`effects` は `effects_len` 要素分、`sends` は
/// `sends_len` 要素分、`game_params` は `game_params_len` 要素分の有効領域を指すこと (長さ 0 なら NULL 可)。
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn nezia_sound_register_clips(
    engine: *mut NeziaEngine,
    params: *const NeziaClipParams,
    out_ids: *mut NeziaSoundId,
    count: usize,
    effects: *const NeziaClipEffect,
    effects_len: usize,
    sends: *const NeziaClipSend,
    sends_len: usize,
    game_params: *const NeziaClipGameParam,
    game_params_len: usize,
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
        if (effects_len > 0 && effects.is_null())
            || (sends_len > 0 && sends.is_null())
            || (game_params_len > 0 && game_params.is_null())
        {
            return -1;
        }
        // SAFETY: 呼出側契約により effects / sends / game_params は各長さぶんの有効領域 (長さ 0 なら読まない)。
        let all_effects: &[NeziaClipEffect] = if effects_len == 0 {
            &[]
        } else {
            unsafe { slice::from_raw_parts(effects, effects_len) }
        };
        let all_sends: &[NeziaClipSend] = if sends_len == 0 {
            &[]
        } else {
            unsafe { slice::from_raw_parts(sends, sends_len) }
        };
        let all_params: &[NeziaClipGameParam] = if game_params_len == 0 {
            &[]
        } else {
            unsafe { slice::from_raw_parts(game_params, game_params_len) }
        };
        let converted: Vec<Option<ClipParams>> = input
            .iter()
            .map(|p| p.to_core(all_effects, all_sends, all_params))
            .collect();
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

/// Sequence Container (Step) を登録する。再生するたびに次の子を 1 つ鳴らし、最後まで行くと先頭に戻る。
/// 子は 1 個以上で、すべて登録済みであること。失敗時は INVALID。
///
/// # 安全性
/// `children` は `count` 要素分の有効領域を指すこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_sound_register_sequence_step(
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
            .register_sequence_step(&ids)
            .map(NeziaSoundId::from_core)
            .unwrap_or(NeziaSoundId::INVALID)
    })
}

/// `NeziaSequenceParams::join`: 子の間に `join_seconds` の無音をはさむ (`0` ならすき間なくつなぐ)。
pub const NEZIA_SEQUENCE_JOIN_GAP: u8 = 0;
/// `NeziaSequenceParams::join`: 前の子の終わりと次の子の始まりを `join_seconds` 重ねる。
/// どちらかの子の長さの半分が上限。ストリーミングの子の前後では、重ねずにすき間なくつなぐ。
pub const NEZIA_SEQUENCE_JOIN_CROSSFADE: u8 = 1;

/// Sequence Container (Continuous) の設定。ゼロ初期化で「すき間なくつなぐ・ループなし」。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NeziaSequenceParams {
    /// つなぎ方の秒数 (0 以上)。
    pub join_seconds: f32,
    /// `NEZIA_SEQUENCE_JOIN_*`。
    pub join: u8,
    /// 0 以外なら、最後の子の次に先頭の子へ戻る。
    pub looping: u8,
    pub _pad: [u8; 2],
}

/// Sequence Container (Continuous) を登録する。再生すると子を順に続けて鳴らす
/// (BGM のイントロ → ループなど)。つなぎ目はサンプル単位で合う。
///
/// 入れ子の Random などは再生した時点で全部選ぶ。ループする Clip を子にすると、そこで鳴り続ける。
/// 同時に再生できる数は `NeziaEngineConfig::max_sequences`。
/// 子は 1 個以上 (入れ子を平らにして 64 個まで) で、すべて登録済みであること。失敗時は INVALID。
///
/// # 安全性
/// `children` は `count` 要素分の有効領域を、`params` は有効な構造体を指すこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_sound_register_sequence_continuous(
    engine: *mut NeziaEngine,
    children: *const NeziaSoundId,
    count: usize,
    params: *const NeziaSequenceParams,
) -> NeziaSoundId {
    guard_value(NeziaSoundId::INVALID, || {
        let (Some(engine), Some(params)) = (unsafe { engine.as_mut() }, unsafe { params.as_ref() })
        else {
            return NeziaSoundId::INVALID;
        };
        if children.is_null() || count == 0 {
            return NeziaSoundId::INVALID;
        }
        let join = match params.join {
            NEZIA_SEQUENCE_JOIN_GAP => SequenceJoin::Gap(params.join_seconds),
            NEZIA_SEQUENCE_JOIN_CROSSFADE => SequenceJoin::Crossfade(params.join_seconds),
            _ => return NeziaSoundId::INVALID,
        };
        // SAFETY: 呼出側契約により children は count 要素分の有効領域。
        let ids: Vec<SoundId> = unsafe { slice::from_raw_parts(children, count) }
            .iter()
            .map(|c| c.to_core())
            .collect();
        let params = SequenceParams {
            join,
            looping: params.looping != 0,
        };
        engine
            .inner
            .register_sequence_continuous(&ids, &params)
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

/// エミッター上でサウンドオブジェクトを再生し、Playing のハンドルを返す。失敗時は INVALID。
///
/// 鳴り方 (音量・ピッチ・ループ・優先度・バス・3D) は Clip の定義に従い、
/// `volume_scale` / `pitch_scale` を掛ける。`start_dsp_frame = 0` で即時再生。
/// 終わりは `nezia_engine_poll_notifications()` の `EVENT_ENDED` で届く (終わり方の理由は
/// その前に届く `VOICE_ENDED` の `reason`)。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_sound_play(
    engine: *mut NeziaEngine,
    sound: NeziaSoundId,
    emitter: NeziaEmitterId,
    start_dsp_frame: u64,
    volume_scale: f32,
    pitch_scale: f32,
) -> NeziaPlayingId {
    guard_value(NeziaPlayingId::INVALID, || {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaPlayingId::INVALID;
        };
        engine
            .inner
            .play_sound_at_frame(
                sound.to_core(),
                emitter.to_core(),
                start_dsp_frame,
                volume_scale,
                pitch_scale,
            )
            .map(NeziaPlayingId::from_core)
            .unwrap_or(NeziaPlayingId::INVALID)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game_param::{NeziaGameParamCurveId, NeziaGameParamId};

    fn send() -> NeziaClipSend {
        NeziaClipSend {
            target: NeziaEntityId {
                index: 1,
                generation: 0,
            },
            gain: 0.5,
            position: 1,
            target_kind: NEZIA_CLIP_SEND_TO_BUS,
            _pad: [0; 2],
        }
    }

    fn params() -> NeziaClipParams {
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
            effect_start: 0,
            send_start: 0,
            effect_count: 0,
            send_count: 0,
            has_cone: 0,
            min_layer: 0,
            cone_inner_angle: 360.0,
            cone_outer_angle: 360.0,
            cone_outer_gain: 1.0,
            cone_outer_lpf: 0.0,
            param_start: 0,
            param_count: 0,
            _pad: [0; 3],
        }
    }

    #[test]
    fn cone_is_read_only_when_enabled() {
        let mut p = params();
        p.spatial = 1;
        p.cone_inner_angle = 60.0;
        p.cone_outer_angle = 120.0;
        p.cone_outer_gain = 0.25;
        p.cone_outer_lpf = 0.5;
        let spatial = |p: NeziaClipParams| p.to_core(&[], &[], &[]).unwrap().spatial.unwrap();
        assert_eq!(spatial(p).cone, None);
        p.has_cone = 1;
        assert_eq!(
            spatial(p).cone,
            Some(ClipCone {
                inner_angle: 60.0,
                outer_angle: 120.0,
                outer_gain: 0.25,
                outer_lpf: 0.5,
            })
        );
    }

    #[test]
    fn chain_reads_its_own_range() {
        let effects = [
            NeziaClipEffect::default(),
            NeziaClipEffect {
                kind: NEZIA_CLIP_EFFECT_PEAKING_EQ,
                _pad: [0; 3],
                p0: 1000.0,
                p1: 2.0,
                p2: -6.0,
            },
        ];
        let sends = [send(), send()];
        let mut p = params();
        p.effect_start = 1;
        p.effect_count = 1;
        p.send_start = 1;
        p.send_count = 1;
        let c = p.to_core(&effects, &sends, &[]).expect("valid");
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
        // 件数 0 なら範囲は見ない。
        assert!(params().to_core(&[], &[], &[]).is_some());
    }

    #[test]
    fn invalid_chain_is_rejected() {
        let effects = [NeziaClipEffect::default()];
        let sends = [send()];

        let mut p = params();
        p.effect_count = 1;
        let bad = [NeziaClipEffect {
            kind: 9,
            ..NeziaClipEffect::default()
        }];
        assert!(p.to_core(&bad, &sends, &[]).is_none(), "未知の種類");

        let mut p = params();
        p.effect_count = 2;
        assert!(p.to_core(&effects, &sends, &[]).is_none(), "範囲外");

        let mut p = params();
        p.send_count = 1;
        let mut s = send();
        s.position = 7;
        assert!(p.to_core(&effects, &[s], &[]).is_none(), "不正なタップ位置");

        let mut s = send();
        s.target_kind = 9;
        assert!(p.to_core(&effects, &[s], &[]).is_none(), "未知の送り先種別");

        let mut p = params();
        p.effect_count = MAX_CLIP_EFFECTS as u8 + 1;
        assert!(p.to_core(&effects, &sends, &[]).is_none(), "件数超過");
    }

    #[test]
    fn game_params_read_their_own_range() {
        let link = |i| NeziaClipGameParam {
            param: NeziaGameParamId {
                index: i,
                generation: 1,
            },
            curve: NeziaGameParamCurveId {
                index: i + 10,
                generation: 2,
            },
        };
        let all: [_; 6] = std::array::from_fn(|i| link(i as u32));
        let mut p = params();
        (p.param_start, p.param_count) = (1, 2);
        let c = p.to_core(&[], &[], &all).expect("valid");
        let want = [Some(all[1].to_core()), Some(all[2].to_core()), None, None];
        assert_eq!(c.params, want);
        (p.param_start, p.param_count) = (5, 2);
        assert!(p.to_core(&[], &[], &all).is_none(), "範囲外");
        (p.param_start, p.param_count) = (0, 5);
        assert!(p.to_core(&[], &[], &all).is_none(), "件数超過");
    }
}
