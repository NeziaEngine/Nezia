//! エンジン生成・破棄・グローバル制御。

use nezia_core::{EngineConfig, SoundEngine};

use crate::panic::{guard_entity, guard_result, guard_value};
use crate::types::{NeziaEngineConfig, NeziaEntityId, NeziaMemoryBudget, NeziaResult};

/// 不透明エンジンハンドル。
///
/// `*mut NeziaEngine` は `Box<SoundEngine>` を `into_raw` したポインタとして扱う。
pub struct NeziaEngine {
    pub(crate) inner: SoundEngine,
    /// `nezia_engine_poll_notifications` で取り出したが、呼出側の配列に入りきらなかった通知。
    /// 次の呼び出しで先に返す (メインスレッドなので確保してよい、容量は再利用)。
    pub(crate) pending: std::collections::VecDeque<crate::types::NeziaNotification>,
}

/// エンジンを生成する。失敗時は NULL を返す。
///
/// # 安全性
/// 戻り値は `nezia_engine_free` で必ず解放すること。
#[unsafe(no_mangle)]
pub extern "C" fn nezia_engine_new() -> *mut NeziaEngine {
    guard_value(std::ptr::null_mut(), || match SoundEngine::new() {
        Ok(engine) => Box::into_raw(Box::new(NeziaEngine {
            inner: engine,
            pending: std::collections::VecDeque::new(),
        })),
        Err(_) => std::ptr::null_mut(),
    })
}

/// `EngineConfig` を指定してエンジンを生成する。失敗時は NULL を返す。
///
/// `config` が NULL、または `validate()` を通らなかった場合 (`max_sources == 0` /
/// `max_physical_voices == 0` / `max_physical_voices > max_sources` / `max_emitters < 2` /
/// `max_playing == 0`) は NULL を
/// 返す。`nezia_engine_new` と同様に成功時は `nezia_engine_free` で解放すること。
///
/// # 安全性
/// `config` が非 NULL のとき `*config` が有効な `NeziaEngineConfig` であること。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_engine_new_with_config(
    config: *const NeziaEngineConfig,
) -> *mut NeziaEngine {
    guard_value(std::ptr::null_mut(), || {
        if config.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: 呼出側契約により `config` が非 NULL なら `*config` は有効。
        let cfg = unsafe { (*config).to_core() };
        match SoundEngine::with_config(cfg) {
            Ok(engine) => Box::into_raw(Box::new(NeziaEngine {
                inner: engine,
                pending: std::collections::VecDeque::new(),
            })),
            Err(_) => std::ptr::null_mut(),
        }
    })
}

/// 設定から、エンジンが使うメモリ量をデバイスを開かずに求める (メモリ予算の確認用)。
///
/// 実際と同じ確保を行ってから数えて捨てるので、起動時やツールで呼ぶ (毎フレーム呼ばない)。
/// 設定が不正なら `InvalidArgument`。
///
/// # 安全性
/// `config` は有効な `NeziaEngineConfig`、`out_budget` は書き込み可能な `NeziaMemoryBudget` を
/// 指していること (NULL なら `NullPointer`)。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_engine_config_memory_budget(
    config: *const NeziaEngineConfig,
    sample_rate: u32,
    channels: u16,
    out_budget: *mut NeziaMemoryBudget,
) -> NeziaResult {
    guard_result(|| {
        if config.is_null() || out_budget.is_null() {
            return NeziaResult::NullPointer;
        }
        // SAFETY: 呼出側契約により `config` は有効。
        let config = unsafe { (*config).to_core() };
        let Ok(b) = config.memory_budget(sample_rate, channels) else {
            return NeziaResult::InvalidArgument;
        };
        // SAFETY: 呼出側契約により `out_budget` は書き込み可能。
        unsafe {
            *out_budget = NeziaMemoryBudget {
                fixed_bytes: b.fixed_bytes,
                capture_bytes: b.capture_bytes,
                profiler_bytes: b.profiler_bytes,
                game_param_bytes: b.game_param_bytes,
            };
        }
        NeziaResult::Ok
    })
}

/// 現行ビルドのデフォルト `EngineConfig` を `out_config` に書き出す。
///
/// 部分的に上書きするときのテンプレートを取得するために使う。
/// `out_config` が NULL なら何もせず `NullPointer` を返す。
///
/// # 安全性
/// `out_config` が非 NULL のとき書き込み可能な `NeziaEngineConfig` を指していること。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_engine_config_default(
    out_config: *mut NeziaEngineConfig,
) -> NeziaResult {
    guard_result(|| {
        if out_config.is_null() {
            return NeziaResult::NullPointer;
        }
        // SAFETY: 呼出側契約により `out_config` は書き込み可能。
        unsafe { *out_config = NeziaEngineConfig::from_core(EngineConfig::default()) };
        NeziaResult::Ok
    })
}

