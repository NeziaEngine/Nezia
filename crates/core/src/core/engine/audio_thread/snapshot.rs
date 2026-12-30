//! Phase 3-2: Mixer Snapshot のサウンドスレッド側適用ロジック。
//!
//! `Command::ApplySnapshot` 受信時に Snapshot を ID 解決 + 現在値キャプチャして
//! `ActiveSnapshot` に展開し、毎コールバックで lerp して各 *World に書き戻す。

use std::sync::Arc;

use arc_swap::ArcSwap;

use crate::bus::BusWorld;
use crate::effect::{
    CompressorParam, CompressorWorld, EffectWorld, EffectWorlds, HpfParam, HpfWorld, LimiterParam,
    LimiterWorld, LpfParam, LpfWorld, PeakingEqParam, PeakingEqWorld, ReverbParam, ReverbWorld,
};
use crate::source::SourceWorld;

/// `Command::ApplySnapshot` 処理本体。Snapshot を resolve + 全エントリを ID 解決 +
/// 現在値キャプチャして `ActiveSnapshot` に展開する。
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_snapshot(
    id: crate::snapshot::SnapshotId,
    fade_samples: u64,
    shared_snapshots: &Arc<ArcSwap<Vec<Option<Arc<crate::snapshot::Snapshot>>>>>,
    active: &mut crate::snapshot::ActiveSnapshot,
    bus_world: &BusWorld,
    source_world: &SourceWorld,
    effect_world: &EffectWorld,
    worlds: &EffectWorlds,
) {
    let snapshots = shared_snapshots.load();
    let Some(snapshot) = snapshots.get(id.index as usize).and_then(|s| s.as_ref()) else {
        return;
    };

    // 既存の進行中補間を破棄して再構築する (interrupt-and-restart)。
    active.clear();
    active.fade_total_samples = fade_samples;
    active.fade_remaining_samples = fade_samples;
    active.completion = Some(id);

    // ── バスゲイン ──
    for entry in &snapshot.bus_gains {
        if let Some(dense) = bus_world.resolve(entry.bus) {
            let from = bus_world.gains()[dense];
            active.bus_gain_id.push(entry.bus);
            active.bus_gain_from.push(from);
            active.bus_gain_to.push(entry.gain);
        }
    }
    // ── バスミュート ──
    for entry in &snapshot.bus_muted {
        if bus_world.contains(entry.bus) {
            active.bus_muted_id.push(entry.bus);
            active.bus_muted_to.push(entry.muted);
            active.bus_muted_applied.push(false);
        }
    }
    // ── Send gain (Phase 3-3 / source 起点も対応) ──
    for entry in &snapshot.send_gains {
        if let Some((bus_dense, slot)) = bus_world.resolve_send(entry.send) {
            let from = bus_world.send_gain_at(bus_dense, slot).unwrap_or(0.0);
            active.send_gain_id.push(entry.send);
            active.send_gain_from.push(from);
            active.send_gain_to.push(entry.gain);
        } else if let Some((src_dense, slot)) = source_world.resolve_send(entry.send) {
            let from = source_world.send_gain_at(src_dense, slot).unwrap_or(0.0);
            active.send_gain_id.push(entry.send);
            active.send_gain_from.push(from);
            active.send_gain_to.push(entry.gain);
        }
    }
    // ── エフェクトパラメータ ──
    for entry in &snapshot.effect_params {
        let Some(meta_dense) = effect_world.resolve(entry.effect) else {
            continue;
        };
        let kind = effect_world.kinds()[meta_dense];
        let state_index = effect_world.state_indices()[meta_dense];
        // kind 不一致は no-op (ユーザー側の指定ミス)。
        let from = match (kind, entry.kind) {
            (crate::effect::EffectKind::Lpf, crate::snapshot::SnapshotEffectKind::Lpf) => {
                read_lpf_param(&worlds.lpf, state_index, entry.param)
            }
            (crate::effect::EffectKind::Hpf, crate::snapshot::SnapshotEffectKind::Hpf) => {
                read_hpf_param(&worlds.hpf, state_index, entry.param)
            }
            (crate::effect::EffectKind::Reverb, crate::snapshot::SnapshotEffectKind::Reverb) => {
                read_reverb_param(&worlds.reverb, state_index, entry.param)
            }
            (
                crate::effect::EffectKind::Compressor,
                crate::snapshot::SnapshotEffectKind::Compressor,
            ) => read_compressor_param(&worlds.compressor, state_index, entry.param),
            (
                crate::effect::EffectKind::PeakingEq,
                crate::snapshot::SnapshotEffectKind::PeakingEq,
            ) => read_peq_param(&worlds.peq, state_index, entry.param),
            (crate::effect::EffectKind::Limiter, crate::snapshot::SnapshotEffectKind::Limiter) => {
                read_limiter_param(&worlds.limiter, state_index, entry.param)
            }
            _ => continue,
        };
        // 種別にないパラメータ番号を大量に指定されても、事前確保の範囲を超えない。
        if active.effect_kind.len() == active.effect_kind.capacity() {
            break;
        }
        active.effect_kind.push(entry.kind);
        active.effect_id.push(entry.effect);
        active.effect_param.push(entry.param);
        active.effect_from.push(from);
        active.effect_to.push(entry.value);
    }

    // fade_samples = 0 のときは active.is_active() が
    // has_pending_bool_changes / 補間有 のいずれかで true になり、続く
    // tick_snapshot_interpolation で即時適用される (`fade_total=0` で `t=1.0` 計算)。
}

