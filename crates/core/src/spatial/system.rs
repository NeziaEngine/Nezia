use std::f32::consts::FRAC_PI_4;
use std::sync::Arc;

use super::cone::FilteredVoiceWorld;
use super::curve::AttenuationCurve;
use super::world::{AttenuationModel, SpatialWorld};
use crate::emitter::EmitterResults;
use crate::param::ParamOutput;

/// SP-10: Doppler ピッチ倍率の許容範囲。
/// 上限はリスナー超音速・分母 0 近傍の発散を抑える。
/// 下限は近接時の極端な低ピッチを抑える。
/// Unity の `AudioSource.dopplerLevel` 効果幅もおおよそこの範囲に収まる。
const DOPPLER_PITCH_MIN: f32 = 0.5;
const DOPPLER_PITCH_MAX: f32 = 4.0;

/// 3D 空間ゲイン計算システム (空間計算 pass 2、ボイス単位)。
///
/// 幾何計算 (距離・方向・相対速度) は pass 1 (`EmitterSpatialSystem`) がエミッター単位で
/// 済ませている。ここではボイスごとに `results[emitter_slot]` を引き、ボイス自身の設定
/// (減衰モデル・カーブ・Doppler の強さ) を適用して `left_gains` / `right_gains` /
/// `doppler_pitches` に書く。`SourceMixingSystem::update()` より前に呼び出すこと。
pub struct SpatialSystem;

impl SpatialSystem {
    /// 全ボイスの空間ゲインとピッチ倍率を計算して `SpatialWorld` に書き込む。
    ///
    /// `vols` は `SourceWorld::vols()`、`n` はアクティブなボイス数。
    /// `curves` は curve registry の snapshot (`AttenuationModel::Custom` のとき参照)。
    pub(crate) fn compute_gains(
        world: &mut SpatialWorld,
        vols: &[f32],
        n: usize,
        curves: &[Option<Arc<AttenuationCurve>>],
        results: &EmitterResults,
    ) {
        for i in 0..n {
            Self::compute_voice(world, vols, i, curves, results);
        }
        // ゲームパラメータとコーンは使うボイスだけを回す (使わないボイスの仕事は増えない)。
        // こもりの量はコーンの分と足すので、コーンより先に求める。
        apply_params(world, results);
        for row in 0..world.filtered.len() {
            apply_cone(world, row, results);
        }
    }

    /// ボイス 1 体分の計算。Sequence がコールバックの途中で次の子を始めるときにも使う。
    #[inline]
    pub(crate) fn compute_gain_at(
        world: &mut SpatialWorld,
        vols: &[f32],
        i: usize,
        curves: &[Option<Arc<AttenuationCurve>>],
        results: &EmitterResults,
    ) {
        Self::compute_voice(world, vols, i, curves, results);
        let (emitter, spatial) = (world.emitter_slots[i], world.spatial_enabled[i]);
        if let Some(out) = world
            .params
            .installed()
            .and_then(|p| p.output_of(i, emitter, spatial, results))
        {
            apply_param_output(
                &mut world.left_gains,
                &mut world.right_gains,
                &mut world.doppler_pitches,
                &mut world.filtered,
                i,
                out,
            );
        }
        if let Some(row) = world.filtered.row_of(i) {
            apply_cone(world, row, results);
        }
    }

    /// コーン以外の計算。
    #[inline]
    fn compute_voice(
        world: &mut SpatialWorld,
        vols: &[f32],
        i: usize,
        curves: &[Option<Arc<AttenuationCurve>>],
        results: &EmitterResults,
    ) {
        let slot = world.emitter_slots[i] as usize;
        let gain = results.gain[slot];
        let pitch = results.pitch[slot];
        let enabled = world.spatial_enabled[i];
        apply_gains(
            world,
            vols,
            curves,
            i,
            enabled,
            results.dist[slot],
            results.local_x[slot],
            results.local_z[slot],
        );
        world.left_gains[i] *= gain;
        world.right_gains[i] *= gain;
        let level = world.doppler_levels[i];
        let doppler = if enabled && level > 0.0 {
            doppler_ratio(
                results.v_listener[slot],
                results.v_source[slot],
                level,
                world.sound_speed.max(1e-3),
            )
        } else {
            1.0
        };
        world.doppler_pitches[i] = doppler * pitch;
    }
}

/// ゲームパラメータの音量とピッチを掛け、こもりの量を LPF へ渡す。
fn apply_params(world: &mut SpatialWorld, results: &EmitterResults) {
    let SpatialWorld {
        params,
        emitter_slots,
        spatial_enabled,
        left_gains,
        right_gains,
        doppler_pitches,
        filtered,
        ..
    } = world;
    if let Some(p) = params.installed() {
        p.apply(emitter_slots, spatial_enabled, results, |i, out| {
            apply_param_output(left_gains, right_gains, doppler_pitches, filtered, i, out);
        });
    }
}

#[inline]
fn apply_param_output(
    left: &mut [f32],
    right: &mut [f32],
    pitch: &mut [f32],
    filtered: &mut FilteredVoiceWorld,
    i: usize,
    out: ParamOutput,
) {
    left[i] *= out.gain;
    right[i] *= out.gain;
    pitch[i] *= out.pitch;
    if let Some(amount) = out.low_pass {
        filtered.set_param_amount(i, amount);
    }
}

