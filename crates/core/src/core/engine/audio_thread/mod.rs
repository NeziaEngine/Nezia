//! オーディオスレッド側の所有状態とフレーム処理。
//!
//! cpal のコールバック内に直接ロジックを書くと engine.rs が肥大化するため、
//! `AudioThread` 構造体に状態を集約し `process()` を 1 コールバック分の処理として切り出している。
//! 内部はさらに以下のサブモジュールに責務分離している:
//! - [`command`] — 受信コマンドのワールド反映
//! - [`effect`] — DSP エフェクトの spawn / despawn / param 適用
//! - [`sequence`] — Sequence Container (Continuous) の子のつなぎ
//! - [`snapshot`] — Mixer Snapshot の補間 (Phase 3-2)

mod command;
mod effect;
mod event;
mod sequence;
mod snapshot;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arc_swap::ArcSwap;
use ringbuf::traits::{Consumer, Producer};

use crate::audio::AudioBuffer;
use crate::bus::{BusSystem, BusWorld};
use crate::capture::{CaptureShared, CaptureSink};
use crate::command::Command;
use crate::effect::{EffectWorld, EffectWorlds};
use crate::emitter::{
    EmitterReleaseState, EmitterResults, EmitterShared, EmitterSpatialSystem, EmitterWorld,
};
use crate::entity::EntityId;
use crate::limiter::apply_soft_clip;
use crate::metrics::{EngineMetrics, update_peak};
use crate::notification::{Notification, NotificationKind, VoiceEndState};
use crate::param::BusTarget;
use crate::source::{AdpcmWork, MIX_PLAYED, SourceState};
use crate::source::{SourceLifecycleSystem, SourceMixingSystem, SourceWorld, VoiceVirtualizer};
use crate::spatial::{AttenuationCurve, ListenerState, SpatialWorld};

use super::SourceLiveParams;
use super::SourceSnapshot;

use command::process_command;
use snapshot::{apply_snapshot, tick_snapshot_interpolation};

/// オーディオスレッド側の所有状態を一括で持つ構造体。
pub(in crate::core::engine) struct AudioThread {
    command_consumer: ringbuf::HeapCons<Command>,
    notification_producer: ringbuf::HeapProd<Notification>,
    /// 通知の購読マスク (制御側と共有)。コールバックの最初に `notify_bits` へ読む。
    notify_mask: Arc<crate::notification::NotificationMask>,
    /// このコールバックの購読マスク。
    notify_bits: u64,
    /// ボイスの状態 (鳴り始め・仮想化・ループ回数) の共有。制御側が差分を取る。
    voice_state: Arc<crate::notification::VoiceStateShared>,
    /// ミキシングの結果 (dense 添字、`MIX_PLAYED` | ループで戻った回数)。使ったら 0 に戻す。
    mix_report: Vec<u32>,
    /// このコールバックで鳴り始めを立てるビット (スロット添字の語)。
    started_words: Vec<u64>,
    /// 最後に公開した仮想化のビットと、これから公開するビット。
    virt_last: Vec<u64>,
    virt_next: Vec<u64>,
    /// ボイス終了の共有状態 (終了ビットセット + 理由)。メインスレッドと共有。
    end_state: Arc<VoiceEndState>,
    listener_output: triple_buffer::Output<ListenerState>,
    /// 鳴っているエミッターのスパースセット (pass 1 の対象)。
    emitter_world: EmitterWorld,
    /// pass 1 の結果 (スロット添字)。
    emitter_results: EmitterResults,
    /// メインスレッドが書くエミッターの姿勢 (atomic SoA)。
    emitter_shared: Arc<EmitterShared>,
    /// destroy されたエミッターのボイスが尽きたことの通知。
    emitter_release: Arc<EmitterReleaseState>,
    /// エミッターごとの Source Override (スロット番号で引く)。
    emitter_overrides: crate::emitter::OverrideTable,
    source_snapshots_input: triple_buffer::Input<Vec<SourceSnapshot>>,
    /// M3 可視化: プロファイラフレームの publish 先 (初回 enable 時にメインから届く)。
    /// `profiler_enabled` で丸ごとゲート。
    profiler_sink: crate::core::engine::profiler::ProfilerSink,
    profiler_enabled: crate::core::engine::profiler::ProfilerEnabled,
    bus_world: BusWorld,
    source_world: SourceWorld,
    spatial_world: SpatialWorld,
    effect_world: EffectWorld,
    effect_worlds: EffectWorlds,
    /// Clip の雛形から作るボイスのエフェクトの ID プール (起動時に全件確保)。
    voice_effects: crate::effect::VoiceEffectPool,
    /// Source Pre-Spatial chain 適用用の事前確保 mono スクラッチ。
    /// 容量は `MAX_MIX_BUFFER_SIZE / 1ch` でフレーム単位。サウンドスレッド alloc 0。
    mono_scratch: Vec<f32>,
    /// 内蔵 LPF を使うボイスをまとめて処理する作業領域。
    pub(in crate::core::engine) voice_batch: crate::source::VoiceBatch,
    /// ADPCM のバッファを展開する作業領域。
    adpcm: AdpcmWork,
    /// Phase 3-4: 予約再生のサブコールバック開始 frame オフセット (per-source)。
    /// `activate_scheduled` が dense index ごとに「この callback の何 frame 目から鳴らすか」
    /// を書き、mix system が `bus_buf[off * channels..]` で消費する。
    /// 容量 `MAX_SOURCES`、毎 callback 冒頭で 0 リセット。
    start_offset_scratch: Vec<u32>,
    shared_buffers: Arc<ArcSwap<Vec<Option<Arc<AudioBuffer>>>>>,
    /// Phase 3-1: Custom Attenuation Curve のレジストリ snapshot。
    /// `compute_gains` が `AttenuationModel::Custom` 指定ソースで参照する。
    shared_curves: Arc<ArcSwap<Vec<Option<Arc<AttenuationCurve>>>>>,
    /// サウンドオブジェクト (Clip) の定義表 (メインが書き、ここは読むだけ)。
    sound_objects: crate::sound_object::SoundObjectReader,
    /// Phase 3-2: Mixer Snapshot のレジストリ snapshot。
    /// `Command::ApplySnapshot` 受信時に 1 度 load して `ActiveSnapshot` に展開する。
    shared_snapshots: Arc<ArcSwap<Vec<Option<Arc<crate::snapshot::Snapshot>>>>>,
    /// Phase 3-2: 進行中の Snapshot 補間状態。`fade_remaining_samples > 0` の間、
    /// 毎コールバックで lerp + BusWorld / 各 *World への書き戻しを行う。
    active_snapshot: crate::snapshot::ActiveSnapshot,
    /// メインスレッドと共有する SoA ライブパラメータ。
    /// コールバック冒頭で全アクティブソースに対して atomic load → dense 配列へ反映する。
    live_params: Arc<SourceLiveParams>,
    master_bus_id: EntityId,
    device_sample_rate: f32,
    device_channels: usize,
    /// Voice Virtualization の物理ボイス上限 (`EngineConfig::max_physical_voices`)。
    max_physical_voices: usize,
    /// Voice Virtualizer (スコア・state スナップショットのスクラッチを保持)。
    virtualizer: VoiceVirtualizer,
    /// マスター出力キャプチャ用 SPSC リングの producer (初回の enable で届く)。
    /// `capture_shared.enabled` が false のときは触らない (hot path コスト 0)。
    capture_sink: CaptureSink,
    /// メインスレッドと共有する制御フラグ + ドロップ累積。
    capture_shared: Arc<CaptureShared>,
    /// エンジン起動以降の累積処理フレーム数 (per-channel sample count)。
    /// 任意スレッドから `SoundEngine::dsp_time_samples()` 経由で読まれる。
    dsp_time_frames: Arc<AtomicU64>,
    /// ベンチマーク用ランタイム計測値。任意スレッドから `SoundEngine::dsp_stats()` 等で読まれる。
    metrics: Arc<EngineMetrics>,
    /// Event の時刻付きアクション (遅延付きのアクションを DSP フレームで実行する)。
    timed_actions: crate::event::TimedActionWorld,
    /// 再生中の Sequence (Continuous)。
    sequences: crate::sequence::SequenceWorld,
    /// Playing ごとの実行済みアクション数 (メインスレッドと共有)。
    playing_shared: Arc<crate::event::PlayingShared>,
    /// 直接経路 (停止・一時停止) の共有状態と、取り出したビットの作業領域 (事前確保)。
    direct: Arc<crate::direct::DirectPath>,
    stop_emitter_bits: Vec<u64>,
    stop_playing_bits: Vec<u64>,
    pause_emitter_bits: Vec<u64>,
    pause_playing_bits: Vec<u64>,
}

