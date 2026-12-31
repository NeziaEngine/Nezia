//! コマンドリングバッファ経由で受け取った `Command` をサウンドスレッド側のワールドに反映する。
//!
//! `Command::ApplySnapshot` だけは `active_snapshot` / `shared_snapshots` への
//! アクセスが必要なため呼び出し側 (`AudioThread::process`) でインターセプトしており、
//! ここでは到達不能扱い (debug_assert) にしている。

use std::sync::atomic::Ordering;

use crate::adpcm::AdpcmLayer;
use crate::buffer_pool::BufferKey;
use crate::bus::{BusComponent, BusWorld, SendDestKind};
use crate::command::{Command, SendDestination, SpawnSpatialInit};
use crate::effect::VoiceEffectPool;
use crate::effect::{CompressorWorld, EffectKind, EffectWorld, EffectWorlds};
use crate::emitter::{
    EmitterReleaseState, EmitterShared, EmitterWorld, OverrideRow, OverrideTable,
};
use crate::entity::EntityId;
use crate::metrics::EngineMetrics;
use crate::notification::{EndReason, VoiceEndState};
use crate::sound_object::{CHAIN_NONE, CLIP_KIND_CLIP, SoundObjectReader};
use crate::source::{SourceComponent, SourceState, SourceWorld};
use crate::spatial::SpatialWorld;

use super::effect::{
    apply_effect_param, attach_clip_chain, despawn_effect, release_voice_effects, spawn_effect,
};

