//! ゲームパラメータ (ゲームの値で、鳴っている音を連続的に変える)。
//! 設計は `docs/design/core/game-parameter.md`。

use core::slice;

use nezia_core::{
    ClipParam, GameParamBindingId, GameParamCurveId, GameParamDef, GameParamId, GameParamSource,
    GameParamTarget, LogicalId,
};

use crate::engine::NeziaEngine;
use crate::panic::{guard_result, guard_value};
use crate::types::{NeziaEmitterId, NeziaEntityId, NeziaResult};

/// `NeziaGameParamDef::source`: ゲームが書く。
pub const NEZIA_GAME_PARAM_SOURCE_GAME: u8 = 0;
/// `NeziaGameParamDef::source`: リスナーまでの距離。
pub const NEZIA_GAME_PARAM_SOURCE_DISTANCE: u8 = 1;
/// `NeziaGameParamDef::source`: 音源の正面とリスナーの方向のなす角 (0〜180 度)。
pub const NEZIA_GAME_PARAM_SOURCE_DIRECTION: u8 = 2;

/// カーブで動かすもの: 音量 (dB、-96 以下は無音)。
pub const NEZIA_GAME_PARAM_TARGET_VOLUME: u32 = 0;
/// カーブで動かすもの: ピッチ (半音)。
pub const NEZIA_GAME_PARAM_TARGET_PITCH: u32 = 1;
/// カーブで動かすもの: こもりの量 (0〜1)。ステレオの素材はモノラルにして鳴らす。
pub const NEZIA_GAME_PARAM_TARGET_LOW_PASS: u32 = 2;
/// カーブで動かすもの: エフェクトのパラメータの値そのもの (`nezia_effect_bind_param` 専用)。
pub const NEZIA_GAME_PARAM_TARGET_EFFECT_PARAM: u32 = 3;

/// `{ index, generation }` のハンドルを定義する。
macro_rules! handle {
    ($name:ident, $core:ident) => {
        impl $name {
            const INVALID: Self = Self {
                index: u32::MAX,
                generation: 0,
            };

            fn from_core(id: Option<$core>) -> Self {
                id.map_or(Self::INVALID, |id| Self {
                    index: id.index,
                    generation: id.generation,
                })
            }

            fn to_core(self) -> $core {
                $core {
                    index: self.index,
                    generation: self.generation,
                }
            }
        }
    };
}

/// ゲームパラメータのハンドル (`core::GameParamId` の ABI ミラー)。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeziaGameParamId {
    pub index: u32,
    pub generation: u32,
}
handle!(NeziaGameParamId, GameParamId);

/// カーブのハンドル (`core::GameParamCurveId` の ABI ミラー)。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeziaGameParamCurveId {
    pub index: u32,
    pub generation: u32,
}
handle!(NeziaGameParamCurveId, GameParamCurveId);

/// バスの音量・エフェクトのパラメータへのつなぎのハンドル (`core::GameParamBindingId` の ABI ミラー)。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeziaGameParamBindingId {
    pub index: u32,
    pub generation: u32,
}
handle!(NeziaGameParamBindingId, GameParamBindingId);

/// ゲームパラメータの定義。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NeziaGameParamDef {
    /// 値の範囲。範囲外の値は丸める。`min_value < max_value` であること。
    pub min_value: f32,
    pub max_value: f32,
    /// 書くまでの値。
    pub default_value: f32,
    /// 値が上がる / 下がるとき、範囲の端から端まで動くのにかかる秒数 (推奨 0.1)。0 で即座に変わる。
    pub rise_seconds: f32,
    pub fall_seconds: f32,
    /// 名前の論理 ID。`has_name = 0` なら無視する。Event やサウンドの名前とは別に扱う。
    pub name: u32,
    /// 0 = 名前なし / 1 = あり。
    pub has_name: u8,
    /// 値をどこから取るか (`NEZIA_GAME_PARAM_SOURCE_*`)。
    pub source: u8,
    pub _pad: [u8; 2],
}

impl NeziaGameParamDef {
    fn to_core(self) -> Option<GameParamDef> {
        Some(GameParamDef {
            min: self.min_value,
            max: self.max_value,
            default: self.default_value,
            rise_seconds: self.rise_seconds,
            fall_seconds: self.fall_seconds,
            source: match self.source {
                NEZIA_GAME_PARAM_SOURCE_GAME => GameParamSource::Game,
                NEZIA_GAME_PARAM_SOURCE_DISTANCE => GameParamSource::Distance,
                NEZIA_GAME_PARAM_SOURCE_DIRECTION => GameParamSource::Direction,
                _ => return None,
            },
            name: (self.has_name != 0).then_some(LogicalId(self.name)),
        })
    }
}

/// Clip のつなぎ 1 件 (どの値を、どのカーブで)。`nezia_sound_register_clips` に渡す。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeziaClipGameParam {
    pub param: NeziaGameParamId,
    pub curve: NeziaGameParamCurveId,
}

impl NeziaClipGameParam {
    pub(crate) fn to_core(self) -> ClipParam {
        ClipParam {
            param: self.param.to_core(),
            curve: self.curve.to_core(),
        }
    }
}

