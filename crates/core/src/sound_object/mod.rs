//! サウンドオブジェクト (Clip と、Random / Switch / Sequence Container)。設計は `docs/design/core/sound-object.md`。
//!
//! - **登録簿** (`SoundObjectWorld`、メインスレッド): 世代付きスロット。Clip と Container を
//!   同じ ID 空間 ([`SoundId`]) で扱う。Container の子は親より先に登録されていなければならない
//!   (参照関係は構造上 DAG になり、循環の検出は不要)。
//! - **Clip の定義表** (`ClipTable`): 1 件 64 B の [`ClipDef`] を 256 件ずつのチャンクに分け、
//!   `ArcSwap` でサウンドスレッドと共有する。再生コマンドは「どの Clip を鳴らすか」だけを運び、
//!   鳴り方 (音量・ピッチ・ループ・優先度・バス・3D) はサウンドスレッドが定義表から読む。
//! - **エフェクト / Send の雛形** (`ChainTable`): 雛形を持つ Clip だけが 1 件 ([`ChainDef`]) を
//!   使う。サウンドスレッドは発音時に雛形からエフェクトと Send を作り、ボイスの終了時に回収する。

mod table;
mod world;

pub(crate) use table::{ChainTable, ChunkTableReader, ClipTable};
pub(crate) use world::{Resolved, ResolvedClip, SoundObjectWorld};

use crate::adpcm::AdpcmLayer;
use crate::buffer_pool::{BufferId, BufferKey};
use crate::bus::SendPosition;
use crate::effect::{EffectId, MAX_EFFECTS_PER_SOURCE};
use crate::entity::EntityId;
use crate::param::{ClipParam, MAX_CLIP_PARAMS, NO_LINKS, ParamLinks};
use crate::source::MAX_SENDS_PER_SOURCE;
use crate::spatial::{AttenuationCurveId, AttenuationModel, ConeDef};

/// サウンドスレッドが読む表一式 (Clip の定義と、エフェクト / Send の雛形)。
#[derive(Clone)]
pub(crate) struct SoundObjectReader {
    pub clips: ChunkTableReader<ClipDef>,
    pub chains: ChunkTableReader<ChainDef>,
}

/// Clip 1 件あたりのエフェクトの上限 (ボイスのエフェクトチェーンの長さと同じ)。
pub const MAX_CLIP_EFFECTS: usize = MAX_EFFECTS_PER_SOURCE;
/// Clip 1 件あたりの Send の上限 (ボイスの Send の本数と同じ)。
pub const MAX_CLIP_SENDS: usize = MAX_SENDS_PER_SOURCE;

/// Clip のエフェクトの雛形。ボイスの Pre-Spatial (モノラル) チェーンに入る。
///
/// ボイスに挿せる種類だけを持つ (Reverb / Compressor / Limiter はバス専用。Aux バスへの
/// Send で使う)。発音ごとにサウンドスレッドが作り、ボイスの終了時に回収する。
/// 作られたエフェクトをゲーム側から 1 つずつ操作する API は無い (変化させたい場合は
/// バスのエフェクトか Snapshot を使う)。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ClipEffect {
    Lpf {
        cutoff_hz: f32,
        q: f32,
    },
    Hpf {
        cutoff_hz: f32,
        q: f32,
    },
    PeakingEq {
        center_hz: f32,
        q: f32,
        gain_db: f32,
    },
}

/// Clip の Send の送り先。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ClipSendTarget {
    /// バス (Aux Send)。
    Bus(EntityId),
    /// バスに挿した Compressor の sidechain 入力 (ダッキングのトリガー)。
    /// 発音時に sidechain 駆動が自動で有効になる。
    CompressorSidechain(EffectId),
}

/// Clip の Send の雛形。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClipSend {
    /// 送り先。発音時に消えていれば、その Send だけ省く。
    pub target: ClipSendTarget,
    pub gain: f32,
    pub position: SendPosition,
}

/// サウンドオブジェクト (Clip / Container) のハンドル。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SoundId {
    pub index: u32,
    pub generation: u32,
}

/// Sequence Container (Continuous) の子の数の上限。入れ子の子を平らにした数で数える
/// (解決済みの子のリストを、再生ごとに固定長で確保しておくため)。
pub const MAX_SEQUENCE_CHILDREN: usize = 64;