/// 1 コールバック分 (`samples` フレーム) 進めて補間値を BusWorld / 各 *World に書き戻す。
/// フェードが終わったら、その Snapshot の ID を返す (`SnapshotFadeCompleted` の通知用)。
pub(super) fn tick_snapshot_interpolation(
    active: &mut crate::snapshot::ActiveSnapshot,
    samples: u64,
    bus_world: &mut BusWorld,
    source_world: &mut SourceWorld,
    effect_world: &EffectWorld,
    worlds: &mut EffectWorlds,
) -> Option<crate::snapshot::SnapshotId> {
    // 進行率 t を計算。fade_total_samples == 0 のときは即時 (t = 1.0)。
    let t = if active.fade_total_samples == 0 {
        1.0_f32
    } else {
        let consumed = active
            .fade_total_samples
            .saturating_sub(active.fade_remaining_samples);
        let next_consumed = (consumed + samples).min(active.fade_total_samples);
        next_consumed as f32 / active.fade_total_samples as f32
    };

    // 残りサンプルを減算。
    if active.fade_remaining_samples > samples {
        active.fade_remaining_samples -= samples;
    } else {
        active.fade_remaining_samples = 0;
    }

    // ── バスゲイン lerp (dB 空間で線形補間) ──
    // 線形ゲイン空間で lerp すると人間の聴覚 (対数) と一致せず、
    // 「序盤ほぼ変化なし → 終盤急減」と感じる。dB 空間で lerp することで
    // 聴感的に一様なフェードになる (Unity AudioMixer と互換)。
    for i in 0..active.bus_gain_id.len() {
        let Some(dense) = bus_world.resolve(active.bus_gain_id[i]) else {
            continue;
        };
        let from = active.bus_gain_from[i];
        let to = active.bus_gain_to[i];
        let v = lerp_db_gain(from, to, t);
        bus_world.write_gain_by_dense(dense, v);
    }

    // ── Send gain lerp (Phase 3-3、dB 空間でバスゲインと同じ補間) ──
    for i in 0..active.send_gain_id.len() {
        let send = active.send_gain_id[i];
        let from = active.send_gain_from[i];
        let to = active.send_gain_to[i];
        let v = lerp_db_gain(from, to, t);
        if let Some((dense, slot)) = bus_world.resolve_send(send) {
            bus_world.write_send_gain_by_dense(dense, slot, v);
        } else if let Some((dense, slot)) = source_world.resolve_send(send) {
            source_world.write_send_gain_by_dense(dense, slot, v);
        }
    }

    // ── バスミュート ──
    // 補間できない bool 値は **fade 完了時にのみ snap** する (Phase 3-2 設計)。
    // ユーザーが「フェードアウトしてからミュート」を実現したい場合は、同じ snapshot に
    // `set_bus_gain(0.0)` も併記することで gain が滑らかに 0 へ向かい、完了時にミュート
    // フラグが立つ。中点 (`t >= 0.5`) snap は時間差で gain と muted の整合が取れず
    // プチノイズの原因になるため採用しない。
    // 完了書き込みは下の fade_remaining == 0 ブロックで行う。

    // ── エフェクトパラメータ lerp ──
    for i in 0..active.effect_kind.len() {
        let Some(meta_dense) = effect_world.resolve(active.effect_id[i]) else {
            continue;
        };
        let state_dense = effect_world.state_indices()[meta_dense];
        let param = active.effect_param[i];
        let from = active.effect_from[i];
        let to = active.effect_to[i];
        let v = from + (to - from) * t;
        match active.effect_kind[i] {
            crate::snapshot::SnapshotEffectKind::Lpf => {
                if param == LpfParam::Cutoff as u8 {
                    worlds.lpf.set_cutoff(state_dense, v);
                } else if param == LpfParam::Q as u8 {
                    worlds.lpf.set_q(state_dense, v);
                }
            }
            crate::snapshot::SnapshotEffectKind::Hpf => {
                if param == HpfParam::Cutoff as u8 {
                    worlds.hpf.set_cutoff(state_dense, v);
                } else if param == HpfParam::Q as u8 {
                    worlds.hpf.set_q(state_dense, v);
                }
            }
            crate::snapshot::SnapshotEffectKind::Reverb => {
                if param == ReverbParam::RoomSize as u8 {
                    worlds.reverb.set_room_size(state_dense, v);
                } else if param == ReverbParam::Damping as u8 {
                    worlds.reverb.set_damping(state_dense, v);
                } else if param == ReverbParam::Wet as u8 {
                    worlds.reverb.set_wet(state_dense, v);
                } else if param == ReverbParam::Dry as u8 {
                    worlds.reverb.set_dry(state_dense, v);
                } else if param == ReverbParam::Width as u8 {
                    worlds.reverb.set_width(state_dense, v);
                }
            }
            crate::snapshot::SnapshotEffectKind::Compressor => {
                if param == CompressorParam::ThresholdDb as u8 {
                    worlds.compressor.set_threshold_db(state_dense, v);
                } else if param == CompressorParam::Ratio as u8 {
                    worlds.compressor.set_ratio(state_dense, v);
                } else if param == CompressorParam::AttackMs as u8 {
                    worlds.compressor.set_attack_ms(state_dense, v);
                } else if param == CompressorParam::ReleaseMs as u8 {
                    worlds.compressor.set_release_ms(state_dense, v);
                } else if param == CompressorParam::KneeDb as u8 {
                    worlds.compressor.set_knee_db(state_dense, v);
                } else if param == CompressorParam::MakeupDb as u8 {
                    worlds.compressor.set_makeup_db(state_dense, v);
                }
            }
            crate::snapshot::SnapshotEffectKind::PeakingEq => {
                if param == PeakingEqParam::CenterHz as u8 {
                    worlds.peq.set_center_hz(state_dense, v);
                } else if param == PeakingEqParam::Q as u8 {
                    worlds.peq.set_q(state_dense, v);
                } else if param == PeakingEqParam::GainDb as u8 {
                    worlds.peq.set_gain_db(state_dense, v);
                }
            }
            crate::snapshot::SnapshotEffectKind::Limiter => {
                if param == LimiterParam::CeilingDb as u8 {
                    worlds.limiter.set_ceiling_db(state_dense, v);
                } else if param == LimiterParam::ReleaseMs as u8 {
                    worlds.limiter.set_release_ms(state_dense, v);
                }
            }
        }
    }

    // fade 完了で全 muted を確実に適用 + clear。
    if active.fade_remaining_samples == 0 {
        for i in 0..active.bus_muted_id.len() {
            if !active.bus_muted_applied[i] {
                if let Some(dense) = bus_world.resolve(active.bus_muted_id[i]) {
                    bus_world.write_muted_by_dense(dense, active.bus_muted_to[i]);
                }
                active.bus_muted_applied[i] = true;
            }
        }
        let completed = active.completion.take();
        active.clear();
        return completed;
    }
    None
}