/// `nezia_emitter_batch_set_game_param` の 1 件。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NeziaEmitterGameParam {
    pub emitter: NeziaEmitterId,
    pub value: f32,
}

fn ok_or_invalid(ok: bool) -> NeziaResult {
    if ok {
        NeziaResult::Ok
    } else {
        NeziaResult::InvalidHandle
    }
}

/// 値を書く関数の共通部。NaN は `InvalidArgument`、`set` が `false` なら `InvalidHandle`。
unsafe fn write_value(
    engine: *mut NeziaEngine,
    value: f32,
    set: impl FnOnce(&mut NeziaEngine) -> bool,
) -> NeziaResult {
    guard_result(|| {
        // SAFETY: 呼出側契約により `engine` は NULL か有効。
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if value.is_nan() {
            return NeziaResult::InvalidArgument;
        }
        ok_or_invalid(set(engine))
    })
}

/// 値の種類を登録する。定義が不正・名前が登録済みのゲームパラメータと重なる・上限
/// (`NeziaEngineConfig::max_game_params`) なら INVALID。
///
/// # 安全性
/// `def` は NULL か、有効な `NeziaGameParamDef` を指すこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_game_param_register(
    engine: *mut NeziaEngine,
    def: *const NeziaGameParamDef,
) -> NeziaGameParamId {
    guard_value(NeziaGameParamId::INVALID, || {
        // SAFETY: 呼出側契約により、どちらも NULL か有効。
        let (Some(engine), Some(def)) = (unsafe { (engine.as_mut(), def.as_ref()) }) else {
            return NeziaGameParamId::INVALID;
        };
        let id = def
            .to_core()
            .and_then(|def| engine.inner.register_game_param(&def));
        NeziaGameParamId::from_core(id)
    })
}

/// 登録を解除する。鳴っている音とバスのつなぎは、そのときの値のまま残る。名前はすぐ使い直せる。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_game_param_unregister(
    engine: *mut NeziaEngine,
    param: NeziaGameParamId,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        ok_or_invalid(engine.inner.unregister_game_param(param.to_core()))
    })
}

/// 名前 (論理 ID) から引く。登録されていなければ INVALID。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_game_param_find(
    engine: *const NeziaEngine,
    name: u32,
) -> NeziaGameParamId {
    guard_value(NeziaGameParamId::INVALID, || {
        let Some(engine) = (unsafe { engine.as_ref() }) else {
            return NeziaGameParamId::INVALID;
        };
        NeziaGameParamId::from_core(engine.inner.find_game_param(LogicalId(name)))
    })
}

/// 全体の値を書く。範囲外は丸める。NaN は `InvalidArgument`、無効な ID と自動の値は `InvalidHandle`。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_game_param_set(
    engine: *mut NeziaEngine,
    param: NeziaGameParamId,
    value: f32,
) -> NeziaResult {
    unsafe {
        write_value(engine, value, |e| {
            e.inner.set_game_param(param.to_core(), value)
        })
    }
}

/// 名前 (論理 ID) で指定して全体の値を書く。名前がなければ `InvalidHandle`。
/// 毎フレーム多数書くなら、`nezia_game_param_find` で引いた ID を使う。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_game_param_set_by_name(
    engine: *mut NeziaEngine,
    name: u32,
    value: f32,
) -> NeziaResult {
    unsafe {
        write_value(engine, value, |e| {
            e.inner.set_game_param_by_name(LogicalId(name), value)
        })
    }
}

/// エミッターの値を書く (全体の値より優先する)。NaN は `InvalidArgument`。無効な ID・自動の値・
/// 上書きの上限 (`NeziaEngineConfig::max_param_overrides`) は `InvalidHandle`。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_emitter_set_game_param(
    engine: *mut NeziaEngine,
    emitter: NeziaEmitterId,
    param: NeziaGameParamId,
    value: f32,
) -> NeziaResult {
    unsafe {
        write_value(engine, value, |e| {
            e.inner
                .set_emitter_game_param(emitter.to_core(), param.to_core(), value)
        })
    }
}

/// 名前 (論理 ID) で指定してエミッターの値を書く。名前がなければ `InvalidHandle`。
/// ほかは `nezia_emitter_set_game_param` と同じ。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_emitter_set_game_param_by_name(
    engine: *mut NeziaEngine,
    emitter: NeziaEmitterId,
    name: u32,
    value: f32,
) -> NeziaResult {
    unsafe {
        write_value(engine, value, |e| {
            e.inner
                .set_emitter_game_param_by_name(emitter.to_core(), LogicalId(name), value)
        })
    }
}