/// 1 個のコマンドをサウンドスレッド側のワールドに反映する。
#[allow(clippy::too_many_arguments)]
pub(super) fn process_command(
    cmd: Command,
    bus_world: &mut BusWorld,
    source_world: &mut SourceWorld,
    spatial_world: &mut SpatialWorld,
    effect_world: &mut EffectWorld,
    effect_worlds: &mut EffectWorlds,
    voice_effects: &mut VoiceEffectPool,
    emitter_world: &mut EmitterWorld,
    emitter_shared: &EmitterShared,
    emitter_release: &EmitterReleaseState,
    overrides: &mut OverrideTable,
    sound_objects: &SoundObjectReader,
    end_state: &VoiceEndState,
    master_bus_id: EntityId,
    metrics: &EngineMetrics,
) {
    // 大半のセッタは bool (= 解決成功か) を返すが、コマンド経路では戻り値を使わない。
    // 各 arm を `{ ...; }` で `()` に揃える。
    match cmd {
        // ── マスター / 全体 ──────────────────────────────────────────────
        Command::SetVolume(v) => {
            bus_world.set_gain(master_bus_id, v.clamp(0.0, 1.0));
        }
        Command::StopAll => {
            emitter_world.clear_all_voices(emitter_release);
            for dense in 0..source_world.len() {
                release_voice_effects(
                    source_world.pre_chain_slice(dense),
                    effect_world,
                    effect_worlds,
                    voice_effects,
                );
            }
            stop_all(source_world, spatial_world, end_state);
            // 音が尽きた、破棄済みのエミッターの値を返す。
            if let Some(p) = spatial_world.params_mut() {
                p.free_orphans(|slot| emitter_world.is_sounding(slot));
            }
        }
        Command::ReleaseEmitter { slot, stop } => {
            if stop {
                // そのエミッターのボイスを停止する (despawn は lifecycle が行い、
                // 最後のボイスが消えた時点で解放が通知される)。
                let states = source_world.states_mut();
                for (dense, &s) in spatial_world.emitter_slots().iter().enumerate() {
                    if s == slot {
                        states[dense] = SourceState::Stopped;
                    }
                }
            }
            if let Some(p) = spatial_world.params_mut() {
                p.emitter_released(slot, emitter_world.is_sounding(slot));
            }
            emitter_world.release(slot, emitter_release);
            // スロットは再利用されるので上書きを消しておく。
            overrides.set(slot, OverrideRow::NONE);
        }
        Command::SetEmitterOverride { slot, row } => {
            overrides.set(slot, row);
        }
        Command::Param(cmd) => spatial_world.param_command(cmd),
        Command::UpdateProcessOrder { order, len } => {
            bus_world.set_process_order(&order[..len as usize]);
        }
        Command::EventAction { .. } | Command::PlaySequence { .. } => {
            // process() 内で intercept されるためここには来ない (網羅性のため arm を置く)。
            debug_assert!(
                false,
                "Event / Sequence commands should be handled before process_command"
            );
        }
        Command::ApplySnapshot { .. } => {
            // process() 内で intercept されるためここには来ない (網羅性のため arm を置く)。
            debug_assert!(
                false,
                "ApplySnapshot should be handled before process_command"
            );
        }

        // ── 発音 ──────────────────────────────────────────────────────────
        Command::PlaySound {
            id,
            emitter_slot,
            clip_slot,
            clip_generation,
            curve_index,
            volume_scale,
            pitch_scale,
            start_dsp_frame,
            playing,
            sound_slot,
            fence,
        } => {
            // 共有の Clip 定義表から鳴り方を読む。解除済み・再利用済みなら世代が合わない。
            let def = sound_objects
                .clips
                .get(clip_slot)
                .filter(|d| d.kind == CLIP_KIND_CLIP && d.generation == clip_generation);
            let Some(mut def) = def else {
                metrics.dropped_play_calls.fetch_add(1, Ordering::Relaxed);
                end_state.mark(id.index, EndReason::Failed);
                return;
            };
            // エミッターの Source Override (マスクが立っている項目だけ) を写しへ上書きする。
            let mut curve_index = curve_index;
            overrides
                .get(emitter_slot)
                .apply(&mut def, &mut curve_index);
            // バスが消えていればマスターへ流す。
            let output_bus = bus_world.resolve(def.output_bus).unwrap_or(0) as u32;
            let spatial_init = SpawnSpatialInit {
                enabled: def.spatial(),
                model: def.attenuation_model(),
                min_distance: def.min_distance,
                max_distance: def.max_distance,
                rolloff: def.rolloff,
                doppler_level: def.doppler_level,
                curve_index,
                cone: def.cone(),
            };
            let spawned = try_spawn_source(
                source_world,
                spatial_world,
                emitter_world,
                emitter_shared,
                emitter_slot,
                end_state,
                metrics,
                id,
                build_source_component(
                    def.buffer,
                    def.volume * volume_scale,
                    def.pitch * pitch_scale,
                    output_bus,
                    def.looping(),
                    start_dsp_frame,
                    def.priority,
                    def.min_layer(),
                    playing,
                    sound_slot,
                    fence,
                ),
                spatial_init,
            );
            // エフェクト / Send / ゲームパラメータの雛形。持ち主が違えば (件が再利用された直後) 使わない。
            if spawned && def.chain != CHAIN_NONE {
                let owner = crate::sound_object::SoundId {
                    index: clip_slot,
                    generation: clip_generation,
                };
                if let Some(chain) = sound_objects
                    .chains
                    .get(def.chain)
                    .filter(|c| c.owner == owner)
                {
                    // 発音したボイスは密配列の末尾にいる。
                    let dense = source_world.len() - 1;
                    if !chain.params[0].is_none() {
                        spatial_world.attach_params(dense, &chain.params);
                    }
                    attach_clip_chain(
                        &chain,
                        dense,
                        bus_world,
                        source_world,
                        effect_world,
                        effect_worlds,
                        voice_effects,
                        metrics,
                    );
                }
            }
        }

        // ── ライブソース制御 ──────────────────────────────────────────────
        // SetSourceVolume / SetSourcePitch / SetSourceSpatialEnabled は live_params 経由で
        // 反映するため、コマンド経路は廃止された。
        Command::SeekSource { id, frame_offset } => {
            source_world.set_sample_offset(id, frame_offset.into());
        }
        Command::SetSourceLoop { id, looping } => {
            source_world.set_looping(id, looping);
        }
        Command::SetSourcePriority { id, priority } => {
            source_world.set_priority(id, priority);
        }

        // ── バス ──────────────────────────────────────────────────────────
        Command::SpawnBus {
            id,
            gain,
            output_bus_dense,
        } => {
            bus_world.spawn_with_id(
                id,
                BusComponent {
                    gain,
                    output_bus_dense,
                },
            );
        }
        Command::DespawnBus { id } => {
            if let Some(removed) = bus_world.resolve(id)
                && bus_world.despawn(id)
            {
                // despawn 後の len = 旧末尾の番号。
                source_world.bus_despawned(removed as u32, bus_world.len() as u32);
            }
        }
        Command::SetBusGain { id, gain } => {
            bus_world.set_gain(id, gain);
        }
        Command::SetBusMuted { id, muted } => {
            bus_world.set_muted(id, muted);
        }
        Command::SetBusOutput {
            id,
            output_bus_dense,
        } => {
            bus_world.set_output_bus_dense(id, output_bus_dense);
        }

        // ── 3D 空間 ────────────────────────────────────────────────────
        Command::SetSourceSpatialParams {
            id,
            model,
            min_distance,
            max_distance,
            rolloff,
        } => {
            if let Some(dense) = source_world.resolve(id) {
                spatial_world.set_params(dense, model, min_distance, max_distance, rolloff);
            }
        }
        Command::SetListenerFocus {
            focus_point,
            distance_focus_level,
            direction_focus_level,
        } => {
            spatial_world.listener.set_focus(
                focus_point,
                distance_focus_level,
                direction_focus_level,
            );
        }
        Command::SetSourceDopplerLevel { id, level } => {
            if let Some(dense) = source_world.resolve(id) {
                spatial_world.set_doppler_level(dense, level);
            }
        }
        Command::SetSoundSpeed { speed } => {
            spatial_world.set_sound_speed(speed);
        }
        Command::SetSourceAttenuationCurve { id, curve_index } => {
            if let Some(dense) = source_world.resolve(id) {
                spatial_world.set_curve_index(dense, curve_index);
            }
        }

        // ── DSP エフェクト ──────────────────────────────────────────────
        Command::SpawnEffect {
            id,
            target,
            kind,
            algo,
            position,
        } => {
            spawn_effect(
                id,
                target,
                kind,
                algo,
                position,
                bus_world,
                source_world,
                effect_world,
                effect_worlds,
            );
        }
        Command::DespawnEffect { id } => {
            despawn_effect(id, bus_world, source_world, effect_world, effect_worlds);
        }
        Command::SetEffectEnabled { id, enabled } => {
            effect_world.set_enabled(id, enabled);
        }
        Command::SetEffectParam { id, param, value } => {
            apply_effect_param(id, param, value, effect_world, effect_worlds);
        }

        // ── Send (Phase 3-3) ────────────────────────────────────────────
        Command::AddSend {
            id,
            src_dense,
            dst,
            position,
            gain,
        } => handle_add_send(
            id,
            src_dense,
            dst,
            position,
            gain,
            bus_world,
            effect_world,
            &mut effect_worlds.compressor,
        ),
        Command::RemoveSend { id } => {
            // SendId プールは bus / source 起点で共有しているため、bus 側で
            // 見つからなければ source 側に dispatch する。
            if !bus_world.remove_send(id) {
                let _ = source_world.remove_send(id);
            }
        }
        Command::SetSendGain { id, gain } => {
            if !bus_world.set_send_gain(id, gain) {
                let _ = source_world.set_send_gain(id, gain);
            }
        }
        Command::SetSendPosition { id, position } => {
            if !bus_world.set_send_position(id, position) {
                let _ = source_world.set_send_position(id, position);
            }
        }
        Command::SetCompressorSidechainEnabled { id, enabled } => {
            handle_set_compressor_sidechain(
                id,
                enabled,
                effect_world,
                &mut effect_worlds.compressor,
            );
        }
        Command::AddSourceSend {
            id,
            src_entity,
            dst,
            position,
            gain,
        } => handle_add_source_send(
            id,
            src_entity,
            dst,
            position,
            gain,
            source_world,
            effect_world,
            &mut effect_worlds.compressor,
        ),
    }
}

