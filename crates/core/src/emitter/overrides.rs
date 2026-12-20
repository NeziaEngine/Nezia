//! Source Override (エミッターごとの Clip 設定の上書き)。
//! 設計は `docs/design/core/sound-object.md`「Source Override はエミッターの設定」。
//!
//! Unity の「Source 側で Clip の値を上書きする」設定を、再生コマンドに毎回載せずに
//! **エミッターに保存** する。上書きの表はサウンドスレッドが持ち (スロット番号で引く)、
//! 発音時に「マスクが立っている項目だけ」Clip の定義の写しへ上書きする。
//! そのため Event から鳴らしたとき (9d) にも同じ上書きが効く。
//!
//! 更新は Inspector で値を変えたときだけ起きる想定なので、コマンドで送る (再生と同じ
//! キューを通るので、「上書き → 再生」の順序がそのまま守られる)。

use crate::entity::EntityId;
use crate::sound_object::{CLIP_FLAG_LOOP, CLIP_FLAG_SPATIAL, ClipDef, model_to_u8};
use crate::spatial::{AttenuationCurveId, AttenuationModel};

/// 3D 設定の上書き。`enabled = false` なら 2D で鳴らす (距離の値は使わない)。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpatialOverride {
    pub enabled: bool,
    pub model: AttenuationModel,
    pub min_distance: f32,
    pub max_distance: f32,
    pub rolloff: f32,
}

/// エミッターの Source Override。`None` の項目は Clip の値をそのまま使う。
///
/// 音量・ピッチは上書きではなく、再生時の倍率 (`play_sound` の `volume_scale` /
/// `pitch_scale`) とエミッターの gain / pitch で扱う。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct EmitterOverride {
    /// 出力バス。発音時に消えていればマスターへ流す。
    pub output_bus: Option<EntityId>,
    pub looping: Option<bool>,
    pub priority: Option<u8>,
    pub spatial: Option<SpatialOverride>,
    /// `[0.0, 1.0]`。
    pub doppler_level: Option<f32>,
    /// カスタム減衰カーブ (`model = Custom` のとき使われる)。
    pub curve: Option<AttenuationCurveId>,
}

pub(crate) const OV_OUTPUT_BUS: u8 = 1 << 0;
pub(crate) const OV_LOOP: u8 = 1 << 1;
pub(crate) const OV_PRIORITY: u8 = 1 << 2;
pub(crate) const OV_SPATIAL: u8 = 1 << 3;
pub(crate) const OV_DOPPLER: u8 = 1 << 4;
pub(crate) const OV_CURVE: u8 = 1 << 5;

/// サウンドスレッドが持つ上書きの 1 行 (40 B)。`mask` が 0 なら上書きなし。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct OverrideRow {
    pub mask: u8,
    pub looping: bool,
    pub priority: u8,
    pub spatial: bool,
    pub model: u8,
    pub output_bus: EntityId,
    pub min_distance: f32,
    pub max_distance: f32,
    pub rolloff: f32,
    pub doppler_level: f32,
    /// メインが登録時に解決したカーブの index。
    pub curve_index: u32,
}

impl OverrideRow {
    pub(crate) const NONE: Self = Self {
        mask: 0,
        looping: false,
        priority: 128,
        spatial: false,
        model: 0,
        output_bus: EntityId {
            index: 0,
            generation: 0,
        },
        min_distance: 1.0,
        max_distance: 500.0,
        rolloff: 1.0,
        doppler_level: 1.0,
        curve_index: crate::spatial::CURVE_INDEX_NONE,
    };

