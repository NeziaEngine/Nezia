//! DSP エフェクトの spawn / despawn / param 適用。
//!
//! メインスレッドが事前発行した `EffectId` を使い、
//! 種別 World (Lpf/Hpf/Reverb 等) に state を確保 → メタ層 (`EffectWorld`) に登録 →
//! owner (Bus / Source) のチェーンに slot を追加、という 3 段階を一括で扱う。

use crate::bus::BusWorld;
use crate::bus::SendDestKind;
use crate::effect::{
    CompressorParam, EffectHost, EffectKind, EffectPosition, EffectWorld, EffectWorlds, HpfParam,
    LimiterParam, LpfParam, Owner, PeakingEqParam, ReverbParam,
};
use crate::effect::{EffectId, MAX_EFFECTS_PER_SOURCE, VoiceEffectPool};
use crate::metrics::EngineMetrics;
use crate::sound_object::{ChainDef, ClipEffect, ClipSendTarget};
use crate::source::SourceWorld;

/// エフェクトを生成する。
#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_effect(
    id: crate::effect::EffectId,
    target: EffectHost,
    kind: EffectKind,
    algo: u8,
    position: EffectPosition,
    bus_world: &mut BusWorld,
    source_world: &mut SourceWorld,
    effect_world: &mut EffectWorld,
    worlds: &mut EffectWorlds,
) {
    // 1. owner dense を解決。
    let owner = match target {
        EffectHost::Bus(bus_id) => match bus_world.resolve(bus_id) {
            Some(d) => Owner::Bus(d as u32),
            None => return,
        },
        EffectHost::Source(src_id) => {
            // Source 対象 + Reverb / Compressor / Limiter は Bus 専用 (Aux Bus + Send 経由で利用)。
            if matches!(
                kind,
                EffectKind::Reverb | EffectKind::Compressor | EffectKind::Limiter
            ) {
                return;
            }
            // Phase 2-3 では Source の Post-Spatial も未実装。
            if matches!(position, EffectPosition::Post) {
                return;
            }
            match source_world.resolve(src_id) {
                Some(d) => Owner::Source(d as u32),
                None => return,
            }
        }
    };

    // 2. 種別 World に state 確保。
    let state_index = match kind {
        EffectKind::Lpf => match worlds.lpf.spawn(id, 1000.0, 0.707) {
            Some(d) => d,
            None => return,
        },
        EffectKind::Hpf => match worlds.hpf.spawn(id, 200.0, 0.707) {
            Some(d) => d,
            None => return,
        },
        EffectKind::Reverb => match worlds.reverb.spawn(id) {
            Some(d) => d,
            None => return,
        },
        EffectKind::Compressor => match worlds.compressor.spawn(id) {
            Some(d) => d,
            None => return,
        },
        EffectKind::PeakingEq => match worlds.peq.spawn(id, 1000.0, 1.0, 0.0) {
            Some(d) => d,
            None => return,
        },
        EffectKind::Limiter => match worlds.limiter.spawn(id) {
            Some(d) => d,
            None => return,
        },
    };

    // 3. owner のチェーンに slot を追加。失敗したら state も巻き戻す。
    let slot_ok = match owner {
        Owner::Bus(d) => bus_world.push_effect(d as usize, position, id).is_some(),
        Owner::Source(d) => source_world.push_pre_effect(d as usize, id).is_some(),
    };
    if !slot_ok {
        // チェーン満杯。state を巻き戻す。
        match kind {
            EffectKind::Lpf => {
                let _ = worlds.lpf.despawn(state_index);
            }
            EffectKind::Hpf => {
                let _ = worlds.hpf.despawn(state_index);
            }
            EffectKind::Reverb => {
                let _ = worlds.reverb.despawn(state_index);
            }
            EffectKind::Compressor => {
                let _ = worlds.compressor.despawn(state_index);
            }
            EffectKind::PeakingEq => {
                let _ = worlds.peq.despawn(state_index);
            }
            EffectKind::Limiter => {
                let _ = worlds.limiter.despawn(state_index);
            }
        }
        return;
    }
    let slot = match owner {
        Owner::Bus(d) => match position {
            EffectPosition::Pre => bus_world.pre_chain_slice(d as usize).len() as u8 - 1,
            EffectPosition::Post => bus_world.post_chain_slice(d as usize).len() as u8 - 1,
        },
        Owner::Source(d) => source_world.pre_chain_slice(d as usize).len() as u8 - 1,
    };

    // 4. メタ層に登録。
    effect_world.spawn_with_id(id, kind, algo, owner, position, slot, state_index);
}

