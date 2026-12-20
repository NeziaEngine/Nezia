//! サウンドオブジェクト (Clip / Random Container)。設計は `docs/design/core/sound-object.md`。
//!
//! - **登録簿** (`SoundObjectWorld`、メインスレッド): 世代付きスロット。Clip と Container を
//!   同じ ID 空間 ([`SoundId`]) で扱う。Container の子は親より先に登録されていなければならない
//!   (参照関係は構造上 DAG になり、循環の検出は不要)。
//! - **Clip の定義表** (`ClipTable`): 1 件 64 B の [`ClipDef`] を 256 件ずつのチャンクに分け、
//!   `ArcSwap` でサウンドスレッドと共有する。再生コマンドは「どの Clip を鳴らすか」だけを運び、
//!   鳴り方 (音量・ピッチ・ループ・優先度・バス・3D) はサウンドスレッドが定義表から読む。

mod table;
mod world;

pub(crate) use table::{ClipTable, ClipTableReader};
pub(crate) use world::SoundObjectWorld;

use crate::buffer_pool::BufferId;
use crate::entity::EntityId;
use crate::spatial::{AttenuationCurveId, AttenuationModel};

/// サウンドオブジェクト (Clip / Container) のハンドル。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SoundId {
    pub index: u32,
    pub generation: u32,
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
    /// 出力先バス。`None` ならマスター。
    pub output_bus: Option<EntityId>,
    /// 3D 設定。`None` なら 2D。
    pub spatial: Option<ClipSpatial>,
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
            output_bus: None,
            spatial: None,
        }
    }
}

/// サウンドスレッドと共有する Clip の定義。**1 件 64 B 以内** (キャッシュライン 1 本)。
///
/// 再生時は 1 件をランダムに引いて全フィールドを使うので、SoA ではなく 1 件をまとめて置く
/// (`ecs.md`「データ構造の使い分け」)。エフェクト / Send の雛形の範囲とコーンは 9c-2 / 12 で使う。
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
    pub buffer_index: u32,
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
    /// 予約: コーン (半角 cos ×2 を i16、外側の音量 / LPF を u8)、エフェクト / Send の範囲。
    pub _reserved: [u8; 8],
}

const _: () = assert!(std::mem::size_of::<ClipDef>() <= 64);

pub(crate) const CLIP_KIND_EMPTY: u8 = 0;
pub(crate) const CLIP_KIND_CLIP: u8 = 1;
pub(crate) const CLIP_FLAG_LOOP: u8 = 1 << 0;
pub(crate) const CLIP_FLAG_SPATIAL: u8 = 1 << 1;

impl ClipDef {
    pub(crate) const EMPTY: Self = Self {
        generation: 0,
        kind: CLIP_KIND_EMPTY,
        flags: 0,
        priority: 128,
        model: 0,
        buffer_index: 0,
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
        _reserved: [0; 8],
    };

    pub(crate) fn from_params(p: &ClipParams, generation: u32, master: EntityId) -> Self {
        let mut flags = 0;
        if p.looping {
            flags |= CLIP_FLAG_LOOP;
        }
        let mut def = Self {
            generation,
            kind: CLIP_KIND_CLIP,
            flags,
            priority: p.priority,
            buffer_index: p.buffer.index,
            volume: p.volume,
            pitch: p.pitch,
            output_bus: p.output_bus.unwrap_or(master),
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
    pub(crate) fn attenuation_model(&self) -> AttenuationModel {
        model_from_u8(self.model)
    }
}

fn model_to_u8(m: AttenuationModel) -> u8 {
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
