//! Event のアクションをサウンドスレッドで実行する (即時・時刻付きの両方)。
//!
//! 対象のボイスは「エミッター (または全体)」と「サウンド (または全部)」で選ぶ。
//! 停止はボイスに停止フレームとフェード長を書くだけで、実際に止めるのはミックス
//! (`SourceMixingSystem`) なので、停止の開始はサンプル単位になる。

use std::sync::Arc;

use arc_swap::ArcSwap;
use ringbuf::HeapProd;

use crate::audio::AudioBuffer;
use crate::bus::BusWorld;
use crate::effect::{EffectWorld, EffectWorlds};
use crate::event::{PlayingId, SoundAction};
use crate::metrics::EngineMetrics;
use crate::notification::Notification;
use crate::source::{SourceState, SourceWorld};
use crate::spatial::SpatialWorld;

use super::emit_notification;
use super::snapshot::apply_snapshot;

/// 「どのサウンドでもよい」。
const ANY: u32 = u32::MAX;

/// アクションの実行に要るサウンドスレッドの状態 (借用をまとめたもの)。
pub(super) struct ActionCtx<'a> {
    pub source_world: &'a mut SourceWorld,
    pub spatial_world: &'a SpatialWorld,
    pub buffers: &'a [Option<Arc<AudioBuffer>>],
    pub notifications: &'a mut HeapProd<Notification>,
    /// このコールバックの購読マスク。
    pub notify_bits: u64,
    pub metrics: &'a EngineMetrics,
    pub shared_snapshots: &'a Arc<ArcSwap<Vec<Option<Arc<crate::snapshot::Snapshot>>>>>,
    pub active_snapshot: &'a mut crate::snapshot::ActiveSnapshot,
    pub bus_world: &'a BusWorld,
    pub effect_world: &'a EffectWorld,
    pub effect_worlds: &'a EffectWorlds,
}

/// アクションを 1 件実行する。`frame` は実行の DSP フレーム (停止の開始位置に使う)。
pub(super) fn run_action(
    ctx: &mut ActionCtx<'_>,
    action: SoundAction,
    frame: u64,
    playing: u32,
    emitter: u32,
) {
    match action {
        SoundAction::Stop {
            sound,
            global,
            fade_frames,
        } => {
            for d in 0..ctx.source_world.len() {
                if is_target(ctx, d, emitter, global, sound) {
                    ctx.source_world.schedule_stop(d, frame, fade_frames);
                }
            }
        }
        SoundAction::Pause { sound, global } => {
            for d in 0..ctx.source_world.len() {
                if is_target(ctx, d, emitter, global, sound)
                    && ctx.source_world.states()[d] == SourceState::Playing
                {
                    ctx.source_world.set_state_at(d, SourceState::Pausing);
                }
            }
        }
        SoundAction::Resume { sound, global } => {
            for d in 0..ctx.source_world.len() {
                if is_target(ctx, d, emitter, global, sound)
                    && ctx.source_world.states()[d] == SourceState::Pausing
                {
                    ctx.source_world.set_state_at(d, SourceState::Playing);
                }
            }
        }
        SoundAction::Seek { sound, seconds } => {
            for d in 0..ctx.source_world.len() {
                // Sequence は今の子だけを動かす。
                if !is_target(ctx, d, emitter, false, sound)
                    || ctx.source_world.sequence_at(d).is_hidden()
                {
                    continue;
                }
                let buf = ctx.source_world.audio_buffer_index_at(d) as usize;
                // ストリーミングは再生位置をワーカが持つので、ここでは動かせない。
                if let Some(b) = ctx.buffers.get(buf).and_then(|b| b.as_ref())
                    && !b.is_streaming()
                {
                    let pos =
                        (f64::from(seconds) * f64::from(b.sample_rate)).min(b.frame_count() as f64);
                    ctx.source_world.write_sample_offset(d, pos);
                }
            }
        }
        SoundAction::ApplySnapshot {
            snapshot,
            generation,
            fade_samples,
        } => {
            apply_snapshot(
                crate::snapshot::SnapshotId {
                    index: snapshot,
                    generation,
                },
                u64::from(fade_samples),
                ctx.shared_snapshots,
                ctx.active_snapshot,
                ctx.bus_world,
                ctx.source_world,
                ctx.effect_world,
                ctx.effect_worlds,
            );
        }
        SoundAction::Notify { tag, generation } => {
            emit_notification(
                ctx.notifications,
                ctx.metrics,
                ctx.notify_bits,
                Notification::UserNotify {
                    playing: PlayingId {
                        index: playing,
                        generation,
                    },
                    tag,
                },
            );
        }
    }
}

/// dense のボイスが対象か (エミッター (または全体) と、サウンド (または全部) で選ぶ)。
#[inline]
fn is_target(ctx: &ActionCtx<'_>, dense: usize, emitter: u32, global: bool, sound: u32) -> bool {
    (global || ctx.spatial_world.emitter_slots()[dense] == emitter)
        && (sound == ANY || ctx.source_world.sounds()[dense] == sound)
}