pub(super) fn despawn_effect(
    id: crate::effect::EffectId,
    bus_world: &mut BusWorld,
    source_world: &mut SourceWorld,
    effect_world: &mut EffectWorld,
    worlds: &mut EffectWorlds,
) {
    let Some(meta_dense) = effect_world.resolve(id) else {
        return;
    };
    let owner = effect_world.owners()[meta_dense];
    let position = effect_world.positions()[meta_dense];

    // 1. owner のチェーンから slot を除去。
    match owner {
        Owner::Bus(d) => {
            // バスの行は他のバスの削除で変わるので、記録した行に無ければ全体から探す。
            if !bus_world.remove_effect(d as usize, position, id) {
                let _ = (0..bus_world.len()).any(|i| bus_world.remove_effect(i, position, id));
            }
        }
        Owner::Source(d) => {
            // ボイスの行は他のボイスの終了や Sequence の子の交代で変わるので、記録した行に
            // 無ければ全体から探す。
            if !source_world.remove_pre_effect(d as usize, id) {
                let _ = (0..source_world.len()).any(|i| source_world.remove_pre_effect(i, id));
            }
        }
    }

    let kind = effect_world.kinds()[meta_dense];
    let state_index = effect_world.state_indices()[meta_dense];
    despawn_effect_state(id, effect_world, worlds);
    if kind == EffectKind::Compressor {
        // despawn 後の len = 旧末尾の番号。
        let last_was = worlds.compressor.len() as u32;
        bus_world.compressor_despawned(state_index, last_was);
        source_world.compressor_despawned(state_index, last_was);
    }
}

/// メタ層と種別 World から消す (チェーンからの除去は呼出側)。
fn despawn_effect_state(
    id: crate::effect::EffectId,
    effect_world: &mut EffectWorld,
    worlds: &mut EffectWorlds,
) {
    // 2. メタ層から削除し state_index を取得。
    let Some((kind, state_index)) = effect_world.despawn(id) else {
        return;
    };

    // 3. 種別 World で state を swap-remove し、移動した state があればメタ層を再マップ。
    let moved = match kind {
        EffectKind::Lpf => worlds.lpf.despawn(state_index),
        EffectKind::Hpf => worlds.hpf.despawn(state_index),
        EffectKind::Reverb => worlds.reverb.despawn(state_index),
        EffectKind::Compressor => worlds.compressor.despawn(state_index),
        EffectKind::PeakingEq => worlds.peq.despawn(state_index),
        EffectKind::Limiter => worlds.limiter.despawn(state_index),
    };
    if let Some((moved_id, new_state_index)) = moved {
        let _ = moved_id;
        // 末尾要素 (元の last_dense) が state_index 位置に移動した。
        // メタ層側で「kind 種別 + state_index == 旧末尾」を新位置に書き換える。
        // 旧末尾 index は "新サイズ" (despawn 後の len)。
        let last_after = match kind {
            EffectKind::Lpf => worlds.lpf.len() as u32,
            EffectKind::Hpf => worlds.hpf.len() as u32,
            EffectKind::Reverb => worlds.reverb.len() as u32,
            EffectKind::Compressor => worlds.compressor.len() as u32,
            EffectKind::PeakingEq => worlds.peq.len() as u32,
            EffectKind::Limiter => worlds.limiter.len() as u32,
        };
        effect_world.remap_state_index(kind, last_after, new_state_index);
    }
}

