use std::sync::Arc;

use crate::audio::AudioBuffer;
use crate::emitter::{EmitterReleaseState, EmitterWorld};
use crate::notification::{EndReason, VoiceEndState};
use crate::spatial::SpatialWorld;

use super::world::{SourceState, SourceWorld};

/// Source ライフサイクル管理システム。
///
/// 再生が完了した・停止済みの Source を検出し、
/// `SourceWorld` と `SpatialWorld` から一括 despawn する。
/// `SourceMixingSystem` のミキシングとは責務を分離している。
pub struct SourceLifecycleSystem;

impl SourceLifecycleSystem {
    /// 毎オーディオコールバックで `SourceMixingSystem::update()` の直後に呼び出す。
    ///
    /// 逆順で走査することで swap-remove によるインデックスずれを防ぐ。
    /// despawn したボイスは `end_state` に終了理由付きで記録する (メインスレッドが
    /// `poll_notifications()` で取り出す)。`before_despawn(world, dense)` は各ボイスを消す直前に
    /// 呼ばれる。
    pub(crate) fn update(
        world: &mut SourceWorld,
        spatial: &mut SpatialWorld,
        emitters: &mut EmitterWorld,
        emitter_release: &EmitterReleaseState,
        buffers: &[Option<Arc<AudioBuffer>>],
        end_state: &VoiceEndState,
        mut before_despawn: impl FnMut(&SourceWorld, usize),
    ) {
        for source_i in (0..world.vol.len()).rev() {
            // 音源が解放されたボイスは、一時停止中・予約中でも残さない。Sequence は `run_sequences` が見る。
            let buffer = world.audio_buffer[source_i].get(buffers);
            let unloaded = buffer.is_none() && world.sequence[source_i].is_none();
            let natural_finish = match world.state[source_i] {
                SourceState::Stopped => false,
                SourceState::Finished => true,
                _ if unloaded => true,
                // Sequence の子の終わりは `run_sequences` が見る (次の子へつなぐ)。
                SourceState::Playing if !world.sequence[source_i].is_none() => false,
                // Phase 3-4: 予約再生中は発音前なので natural finish しない。
                // Stop された場合のみ後段の `should_despawn` で despawn される。
                SourceState::Scheduled => false,
                SourceState::Playing => {
                    if world.looping[source_i] {
                        false
                    } else {
                        match buffer {
                            Some(ab) => {
                                if ab.is_streaming() {
                                    // streaming: worker の EOF + ring 空 (= read_available_frames == 0
                                    // かつ status == EOF) で natural finish。
                                    if let Some(state) = ab.streaming_state() {
                                        let status =
                                            state.status.load(std::sync::atomic::Ordering::Acquire);
                                        let empty = state.ring.read_available_frames() == 0;
                                        empty
                                            && (status == crate::streaming::status::EOF
                                                || status == crate::streaming::status::STOPPED)
                                    } else {
                                        false
                                    }
                                } else {
                                    world.sample_offset[source_i] as usize >= ab.frame_count()
                                }
                            }
                            None => true,
                        }
                    }
                }
                SourceState::Pausing => false,
            };
            let should_despawn =
                natural_finish || matches!(world.state[source_i], SourceState::Stopped);

            if should_despawn {
                if let Some(id) = world.entity_at_dense(source_i) {
                    let reason = if natural_finish {
                        EndReason::Finished
                    } else {
                        EndReason::Stopped
                    };
                    end_state.mark(id.index, reason);
                }
                emitters.remove_voice(spatial.emitter_slots()[source_i], emitter_release);
                // ボイスが持つ資源 (雛形から作ったエフェクト) を回収する。
                before_despawn(world, source_i);
                world.despawn_by_dense_index(source_i);
                spatial.swap_remove(source_i);
            }
        }
    }
}
