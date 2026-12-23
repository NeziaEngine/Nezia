//! ランタイムプロファイラのメインスレッド公開 API (M3 可視化基盤)。
//!
//! Editor の可視化ウィンドウが数 Hz〜数十 Hz でポーリングする想定。
//! `profiler_frame()` は triple buffer の newest-wins 読みなので、
//! どの頻度で呼んでもサウンドスレッドを妨げない。

use std::sync::atomic::Ordering;

use super::EngineCore;

impl EngineCore {
    /// プロファイラの publish を有効/無効にする。
    ///
    /// 無効時のサウンドスレッド追加コストは atomic load 1 回のみ。
    /// 可視化ウィンドウを開いたときだけ有効にする運用を想定する。
    ///
    /// フレーム領域 (triple buffer) は初回の有効化時にメインスレッドで確保する。
    /// 一度も有効にしなければ確保しない。無効化しても解放はせず、再有効化で再利用する。
    pub fn set_profiling_enabled(&self, enabled: bool) {
        if enabled {
            self.profiler_host
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .ensure_allocated();
        }
        self.profiler_enabled.store(enabled, Ordering::Relaxed);
    }

    /// プロファイラ publish が有効か。
    #[must_use]
    pub fn profiling_enabled(&self) -> bool {
        self.profiler_enabled.load(Ordering::Relaxed)
    }
}