/// `PlaySound` のボイス (SoA フィールド) を組み立てる。
/// `sample_offset` 0 はここで集約する。`priority` はコマンド側で持ち回る (既定 128)。
#[inline]
#[allow(clippy::too_many_arguments)]
fn build_source_component(
    audio_buffer: BufferKey,
    vol: f32,
    pitch: f32,
    output_bus: u32,
    looping: bool,
    start_dsp_frame: u64,
    priority: u8,
    min_layer: AdpcmLayer,
    playing: u32,
    sound: u32,
    fence: u32,
) -> SourceComponent {
    SourceComponent {
        playing,
        sound,
        fence,
        sequence: crate::source::SequenceTag::NONE,
        vol,
        pitch,
        sample_offset: 0.0,
        audio_buffer,
        output_bus,
        looping,
        priority,
        min_layer,
        start_dsp_frame,
    }
}

/// ボイスを生成する。ID はメインスレッドが発行済み (`spawn_with_id`)。
/// 失敗時は `dropped_play_calls` をインクリメントし、そのスロットを終了理由 `Failed` で
/// 記録する (メインスレッドがスロットを回収し、`VoiceEnded { Failed }` を通知する)。
///
/// 成功時は spatial_world のスロットを push してから `spatial_init` を反映する。
/// `enabled = false` の場合も struct 全体を順に書き込む (push_defaults 直後の hot 領域への
/// 連続書き込みなのでコスト差は無視できる)。
#[allow(clippy::too_many_arguments)]
pub(super) fn try_spawn_source(
    source_world: &mut SourceWorld,
    spatial_world: &mut SpatialWorld,
    emitter_world: &mut EmitterWorld,
    emitter_shared: &EmitterShared,
    emitter_slot: u32,
    end_state: &VoiceEndState,
    metrics: &EngineMetrics,
    id: EntityId,
    component: SourceComponent,
    spatial_init: SpawnSpatialInit,
) -> bool {
    if source_world.spawn_with_id(id, component) {
        spatial_world.push_defaults();
        // push_defaults 直後の末尾エントリに対して spatial_init を適用する。
        // 末尾 dense は SourceWorld と同期しているので `len() - 1` で参照できる。
        let dense = spatial_world.len() - 1;
        spatial_world.set_params(
            dense,
            spatial_init.model,
            spatial_init.min_distance,
            spatial_init.max_distance,
            spatial_init.rolloff,
        );
        spatial_world.set_doppler_level(dense, spatial_init.doppler_level);
        spatial_world.set_curve_index(dense, spatial_init.curve_index);
        spatial_world.set_enabled(dense, spatial_init.enabled);
        spatial_world.set_emitter_slot(dense, emitter_slot);
        spatial_world.set_cone(dense, spatial_init.cone);
        emitter_world.add_voice(emitter_slot, emitter_shared);
        true
    } else {
        metrics.dropped_play_calls.fetch_add(1, Ordering::Relaxed);
        end_state.mark(id.index, EndReason::Failed);
        false
    }
}

