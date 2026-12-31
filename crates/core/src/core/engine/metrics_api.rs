//! ベンチマーク・観測用のメトリクス公開 API。
//!
//! いずれも任意スレッドから lock-free に読める (atomic relaxed load)。
//! Unity の `AudioSettings.GetCPULoad()` や `Time.time` との比較ベンチマークに使う。

use std::sync::atomic::Ordering;

use crate::command::Command;
use crate::memory::{self, NeziaMemoryStats, vec_cap_bytes};
use crate::metrics::{DropoutStats, DspStats};
use crate::notification::Notification;

use ringbuf::traits::Observer;

use super::{COMMAND_RING_CAPACITY, EngineCore};

impl EngineCore {
    /// エンジン起動以降に audio thread が処理した累積フレーム数 (per-channel sample count)。
    ///
    /// Unity の `Time.time` / 動画フレーム位置と相関を取って、録音 PCM とビデオの
    /// 同期点を決めるのに使う。
    #[must_use]
    pub fn dsp_time_samples(&self) -> u64 {
        self.dsp_time_frames.load(Ordering::Relaxed)
    }

    /// `dsp_time_samples()` を秒に換算した値。
    #[must_use]
    pub fn dsp_time_seconds(&self) -> f64 {
        let frames = self.dsp_time_samples() as f64;
        let sr = self.device_sample_rate as f64;
        if sr <= 0.0 { 0.0 } else { frames / sr }
    }

    /// 今から `delay_seconds` 後の DSP frame (`play_sound_at_frame` の予約時刻)。
    /// `delay_seconds <= 0.0` は `0` (= 即時)。計算結果が `0` になる場合は `1` に繰り上げる。
    #[must_use]
    pub fn dsp_frame_after(&self, delay_seconds: f64) -> u64 {
        if delay_seconds <= 0.0 {
            return 0;
        }
        let delta = (delay_seconds * self.device_sample_rate as f64) as u64;
        self.dsp_time_samples().saturating_add(delta).max(1)
    }

    /// 直近 audio callback の DSP CPU 計測値スナップショットを返す。
    #[must_use]
    pub fn dsp_stats(&self) -> DspStats {
        DspStats {
            last_callback_ns: self.metrics.last_callback_ns.load(Ordering::Relaxed),
            peak_callback_ns: self.metrics.peak_callback_ns.load(Ordering::Relaxed),
            callback_count: self.metrics.callback_count.load(Ordering::Relaxed),
            callback_total_ns: self.metrics.callback_total_ns.load(Ordering::Relaxed),
            last_callback_budget_ns: self.metrics.last_callback_budget_ns.load(Ordering::Relaxed),
        }
    }

    /// 直近 audio callback 末尾で観測された生存ソース数 (Playing/Pausing/Stopped 含む)。
    ///
    /// `poll_notifications()` 経由のスナップショットではなく、audio thread が atomic に
    /// 公開した最新値。ベンチマーク時に「実際にいま鳴っているボイス本数」を
    /// 計測するのに使う。`poll_notifications()` 不要。
    #[must_use]
    pub fn active_source_count(&self) -> u32 {
        self.metrics.active_source_count.load(Ordering::Relaxed)
    }

    /// 直近 audio callback 末尾で virtualized (mix スキップ) 状態だったボイス数。
    #[must_use]
    pub fn virtualized_voice_count(&self) -> u32 {
        self.metrics.virtualized_voice_count.load(Ordering::Relaxed)
    }

    /// ドロップアウト系カウンタのスナップショット (cumulative)。
    ///
    /// - `voice_steal`: callback ごとの virtualized voice 数の累積和 (voice-frame 単位)。
    ///   現状の Nezia は MAX_PHYSICAL_VOICES 超過時に「古いボイスを止める」のではなく
    ///   「優先度下位を一時的に mix スキップ」する設計のため、伝統的な voice steal とは
    ///   意味が異なる点に注意。
    /// - `streaming_underrun`: ストリーミングバッファ underrun の累積発生回数。
    /// - `dropped_play_calls`: ボイス (`max_sources`) / Playing (`max_playing`) の上限による発音失敗の累積回数。
    /// - `command_queue_full`: `update()` がコマンドリングへ送るときに満杯だった累積回数。
    ///   コマンドは落とさず次の `update()` に持ち越すので、再生の失敗ではなく
    ///   「1 フレームの API バーストがリング容量を超えた (サウンドスレッドへ届くのが遅れた)」
    ///   ことを示す。`dropped_play_calls` とは原因が異なる。
    #[must_use]
    pub fn dropouts(&self) -> DropoutStats {
        DropoutStats {
            voice_steal: self.metrics.voice_steal_count.load(Ordering::Relaxed),
            streaming_underrun: self
                .metrics
                .streaming_underrun_count
                .load(Ordering::Relaxed),
            dropped_play_calls: self.metrics.dropped_play_calls.load(Ordering::Relaxed),
            command_queue_full: self.metrics.command_queue_full.load(Ordering::Relaxed),
            notification_queue_full: self.metrics.notification_queue_full.load(Ordering::Relaxed),
            dropped_clip_effects: self.metrics.dropped_clip_effects.load(Ordering::Relaxed),
        }
    }