/// dB 空間で線形補間してから linear gain に戻す (Phase 3-2)。
/// 端点 (`t <= 0` / `t >= 1`) では正確に from / to を返す。
/// `from` / `to` が 0 (= -∞ dB) のとき内部で `1e-5` (= -100 dB) に floor して計算するが、
/// 端点では正確な 0 を返すため、フェード完了時は厳密に 0 になる。
#[inline]
fn lerp_db_gain(from: f32, to: f32, t: f32) -> f32 {
    if t >= 1.0 {
        return to;
    }
    if t <= 0.0 {
        return from;
    }
    if from == to {
        return from;
    }
    // -100 dB をフロアとして扱う (聴感上は完全な silence と区別不能)。
    const MIN_LIN: f32 = 1e-5;
    let from_db = 20.0 * from.max(MIN_LIN).log10();
    let to_db = 20.0 * to.max(MIN_LIN).log10();
    let v_db = from_db + (to_db - from_db) * t;
    10.0_f32.powf(v_db / 20.0)
}

#[inline]
fn read_lpf_param(world: &LpfWorld, state_dense: u32, param: u8) -> f32 {
    if param == LpfParam::Cutoff as u8 {
        world.cutoffs()[state_dense as usize]
    } else if param == LpfParam::Q as u8 {
        world.qs()[state_dense as usize]
    } else {
        0.0
    }
}