impl AudioThread {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::core::engine) fn new(
        command_consumer: ringbuf::HeapCons<Command>,
        notification_producer: ringbuf::HeapProd<Notification>,
        notify_mask: Arc<crate::notification::NotificationMask>,
        voice_state: Arc<crate::notification::VoiceStateShared>,
        end_state: Arc<VoiceEndState>,
        listener_output: triple_buffer::Output<ListenerState>,
        emitter_world: EmitterWorld,
        emitter_results: EmitterResults,
        emitter_shared: Arc<EmitterShared>,
        emitter_release: Arc<EmitterReleaseState>,
        emitter_overrides: crate::emitter::OverrideTable,
        source_snapshots_input: triple_buffer::Input<Vec<SourceSnapshot>>,
        profiler_sink: crate::core::engine::profiler::ProfilerSink,
        profiler_enabled: crate::core::engine::profiler::ProfilerEnabled,
        bus_world: BusWorld,
        source_world: SourceWorld,
        spatial_world: SpatialWorld,
        effect_world: EffectWorld,
        effect_worlds: EffectWorlds,
        voice_effects: crate::effect::VoiceEffectPool,
        shared_buffers: Arc<ArcSwap<Vec<Option<Arc<AudioBuffer>>>>>,
        shared_curves: Arc<ArcSwap<Vec<Option<Arc<AttenuationCurve>>>>>,
        sound_objects: crate::sound_object::SoundObjectReader,
        shared_snapshots: Arc<ArcSwap<Vec<Option<Arc<crate::snapshot::Snapshot>>>>>,
        active_snapshot: crate::snapshot::ActiveSnapshot,
        live_params: Arc<SourceLiveParams>,
        master_bus_id: EntityId,
        device_sample_rate: f32,
        device_channels: usize,
        max_physical_voices: usize,
        max_sources: usize,
        capture_sink: CaptureSink,
        capture_shared: Arc<CaptureShared>,
        dsp_time_frames: Arc<AtomicU64>,
        metrics: Arc<EngineMetrics>,
        timed_actions: crate::event::TimedActionWorld,
        sequences: crate::sequence::SequenceWorld,
        playing_shared: Arc<crate::event::PlayingShared>,
        direct: Arc<crate::direct::DirectPath>,
        adpcm: AdpcmWork,
        voice_batch: crate::source::VoiceBatch,
    ) -> Self {
        Self {
            command_consumer,
            notification_producer,
            notify_bits: notify_mask.load(),
            notify_mask,
            mix_report: vec![0; max_sources],
            started_words: vec![0; voice_state.words()],
            virt_last: vec![0; voice_state.words()],
            virt_next: vec![0; voice_state.words()],
            voice_state,
            end_state,
            listener_output,
            emitter_world,
            emitter_results,
            emitter_shared,
            emitter_release,
            emitter_overrides,
            source_snapshots_input,
            profiler_sink,
            profiler_enabled,
            bus_world,
            source_world,
            spatial_world,
            effect_world,
            effect_worlds,
            voice_effects,
            mono_scratch: vec![0.0; crate::bus::MAX_MIX_BUFFER_SIZE],
            voice_batch,
            adpcm,
            start_offset_scratch: vec![0; max_sources],
            shared_buffers,
            shared_curves,
            sound_objects,
            shared_snapshots,
            active_snapshot,
            live_params,
            master_bus_id,
            device_sample_rate,
            device_channels,
            max_physical_voices,
            virtualizer: VoiceVirtualizer::with_capacity(max_sources),
            capture_sink,
            capture_shared,
            dsp_time_frames,
            metrics,
            timed_actions,
            sequences,
            playing_shared,
            stop_emitter_bits: vec![0; direct.emitters.words()],
            stop_playing_bits: vec![0; direct.playings.words()],
            pause_emitter_bits: vec![0; direct.emitters.words()],
            pause_playing_bits: vec![0; direct.playings.words()],
            direct,
        }
    }

    /// (生きているエフェクトの数, 雛形のエフェクトの空き)。漏れの検査に使う。
    #[cfg(test)]
    pub(in crate::core::engine) fn voice_effect_counts(&self) -> (usize, usize) {
        (self.effect_world.len(), self.voice_effects.available())
    }

    #[cfg(test)]
    pub(in crate::core::engine) fn spatial_world(&self) -> &SpatialWorld {
        &self.spatial_world
    }

    #[cfg(test)]
    pub(in crate::core::engine) fn param_voice_count(&mut self) -> usize {
        self.spatial_world
            .params_mut()
            .map_or(0, |p| p.voice_count())
    }

    #[cfg(test)]
    pub(in crate::core::engine) fn effect_param<P: crate::effect::EffectParamId>(
        &self,
        id: crate::effect::EffectId,
        param: P,
    ) -> Option<f32> {
        let d = self.effect_world.resolve(id)?;
        self.effect_worlds.param(
            self.effect_world.kinds()[d],
            self.effect_world.state_indices()[d],
            param.as_u8(),
        )
    }

    /// cpal のコールバック 1 回分の処理。
    pub(in crate::core::engine) fn process(&mut self, data: &mut [f32]) {
        // 以下で確保・解放をしたらテストを失敗させる。`arc-swap` だけは、スレッドごとに最初の
        // `load()` で管理用のノードを 1 個確保するので、検査の前に済ませる。
        #[cfg(test)]
        let _no_alloc = {
            drop(self.shared_buffers.load());
            crate::rt_check::NoAllocGuard::new()
        };
        let sample_count = data.len();
        // ベンチマーク用に DSP 処理時間を計測。Instant::now() は macOS / Linux /
        // Windows いずれもナノ秒精度の vDSO 経由で <50 ns のオーバヘッド。
        let t_start = std::time::Instant::now();

        // コマンドを先に処理する。spawn 系を反映してから triple buffer の
        // 位置更新を適用しないと、spawn と同フレームで publish された位置が
        // resolve 失敗で捨てられ、初回 callback がデフォルト位置 [0,0,0] で
        // 再生されてしまう。
        // Phase 3-4: 予約再生用に「この callback の冒頭での DSP clock」を読む。
        // dsp_time_frames は callback 末尾で fetch_add されるため、ここでの load は
        // 「直前 callback まで完了済みの累積 frame」= 「この callback の最初の frame の DSP 時刻」。
        let clock_at_callback_start = self.dsp_time_frames.load(Ordering::Relaxed);
        // 購読マスクはコールバックごとに 1 回だけ読む。
        self.notify_bits = self.notify_mask.load();
        let frames_in_callback = (sample_count / self.device_channels.max(1)) as u64;
        // ロックフリーでバッファリストのスナップショットを取得。
        let buffers = self.shared_buffers.load();
        // 前のコールバックで音が尽きた、破棄済みのエミッターの値を返す (コマンドより前)。
        let emitter_world = &self.emitter_world;
        if let Some(p) = self.spatial_world.params_mut() {
            p.free_orphans(|slot| emitter_world.is_sounding(slot));
        }

        while let Some(cmd) = self.command_consumer.try_pop() {
            // Event 層のコマンドは時刻付きアクションの表とアクションの実行に要る状態を触るので、
            // 共通の process_command ではなくここで処理する。
            match cmd {
                Command::EventAction {
                    frame,
                    playing,
                    emitter_slot,
                    action,
                    fence,
                } => {
                    // 順序柵: このアクションより後に呼ばれた停止が先に届いていたら捨てる。
                    if self.fenced(fence, emitter_slot, playing.index) {
                        self.playing_shared.mark_done(playing.index);
                        continue;
                    }
                    self.event_action(
                        frame,
                        playing,
                        emitter_slot,
                        action,
                        fence,
                        clock_at_callback_start,
                        &buffers,
                    );
                    continue;
                }
                Command::PlaySound {
                    id,
                    emitter_slot,
                    playing,
                    fence,
                    ..
                } if self.fenced(fence, emitter_slot, playing) => {
                    // 順序柵: この再生より後に呼ばれた停止が先に届いていた。鳴らさずに終える。
                    self.end_state
                        .mark(id.index, crate::notification::EndReason::Stopped);
                    continue;
                }
                Command::PlaySequence {
                    voices,
                    slot,
                    len,
                    looping,
                    join,
                    emitter_slot,
                    volume_scale,
                    pitch_scale,
                    start_dsp_frame,
                    playing,
                    sound_slot,
                    fence,
                } => {
                    if self.fenced(fence, emitter_slot, playing) {
                        for v in voices {
                            self.end_state
                                .mark(v.index, crate::notification::EndReason::Stopped);
                        }
                        continue;
                    }
                    self.start_sequence(
                        sequence::PlaySequence {
                            voices,
                            slot,
                            len,
                            looping,
                            join,
                            emitter_slot,
                            start_dsp_frame,
                            volume_scale,
                            pitch_scale,
                            playing,
                            sound_slot,
                            fence,
                        },
                        &buffers,
                    );
                    if self.starts_paused(emitter_slot, playing) {
                        self.pause_new_voice(voices[0]);
                    }
                    continue;
                }
                Command::ReleaseEmitter { slot, .. } => {
                    // 破棄したエミッターで呼ばれた未実行のアクションは捨てる (スロットが
                    // 再利用されたとき、別のエミッターに効かないように)。
                    let shared = &self.playing_shared;
                    self.timed_actions
                        .cancel_emitter(slot, |a| shared.mark_done(a.playing));
                }
                Command::StopAll => {
                    // 未実行の時刻付きアクションも捨てる (ボイスの停止は process_command)。
                    let shared = &self.playing_shared;
                    self.timed_actions.clear(|a| shared.mark_done(a.playing));
                    self.sequences.clear();
                }
                _ => {}
            }
            // Phase 3-2: ApplySnapshot は active_snapshot / shared_snapshots に
            // アクセスする必要があるため、共通の process_command ではなくここで処理する。
            if let Command::ApplySnapshot {
                snapshot_index,
                generation,
                fade_samples,
            } = cmd
            {
                apply_snapshot(
                    crate::snapshot::SnapshotId {
                        index: snapshot_index,
                        generation,
                    },
                    fade_samples,
                    &self.shared_snapshots,
                    &mut self.active_snapshot,
                    &self.bus_world,
                    &self.source_world,
                    &self.effect_world,
                    &self.effect_worlds,
                );
                continue;
            }
            // 一時停止中のエミッター / Playing で鳴らした音は、一時停止した状態で始める。
            let start_paused = match cmd {
                Command::PlaySound {
                    id,
                    emitter_slot,
                    playing,
                    ..
                } if self.starts_paused(emitter_slot, playing) => Some(id),
                _ => None,
            };
            let Some(cmd) = self.redirect_sequence_command(cmd) else {
                continue;
            };
            process_command(
                cmd,
                &mut self.bus_world,
                &mut self.source_world,
                &mut self.spatial_world,
                &mut self.effect_world,
                &mut self.effect_worlds,
                &mut self.voice_effects,
                &mut self.emitter_world,
                &self.emitter_shared,
                &self.emitter_release,
                &mut self.emitter_overrides,
                &self.sound_objects,
                &self.end_state,
                self.master_bus_id,
                &self.metrics,
            );
            if let Some(id) = start_paused {
                self.pause_new_voice(id);
            }
        }

        // 直接経路 (停止・一時停止) を当てる。コマンドの後なので、同じフレームで生まれた
        // ボイスも対象になる (順序柵で「停止より後の再生」は除く)。
        self.apply_direct(clock_at_callback_start);

        // 時刻付きアクションのうち、このコールバックの範囲に入ったものを時刻順に実行する。
        self.run_due_actions(clock_at_callback_start + frames_in_callback, &buffers);

        // Phase 3-2: 進行中の Snapshot 補間を進める (毎コールバックで sample_count 進む)。
        if self.active_snapshot.is_active()
            && let Some(snapshot) = tick_snapshot_interpolation(
                &mut self.active_snapshot,
                sample_count as u64,
                &mut self.bus_world,
                &mut self.source_world,
                &self.effect_world,
                &mut self.effect_worlds,
            )
        {
            emit_notification(
                &mut self.notification_producer,
                &self.metrics,
                self.notify_bits,
                Notification::SnapshotFadeCompleted { snapshot },
            );
        }

        // ゲームパラメータの値を目標へ近づけ、バスのつなぎに反映する。Snapshot より後なので、
        // エフェクトのパラメータはつなぎの値が勝つ。
        self.spatial_world.update_param_values(frames_in_callback);
        if let Some(p) = self.spatial_world.params_mut()
            && p.has_buses()
        {
            self.bus_world.reset_param_gains();
            p.apply_buses(|target, v| match target {
                BusTarget::Gain(bus) => self.bus_world.mul_param_gain(bus, v),
                BusTarget::Effect { id, param } => effect::apply_effect_param(
                    id,
                    param,
                    v,
                    &self.effect_world,
                    &mut self.effect_worlds,
                ),
            });
        }

        // DSP パラメータ変更で立った dirty フラグをフラッシュして係数を再計算する。
        self.effect_worlds.flush_dirty(self.device_sample_rate);

        // Phase 3-3: Compressor の sidechain buffer は、Send tap 書き込み前に
        // 必ずゼロクリアしておく必要がある (per-callback の最大値が乗らないと検波器が誤反応)。
        self.effect_worlds
            .clear_compressor_sidechain_buffers(sample_count);

        // triple buffer から最新の listener を取り込む。エミッターの位置は共有 atomic SoA を
        // pass 1 が直接読む (commands の後なので、同フレームで生まれたボイスのエミッターも対象)。
        if self.listener_output.update() {
            // SP-06: フォーカス系フィールドは Command で管理しているため
            // pose（位置・向き）のみを反映する。直接代入すると triple buffer
            // 入力側に残っているデフォルト focus 値で上書きされてしまう。
            // SP-10: velocity も入力側で publish される最新値をそのまま反映する。
            let pose = self.listener_output.output_buffer_mut();
            self.spatial_world
                .listener
                .update(pose.position, pose.forward, pose.up);
            self.spatial_world.listener.velocity = pose.velocity;
        }
        // ライブパラメータ（volume / pitch / spatial_enabled）を atomic から dense へ反映。
        // generation 一致しないスロット（古い設定 or 未初期化）は無視する。
        // dense 配列をシーケンシャルに走査するため L1 キャッシュ親和的。
        apply_live_params(
            &self.live_params,
            &mut self.source_world,
            &mut self.spatial_world,
        );

        // mix_buffer をゼロクリア。
        self.bus_world.clear_mix_buffers(sample_count);

        // Phase 3-1: Custom Attenuation Curve のレジストリも snapshot 取得。
        let curves = self.shared_curves.load();

        // 空間計算 pass 1: 鳴っているエミッターの幾何計算をエミッター単位で 1 回だけ行う。
        EmitterSpatialSystem::update(
            &mut self.emitter_world,
            &self.emitter_shared,
            &self.spatial_world.listener,
            &mut self.emitter_results,
        );

        self.adpcm.lod.update_buses(&self.bus_world);
        // Source ミキシング → BusWorld の mix_buffer に加算。
        {
            let mix_buf = self.bus_world.mix_buffer_mut();
            SourceMixingSystem::update(
                &mut self.source_world,
                &mut self.spatial_world,
                &mut self.effect_world,
                &mut self.effect_worlds,
                &mut self.mono_scratch,
                &mut self.adpcm,
                &mut self.voice_batch,
                &mut self.start_offset_scratch,
                mix_buf,
                crate::bus::MAX_MIX_BUFFER_SIZE,
                sample_count,
                self.device_channels,
                self.device_sample_rate,
                clock_at_callback_start,
                frames_in_callback,
                &buffers,
                &curves,
                &self.emitter_results,
                self.max_physical_voices,
                &mut self.virtualizer,
                &mut self.mix_report,
            );
        }

        // Sequence のボイスを鳴らす (コールバックの途中で次の子へつなぐ)。
        if !self.sequences.active().is_empty() {
            self.run_sequences(
                clock_at_callback_start,
                frames_in_callback,
                &buffers,
                &curves,
            );
        }

        self.source_world.gains.finish();

        // ボイスの状態 (鳴り始め・仮想化・ループ回数) を公開する。despawn より前に行う
        // (このコールバックで鳴って終わったボイスも、鳴り始めとループ回数を残す)。
        self.publish_voice_state();

        // 再生終了 Source の despawn。終了理由を end_state に記録する。
        SourceLifecycleSystem::update(
            &mut self.source_world,
            &mut self.spatial_world,
            &mut self.emitter_world,
            &self.emitter_release,
            &buffers,
            &self.end_state,
            |world, dense| {
                effect::release_voice_effects(
                    world.pre_chain_slice(dense),
                    &mut self.effect_world,
                    &mut self.effect_worlds,
                    &mut self.voice_effects,
                )
            },
        );

        // コーン / 内蔵 LPF の上限を超えたボイスがあれば、コールバックごとに 1 件にまとめて知らせる。
        let overflow = self.spatial_world.take_cone_overflow();
        if overflow > 0 {
            emit_notification(
                &mut self.notification_producer,
                &self.metrics,
                self.notify_bits,
                Notification::FilteredVoiceOverflow { count: overflow },
            );
        }

        // ゲームパラメータも同じ。
        let overflow = self
            .spatial_world
            .params_mut()
            .map_or(0, |p| p.take_overflow());
        if overflow > 0 {
            emit_notification(
                &mut self.notification_producer,
                &self.metrics,
                self.notify_bits,
                Notification::ParamVoiceOverflow { count: overflow },
            );
        }

        // バス処理 → output_buffer へ書き出し。
        BusSystem::update(
            &mut self.bus_world,
            &mut self.effect_world,
            &mut self.effect_worlds,
            data,
            self.device_channels,
            sample_count,
        );

        // マスター出力 soft limiter。多重再生時にサンプル総和が ±1.0 を超えても
        // デバイス側でハードクリップせず ±1.0 に漸近する。透過域は |x| <= 0.8 で、
        // 単発再生やゲイン段の単体テスト相当の信号には影響しない。capture も
        // この後で取るため、外部録音にもリミッタ後の信号が反映される。
        apply_soft_clip(data);

        // マスター出力キャプチャ。enabled でない限り capture_sink には触らない。
        // SPSC リングはメインが確保して渡すので alloc 0、push_slice は memcpy + atomic 1 回。
        if self.capture_shared.enabled.load(Ordering::Relaxed)
            && let Some(producer) = self.capture_sink.producer_mut()
        {
            let pushed = producer.push_slice(data);
            if pushed < data.len() {
                let dropped = (data.len() - pushed) as u64;
                self.capture_shared
                    .dropped_samples
                    .fetch_add(dropped, Ordering::Relaxed);
                // CaptureOverflow イベントは「同一 callback で取りこぼしが発生した」場合のみ
                // 1 度だけ発火する。連続発火時は「何 sample 落ちたか」が累積で
                // dropped_samples() 経由で取れるので、イベント側は U32_MAX で頭打ち。
                let dropped_u32 = dropped.min(u32::MAX as u64) as u32;
                emit_notification(
                    &mut self.notification_producer,
                    &self.metrics,
                    self.notify_bits,
                    Notification::CaptureOverflow {
                        dropped_samples: dropped_u32,
                    },
                );
            }
        }

        // DSP クロックを進める。frames = サンプル数 / チャンネル数 (per-channel)。
        // device_channels == 0 は new() で弾いているので除算は安全。
        let frames_advanced = (sample_count / self.device_channels) as u64;
        self.dsp_time_frames
            .fetch_add(frames_advanced, Ordering::Relaxed);

        // streaming バッファの underrun フラグをドレインしてイベント発火。
        // BufferId は `StreamingState::buffer_id_packed` (load_streaming 時に書き込み済み)
        // から読み出すことで slot 再利用後も正しい generation 付きで通知できる。
        // 連続発火を抑える簡易抑制 (per-buffer last-emitted カウンタ) は Phase 2-4 では未実装。
        for slot in buffers.iter() {
            let Some(buf) = slot.as_ref() else { continue };
            let Some(state) = buf.streaming_state() else {
                continue;
            };
            if state
                .underrun_flag
                .swap(false, std::sync::atomic::Ordering::AcqRel)
            {
                self.metrics
                    .streaming_underrun_count
                    .fetch_add(1, Ordering::Relaxed);
                if let Some(id) = state.buffer_id() {
                    emit_notification(
                        &mut self.notification_producer,
                        &self.metrics,
                        self.notify_bits,
                        Notification::StreamingUnderrun { buffer: id },
                    );
                }
            }
        }

        // 生存ソースのスナップショットを publish する（メインスレッドのクエリ用）。
        publish_source_snapshots(&mut self.source_snapshots_input, &self.source_world);

        // M3 可視化: プロファイラフレームを publish する。OFF のときのコストは
        // この atomic load 1 回のみ (最速経路のガードレール)。
        // 有効化直後でメイン側の確保がまだ届いていない callback は publish をスキップする。
        if self
            .profiler_enabled
            .load(std::sync::atomic::Ordering::Relaxed)
            && let Some(profiler_input) = self.profiler_sink.input_mut()
        {
            crate::core::engine::profiler::publish_profiler_frame(
                profiler_input,
                data,
                self.device_channels,
                &self.bus_world,
                &self.source_world,
                &self.spatial_world,
                &self.emitter_shared,
                &self.active_snapshot,
            );
        }

        // ベンチマーク用カウンタを更新する。
        // - Playing 数: ベンチで「実際に鳴っているボイス本数」として読まれる。
        // - virtualized 数: mix スキップされた本数 (現状の Nezia の voice steal 相当)。
        // 線形スキャン (高々 MAX_SOURCES = 256) で SoA を 1 度だけ走る。
        let mut playing = 0u32;
        let mut virt = 0u32;
        let states = self.source_world.states();
        let virts = self.source_world.is_virtuals();
        let n = states.len();
        for i in 0..n {
            if states[i] == crate::source::SourceState::Playing {
                playing += 1;
                if virts[i] {
                    virt += 1;
                }
            }
        }
        self.metrics
            .active_source_count
            .store(playing, Ordering::Relaxed);
        self.metrics
            .virtualized_voice_count
            .store(virt, Ordering::Relaxed);
        self.metrics
            .voice_steal_count
            .fetch_add(virt as u64, Ordering::Relaxed);

        // DSP 処理時間と予算を atomic に publish。
        let elapsed_ns = t_start.elapsed().as_nanos() as u64;
        // 予算 = (per-channel sample 数 / sample_rate) * 1e9。device_channels == 0 は
        // new() で除外済みのため安全。sample_rate <= 0 のときは 0 を入れる。
        let budget_ns = if self.device_sample_rate > 0.0 {
            let per_channel = (sample_count / self.device_channels) as f64;
            ((per_channel / self.device_sample_rate as f64) * 1.0e9) as u64
        } else {
            0
        };
        self.metrics
            .last_callback_ns
            .store(elapsed_ns, Ordering::Relaxed);
        self.metrics
            .last_callback_budget_ns
            .store(budget_ns, Ordering::Relaxed);
        self.metrics.callback_count.fetch_add(1, Ordering::Relaxed);
        self.metrics
            .callback_total_ns
            .fetch_add(elapsed_ns, Ordering::Relaxed);
        update_peak(&self.metrics.peak_callback_ns, elapsed_ns);
    }

    /// アクションの実行に要る状態の借用をまとめる。
    fn action_ctx<'a>(
        &'a mut self,
        buffers: &'a [Option<Arc<AudioBuffer>>],
    ) -> (
        event::ActionCtx<'a>,
        &'a mut crate::event::TimedActionWorld,
        &'a crate::event::PlayingShared,
    ) {
        (
            event::ActionCtx {
                source_world: &mut self.source_world,
                spatial_world: &self.spatial_world,
                buffers,
                notifications: &mut self.notification_producer,
                notify_bits: self.notify_bits,
                metrics: &self.metrics,
                shared_snapshots: &self.shared_snapshots,
                active_snapshot: &mut self.active_snapshot,
                bus_world: &self.bus_world,
                effect_world: &self.effect_world,
                effect_worlds: &self.effect_worlds,
            },
            &mut self.timed_actions,
            &self.playing_shared,
        )
    }

    /// `Command::EventAction`: 時刻が来ていれば実行、先なら時刻付きアクションの表に積む。
    /// 表が満杯なら捨てて `EventFailed` を通知する。どの場合も実行済み数を 1 増やす
    /// (積んだものは実行・破棄したときに増やす)。
    #[allow(clippy::too_many_arguments)]
    fn event_action(
        &mut self,
        frame: u64,
        playing: crate::event::PlayingId,
        emitter: u32,
        action: crate::event::SoundAction,
        fence: u32,
        clock_at_callback_start: u64,
        buffers: &[Option<Arc<AudioBuffer>>],
    ) {
        let (mut ctx, timed, shared) = self.action_ctx(buffers);
        if frame <= clock_at_callback_start {
            event::run_action(
                &mut ctx,
                action,
                clock_at_callback_start,
                playing.index,
                emitter,
            );
            shared.mark_done(playing.index);
            return;
        }
        let pushed = timed.push(crate::event::TimedAction {
            frame,
            action,
            playing: playing.index,
            emitter,
            fence,
        });
        if !pushed {
            shared.mark_done(playing.index);
            emit_notification(
                ctx.notifications,
                ctx.metrics,
                ctx.notify_bits,
                Notification::EventFailed {
                    playing,
                    reason: crate::event::EventFailReason::TimedActionOverflow,
                },
            );
        }
    }

    /// この再生を一時停止した状態で始めるか (エミッターか Playing が一時停止中)。
    #[inline]
    fn starts_paused(&self, emitter: u32, playing: u32) -> bool {
        self.direct.emitters.is_paused(emitter) || self.direct.playings.is_paused(playing)
    }

    fn pause_new_voice(&mut self, id: EntityId) {
        if let Some(d) = self.source_world.resolve(id)
            && self.source_world.states()[d] == SourceState::Playing
        {
            self.source_world.set_state_at(d, SourceState::Pausing);
        }
    }

    /// 順序柵: 番号 `fence` の再生 / アクションより後に、エミッターか Playing の停止が呼ばれているか。
    #[inline]
    fn fenced(&self, fence: u32, emitter: u32, playing: u32) -> bool {
        use crate::direct::seq_before;
        seq_before(fence, self.direct.emitters.stop_seq(emitter))
            || seq_before(fence, self.direct.playings.stop_seq(playing))
    }

    /// 直接経路の停止・一時停止を当てる (コマンドの取り込みの直後に 1 回)。
    ///
    /// - 停止: 取り出した対象のボイスを `frame` から止める (フェードは対象ごと)。
    ///   どちらの停止も、その停止より前に呼ばれた再生 (順序柵) だけ。未実行の時刻付きアクションも同様に捨てる。
    /// - 一時停止: 書き換えられた対象のボイスに、そのときの状態 (エミッターか Playing の
    ///   どちらかが一時停止中なら一時停止) を当てる。予約中のボイスは対象外。
    fn apply_direct(&mut self, frame: u64) {
        use crate::direct::{bit, seq_before};
        let direct = &*self.direct;
        let stop_e = direct.emitters.take_stops(&mut self.stop_emitter_bits);
        let stop_p = direct.playings.take_stops(&mut self.stop_playing_bits);
        let pause_e = direct
            .emitters
            .take_pause_dirty(&mut self.pause_emitter_bits);
        let pause_p = direct
            .playings
            .take_pause_dirty(&mut self.pause_playing_bits);
        if !(stop_e || stop_p || pause_e || pause_p) {
            return;
        }
        let emitters = self.spatial_world.emitter_slots();
        for (d, &e) in emitters.iter().enumerate().take(self.source_world.len()) {
            let p = self.source_world.playings()[d];
            let fence = self.source_world.fences()[d];
            // Playing にも順序柵が要る: 鳴り終わった Playing への停止は、スロットが次の再生に
            // 使い回された後で届くことがある。
            if stop_p
                && bit(&self.stop_playing_bits, p)
                && seq_before(fence, direct.playings.stop_seq(p))
            {
                let fade = direct.playings.stop_fade(p);
                self.source_world.schedule_stop(d, frame, fade);
                continue;
            }
            if stop_e
                && bit(&self.stop_emitter_bits, e)
                && seq_before(fence, direct.emitters.stop_seq(e))
            {
                let fade = direct.emitters.stop_fade(e);
                self.source_world.schedule_stop(d, frame, fade);
                continue;
            }
            if (pause_e && bit(&self.pause_emitter_bits, e))
                || (pause_p && bit(&self.pause_playing_bits, p))
            {
                let paused = direct.emitters.is_paused(e) || direct.playings.is_paused(p);
                match (self.source_world.states()[d], paused) {
                    (SourceState::Playing, true) => {
                        self.source_world.set_state_at(d, SourceState::Pausing)
                    }
                    (SourceState::Pausing, false) => {
                        self.source_world.set_state_at(d, SourceState::Playing)
                    }
                    _ => {}
                }
            }
        }
        if (stop_e || stop_p) && self.timed_actions.len() > 0 {
            let shared = &self.playing_shared;
            self.timed_actions.cancel_stopped(
                &self.stop_playing_bits,
                &self.stop_emitter_bits,
                |p| direct.playings.stop_seq(p),
                |e| direct.emitters.stop_seq(e),
                |a| shared.mark_done(a.playing),
            );
        }
    }

    /// 時刻付きアクションのうち `frame < until` のものを時刻順に実行する。
    fn run_due_actions(&mut self, until: u64, buffers: &[Option<Arc<AudioBuffer>>]) {
        if self.timed_actions.len() == 0 {
            return;
        }
        let (mut ctx, timed, shared) = self.action_ctx(buffers);
        timed.drain_due(until, |a| {
            event::run_action(&mut ctx, a.action, a.frame, a.playing, a.emitter);
            shared.mark_done(a.playing);
        });
    }
}