/// Sequence Container (Continuous) の、子と子のつなぎ方。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SequenceJoin {
    /// 無音を `秒` はさむ。`0.0` ならサンプル単位ですき間なくつなぐ。
    Gap(f32),
    /// 前の子の終わりと次の子の始まりを `秒` 重ねる (等パワー)。どちらかの子の長さの半分が
    /// 上限。ストリーミングの子の前後では重ねず、すき間なくつなぐ (長さが分からないため)。
    Crossfade(f32),
}

/// Sequence Container (Continuous) の設定。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SequenceParams {
    pub join: SequenceJoin,
    /// 最後の子の次に、先頭の子へ戻る。
    pub looping: bool,
}

impl Default for SequenceParams {
    /// すき間なくつなぎ、ループしない。
    fn default() -> Self {
        Self {
            join: SequenceJoin::Gap(0.0),
            looping: false,
        }
    }
}

impl SequenceParams {
    /// 秒数が 0 以上の有限値か。
    pub(crate) fn is_valid(&self) -> bool {
        let (SequenceJoin::Gap(s) | SequenceJoin::Crossfade(s)) = self.join;
        s.is_finite() && s >= 0.0
    }
}

/// サウンドコーン (向きのある音)。エミッターの向き (`set_emitter_forward`) を軸に、内側では
/// 満額で鳴り、内角から外角へ向かって音量が下がり、こもっていく。
///
/// 値は登録時に範囲へ丸める (外角が内角より小さければ内角にそろえる)。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClipCone {
    /// 満額で鳴る範囲の角度 (度、`0..=360`)。軸をまたいだ全体の角度。
    pub inner_angle: f32,
    /// ここから外は `outer_gain` / `outer_lpf` がそのまま効く (度、`0..=360`)。
    pub outer_angle: f32,
    /// 外角の外での音量 (`0.0..=1.0`)。
    pub outer_gain: f32,
    /// 外角の外でのこもり (`0.0..=1.0`、1 で約 200 Hz まで落とす)。0 より大きいと、ステレオの
    /// 素材はモノラルにして鳴らす。
    pub outer_lpf: f32,
}

impl ClipCone {
    fn to_def(self) -> ConeDef {
        ConeDef::new(
            self.inner_angle,
            self.outer_angle,
            self.outer_gain,
            self.outer_lpf,
        )
    }
}

/// Clip の 3D 設定 (登録用)。
#[derive(Debug, Clone, Copy)]
pub struct ClipSpatial {
    pub model: AttenuationModel,
    pub min_distance: f32,
    pub max_distance: f32,
    pub rolloff: f32,
    /// `[0.0, 1.0]`。Unity `AudioSource.dopplerLevel` 互換。
    pub doppler_level: f32,
    /// `model = Custom` のときのカーブ。
    pub curve: Option<AttenuationCurveId>,
    /// サウンドコーン。`None` なら全方向に同じように鳴る。
    pub cone: Option<ClipCone>,
}

/// Clip の定義 (登録用の入力)。鳴り方は Clip が持つ (Clip-centric)。
#[derive(Debug, Clone, Copy)]
pub struct ClipParams {
    pub buffer: BufferId,
    pub volume: f32,
    pub pitch: f32,
    pub looping: bool,
    /// Voice Virtualization 用優先度 (0..=255、高いほど優先、既定 128)。
    pub priority: u8,
    /// 層つき ADPCM のバッファを鳴らすとき、音が小さくても使う層 (既定 `Base`)。
    /// コンプレッサーなどで後から大きく持ち上げる素材は、上げておく。
    pub min_layer: AdpcmLayer,
    /// 出力先バス。`None` ならマスター。
    pub output_bus: Option<EntityId>,
    /// 3D 設定。`None` なら 2D。
    pub spatial: Option<ClipSpatial>,
    /// エフェクトの雛形 (前詰め)。`add_effect` で追加する。
    pub effects: [Option<ClipEffect>; MAX_CLIP_EFFECTS],
    /// Send の雛形 (前詰め)。`add_send` で追加する。
    pub sends: [Option<ClipSend>; MAX_CLIP_SENDS],
    /// ゲームパラメータのつなぎ (前詰め)。`add_param` で追加する。
    pub params: [Option<ClipParam>; MAX_CLIP_PARAMS],
}