/// SP-11: コーンの音量をゲインに掛け、内蔵 LPF の係数を決める。2D のボイスにコーンは効かない。
#[inline]
fn apply_cone(world: &mut SpatialWorld, row: usize, results: &EmitterResults) {
    let i = world.filtered.voice_at(row);
    let slot = world.emitter_slots[i] as usize;
    let cos = world.spatial_enabled[i].then(|| results.cos_facing[slot]);
    let gain = world.filtered.update_row(row, cos);
    world.left_gains[i] *= gain;
    world.right_gains[i] *= gain;
}

/// SP-10: Doppler のピッチ倍率。
///
/// 物理式（OpenAL / 一般物理学準拠）: `f_obs / f_src = (c + v_l_toward) / (c - v_s_toward)`。
/// `v_*_toward` は対側に向かう速度成分（接近正・離反負）で、pass 1 がエミッター単位で
/// 計算済み。`level` (Unity `dopplerLevel`) で速度成分を線形スケールする。
#[inline]
fn doppler_ratio(v_l_toward: f32, v_s_toward: f32, level: f32, sound_speed: f32) -> f32 {
    if v_l_toward == 0.0 && v_s_toward == 0.0 {
        return 1.0;
    }
    let num = sound_speed + v_l_toward * level;
    let den = sound_speed - v_s_toward * level;
    // 超音速ソース接近で den <= 0 になると ratio が非物理的（負・発散）になるため
    // 最大ピッチへ張り付かせる。リスナーが超音速で離反する (num <= 0) ケースも同様に
    // 物理的に意味がないため最小ピッチへ張り付かせる。
    let ratio = if den <= 1e-3 {
        DOPPLER_PITCH_MAX
    } else if num <= 1e-3 {
        DOPPLER_PITCH_MIN
    } else {
        num / den
    };
    ratio.clamp(DOPPLER_PITCH_MIN, DOPPLER_PITCH_MAX)
}

/// ソース 1 体分のゲインを計算して `SpatialWorld` に書き込む。
///
/// `spatial_enabled` は呼出側が 1 度だけ load した値を渡す (`apply_doppler` と共有して
/// 2 重 load 回避)。
#[inline]
#[allow(clippy::too_many_arguments)]
fn apply_gains(
    world: &mut SpatialWorld,
    vols: &[f32],
    curves: &[Option<Arc<AttenuationCurve>>],
    i: usize,
    spatial_enabled: bool,
    dist: f32,
    local_x: f32,
    local_z: f32,
) {
    let vol = vols[i];

    if !spatial_enabled {
        world.left_gains[i] = vol;
        world.right_gains[i] = vol;
        return;
    }

    let model = world.attenuation_models[i];
    let dist_gain = if matches!(model, AttenuationModel::Custom) {
        // Phase 3-1: Custom Attenuation Curve。curve registry slot を引いて LUT サンプリング。
        // curve_index 未指定 / out-of-range / slot 空 のいずれも silent fallback (0.0)。
        let min_d = world.min_distances[i];
        let max_d = world.max_distances[i];
        let range = max_d - min_d;
        if range <= 0.0 {
            0.0
        } else {
            let curve_idx = world.curve_indices[i] as usize;
            match curves.get(curve_idx).and_then(|c| c.as_ref()) {
                Some(curve) => {
                    let t = ((dist - min_d) / range).clamp(0.0, 1.0);
                    curve.sample(t).max(0.0)
                }
                None => 0.0,
            }
        }
    } else {
        compute_attenuation(
            dist,
            model,
            world.min_distances[i],
            world.max_distances[i],
            world.rolloff_factors[i],
        )
    };

    // 水平面投影ベクトルの sin(azimuth) を直接パン値に使う。
    // 真前/真後ろで pan=0、真横で pan=±1。後方半球では真後ろに向かって滑らかにセンターへ戻る。
    // 前後の区別は付かない（前後混同）が、これは HRTF を導入するまでステレオでは原理的に解消できない。
    // 旧実装の atan2 + clamp は真後ろで full L↔R の不連続を生み、後方半球が常に飽和していた。
    let horiz = (local_x * local_x + local_z * local_z).sqrt();
    let pan = if horiz > 0.0 {
        (local_x / horiz).clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let angle = (pan + 1.0) * FRAC_PI_4;

    let base = vol * dist_gain;
    world.left_gains[i] = base * angle.cos();
    world.right_gains[i] = base * angle.sin();
}

/// 距離減衰ゲインを計算する。
#[inline]
fn compute_attenuation(
    dist: f32,
    model: AttenuationModel,
    min_dist: f32,
    max_dist: f32,
    rolloff: f32,
) -> f32 {
    let dist = dist.clamp(min_dist, max_dist);
    match model {
        AttenuationModel::None => 1.0,
        AttenuationModel::Linear => {
            let range = max_dist - min_dist;
            if range <= 0.0 {
                return 0.0;
            }
            (1.0 - rolloff * (dist - min_dist) / range).clamp(0.0, 1.0)
        }
        AttenuationModel::InverseDistance => {
            let denom = min_dist + rolloff * (dist - min_dist);
            if denom <= 0.0 {
                return 1.0;
            }
            (min_dist / denom).clamp(0.0, 1.0)
        }
        AttenuationModel::Exponential => {
            if min_dist <= 0.0 {
                return 1.0;
            }
            (dist / min_dist).powf(-rolloff).clamp(0.0, 1.0)
        }
        // Custom は apply_gains 内で handle されるためこの関数には到達しない。
        AttenuationModel::Custom => 1.0,
    }
}