    /// Nezia エンジンの**メモリ使用量スナップショット**を返す。
    ///
    /// 計測経路は 2 系統:
    ///
    /// 1. **グローバルアロケータ統計** (`heap_*` / `alloc_count` / `free_count`)
    ///    [`crate::TrackingAllocator`] が `#[global_allocator]` として登録された
    ///    実行体 (典型: `nezia-ffi` の cdylib) でのみ有効。それ以外では `heap_tracked = false`
    ///    かつ `heap_*` / `alloc_count` / `free_count` は 0。
    ///
    /// 2. **サブシステム別 walker** (`voices_bytes` / `buffers_bytes` / `effects_bytes` / `graph_bytes`)
    ///    各 World / Pool / Registry が確保している `Vec` / `Box<[T]>` の **capacity ベース**
    ///    のヒープ実バイト合計。常時取得可能。
    ///
    /// 取得コストは μs 未満 (各 World の Vec::capacity を読むだけ)。毎フレーム呼んでも問題ない。
    /// audio thread の hot path には一切影響しない。
    #[must_use]
    pub fn memory_stats(&self) -> NeziaMemoryStats {
        let (heap_in_use, heap_peak, allocs, frees, tracked) = memory::snapshot_global();

        // ── voices_bytes: ソース・空間情報・ライブパラメータ・スナップショット ──
        // SourceWorld / SpatialWorld は audio thread に move 済みなので、init 時に
        // 静的キャッシュした値 (`audio_thread_static_bytes`) からは引き出せず、
        // walker からは触れない。便宜上、audio_thread_static_bytes を `voices_bytes` に
        // **含めず** 別カウントにすると合計が見えにくいので、ここでは
        // 「main thread 側のソース関連 Vec のみ」を voices に集計し、audio thread 側は
        // graph_bytes に押し込む (元 World の所有者がいないため)。
        // → ユーザ向け表示では `breakdown_total()` がほぼ heap_bytes_in_use と一致する。
        // 位置・速度はボイスではなくエミッターが持つ (共有 atomic SoA、下の emitter_bytes)。
        let triple_buffer_per_source = std::mem::size_of::<super::SourceSnapshot>();
        // 各 triple_buffer は 3 スロット (alloc 不要を保つため init 時に max_sources で確保済み)。
        let max_sources = self.live_params.memory_bytes()
            / (3 * std::mem::size_of::<std::sync::atomic::AtomicU64>()).max(1); // 3 fields × AtomicU64
        let triple_buffer_bytes = (3 * max_sources * triple_buffer_per_source) as u64;

        // エミッター: メインの発行管理 + 共有 atomic SoA + 解放ビットセット。
        // (サウンドスレッド側の EmitterWorld / pass 1 結果は audio_thread_static_bytes に含む)
        let emitter_bytes = (self.emitters.memory_bytes()
            + self.emitter_shared.memory_bytes()
            + self.emitter_release.memory_bytes()) as u64;

        let voices_bytes = self.source_slots.memory_bytes() as u64
            + self.live_params.memory_bytes() as u64
            + self.source_state_cache.memory_bytes() as u64
            + vec_cap_bytes(&self.source_sends) as u64
            + triple_buffer_bytes
            + emitter_bytes;

        // ── buffers_bytes: AudioBufferPool (PCM + streaming リング) ──
        let buffers_bytes = self.buffer_pool.memory_bytes() as u64;

        // ── effects_bytes: メイン側エフェクト管理 + audio thread 側エフェクト World ──
        // audio_thread_static_bytes は SourceWorld / SpatialWorld / BusWorld /
        // EffectWorld / EffectWorlds の合算なので、ここでは「メインスレッド側の
        // エフェクトハンドルアロケータ + bus_effects」だけを effects に集計し、
        // audio thread 側 World 全体は graph に置く。
        let bus_effects_bytes = (self.bus_effects.capacity()
            * (std::mem::size_of::<crate::effect::EffectId>()
                + std::mem::size_of::<super::effect_api::BusEffect>()
                + 16))  // HashMap entry overhead 概算
            as u64;
        let effects_bytes = self.effect_slots.memory_bytes() as u64 + bus_effects_bytes;

        // ── graph_bytes: バス routing / send / snapshot / curve / サウンドオブジェクト /
        //                 SPSC リング (command/notification/capture) + audio thread 側 World 全体 +
        //                 プロファイラ triple buffer (有効化後のみ) ──
        let command_ring_bytes = (COMMAND_RING_CAPACITY * std::mem::size_of::<Command>()) as u64;
        // 通知: 低頻度の小リング + ボイス終了ビットセット / 理由 + Send 保持ビットセット。
        let notification_bytes =
            (self.notification_consumer.capacity().get() * std::mem::size_of::<Notification>()
                + self.end_state.memory_bytes()
                + self.voice_state.memory_bytes()
                + self.voice_tracking.memory_bytes()
                + self.source_has_sends.capacity() * std::mem::size_of::<u64>()) as u64;

        let graph_bytes = self.bus_routing.memory_bytes() as u64
            + self.send_slots.memory_bytes() as u64
            + self.snapshot_registry.memory_bytes() as u64
            + self.curve_registry.memory_bytes() as u64
            + self.sound_objects.memory_bytes() as u64
            + self.events.memory_bytes() as u64
            + self.dictionary.memory_bytes() as u64
            + self.switches.memory_bytes() as u64
            + self.params.memory_bytes() as u64
            + self.playings.memory_bytes() as u64
            + self.sequence_slots.memory_bytes() as u64
            + self.direct.memory_bytes() as u64
            + self.control.memory_bytes() as u64
            + crate::memory::vec_cap_bytes(&self.playing_done_scratch) as u64
            + crate::memory::vec_cap_bytes(&self.pending_notifications) as u64
            + command_ring_bytes
            + notification_bytes
            + self.capture_host.allocated_bytes()
            + self.audio_thread_static_bytes
            + self
                .profiler_host
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .allocated_bytes();

        NeziaMemoryStats {
            heap_bytes_in_use: heap_in_use,
            heap_bytes_peak: heap_peak,
            alloc_count: allocs,
            free_count: frees,
            heap_tracked: tracked,
            voices_bytes,
            buffers_bytes,
            effects_bytes,
            graph_bytes,
        }
    }
}