impl ClipParams {
    /// 2D・音量 1・ピッチ 1・ループなし・優先度 128・マスター出力の既定値。
    #[must_use]
    pub fn new(buffer: BufferId) -> Self {
        Self {
            buffer,
            volume: 1.0,
            pitch: 1.0,
            looping: false,
            priority: 128,
            min_layer: AdpcmLayer::Base,
            output_bus: None,
            spatial: None,
            effects: [None; MAX_CLIP_EFFECTS],
            sends: [None; MAX_CLIP_SENDS],
            params: [None; MAX_CLIP_PARAMS],
        }
    }

    /// エフェクトの雛形を末尾に足す。上限 (`MAX_CLIP_EFFECTS`) なら `false`。
    #[must_use]
    pub fn add_effect(&mut self, effect: ClipEffect) -> bool {
        push_first_free(&mut self.effects, effect)
    }

    /// Send の雛形を末尾に足す。上限 (`MAX_CLIP_SENDS`) なら `false`。
    #[must_use]
    pub fn add_send(&mut self, send: ClipSend) -> bool {
        push_first_free(&mut self.sends, send)
    }

    /// ゲームパラメータのつなぎを末尾に足す。上限 (`MAX_CLIP_PARAMS`) なら `false`。
    #[must_use]
    pub fn add_param(&mut self, param: ClipParam) -> bool {
        push_first_free(&mut self.params, param)
    }

    pub(crate) fn has_chain(&self) -> bool {
        self.effects.iter().any(Option::is_some)
            || self.sends.iter().any(Option::is_some)
            || self.params.iter().any(Option::is_some)
    }
}

fn push_first_free<T>(slots: &mut [Option<T>], v: T) -> bool {
    match slots.iter_mut().find(|s| s.is_none()) {
        Some(s) => {
            *s = Some(v);
            true
        }
        None => false,
    }
}

/// サウンドスレッドと共有するエフェクト / Send / ゲームパラメータの雛形 (雛形を持つ Clip だけが使う)。
///
/// 雛形の数はボイス側の上限 (チェーン 4 段・Send 4 本) で決まっているので、範囲ではなく
/// 固定長の 1 件にまとめる (空き件の再利用が単純で、断片化しない)。`owner` は持ち主の
/// Clip。表の件が再利用された直後に古い再生が読んでも、持ち主が違えば雛形を使わない。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ChainDef {
    pub owner: SoundId,
    pub effects: [Option<ClipEffect>; MAX_CLIP_EFFECTS],
    pub sends: [Option<ClipSend>; MAX_CLIP_SENDS],
    pub params: ParamLinks,
}

impl ChainDef {
    pub(crate) const EMPTY: Self = Self {
        owner: SoundId {
            index: u32::MAX,
            generation: 0,
        },
        effects: [None; MAX_CLIP_EFFECTS],
        sends: [None; MAX_CLIP_SENDS],
        params: NO_LINKS,
    };
}

// 8 (owner) + 16 × 4 (エフェクト) + 20 × 4 (Send) + 4 × 4 (ゲームパラメータ)。
const _: () = assert!(std::mem::size_of::<ChainDef>() <= 168);

/// `ClipDef::chain` の「雛形なし」。
pub(crate) const CHAIN_NONE: u32 = u32::MAX;

/// サウンドスレッドと共有する Clip の定義。**1 件 64 B 以内** (キャッシュライン 1 本)。
///
/// 再生時は 1 件をランダムに引いて全フィールドを使うので、SoA ではなく 1 件をまとめて置く
/// (`ecs.md`「データ構造の使い分け」)。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ClipDef {
    /// 登録時の世代。再生コマンドの世代と一致しなければ、その再生は失敗させる
    /// (解除後・再利用後の古い再生を弾く)。
    pub generation: u32,
    /// 0 = 空き / 1 = Clip。
    pub kind: u8,
    pub flags: u8,
    pub priority: u8,
    pub model: u8,
    pub buffer: BufferKey,
    pub volume: f32,
    pub pitch: f32,
    pub output_bus: EntityId,
    pub min_distance: f32,
    pub max_distance: f32,
    pub rolloff: f32,
    pub doppler_level: f32,
    /// カスタムカーブの ID (index / generation)。サウンドスレッドでは使わず、メインが
    /// 再生時に検証して解決済みの index をコマンドに載せる。
    pub curve: AttenuationCurveId,
    /// エフェクト / Send の雛形の位置 (`ChainTable`)。雛形が無ければ [`CHAIN_NONE`]。
    pub chain: u32,
    /// コーン (`CLIP_FLAG_CONE` が立っているときだけ有効)。
    pub cone: ConeDef,
}