impl AudioThread {
    /// ボイス `id` の状態として見る行。Sequence の 1 つ目のボイスなら今の子の行、2 つ目なら
    /// `None` (ゲーム側から見えるボイスは 1 つ)、それ以外は自分の行。
    fn voice_state_row(&self, id: EntityId, dense: usize) -> Option<usize> {
        let Some(st) = self
            .source_world
            .sequence_at(dense)
            .slot()
            .and_then(|s| self.sequences.get(s))
        else {
            return Some(dense);
        };
        if st.voices[0] != id {
            return None;
        }
        self.source_world
            .resolve(st.voices[usize::from(st.current)])
    }

    /// ミキシングの結果から、ボイスの状態を制御側と共有する場所へ書く。
    ///
    /// - 鳴り始め: 購読されていれば、ミックスしたボイスのビットを `fetch_or` (語ごとに 1 回)。
    /// - 仮想化: 購読されていれば、鳴っているボイスの `is_virtual` を、一時停止中・停止中の
    ///   ボイスは前回の値を写し、変わった語だけ `store`。
    /// - ループ回数: 制御側が領域を確保していれば `fetch_add`。
    fn publish_voice_state(&mut self) {
        let mask = self.notify_bits;
        let want_started = mask & NotificationKind::VoiceStarted.bit() != 0;
        let want_virtual = crate::notification::NotificationMask::wants_virtual(mask);
        let loops = self.voice_state.loops.get();
        let n = self.source_world.states().len();
        if !want_started && !want_virtual && loops.is_none() {
            // 何も購読していない: ミキシングの結果を消すだけ。
            if let Some(r) = self.mix_report.get_mut(..n) {
                r.fill(0);
            }
            return;
        }
        if want_virtual {
            self.virt_next.fill(0);
        }
        let states = self.source_world.states();
        let virtuals = self.source_world.is_virtuals();
        for d in 0..n {
            let report = self.mix_report.get_mut(d).map_or(0, std::mem::take);
            if report == 0 && !want_virtual {
                continue;
            }
            let Some(id) = self.source_world.entity_at_dense(d) else {
                continue;
            };
            let (w, bit) = ((id.index / 64) as usize, 1u64 << (id.index % 64));
            if want_started
                && report & MIX_PLAYED != 0
                && let Some(word) = self.started_words.get_mut(w)
            {
                *word |= bit;
            }
            let wrapped = report & 0xFFFF;
            if wrapped != 0
                && let Some(counter) = loops.and_then(|l| l.get(id.index as usize))
            {
                counter.fetch_add(wrapped as u16, Ordering::Relaxed);
            }
            // Sequence は、ゲーム側から見えるボイスに今の子の状態を載せる。
            if want_virtual
                && let Some(d) = self.voice_state_row(id, d)
                && let Some(next) = self.virt_next.get_mut(w)
            {
                let on = match states[d] {
                    SourceState::Playing => virtuals[d],
                    SourceState::Pausing | SourceState::Stopped | SourceState::Finished => {
                        self.virt_last.get(w).is_some_and(|l| l & bit != 0)
                    }
                    SourceState::Scheduled => false,
                };
                if on {
                    *next |= bit;
                }
            }
        }
        if want_started {
            for (word, shared) in self
                .started_words
                .iter_mut()
                .zip(self.voice_state.started.iter())
            {
                if *word != 0 {
                    shared.fetch_or(std::mem::take(word), Ordering::Release);
                }
            }
        }
        if want_virtual {
            for ((next, last), shared) in self
                .virt_next
                .iter()
                .zip(self.virt_last.iter_mut())
                .zip(self.voice_state.virtual_bits.iter())
            {
                if *next != *last {
                    *last = *next;
                    shared.store(*next, Ordering::Release);
                }
            }
        }
    }
}