/// `Command::StopAll` 本体。既存ソースすべてを終了理由 `StopAll` で記録して消す。
///
/// 確保した領域は残し、リスナーのフォーカスと音速にも触らない。
///
/// 終了はビットセットに記録するので、全ボイスが一度に終わっても溢れない。
fn stop_all(
    source_world: &mut SourceWorld,
    spatial_world: &mut SpatialWorld,
    end_state: &VoiceEndState,
) {
    for dense in (0..source_world.len()).rev() {
        if let Some(id) = source_world.entity_at_dense(dense) {
            end_state.mark(id.index, EndReason::StopAll);
        }
        source_world.despawn_by_dense_index(dense);
        spatial_world.swap_remove(dense);
    }
}

/// `Command::AddSend` 本体。dst が CompressorSidechain の場合は effect_id → state_dense
/// 解決と sidechain mode 自動有効化を行う。解決失敗 / 種別不一致は no-op。
#[allow(clippy::too_many_arguments)]
fn handle_add_send(
    id: crate::bus::SendId,
    src_dense: u32,
    dst: SendDestination,
    position: crate::bus::SendPosition,
    gain: f32,
    bus_world: &mut BusWorld,
    effect_world: &EffectWorld,
    compressor_world: &mut CompressorWorld,
) {
    let (dst_dense, dest_kind) = match dst {
        SendDestination::Bus { dense } => (dense, SendDestKind::Bus),
        SendDestination::CompressorSidechain { effect } => {
            let Some(meta_dense) = effect_world.resolve(effect) else {
                return;
            };
            if effect_world.kinds()[meta_dense] != EffectKind::Compressor {
                return;
            }
            let state_dense = effect_world.state_indices()[meta_dense];
            // Sidechain mode を自動で有効化 (`bind_compressor_sidechain` の暗黙呼出)。
            compressor_world.set_use_sidechain(state_dense, true);
            (state_dense, SendDestKind::CompressorSidechain)
        }
    };
    bus_world.add_send(src_dense as usize, id, dst_dense, dest_kind, gain, position);
}