pub(super) fn apply_effect_param(
    id: crate::effect::EffectId,
    param: u8,
    value: f32,
    effect_world: &EffectWorld,
    worlds: &mut EffectWorlds,
) {
    let Some(meta_dense) = effect_world.resolve(id) else {
        return;
    };
    let kind = effect_world.kinds()[meta_dense];
    let state_index = effect_world.state_indices()[meta_dense];
    match kind {
        EffectKind::Lpf => {
            if param == LpfParam::Cutoff as u8 {
                worlds.lpf.set_cutoff(state_index, value);
            } else if param == LpfParam::Q as u8 {
                worlds.lpf.set_q(state_index, value);
            }
        }
        EffectKind::Hpf => {
            if param == HpfParam::Cutoff as u8 {
                worlds.hpf.set_cutoff(state_index, value);
            } else if param == HpfParam::Q as u8 {
                worlds.hpf.set_q(state_index, value);
            }
        }
        EffectKind::Reverb => {
            if param == ReverbParam::RoomSize as u8 {
                worlds.reverb.set_room_size(state_index, value);
            } else if param == ReverbParam::Damping as u8 {
                worlds.reverb.set_damping(state_index, value);
            } else if param == ReverbParam::Wet as u8 {
                worlds.reverb.set_wet(state_index, value);
            } else if param == ReverbParam::Dry as u8 {
                worlds.reverb.set_dry(state_index, value);
            } else if param == ReverbParam::Width as u8 {
                worlds.reverb.set_width(state_index, value);
            }
        }
        EffectKind::Compressor => {
            if param == CompressorParam::ThresholdDb as u8 {
                worlds.compressor.set_threshold_db(state_index, value);
            } else if param == CompressorParam::Ratio as u8 {
                worlds.compressor.set_ratio(state_index, value);
            } else if param == CompressorParam::AttackMs as u8 {
                worlds.compressor.set_attack_ms(state_index, value);
            } else if param == CompressorParam::ReleaseMs as u8 {
                worlds.compressor.set_release_ms(state_index, value);
            } else if param == CompressorParam::KneeDb as u8 {
                worlds.compressor.set_knee_db(state_index, value);
            } else if param == CompressorParam::MakeupDb as u8 {
                worlds.compressor.set_makeup_db(state_index, value);
            }
        }
        EffectKind::PeakingEq => {
            if param == PeakingEqParam::CenterHz as u8 {
                worlds.peq.set_center_hz(state_index, value);
            } else if param == PeakingEqParam::Q as u8 {
                worlds.peq.set_q(state_index, value);
            } else if param == PeakingEqParam::GainDb as u8 {
                worlds.peq.set_gain_db(state_index, value);
            }
        }
        EffectKind::Limiter => {
            if param == LimiterParam::CeilingDb as u8 {
                worlds.limiter.set_ceiling_db(state_index, value);
            } else if param == LimiterParam::ReleaseMs as u8 {
                worlds.limiter.set_release_ms(state_index, value);
            }
        }
    }
}