#[inline]
fn read_hpf_param(world: &HpfWorld, state_dense: u32, param: u8) -> f32 {
    if param == HpfParam::Cutoff as u8 {
        world.cutoffs()[state_dense as usize]
    } else if param == HpfParam::Q as u8 {
        world.qs()[state_dense as usize]
    } else {
        0.0
    }
}

#[inline]
fn read_compressor_param(world: &CompressorWorld, state_dense: u32, param: u8) -> f32 {
    let Some((th, ratio, atk, rel, knee, makeup)) = world.params_at(state_dense) else {
        return 0.0;
    };
    if param == CompressorParam::ThresholdDb as u8 {
        th
    } else if param == CompressorParam::Ratio as u8 {
        ratio
    } else if param == CompressorParam::AttackMs as u8 {
        atk
    } else if param == CompressorParam::ReleaseMs as u8 {
        rel
    } else if param == CompressorParam::KneeDb as u8 {
        knee
    } else if param == CompressorParam::MakeupDb as u8 {
        makeup
    } else {
        0.0
    }
}

#[inline]
fn read_limiter_param(world: &LimiterWorld, state_dense: u32, param: u8) -> f32 {
    let Some((ceiling, release)) = world.params_at(state_dense) else {
        return 0.0;
    };
    if param == LimiterParam::CeilingDb as u8 {
        ceiling
    } else if param == LimiterParam::ReleaseMs as u8 {
        release
    } else {
        0.0
    }
}

#[inline]
fn read_peq_param(world: &PeakingEqWorld, state_dense: u32, param: u8) -> f32 {
    let i = state_dense as usize;
    if param == PeakingEqParam::CenterHz as u8 {
        world.center_hzs().get(i).copied().unwrap_or(0.0)
    } else if param == PeakingEqParam::Q as u8 {
        world.qs().get(i).copied().unwrap_or(0.0)
    } else if param == PeakingEqParam::GainDb as u8 {
        world.gain_dbs().get(i).copied().unwrap_or(0.0)
    } else {
        0.0
    }
}