    /// `curve_index` はメインが `o.curve` を解決した値 (`o.curve` が `None` なら未使用)。
    pub(crate) fn from_override(o: &EmitterOverride, curve_index: u32) -> Self {
        let mut r = Self::NONE;
        if let Some(b) = o.output_bus {
            r.mask |= OV_OUTPUT_BUS;
            r.output_bus = b;
        }
        if let Some(l) = o.looping {
            r.mask |= OV_LOOP;
            r.looping = l;
        }
        if let Some(p) = o.priority {
            r.mask |= OV_PRIORITY;
            r.priority = p;
        }
        if let Some(s) = o.spatial {
            r.mask |= OV_SPATIAL;
            r.spatial = s.enabled;
            r.model = model_to_u8(s.model);
            r.min_distance = s.min_distance;
            r.max_distance = s.max_distance;
            r.rolloff = s.rolloff;
        }
        if let Some(d) = o.doppler_level {
            r.mask |= OV_DOPPLER;
            r.doppler_level = d;
        }
        if o.curve.is_some() {
            r.mask |= OV_CURVE;
            r.curve_index = curve_index;
        }
        r
    }

    /// マスクが立っている項目だけ、Clip の定義の写しとカーブ index に上書きする。
    #[inline]
    pub(crate) fn apply(&self, def: &mut ClipDef, curve_index: &mut u32) {
        if self.mask == 0 {
            return;
        }
        if self.mask & OV_OUTPUT_BUS != 0 {
            def.output_bus = self.output_bus;
        }
        if self.mask & OV_LOOP != 0 {
            set_flag(&mut def.flags, CLIP_FLAG_LOOP, self.looping);
        }
        if self.mask & OV_PRIORITY != 0 {
            def.priority = self.priority;
        }
        if self.mask & OV_SPATIAL != 0 {
            set_flag(&mut def.flags, CLIP_FLAG_SPATIAL, self.spatial);
            def.model = self.model;
            def.min_distance = self.min_distance;
            def.max_distance = self.max_distance;
            def.rolloff = self.rolloff;
        }
        if self.mask & OV_DOPPLER != 0 {
            def.doppler_level = self.doppler_level;
        }
        if self.mask & OV_CURVE != 0 {
            *curve_index = self.curve_index;
        }
    }
}

fn set_flag(flags: &mut u8, bit: u8, on: bool) {
    if on {
        *flags |= bit;
    } else {
        *flags &= !bit;
    }
}

/// 上書きの表 (サウンドスレッド、スロット番号で引く)。起動時に `max_emitters` 行を確保する。
pub(crate) struct OverrideTable {
    rows: Box<[OverrideRow]>,
}

impl OverrideTable {
    pub(crate) fn new(max_emitters: usize) -> Self {
        Self {
            rows: vec![OverrideRow::NONE; max_emitters].into_boxed_slice(),
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        crate::memory::boxed_slice_bytes(&self.rows)
    }

    #[inline]
    pub(crate) fn get(&self, slot: u32) -> &OverrideRow {
        self.rows.get(slot as usize).unwrap_or(&OverrideRow::NONE)
    }

    pub(crate) fn set(&mut self, slot: u32, row: OverrideRow) {
        if let Some(r) = self.rows.get_mut(slot as usize) {
            *r = row;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_fits_and_only_masked_fields_are_applied() {
        assert!(std::mem::size_of::<OverrideRow>() <= 40);
        let bus = EntityId {
            index: 3,
            generation: 1,
        };
        let o = EmitterOverride {
            output_bus: Some(bus),
            looping: Some(true),
            spatial: Some(SpatialOverride {
                enabled: false,
                model: AttenuationModel::Linear,
                min_distance: 2.0,
                max_distance: 9.0,
                rolloff: 1.0,
            }),
            ..Default::default()
        };
        let row = OverrideRow::from_override(&o, 99);
        let mut def = ClipDef {
            flags: CLIP_FLAG_SPATIAL,
            priority: 7,
            doppler_level: 0.3,
            ..ClipDef::EMPTY
        };
        let mut curve = 5;
        row.apply(&mut def, &mut curve);
        assert_eq!(def.output_bus, bus);
        assert!(def.looping());
        assert!(!def.spatial(), "2D に上書き");
        assert_eq!(def.max_distance, 9.0);
        assert_eq!(def.priority, 7, "上書きしていない項目は Clip のまま");
        assert_eq!(def.doppler_level, 0.3);
        assert_eq!(curve, 5, "カーブは上書きしていない");

        let mut def2 = def;
        OverrideRow::NONE.apply(&mut def2, &mut curve);
        assert_eq!(def2, def);
    }
}