/// Clip の雛形からボイス (`source_dense`) のエフェクトと Send を作る (`PlaySound`)。
///
/// エフェクトの ID はサウンドスレッドのプールから取る。プールか種別 World が尽きたら、
/// 残りのエフェクトは付けずに鳴らし (音は止めない)、`dropped_clip_effects` を数える。
/// Send は送り先バスが消えていればその 1 本だけ省く。
#[allow(clippy::too_many_arguments)]
pub(super) fn attach_clip_chain(
    chain: &ChainDef,
    source_dense: usize,
    bus_world: &BusWorld,
    source_world: &mut SourceWorld,
    effect_world: &mut EffectWorld,
    worlds: &mut EffectWorlds,
    pool: &mut VoiceEffectPool,
    metrics: &EngineMetrics,
) {
    for effect in chain.effects.iter().flatten() {
        if !attach_effect(
            *effect,
            source_dense,
            source_world,
            effect_world,
            worlds,
            pool,
        ) {
            metrics
                .dropped_clip_effects
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    for send in chain.sends.iter().flatten() {
        let dest = match send.target {
            ClipSendTarget::Bus(bus) => bus_world
                .resolve(bus)
                .map(|d| (d as u32, SendDestKind::Bus)),
            ClipSendTarget::CompressorSidechain(effect) => effect_world
                .resolve(effect)
                .filter(|&m| effect_world.kinds()[m] == EffectKind::Compressor)
                .map(|m| {
                    let state = effect_world.state_indices()[m];
                    // バス起点の sidechain Send と同じく、駆動を自動で有効にする。
                    worlds.compressor.set_use_sidechain(state, true);
                    (state, SendDestKind::CompressorSidechain)
                }),
        };
        if let Some((dest, kind)) = dest {
            source_world.add_template_send(source_dense, dest, kind, send.gain, send.position);
        }
    }
}

fn attach_effect(
    effect: ClipEffect,
    source_dense: usize,
    source_world: &mut SourceWorld,
    effect_world: &mut EffectWorld,
    worlds: &mut EffectWorlds,
    pool: &mut VoiceEffectPool,
) -> bool {
    // 発音直後のボイスなのでチェーンは空のはずだが、念のため先に空きを確かめる
    // (後で失敗すると種別 World の巻き戻しが要る)。
    if source_world.pre_chain_slice(source_dense).len() >= MAX_EFFECTS_PER_SOURCE {
        return false;
    }
    let Some(id) = pool.alloc() else {
        return false;
    };
    let spawned = match effect {
        ClipEffect::Lpf { cutoff_hz, q } => worlds
            .lpf
            .spawn(id, cutoff_hz, q)
            .map(|d| (EffectKind::Lpf, d)),
        ClipEffect::Hpf { cutoff_hz, q } => worlds
            .hpf
            .spawn(id, cutoff_hz, q)
            .map(|d| (EffectKind::Hpf, d)),
        ClipEffect::PeakingEq {
            center_hz,
            q,
            gain_db,
        } => worlds
            .peq
            .spawn(id, center_hz, q, gain_db)
            .map(|d| (EffectKind::PeakingEq, d)),
    };
    let Some((kind, state_index)) = spawned else {
        pool.free(id);
        return false;
    };
    // 空きは上で確かめてある。
    let slot = source_world.push_pre_effect(source_dense, id).unwrap_or(0);
    effect_world.spawn_with_id(
        id,
        kind,
        0,
        Owner::Source(source_dense as u32),
        EffectPosition::Pre,
        slot,
        state_index,
    );
    true
}

/// ボイスの終了時に、雛形から作ったエフェクトを回収する (メインが追加したものは触らない)。
/// ボイス自体はこのあと消えるので、チェーンからの除去はしない。
pub(super) fn release_voice_effects(
    chain: &[EffectId],
    effect_world: &mut EffectWorld,
    worlds: &mut EffectWorlds,
    pool: &mut VoiceEffectPool,
) {
    for &id in chain {
        if VoiceEffectPool::owns(id) {
            despawn_effect_state(id, effect_world, worlds);
            pool.free(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::{BusComponent, SendPosition};
    use crate::entity::EntityId;
    use crate::sound_object::{ClipSend, ClipSendTarget, SoundId};
    use crate::source::SourceComponent;

    fn voice(w: &mut SourceWorld) -> usize {
        w.spawn(SourceComponent {
            vol: 1.0,
            pitch: 1.0,
            sample_offset: 0.0,
            audio_buffer_index: 0,
            output_bus: 0,
            looping: false,
            priority: 128,
            start_dsp_frame: 0,
            ..SourceComponent::default()
        })
        .unwrap();
        w.len() - 1
    }

    #[test]
    fn chain_is_attached_from_pool_and_released_on_voice_end() {
        let mut buses = BusWorld::new();
        let aux = EntityId {
            index: 1,
            generation: 0,
        };
        buses.spawn_with_id(
            EntityId {
                index: 0,
                generation: 0,
            },
            BusComponent {
                gain: 1.0,
                output_bus_dense: 0,
            },
        );
        buses.spawn_with_id(
            aux,
            BusComponent {
                gain: 1.0,
                output_bus_dense: 0,
            },
        );
        let mut sources = SourceWorld::new();
        let mut meta = EffectWorld::new();
        let mut worlds = EffectWorlds::new();
        let mut pool = VoiceEffectPool::new();
        let metrics = EngineMetrics::default();

        let mut chain = ChainDef {
            owner: SoundId {
                index: 0,
                generation: 0,
            },
            ..ChainDef::EMPTY
        };
        chain.effects[0] = Some(ClipEffect::Lpf {
            cutoff_hz: 500.0,
            q: 0.7,
        });
        chain.effects[1] = Some(ClipEffect::PeakingEq {
            center_hz: 1000.0,
            q: 1.0,
            gain_db: 3.0,
        });
        chain.sends[0] = Some(ClipSend {
            target: ClipSendTarget::Bus(aux),
            gain: 0.5,
            position: SendPosition::Post,
        });
        // 消えたバスへの Send は省かれる。
        chain.sends[1] = Some(ClipSend {
            target: ClipSendTarget::Bus(EntityId {
                index: 9,
                generation: 0,
            }),
            gain: 1.0,
            position: SendPosition::Post,
        });

        let d = voice(&mut sources);
        attach_clip_chain(
            &chain,
            d,
            &buses,
            &mut sources,
            &mut meta,
            &mut worlds,
            &mut pool,
            &metrics,
        );
        let ids = sources.pre_chain_slice(d).to_vec();
        assert_eq!(ids.len(), 2);
        assert!(ids.iter().all(|&id| VoiceEffectPool::owns(id)));
        assert_eq!(meta.len(), 2);
        assert_eq!((worlds.lpf.len(), worlds.peq.len()), (1, 1));
        assert_eq!(sources.send_count_at(d), 1);
        assert_eq!(sources.send_at(d, 0).1, 0.5);

        release_voice_effects(&ids, &mut meta, &mut worlds, &mut pool);
        assert_eq!(meta.len(), 0);
        assert_eq!((worlds.lpf.len(), worlds.peq.len()), (0, 0));
        assert_eq!(pool.available(), crate::effect::MAX_VOICE_EFFECTS);
        assert_eq!(
            metrics
                .dropped_clip_effects
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
    }

    #[test]
    fn sidechain_send_template_targets_compressor() {
        let mut buses = BusWorld::new();
        let bus = EntityId {
            index: 0,
            generation: 0,
        };
        buses.spawn_with_id(
            bus,
            BusComponent {
                gain: 1.0,
                output_bus_dense: 0,
            },
        );
        let mut sources = SourceWorld::new();
        let mut meta = EffectWorld::new();
        let mut worlds = EffectWorlds::new();
        let comp = EntityId {
            index: 3,
            generation: 0,
        };
        spawn_effect(
            comp,
            crate::effect::EffectHost::Bus(bus),
            EffectKind::Compressor,
            0,
            EffectPosition::Pre,
            &mut buses,
            &mut sources,
            &mut meta,
            &mut worlds,
        );
        assert!(meta.contains(comp));

        let mut chain = ChainDef::EMPTY;
        chain.sends[0] = Some(ClipSend {
            target: ClipSendTarget::CompressorSidechain(comp),
            gain: 1.0,
            position: SendPosition::Pre,
        });
        // Compressor ではない / 存在しない ID は省かれる。
        chain.sends[1] = Some(ClipSend {
            target: ClipSendTarget::CompressorSidechain(EntityId {
                index: 4,
                generation: 0,
            }),
            gain: 1.0,
            position: SendPosition::Pre,
        });
        let d = voice(&mut sources);
        attach_clip_chain(
            &chain,
            d,
            &buses,
            &mut sources,
            &mut meta,
            &mut worlds,
            &mut VoiceEffectPool::new(),
            &EngineMetrics::default(),
        );
        assert_eq!(sources.send_count_at(d), 1);
        assert_eq!(
            sources.send_at(d, 0).3,
            crate::bus::SendDestKind::CompressorSidechain as u8
        );
    }

    #[test]
    fn exhausted_pool_plays_without_effects_and_counts() {
        let buses = BusWorld::new();
        let mut sources = SourceWorld::new();
        let mut meta = EffectWorld::new();
        let mut worlds = EffectWorlds::new();
        let mut pool = VoiceEffectPool::new();
        let metrics = EngineMetrics::default();
        while pool.alloc().is_some() {}

        let mut chain = ChainDef::EMPTY;
        chain.effects[0] = Some(ClipEffect::Hpf {
            cutoff_hz: 200.0,
            q: 0.7,
        });
        let d = voice(&mut sources);
        attach_clip_chain(
            &chain,
            d,
            &buses,
            &mut sources,
            &mut meta,
            &mut worlds,
            &mut pool,
            &metrics,
        );
        assert!(sources.pre_chain_slice(d).is_empty());
        assert_eq!(worlds.hpf.len(), 0);
        assert_eq!(
            metrics
                .dropped_clip_effects
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }

    /// Compressor を消すと、それ宛ての sidechain Send は外れ、番号が詰まった別の Compressor 宛ての
    /// Send は付いていく。同じ番号のバス宛ての Send には触らない。
    #[test]
    fn removing_a_compressor_keeps_other_sends_on_target() {
        let id = |index| EntityId {
            index,
            generation: 0,
        };
        let mut buses = BusWorld::new();
        for i in 1..=2 {
            let c = BusComponent {
                gain: 1.0,
                output_bus_dense: 0,
            };
            assert!(buses.spawn_with_id(id(i), c));
        }
        let mut sources = SourceWorld::new();
        let mut meta = EffectWorld::new();
        let mut worlds = EffectWorlds::new();
        for (comp, bus) in [(3, 1), (4, 2)] {
            spawn_effect(
                id(comp),
                crate::effect::EffectHost::Bus(id(bus)),
                EffectKind::Compressor,
                0,
                EffectPosition::Pre,
                &mut buses,
                &mut sources,
                &mut meta,
                &mut worlds,
            );
        }
        let d = voice(&mut sources);
        for (dest, kind) in [
            (0, SendDestKind::CompressorSidechain),
            (1, SendDestKind::CompressorSidechain),
            (0, SendDestKind::Bus),
        ] {
            sources.add_template_send(d, dest, kind, 1.0, SendPosition::Pre);
        }
        despawn_effect(id(3), &mut buses, &mut sources, &mut meta, &mut worlds);
        let mut left: Vec<(u32, u8)> = (0..sources.send_count_at(d))
            .map(|i| (sources.send_at(d, i).0, sources.send_at(d, i).3))
            .collect();
        left.sort_by_key(|x| x.1);
        assert_eq!(
            left,
            [
                (0, SendDestKind::Bus as u8),
                (0, SendDestKind::CompressorSidechain as u8)
            ]
        );
    }
}