/// 低頻度の通知を小リングへ push し、満杯による失敗を `notification_queue_full` で計数する。
///
/// audio thread から呼ばれるため非ブロッキング必須 (`try_push` + atomic add のみ)。
/// ボイスの終了はこのリングを使わない (`VoiceEndState` のビットセット)。
/// 購読されていない種類 (`mask` にビットが無い) は積まずに捨てる。
pub(super) fn emit_notification(
    producer: &mut ringbuf::HeapProd<Notification>,
    metrics: &EngineMetrics,
    mask: u64,
    n: Notification,
) {
    if !crate::notification::wants(mask, &n) {
        return;
    }
    if producer.try_push(n).is_err() {
        metrics
            .notification_queue_full
            .fetch_add(1, Ordering::Relaxed);
    }
}

/// 共有 atomic スロットから dense 配列へライブパラメータを反映する。
///
/// 全アクティブソースを 1 ループで走査し、各スロットを atomic load する。
/// generation が EntityId と一致しないスロットはスキップ（新スロット reuse 直後の
/// 古い値や、メイン側がまだ priming していないスロットを誤適用しないため）。
fn apply_live_params(
    live: &SourceLiveParams,
    source_world: &mut SourceWorld,
    spatial_world: &mut SpatialWorld,
) {
    let count = source_world.len();
    for dense in 0..count {
        let Some(id) = source_world.entity_at_dense(dense) else {
            continue;
        };
        if let Some(v) = live.load_volume(id) {
            source_world.write_vol(dense, v);
        }
        if let Some(p) = live.load_pitch(id) {
            source_world.write_pitch(dense, p);
        }
        if let Some(e) = live.load_spatial_enabled(id) {
            spatial_world.set_enabled(dense, e);
        }
    }
}

/// 生存ソースのスナップショットを triple buffer に publish する。
///
/// `clear + push` で再確保が起きないよう、入力バッファ容量は `MAX_SOURCES` で
/// 事前確保されている前提（`build_source_snapshots_buffer()` 参照）。
fn publish_source_snapshots(
    input: &mut triple_buffer::Input<Vec<SourceSnapshot>>,
    source_world: &SourceWorld,
) {
    let buf = input.input_buffer_mut();
    buf.clear();
    for (id, sample_offset) in source_world.snapshots() {
        buf.push(SourceSnapshot {
            index: id.index,
            generation: id.generation,
            sample_offset,
        });
    }
    input.publish();
}