/// エンジンを破棄する。NULL は無視する。
///
/// # 安全性
/// `engine` は `nezia_engine_new` の戻り値かつ未解放であること。同一ポインタを
/// 二重解放してはならない。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_engine_free(engine: *mut NeziaEngine) {
    if engine.is_null() {
        return;
    }
    guard_value((), || {
        // SAFETY: 呼出側契約により `engine` は `Box::into_raw` 由来。
        unsafe { drop(Box::from_raw(engine)) };
    });
}

/// マスター音量（マスターバスの gain）を設定する。0.0〜1.0 にクランプされる。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_engine_set_volume(
    engine: *mut NeziaEngine,
    volume: f32,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if engine.inner.set_volume(volume) {
            NeziaResult::Ok
        } else {
            NeziaResult::QueueFull
        }
    })
}

/// すべてのボイスを停止する。登録済みコールバックは解放される（呼ばれない）。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_engine_stop_all(engine: *mut NeziaEngine) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        if engine.inner.stop_all() {
            NeziaResult::Ok
        } else {
            NeziaResult::QueueFull
        }
    })
}

/// 通知の種類 `kind` (`NEZIA_NOTIFICATION_*`) の購読を切り替える。購読していない種類は
/// 積まずに捨てる (以後に起きたものから効く)。既定では頻度の高いもの (`CONTAINER_PICKED` / `VOICE_STARTED` / `VOICE_VIRTUALIZED` /
/// `VOICE_RESTORED` / `LOOP_WRAPPED`) 以外を購読している。
///
/// - `VOICE_ENDED` / `EVENT_ENDED` / `BUFFER_LOADED` / `LOAD_FAILED` は後始末に要るので常に届く。`enabled = false` なら `InvalidArgument`。
/// - 未知の `kind` は `InvalidArgument`。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_engine_set_notification_enabled(
    engine: *mut NeziaEngine,
    kind: u8,
    enabled: bool,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        let Some(kind) = nezia_core::NotificationKind::from_u8(kind) else {
            return NeziaResult::InvalidArgument;
        };
        if engine.inner.set_notification_enabled(kind, enabled) {
            NeziaResult::Ok
        } else {
            NeziaResult::InvalidArgument
        }
    })
}

/// 通知を取り出し、呼出側の配列 `out` (容量 `cap`) に一括コピーする。戻り値はコピーした件数
/// (`engine` が NULL なら -1)。
///
/// ゲームループの毎フレーム末尾で呼ぶ想定。先頭で `nezia_engine_update` と同じ処理
/// (このフレームに積んだ再生などを送る) を行う。内部処理 (ボイスのスロット回収・Send 解放・
/// Playing の終了判定) は `out` に関わらず必ず行う。
///
/// - `out` が NULL または `cap <= 0`: 通知は捨て、内部処理だけ行って 0 を返す。非同期ロードの結果
///   (`BUFFER_LOADED` / `LOAD_FAILED`) だけは捨てずに、次に受け取る呼び出しで返す。
/// - `cap` を超えた分は保持し、次の呼び出しで先に返す (取りこぼさない)。
///
/// # 安全性
/// - `out` は `cap` 要素分の書き込み可能な領域を指すこと。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_engine_poll_notifications(
    engine: *mut NeziaEngine,
    out: *mut crate::types::NeziaNotification,
    cap: i32,
) -> i32 {
    crate::panic::guard_value(-1, || {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return -1;
        };
        let collect = !out.is_null() && cap > 0;
        let pending = &mut engine.pending;
        engine.inner.poll_notifications(|n| {
            let n = crate::types::NeziaNotification::from_core(n);
            if collect || n.is_load_result() {
                pending.push_back(n);
            }
        });
        if !collect {
            pending.retain(crate::types::NeziaNotification::is_load_result);
            return 0;
        }
        let count = pending.len().min(cap as usize);
        for i in 0..count {
            let Some(n) = pending.pop_front() else { break };
            // SAFETY: 呼出側契約により out は cap 要素分の有効領域で、i < count <= cap。
            unsafe { *out.add(i) = n };
        }
        count as i32
    })
}

/// 制御側の処理: このフレームに積んだ要求 (再生・`post_event`・Playing への操作・
/// バスやエフェクトの操作など) を解決し、サウンドスレッドへ送る。
///
/// `nezia_engine_poll_notifications` も先頭で同じ処理を行うので、フレームの終わりに
/// poll していれば呼ばなくてよい。poll より前に再生を送りたいときに呼ぶ。
///
/// # 安全性
/// `engine` は `nezia_engine_new` の戻り値であること。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_engine_update(engine: *mut NeziaEngine) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_mut() }) else {
            return NeziaResult::NullPointer;
        };
        engine.inner.update();
        NeziaResult::Ok
    })
}