/// 多数のエミッターの値をまとめて書く (毎フレーム想定)。書けなかった要素は飛ばす。
/// 戻り値は書けた件数 (`engine` が NULL、または `count > 0` で `values` が NULL なら -1)。
///
/// # 安全性
/// `values` は `count` 要素分の有効領域を指すこと (`count = 0` なら NULL 可)。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_emitter_batch_set_game_param(
    engine: *mut NeziaEngine,
    param: NeziaGameParamId,
    values: *const NeziaEmitterGameParam,
    count: usize,
) -> i32 {
    guard_value(-1, || {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return -1;
        };
        if count == 0 {
            return 0;
        }
        if values.is_null() {
            return -1;
        }
        // SAFETY: 呼出側契約により values は count 要素分の有効領域。
        let values = unsafe { slice::from_raw_parts(values, count) };
        let values = values.iter().map(|v| (v.emitter.to_core(), v.value));
        engine
            .inner
            .batch_set_emitter_game_param(param.to_core(), values) as i32
    })
}

/// エミッターの値を外し、全体の値に戻す。上書きしていなければ `InvalidHandle`。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_emitter_clear_game_param(
    engine: *mut NeziaEngine,
    emitter: NeziaEmitterId,
    param: NeziaGameParamId,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        ok_or_invalid(
            engine
                .inner
                .clear_emitter_game_param(emitter.to_core(), param.to_core()),
        )
    })
}

/// つなぎのカーブを作る。`points` は値の範囲に等間隔で並べた縦軸の値で、単位は `target`
/// (`NEZIA_GAME_PARAM_TARGET_*`) で決まる。内部で 64 点の表にする。
/// 未知の `target`・点が無い・有限でない値がある・上限なら INVALID。
///
/// # 安全性
/// `points` は `points_len` 個の `f32` を読める有効領域を指すこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_game_param_curve_create(
    engine: *mut NeziaEngine,
    target: u32,
    points: *const f32,
    points_len: usize,
) -> NeziaGameParamCurveId {
    guard_value(NeziaGameParamCurveId::INVALID, || {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaGameParamCurveId::INVALID;
        };
        let target = match target {
            NEZIA_GAME_PARAM_TARGET_VOLUME => GameParamTarget::Volume,
            NEZIA_GAME_PARAM_TARGET_PITCH => GameParamTarget::Pitch,
            NEZIA_GAME_PARAM_TARGET_LOW_PASS => GameParamTarget::LowPass,
            NEZIA_GAME_PARAM_TARGET_EFFECT_PARAM => GameParamTarget::EffectParam,
            _ => return NeziaGameParamCurveId::INVALID,
        };
        if points_len == 0 || points.is_null() {
            return NeziaGameParamCurveId::INVALID;
        }
        // SAFETY: 呼出側契約により points は points_len 要素分の有効領域。
        let points = unsafe { slice::from_raw_parts(points, points_len) };
        NeziaGameParamCurveId::from_core(engine.inner.create_game_param_curve(target, points))
    })
}

/// カーブを破棄する。使っている Clip・バスのつなぎと、鳴っている音には影響しない。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_game_param_curve_destroy(
    engine: *mut NeziaEngine,
    curve: NeziaGameParamCurveId,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        ok_or_invalid(engine.inner.destroy_game_param_curve(curve.to_core()))
    })
}

/// 値をバスの音量につなぐ。カーブ (`VOLUME`) の音量を、`nezia_bus_set_gain` や Snapshot で決まる
/// 音量に掛ける。バスは全体の値だけを使う。バスを削除すると外れる。
/// 無効な ID・カーブの種類違い・上限 (エフェクトと合計で 64 件) なら INVALID。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_bus_bind_gain(
    engine: *mut NeziaEngine,
    bus: NeziaEntityId,
    param: NeziaGameParamId,
    curve: NeziaGameParamCurveId,
) -> NeziaGameParamBindingId {
    guard_value(NeziaGameParamBindingId::INVALID, || {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaGameParamBindingId::INVALID;
        };
        NeziaGameParamBindingId::from_core(engine.inner.bind_bus_gain(
            bus.to_core(),
            param.to_core(),
            curve.to_core(),
        ))
    })
}

/// 値をバスのエフェクトのパラメータにつなぐ。`effect_param` の番号は `nezia_effect_set_param` と
/// 同じ。つないでいる間は、カーブ (`EFFECT_PARAM`) の値が `nezia_effect_set_param` と Snapshot より
/// 優先する。エフェクトを削除すると外れる。
/// `nezia_bus_bind_gain` の条件に加え、バスに付いたエフェクトでない・その種別にない番号・
/// そのパラメータにつなぎがあるときも INVALID。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_effect_bind_param(
    engine: *mut NeziaEngine,
    effect: NeziaEntityId,
    effect_param: u8,
    param: NeziaGameParamId,
    curve: NeziaGameParamCurveId,
) -> NeziaGameParamBindingId {
    guard_value(NeziaGameParamBindingId::INVALID, || {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaGameParamBindingId::INVALID;
        };
        NeziaGameParamBindingId::from_core(engine.inner.bind_effect_param_index(
            effect.to_core(),
            effect_param,
            param.to_core(),
            curve.to_core(),
        ))
    })
}

/// バスのつなぎを外す。音量は元に戻り、エフェクトのパラメータは最後の値のまま残る。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_game_param_unbind(
    engine: *mut NeziaEngine,
    binding: NeziaGameParamBindingId,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        ok_or_invalid(engine.inner.unbind_game_param(binding.to_core()))
    })
}