const _: () = assert!(std::mem::size_of::<ClipDef>() <= 64);

pub(crate) const CLIP_KIND_EMPTY: u8 = 0;
pub(crate) const CLIP_KIND_CLIP: u8 = 1;
pub(crate) const CLIP_FLAG_LOOP: u8 = 1 << 0;
pub(crate) const CLIP_FLAG_SPATIAL: u8 = 1 << 1;
pub(crate) const CLIP_FLAG_CONE: u8 = 1 << 2;
/// `ClipParams::min_layer` を入れる 2 ビットの位置。
const CLIP_MIN_LAYER_SHIFT: u32 = 3;

impl ClipDef {
    pub(crate) const EMPTY: Self = Self {
        generation: 0,
        kind: CLIP_KIND_EMPTY,
        flags: 0,
        priority: 128,
        model: 0,
        buffer: BufferKey::NONE,
        volume: 1.0,
        pitch: 1.0,
        output_bus: EntityId {
            index: 0,
            generation: 0,
        },
        min_distance: 1.0,
        max_distance: 500.0,
        rolloff: 1.0,
        doppler_level: 1.0,
        curve: AttenuationCurveId {
            index: u32::MAX,
            generation: 0,
        },
        chain: CHAIN_NONE,
        cone: ConeDef::NONE,
    };

    pub(crate) fn min_layer(&self) -> AdpcmLayer {
        match self.flags >> CLIP_MIN_LAYER_SHIFT & 3 {
            0 => AdpcmLayer::Base,
            1 => AdpcmLayer::Mid,
            _ => AdpcmLayer::High,
        }
    }

    pub(crate) fn from_params(
        p: &ClipParams,
        generation: u32,
        master: EntityId,
        chain: u32,
    ) -> Self {
        let mut flags = (p.min_layer as u8) << CLIP_MIN_LAYER_SHIFT;
        if p.looping {
            flags |= CLIP_FLAG_LOOP;
        }
        let mut def = Self {
            generation,
            kind: CLIP_KIND_CLIP,
            flags,
            priority: p.priority,
            buffer: BufferKey::new(p.buffer),
            volume: p.volume,
            pitch: p.pitch,
            output_bus: p.output_bus.unwrap_or(master),
            chain,
            ..Self::EMPTY
        };
        if let Some(s) = p.spatial {
            def.flags |= CLIP_FLAG_SPATIAL;
            def.model = model_to_u8(s.model);
            def.min_distance = s.min_distance;
            def.max_distance = s.max_distance;
            def.rolloff = s.rolloff;
            def.doppler_level = s.doppler_level;
            if let Some(c) = s.curve {
                def.curve = c;
            }
            if let Some(c) = s.cone {
                def.flags |= CLIP_FLAG_CONE;
                def.cone = c.to_def();
            }
        }
        def
    }

    #[inline]
    pub(crate) fn looping(&self) -> bool {
        self.flags & CLIP_FLAG_LOOP != 0
    }

    #[inline]
    pub(crate) fn spatial(&self) -> bool {
        self.flags & CLIP_FLAG_SPATIAL != 0
    }

    #[inline]
    pub(crate) fn cone(&self) -> Option<ConeDef> {
        (self.flags & CLIP_FLAG_CONE != 0).then_some(self.cone)
    }

    #[inline]
    pub(crate) fn attenuation_model(&self) -> AttenuationModel {
        model_from_u8(self.model)
    }
}

pub(crate) fn model_to_u8(m: AttenuationModel) -> u8 {
    match m {
        AttenuationModel::None => 0,
        AttenuationModel::Linear => 1,
        AttenuationModel::InverseDistance => 2,
        AttenuationModel::Exponential => 3,
        AttenuationModel::Custom => 4,
    }
}

fn model_from_u8(v: u8) -> AttenuationModel {
    match v {
        1 => AttenuationModel::Linear,
        2 => AttenuationModel::InverseDistance,
        3 => AttenuationModel::Exponential,
        4 => AttenuationModel::Custom,
        _ => AttenuationModel::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_def_fits_cache_line_and_roundtrips_model() {
        assert!(std::mem::size_of::<ClipDef>() <= 64);
        for m in [
            AttenuationModel::None,
            AttenuationModel::Linear,
            AttenuationModel::InverseDistance,
            AttenuationModel::Exponential,
            AttenuationModel::Custom,
        ] {
            assert_eq!(model_from_u8(model_to_u8(m)), m);
        }
    }
}