/// マスターバスの EntityId を返す。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_engine_master_bus(engine: *mut NeziaEngine) -> NeziaEntityId {
    guard_entity(|| {
        let Some(engine) = (unsafe { engine.as_ref() }) else {
            return NeziaEntityId::INVALID;
        };
        NeziaEntityId::from_core(engine.inner.master_bus())
    })
}

/// 直近 audio callback の DSP CPU 計測値を取得する (ベンチマーク用)。
///
/// 任意スレッドから lock-free に呼び出せる。NULL 引数はスキップ可。
///
/// - `out_load_pct`: 直近 callback の負荷率 (0.0..=1.0+)。`last_ns / budget_ns`。
/// - `out_callback_us`: 直近 callback の処理時間 (マイクロ秒)。
/// - `out_peak_us`: 起動以降の最大 callback 処理時間 (マイクロ秒)。
/// - `out_average_us`: `callback_total_ns / callback_count` の平均処理時間 (マイクロ秒)。
/// - `out_callback_count`: 起動以降の累積 callback 回数。
///
/// Unity の `AudioSettings.GetCPULoad()` / Profiler Audio DSP CPU の対応物。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_engine_get_dsp_stats(
    engine: *mut NeziaEngine,
    out_load_pct: *mut f32,
    out_callback_us: *mut f32,
    out_peak_us: *mut f32,
    out_average_us: *mut f32,
    out_callback_count: *mut u64,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_ref() }) else {
            return NeziaResult::NullPointer;
        };
        let stats = engine.inner.dsp_stats();
        if !out_load_pct.is_null() {
            unsafe { *out_load_pct = stats.last_load() };
        }
        if !out_callback_us.is_null() {
            unsafe { *out_callback_us = stats.last_callback_ns as f32 / 1000.0 };
        }
        if !out_peak_us.is_null() {
            unsafe { *out_peak_us = stats.peak_callback_ns as f32 / 1000.0 };
        }
        if !out_average_us.is_null() {
            let avg_us = if stats.callback_count == 0 {
                0.0
            } else {
                (stats.callback_total_ns as f64 / stats.callback_count as f64 / 1000.0) as f32
            };
            unsafe { *out_average_us = avg_us };
        }
        if !out_callback_count.is_null() {
            unsafe { *out_callback_count = stats.callback_count };
        }
        NeziaResult::Ok
    })
}

/// 現在再生中 (state == Playing) のソース数を取得する。
///
/// audio thread が毎コールバック末尾に atomic store した最新値を返す
/// (`poll_notifications()` 不要)。Stopped / Pausing は除外される。Unity の
/// Playing Sources カウンタ相当。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_engine_get_active_source_count(
    engine: *mut NeziaEngine,
    out_count: *mut u32,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_ref() }) else {
            return NeziaResult::NullPointer;
        };
        if out_count.is_null() {
            return NeziaResult::NullPointer;
        }
        unsafe { *out_count = engine.inner.active_source_count() };
        NeziaResult::Ok
    })
}

/// ドロップアウト系カウンタを取得する (ベンチマーク用)。
///
/// すべて起動以降の cumulative カウンタ。NULL 引数はスキップ可。
///
/// - `out_voice_steal`: callback ごとの virtualized voice 数の累積和。
///   現状の Nezia は `MAX_PHYSICAL_VOICES` 超過時に「優先度下位を一時的に
///   mix スキップ」する設計のため、伝統的な voice steal とは意味が異なる。
///   ベンチマーク観点では「mix されなかった voice-frame の数」と読める。
/// - `out_underrun`: ストリーミングバッファ underrun の累積発生回数。
/// - `out_dropped_play_calls`: `MAX_SOURCES` 上限到達による Play コマンド失敗の累積回数。
/// - `out_command_queue_full`: SPSC コマンドリングが満杯で `try_push` が失敗した累積回数。
///   `dropped_play_calls` (= MAX_SOURCES 到達) と原因が異なる: 1 フレームで API バーストし
///   audio thread が drain する前にリングが詰まったケースを示す。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nezia_engine_get_dropouts(
    engine: *mut NeziaEngine,
    out_voice_steal: *mut u64,
    out_underrun: *mut u64,
    out_dropped_play_calls: *mut u64,
    out_command_queue_full: *mut u64,
) -> NeziaResult {
    guard_result(|| {
        let Some(engine) = (unsafe { engine.as_ref() }) else {
            return NeziaResult::NullPointer;
        };
        let d = engine.inner.dropouts();
        if !out_voice_steal.is_null() {
            unsafe { *out_voice_steal = d.voice_steal };
        }
        if !out_underrun.is_null() {
            unsafe { *out_underrun = d.streaming_underrun };
        }
        if !out_dropped_play_calls.is_null() {
            unsafe { *out_dropped_play_calls = d.dropped_play_calls };
        }
        if !out_command_queue_full.is_null() {
            unsafe { *out_command_queue_full = d.command_queue_full };
        }
        NeziaResult::Ok
    })
}
