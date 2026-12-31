//! ゲームパラメータ: ゲームの値で、鳴っている音の音量・ピッチ・こもりを連続的に変える。
//! 設計は `docs/design/core/game-parameter.md`。
//!
//! | 面 | 型 | 役割 |
//! |---|---|---|
//! | 制御 | [`ParamHost`] | 値の種類・カーブ・エミッターの上書きの登録簿 |
//! | 共有 | [`ParamShared`] | 目標の値 (atomic) と、使い終わった番号の返却ビット |
//! | サウンド | [`ParamWorld`] | いまの値の列と、つなぎを持つボイスだけの列、バスのつなぎの列 |
//!
//! **最初の値を登録するまで何も確保しない。** 登録した時点で制御側が一式を確保し、サウンド
//! スレッドへ渡す ([`param_channel`])。
//!
//! 値の番号は 1 つの空間にまとめる: `0..max_params` が全体の値、その後ろがエミッターの上書き。
//! つなぎは番号だけを持つので、全体の値か上書きかを区別せずに引ける。

use crate::dictionary::LogicalId;
use crate::effect::EffectId;
use crate::entity::EntityId;

mod curve;
mod host;
mod shared;
mod world;

pub(crate) use curve::CurveTable;
pub use curve::{GameParamCurveId, GameParamTarget};
pub(crate) use host::ParamHost;
pub(crate) use shared::{ParamShared, ParamSink, param_channel};
pub(crate) use world::{MAX_PARAMS, ParamOutput, ParamWorld};

/// Clip 1 件につなげる数の上限。
pub const MAX_CLIP_PARAMS: usize = 4;

/// 登録できるカーブの数の上限。
pub const MAX_PARAM_CURVES: usize = 4096;

/// バスの音量とエフェクトのパラメータへのつなぎの、合計の上限。
pub const MAX_BUS_PARAMS: usize = 64;

/// ゲームパラメータのハンドル。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GameParamId {
    pub index: u32,
    pub generation: u32,
}

/// バスの音量・エフェクトのパラメータへのつなぎのハンドル。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GameParamBindingId {
    pub index: u32,
    pub generation: u32,
}

/// 値をどこから取るか。
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GameParamSource {
    /// ゲームが `set_game_param` / `set_emitter_game_param` で書く。
    #[default]
    Game = 0,
    /// リスナーまでの距離 (フォーカス補正込み)。2D のボイスとバスでは `default` を使う。
    Distance = 1,
    /// 音源の正面とリスナーの方向のなす角 (`0..=180` 度)。2D のボイスとバスでは `default` を使う。
    Direction = 2,
}

/// ゲームパラメータの定義 (登録用)。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GameParamDef {
    /// 値の範囲。範囲外の値は丸める。`min < max` であること。
    pub min: f32,
    pub max: f32,
    /// 書くまでの値。
    pub default: f32,
    /// 値が上がる / 下がるとき、範囲の端から端まで動くのにかかる秒数。`0.0` で即座に変わる。
    /// `source` が `Game` のときだけ効く。
    pub rise_seconds: f32,
    pub fall_seconds: f32,
    pub source: GameParamSource,
    /// 名前 (`find_game_param` / `*_by_name` で引く)。Event やサウンドの名前とは別に扱うので、
    /// 同じ名前でもよい。登録済みのゲームパラメータと重なると、登録に失敗する。
    pub name: Option<LogicalId>,
}

impl GameParamDef {
    /// ゲームが書く、名前のない値。上がる・下がる時間は 0.1 秒。
    #[must_use]
    pub fn new(min: f32, max: f32, default: f32) -> Self {
        Self {
            min,
            max,
            default,
            rise_seconds: 0.1,
            fall_seconds: 0.1,
            source: GameParamSource::Game,
            name: None,
        }
    }

    fn is_valid(&self) -> bool {
        let time = |t: f32| t.is_finite() && t >= 0.0;
        (self.max - self.min).is_finite()
            && self.min < self.max
            && self.default.is_finite()
            && time(self.rise_seconds)
            && time(self.fall_seconds)
    }
}

/// Clip のつなぎ (どの値を、どのカーブで)。何を動かすかはカーブが持つ。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClipParam {
    pub param: GameParamId,
    pub curve: GameParamCurveId,
}

/// つなぎの 1 件 (番号に解決したもの)。`value` は値の番号。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ParamLink {
    pub value: u16,
    pub curve: u16,
}

impl ParamLink {
    pub(crate) const NONE: Self = Self {
        value: u16::MAX,
        curve: u16::MAX,
    };

    #[inline]
    pub(crate) fn is_none(self) -> bool {
        self.value == u16::MAX
    }
}

/// Clip / ボイス 1 つ分のつなぎ (前詰め)。
pub(crate) type ParamLinks = [ParamLink; MAX_CLIP_PARAMS];
pub(crate) const NO_LINKS: ParamLinks = [ParamLink::NONE; MAX_CLIP_PARAMS];

/// バス側のつなぎ先。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum BusTarget {
    Gain(EntityId),
    Effect { id: EffectId, param: u8 },
}

/// バス側のつなぎの 1 件。バスは全体の値だけを使うので、値の番号は変わらない。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct BusParam {
    pub target: BusTarget,
    pub link: ParamLink,
}

const _: () = assert!(std::mem::size_of::<BusParam>() == 16);

/// サウンドスレッドが値を求めるための定義。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ParamRule {
    pub source: GameParamSource,
    /// `Game`: 上がる / 下がる速さ (範囲を 1 としたときの毎秒)。
    /// 自動の値: 範囲の下端と、幅の逆数。
    pub a: f32,
    pub b: f32,
}

/// サウンドスレッドへ送る変更 (`Command::Param`)。再生と同じ列を通り、呼んだ順に反映される。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ParamCommand {
    /// 値の種類を使い始める。
    Install {
        index: u16,
        rule: ParamRule,
    },
    /// 値の種類 / カーブを、鳴っている音が使い終わったら返す。
    RetireParam {
        index: u16,
    },
    /// カーブは数が多いので、64 本ぶんを 1 件にまとめる (`mask` のビット `i` が番号 `word * 64 + i`)。
    RetireCurves {
        word: u16,
        mask: u64,
    },
    /// エミッターに上書きを付ける / 外す。`value` は値の番号。
    Attach {
        value: u16,
        emitter_slot: u32,
        param: u16,
    },
    Detach {
        value: u16,
    },
    /// バスのつなぎを付ける / 外す。`index` はつなぎの番号。
    BindBus {
        index: u16,
        bus: BusParam,
    },
    UnbindBus {
        index: u16,
    },
}