/// `Command::AddSourceSend` 本体。`src_entity` を source dense に解決し、`dst` が
/// CompressorSidechain の場合は effect_id → CompressorWorld dense に解決する。
/// 解決失敗 / 種別不一致は no-op (= main 側で発行済みの SendId は使われずに浮く)。
#[allow(clippy::too_many_arguments)]
fn handle_add_source_send(
    id: crate::bus::SendId,
    src_entity: EntityId,
    dst: SendDestination,
    position: crate::bus::SendPosition,
    gain: f32,
    source_world: &mut crate::source::SourceWorld,
    effect_world: &EffectWorld,
    compressor_world: &mut CompressorWorld,
) {
    let Some(src_dense) = source_world.resolve(src_entity) else {
        return;
    };
    let (dst_dense, dest_kind) = match dst {
        SendDestination::Bus { dense } => (dense, SendDestKind::Bus),
        SendDestination::CompressorSidechain { effect } => {
            let Some(meta_dense) = effect_world.resolve(effect) else {
                return;
            };
            if effect_world.kinds()[meta_dense] != EffectKind::Compressor {
                return;
            }
            let state_dense = effect_world.state_indices()[meta_dense];
            // Sidechain mode を自動で有効化 (`bind_compressor_sidechain` の暗黙呼出)。
            compressor_world.set_use_sidechain(state_dense, true);
            (state_dense, SendDestKind::CompressorSidechain)
        }
    };
    source_world.add_send(src_dense, id, dst_dense, dest_kind, gain, position);
}

/// `Command::SetCompressorSidechainEnabled` 本体。Compressor 以外の effect_id は no-op。
fn handle_set_compressor_sidechain(
    id: crate::effect::EffectId,
    enabled: bool,
    effect_world: &EffectWorld,
    compressor_world: &mut CompressorWorld,
) {
    if let Some(meta_dense) = effect_world.resolve(id)
        && effect_world.kinds()[meta_dense] == EffectKind::Compressor
    {
        let state_dense = effect_world.state_indices()[meta_dense];
        compressor_world.set_use_sidechain(state_dense, enabled);
    }
}