#[inline]
fn read_reverb_param(world: &ReverbWorld, state_dense: u32, param: u8) -> f32 {
    let Some((rs, dp, wet, dry, width)) = world.params_at(state_dense) else {
        return 0.0;
    };
    if param == ReverbParam::RoomSize as u8 {
        rs
    } else if param == ReverbParam::Damping as u8 {
        dp
    } else if param == ReverbParam::Wet as u8 {
        wet
    } else if param == ReverbParam::Dry as u8 {
        dry
    } else if param == ReverbParam::Width as u8 {
        width
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::lerp_db_gain;

    fn approx(a: f32, b: f32, eps: f32) -> bool {
        (a - b).abs() <= eps
    }

    #[test]
    fn db_lerp_returns_exact_endpoints() {
        assert!(approx(lerp_db_gain(1.0, 0.0, 0.0), 1.0, 1e-6));
        assert!(approx(lerp_db_gain(1.0, 0.0, 1.0), 0.0, 1e-6));
        assert!(approx(lerp_db_gain(0.5, 0.25, 0.0), 0.5, 1e-6));
        assert!(approx(lerp_db_gain(0.5, 0.25, 1.0), 0.25, 1e-6));
    }

    #[test]
    fn db_lerp_no_change_when_from_eq_to() {
        assert!(approx(lerp_db_gain(0.7, 0.7, 0.0), 0.7, 1e-6));
        assert!(approx(lerp_db_gain(0.7, 0.7, 0.5), 0.7, 1e-6));
        assert!(approx(lerp_db_gain(0.7, 0.7, 1.0), 0.7, 1e-6));
    }

    #[test]
    fn db_lerp_midpoint_below_linear() {
        // 1.0 (= 0 dB) → 0.5 (= -6.02 dB) の中点。
        // 線形空間: 0.75。dB 空間: 約 0.707 (= -3 dB)。
        // dB 空間補間は線形より小さい値になる (聴感的に半分まで下がる timing が早い)。
        let mid = lerp_db_gain(1.0, 0.5, 0.5);
        assert!(
            mid < 0.75,
            "dB lerp midpoint should be < linear (0.75), got {mid}"
        );
        // -3 dB ≈ 1/√2
        assert!(approx(mid, std::f32::consts::FRAC_1_SQRT_2, 1e-3));
    }

    #[test]
    fn db_lerp_to_zero_floors_then_snaps_at_endpoint() {
        // from=1.0, to=0.0 で fade。
        // 中盤は MIN_LIN floor に従い -∞ ではなく -100 dB へ向かうが、
        // t=1.0 では厳密に 0.0 を返す (snap)。
        let mid = lerp_db_gain(1.0, 0.0, 0.5);
        assert!(
            mid > 0.0 && mid < 0.01,
            "midpoint should be near silence, got {mid}"
        );
        assert_eq!(lerp_db_gain(1.0, 0.0, 1.0), 0.0, "endpoint must be exact 0");
    }

    #[test]
    fn db_lerp_from_zero_starts_at_silence() {
        // fade-in: 0.0 → 1.0。
        // 開始は厳密に 0.0、終端は厳密に 1.0、中盤は対数的に立ち上がる。
        assert_eq!(lerp_db_gain(0.0, 1.0, 0.0), 0.0);
        assert_eq!(lerp_db_gain(0.0, 1.0, 1.0), 1.0);
        let mid = lerp_db_gain(0.0, 1.0, 0.5);
        // dB lerp from -100 to 0 at t=0.5 → -50 dB ≈ 0.00316
        assert!(mid > 0.0 && mid < 0.01);
    }

    #[test]
    fn db_lerp_clamps_t_out_of_range() {
        // t < 0 / t > 1 でも端点に clamp される。
        assert_eq!(lerp_db_gain(1.0, 0.0, -0.5), 1.0);
        assert_eq!(lerp_db_gain(1.0, 0.0, 1.5), 0.0);
    }
}
