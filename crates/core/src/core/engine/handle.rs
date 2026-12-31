//! 公開ハンドル `SoundEngine` と制御スレッド (`docs/design/core/threading.md`)。
//!
//! エンジンの中身 ([`EngineCore`]) は `Arc<Mutex<_>>` に入れ、ゲームスレッドの API 呼び出しと
//! 制御側の処理 (`update()` + 通知の処理 = `EngineCore::pump`) が交互に触る。
//!
//! - **同期モード** ([`UpdateMode::Sync`]): 制御側の処理は `poll_notifications()` (と `update()`) の中で
//!   ゲームスレッドが回す。ロックは常に空いている。
//! - **非同期モード** ([`UpdateMode::Async`]): NEZIA の制御スレッドが一定間隔 (5 ms) と
//!   `update()` / `poll_notifications()` で起こされたときに回す (`poll_notifications()` は
//!   未送信の要求があるときだけ起こす)。ゲームスレッドの API は要求を
//!   積むだけになり、Event の展開・Container の解決・通知の処理はゲームスレッドから外れる。
//!
//! 停止・一時停止・エミッターの姿勢は直接経路 (共有 atomic) でサウンドスレッドに届くので、
//! どちらのモードでも反映は次のコールバック。
//!
//! 公開 API は `EngineCore` のメソッドへ転送する (下の 2 つ目の `impl`)。新しい公開 API を
//! `EngineCore` に足したら、ここにも転送を足す。

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use cpal::Stream;

use crate::audio::{self, AudioBuffer, LoadOptions};
use crate::bus::{SendId, SendPosition};
use crate::config::{EngineConfig, UpdateMode};
use crate::dictionary::{LogicalId, NamedObject, RegisterNamesError};
use crate::effect::{EffectId, EffectKind, EffectParamId, EffectPosition, EffectTarget};
use crate::emitter::{EmitterId, EmitterOverride, EmitterTransform};
use crate::entity::EntityId;
use crate::event::{EventAction, EventId, PlayingId};
use crate::loader::{LoadId, LoadResult, LoadSource, LoadThread, Waited};
use crate::metrics::{DropoutStats, DspStats};
use crate::notification::{Notification, NotificationKind};
use crate::param::{
    GameParamBindingId, GameParamCurveId, GameParamDef, GameParamId, GameParamTarget,
};
use crate::snapshot::SnapshotId;
use crate::sound_object::{ClipParams, SequenceParams, SoundId};
use crate::spatial::{AttenuationCurveId, AttenuationModel};
use crate::streaming::spawn_streaming_worker;
use crate::switch::SwitchGroupId;
use crate::{BufferId, CaptureReader, NeziaMemoryStats, StreamingOpts};

use super::profiler::{ProfilerFrame, ProfilerHost};
use super::snapshot_api::SnapshotBuilder;
use super::{BufferReader, EngineCore};

/// 非同期モードの制御スレッドが起きる間隔 (要求・通知が無くても回す)。
const CONTROL_INTERVAL: Duration = Duration::from_millis(5);
/// 制御スレッドのスタック (予約メモリを抑える)。
const CONTROL_STACK_BYTES: usize = 256 * 1024;

/// サウンドエンジン。ゲームスレッドで保持し、API を呼ぶ。
///
/// 再生・`post_event`・Playing やバスへの操作は要求として積まれ、制御側の処理
/// (同期モードでは `poll_notifications()` / `update()`、非同期モードでは制御スレッド) が
/// 呼んだ順に解決してサウンドスレッドへ送る。
pub struct SoundEngine {
    /// cpal のストリームハンドル。Drop 時に再生が停止される (スレッドをまたげないのでここで持つ)。
    /// フィールドは上から順に破棄される。サウンドスレッドを止めてから `core` を片付けるため、
    /// 先頭に置く。
    _stream: Stream,
    core: Arc<Mutex<EngineCore>>,
    profiler: Arc<Mutex<ProfilerHost>>,
    /// 非同期モードの制御スレッド (同期モードでは `None`)。
    control: Option<ControlThread>,
    /// 非同期ロードのスレッド (最初の `load_async` で作る)。
    loader: Option<LoadThread>,
    last_load: u32,
    /// `poll_notifications()` が取り出した通知 (確保は制御側の `outbox` と入れ替えて再利用)。
    inbox: Vec<Notification>,
}

struct ControlThread {
    handle: JoinHandle<()>,
    stop: Arc<AtomicBool>,
    /// 起こした回数 (テスト用)。
    #[cfg(test)]
    wakes: std::sync::atomic::AtomicU32,
}

impl ControlThread {
    fn spawn(core: Arc<Mutex<EngineCore>>) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("nezia-control".into())
            .stack_size(CONTROL_STACK_BYTES)
            .spawn(move || {
                while !stop_flag.load(Ordering::Acquire) {
                    lock(&core).pump();
                    std::thread::park_timeout(CONTROL_INTERVAL);
                }
            })?;
        Ok(Self {
            handle,
            stop,
            #[cfg(test)]
            wakes: std::sync::atomic::AtomicU32::new(0),
        })
    }

    fn wake(&self) {
        #[cfg(test)]
        self.wakes.fetch_add(1, Ordering::Relaxed);
        self.handle.thread().unpark();
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 最新のプロファイラフレームへの参照 (`SoundEngine::profiler_frame`)。持っている間は
/// プロファイラの読み口をロックしているので、読んだらすぐ手放す。
pub struct ProfilerFrameGuard<'a> {
    host: MutexGuard<'a, ProfilerHost>,
}

impl std::ops::Deref for ProfilerFrameGuard<'_> {
    type Target = ProfilerFrame;
    fn deref(&self) -> &ProfilerFrame {
        self.host.current()
    }
}

impl SoundEngine {
    /// サウンドエンジンを初期化し、オーディオ再生を開始する。
    /// デフォルトのキャパシティ (`EngineConfig::default()`) で動く。
    pub fn new() -> Result<Self, Box<dyn std::error::Error>> {
        Self::with_config(EngineConfig::default())
    }

    /// `EngineConfig` を指定してサウンドエンジンを初期化する。
    /// 設定が `validate()` で弾かれた場合はそのエラーメッセージで失敗する。
    /// `update_mode = Async` なら制御スレッドを起動する。
    pub fn with_config(config: EngineConfig) -> Result<Self, Box<dyn std::error::Error>> {
        let (core, stream) = EngineCore::with_config(&config)?;
        let profiler = Arc::clone(&core.profiler_host);
        let core = Arc::new(Mutex::new(core));
        let control = match config.update_mode {
            UpdateMode::Sync => None,
            UpdateMode::Async => Some(ControlThread::spawn(Arc::clone(&core))?),
        };
        Ok(Self {
            core,
            profiler,
            control,
            loader: None,
            last_load: 0,
            inbox: Vec::with_capacity(256),
            _stream: stream,
        })
    }

    fn core(&self) -> MutexGuard<'_, EngineCore> {
        lock(&self.core)
    }

    /// 制御側の処理を回すスレッド (`EngineConfig::update_mode`)。
    #[must_use]
    pub fn update_mode(&self) -> UpdateMode {
        if self.control.is_some() {
            UpdateMode::Async
        } else {
            UpdateMode::Sync
        }
    }

    /// 積んだ要求 (再生・`post_event`・Playing やバスへの操作) をサウンドスレッドへ送る。
    ///
    /// 同期モードではこの場で解決して送る。非同期モードでは制御スレッドを起こす (submit)。
    /// `poll_notifications()` も同じことをするので、フレームの終わりに poll していれば
    /// 呼ばなくてよい。
    pub fn update(&mut self) {
        match &self.control {
            Some(control) => control.wake(),
            None => self.core().update(),
        }
    }

    /// 通知を取り出して `f` に渡す。ゲームループの毎フレーム末尾で呼ぶ。
    ///
    /// 同期モードでは先に制御側の処理 (要求の解決、ボイスのスロット回収、ボイス起点 Send の
    /// 解放、Playing の終了判定) を行う。非同期モードではそれらは制御スレッドが済ませているので、
    /// 処理済みの通知を受け取り、未送信の要求があれば制御スレッドを起こして送らせる。
    /// 要求が無ければ起こさない (通知は制御スレッドが一定間隔で処理する)。高いフレームレートで
    /// 毎フレーム起こすと、仕事が無くても起こすコストだけがかさむため。
    ///
    /// `f` はエンジンのロックを持たずに呼ぶ。再生の終わりを知るには `EventEnded { playing }` を使う
    /// (Playing ID → 処理の振り分けは呼び出し側が持つ)。
    pub fn poll_notifications(&mut self, mut f: impl FnMut(Notification)) {
        let mut inbox = std::mem::take(&mut self.inbox);
        let unsent;
        {
            let mut core = lock(&self.core);
            if self.control.is_none() {
                core.pump();
            }
            core.take_notifications(&mut inbox);
            unsent = core.has_unsent();
        }
        if let Some(control) = &self.control
            && unsent
        {
            control.wake();
        }
        for n in inbox.drain(..) {
            f(n);
        }
        self.inbox = inbox;
    }

    /// 最新のプロファイラフレームを取得する。
    ///
    /// triple buffer を update してから参照を返す (newest-wins、tearing なし)。
    /// `set_profiling_enabled(true)` 前は空フレーム (容量 0) が返る。
    #[must_use]
    pub fn profiler_frame(&mut self) -> ProfilerFrameGuard<'_> {
        let mut host = lock(&self.profiler);
        let _ = host.read();
        ProfilerFrameGuard { host }
    }

    /// Snapshot ビルダーを取得する (組み立てて `commit()` するまでエンジンをロックする)。
    ///
    /// ```ignore
    /// let s = engine.snapshot_builder()
    ///     .set_bus_gain(bgm, 0.3)
    ///     .set_bus_gain(sfx, 1.0)
    ///     .commit()?;
    /// ```
    pub fn snapshot_builder(&mut self) -> SnapshotBuilder<'_> {
        SnapshotBuilder::new(self.core())
    }
}

impl Drop for SoundEngine {
    fn drop(&mut self) {
        // 戻った後は、借りている元データを読まない。
        if let Some(loader) = self.loader.take() {
            loader.stop();
        }
        if let Some(control) = self.control.take() {
            control.stop.store(true, Ordering::Release);
            control.wake();
            let _ = control.handle.join();
        }
    }
}

// ── 公開 API の転送 (EngineCore のメソッド) ─────────────────────────────

impl SoundEngine {
    /// オーディオファイルを既定の設定 (`LoadOptions::default()`) でロードし、ハンドルを返す。
    pub fn load<P: AsRef<Path>>(
        &mut self,
        path: P,
    ) -> Result<BufferId, Box<dyn std::error::Error>> {
        self.load_with(path, LoadOptions::default())
    }

    /// オーディオファイルをロードし、ハンドルを返す。
    pub fn load_with<P: AsRef<Path>>(
        &mut self,
        path: P,
        options: LoadOptions,
    ) -> Result<BufferId, Box<dyn std::error::Error>> {
        Ok(self.add_buffer(audio::load_with(path, options)?))
    }

    /// メモリ上のエンコード済みバイト列を既定の設定でロードし、ハンドルを返す。
    pub fn load_from_memory(
        &mut self,
        bytes: &[u8],
    ) -> Result<BufferId, Box<dyn std::error::Error>> {
        self.load_from_memory_with(bytes, LoadOptions::default())
    }

    /// メモリ上のエンコード済みバイト列からロードし、ハンドルを返す。
    ///
    /// 統合層からの主要ロード経路。`NeziaAudioClip` の保持バイト列、Addressables、
    /// `UnityWebRequest` などホスト側で取得したバイト列をそのままデコードする。
    pub fn load_from_memory_with(
        &mut self,
        bytes: &[u8],
        options: LoadOptions,
    ) -> Result<BufferId, Box<dyn std::error::Error>> {
        Ok(self.add_buffer(audio::load_from_memory_with(bytes, options)?))
    }

    /// 既にデコード済みの PCM サンプル列を既定の設定でロードし、ハンドルを返す。
    pub fn load_from_pcm(&mut self, samples: &[f32], channels: u16, sample_rate: u32) -> BufferId {
        self.load_from_pcm_with(samples, channels, sample_rate, LoadOptions::default())
    }

    /// 既にデコード済みの PCM サンプル列からロードし、ハンドルを返す。
    ///
    /// Unity 標準 `AudioClip.GetData()` 結果のような、ホスト側で既に展開済みの
    /// PCM を Nezia バッファに取り込む経路（移行期間用ブリッジ）。
    /// `samples` はインターリーブ形式（ステレオなら `[L0, R0, L1, R1, ...]`）。
    /// i16 に量子化してから持つ (16bit 格子上なら誤差なし、それ以外は TPDF ディザ)。
    pub fn load_from_pcm_with(
        &mut self,
        samples: &[f32],
        channels: u16,
        sample_rate: u32,
        options: LoadOptions,
    ) -> BufferId {
        self.add_buffer(audio::load_from_pcm_with(
            samples,
            channels,
            sample_rate,
            options,
        ))
    }

    /// 先に作っておいたバッファ (`nezia::load_with` など) を登録し、ハンドルを返す。
    /// 別のスレッドでデコードしてから渡すと、エンジンを持つスレッドを待たせない。
    pub fn add_buffer(&mut self, buffer: AudioBuffer) -> BufferId {
        self.core().add_buffer(buffer)
    }

    /// 非同期にロードする。デコードと圧縮は NEZIA のロード用スレッド (1 本) が、頼んだ順に行う。
    ///
    /// 結果は `BufferLoaded` / `LoadFailed` の通知で、必ず 1 回だけ届く。`Err` はロード用
    /// スレッドを作れなかったとき。
    pub fn load_async(
        &mut self,
        source: LoadSource,
        options: LoadOptions,
    ) -> std::io::Result<LoadId> {
        let loader = match &mut self.loader {
            Some(loader) => loader,
            none => none.insert(LoadThread::spawn(Arc::clone(&self.core))?),
        };
        // 0 は FFI で「失敗」に使う。
        self.last_load = self.last_load.checked_add(1).unwrap_or(1);
        let id = LoadId(self.last_load);
        loader.push(id, source, options);
        Ok(id)
    }

    /// 非同期ロードの結果を待つ。ロード中の音をすぐ鳴らしたいときに使う。
    ///
    /// 順番待ちなら、ほかのロードを待たずに、呼んだスレッドでロードする。処理中なら終わるまで待つ。
    /// 通知は、待った場合も届く。結果の通知を `poll_notifications()` で受け取った後や、
    /// 知らない ID なら `None`。
    pub fn wait_load(&mut self, id: LoadId) -> Option<LoadResult> {
        if let Some(Waited::Queued(job)) = self.loader.as_ref().map(|l| l.wait(id)) {
            let done = job.run();
            self.core().finish_loads(vec![done]);
        }
        self.core().load_result(id)
    }

    /// 非同期ロードをやめる。結果が決まっていれば `false`。
    ///
    /// `true` でも、入れ違いで終わって `BufferLoaded` が届くことがある。元データは、どちらかの
    /// 通知が届くまで解放しないこと。
    pub fn cancel_load(&mut self, id: LoadId) -> bool {
        let Some(loader) = &self.loader else {
            return false;
        };
        match loader.cancel(id) {
            Some(Waited::Queued(job)) => {
                drop(job);
                let cancelled = (id, Err(crate::LoadFailReason::Cancelled));
                self.core().finish_loads(vec![cancelled]);
                true
            }
            Some(Waited::Finished) => true,
            None => false,
        }
    }

    /// バッファをアンロードする。
    pub fn unload(&mut self, id: BufferId) -> bool {
        self.core().unload(id)
    }

    /// オーディオファイルを **ストリーミング再生用** にロードする (Phase 2-4)。
    ///
    /// バックグラウンドのデコードワーカが起動し、再生位置に応じて部分デコードを行う。
    /// 戻り値の `BufferId` は静的バッファと同じ ID 空間で、`play_with_handle` 等の
    /// 既存 API がそのまま利用できる。長尺 BGM 用途を想定。
    pub fn load_streaming<P: AsRef<Path>>(
        &mut self,
        path: P,
        opts: StreamingOpts,
    ) -> Result<BufferId, Box<dyn std::error::Error>> {
        let handle = spawn_streaming_worker(path, opts)?;
        Ok(self.core().add_streaming(handle))
    }

    /// ストリーミングバッファをシークする (worker に転送)。
    ///
    /// 静的バッファ ID に対しては no-op。`seek_source(EntityId)` と異なり、
    /// streaming はデコーダ側の cursor を移動するためバッファ単位で指定する。
    pub fn seek_streaming(&self, id: BufferId, frame_offset: u64) {
        self.core().seek_streaming(id, frame_offset)
    }

    /// ストリーミングバッファのループフラグを設定する (worker に転送)。
    ///
    /// `true` で worker が EOF 到達時にファイル先頭へ巻き戻す (全体ループ)。
    /// 部分ループ (loop start/end) は将来フェーズで対応。
    /// 静的バッファ ID に対しては no-op。
    pub fn set_streaming_loop(&self, id: BufferId, looping: bool) {
        self.core().set_streaming_loop(id, looping)
    }

    /// 指定バッファに対する読み取り専用ハンドルを開く。
    ///
    /// `BufferReader` は内部で `Arc<AudioBuffer>` を保持するため、main thread が
    /// `unload(id)` してもハンドルが生きている間はバッファのメモリは解放されない。
    /// **任意のスレッドから `read_frames` を呼べる** のが特徴で、Unity の
    /// `AudioClip.Create(stream: true, pcmReadCallback)` のように、main thread と
    /// 別のスレッドから PCM をストリーム供給したいケース向け。
    pub fn open_buffer_reader(&self, id: BufferId) -> Option<BufferReader> {
        self.core().open_buffer_reader(id)
    }

    /// マスター音量を設定する（0.0〜1.0）。マスターバスの gain を変更する。
    #[must_use]
    pub fn set_volume(&mut self, volume: f32) -> bool {
        self.core().set_volume(volume)
    }

    /// マスターバスの EntityId を返す。
    pub fn master_bus(&self) -> EntityId {
        self.core().master_bus()
    }

    /// マスターバスに接続されたバスを生成する。
    pub fn create_bus(&mut self, gain: f32) -> Option<EntityId> {
        self.core().create_bus(gain)
    }

    /// 指定した親バスに接続されたバスを生成する。
    pub fn create_bus_routed(&mut self, gain: f32, parent: EntityId) -> Option<EntityId> {
        self.core().create_bus_routed(gain, parent)
    }

    /// バスを削除する。マスターバスは削除できない（`false` を返す）。
    /// バスに付いたエフェクトも削除する (ID は無効になる)。
    pub fn destroy_bus(&mut self, id: EntityId) -> bool {
        self.core().destroy_bus(id)
    }

    /// バスのゲインを設定する。
    #[must_use]
    pub fn set_bus_gain(&mut self, id: EntityId, gain: f32) -> bool {
        self.core().set_bus_gain(id, gain)
    }

    /// バスのミュートを設定する。
    #[must_use]
    pub fn set_bus_muted(&mut self, id: EntityId, muted: bool) -> bool {
        self.core().set_bus_muted(id, muted)
    }

    /// バスの出力先を変更する。ループが検出された場合は `false` を返す。
    #[must_use]
    pub fn set_bus_output(&mut self, id: EntityId, parent: EntityId) -> bool {
        self.core().set_bus_output(id, parent)
    }

    /// マスター出力 PCM のキャプチャを有効化し、リーダーハンドルを返す。
    ///
    /// 戻り値は **初回呼び出し時のみ Some**。リーダーは 1 個しか発行されないため、
    /// 2 回目以降は `None` を返す (既に取得済みのハンドルが流量を受け続けている)。
    /// `disable_master_capture()` 後に再度 enable すると、新しいリーダーは発行されず、既存の
    /// ハンドルへの流入が再開する。1 秒分のリングは初回の呼び出しで確保し、終了まで持ち続ける。
    ///
    /// 取得後は任意スレッドから `CaptureReader::read_interleaved()` を呼んでよい。
    /// Unity Recorder からは Unity 側のオーディオスレッドや専用録音スレッドで drain 可能。
    pub fn enable_master_capture(&mut self) -> Option<CaptureReader> {
        self.core().enable_master_capture()
    }

    /// マスター出力キャプチャを無効化する。
    ///
    /// audio thread はこれ以降リングへ push しない。既存リーダーはリング内に残る
    /// サンプルを最後まで drain してよい。再 enable も可能 (フラグを再 store するだけ)。
    pub fn disable_master_capture(&self) {
        self.core().disable_master_capture()
    }

    /// デバイス出力フォーマットを `(sample_rate_hz, channels)` で返す。
    ///
    /// Unity Recorder の wav/mp4 mux 設定や、自前の録音 muxer 構築に使う。
    #[must_use]
    pub fn output_format(&self) -> (u32, u16) {
        self.core().output_format()
    }

    /// 積んだ要求の数 (まだ `update()` で解決していないもの)。
    #[must_use]
    pub fn pending_requests(&self) -> usize {
        self.core().pending_requests()
    }

    /// 通知の種類ごとの購読を切り替える。購読していない種類は、サウンドスレッドでも
    /// 制御側でも積まずに捨てる (以後に起きたものから効く)。
    ///
    /// `VoiceEnded` / `EventEnded` / `BufferLoaded` / `LoadFailed` は後始末に要るので常に届き、`false` を渡しても変わらない
    /// (戻り値 `false`)。既定では頻度の高いもの (`ContainerPicked` / `VoiceStarted` /
    /// `VoiceVirtualized` / `VoiceRestored` / `LoopWrapped`) 以外を購読している。
    /// `LoopWrapped` は初めて購読したときにボイスごとの回数の領域を確保する。
    pub fn set_notification_enabled(&mut self, kind: NotificationKind, enabled: bool) -> bool {
        self.core().set_notification_enabled(kind, enabled)
    }

    /// その種類の通知を購読しているか。
    #[must_use]
    pub fn is_notification_enabled(&self, kind: NotificationKind) -> bool {
        self.core().is_notification_enabled(kind)
    }

    /// Playing を止める。そのボイスを `fade_seconds` かけてフェードアウトし、まだ実行して
    /// いない遅延付きのアクションを捨てる。停止の開始はサンプル単位。Playing が終わっていれば `false`。
    pub fn stop_playing(&mut self, playing: PlayingId, fade_seconds: f32) -> bool {
        self.core().stop_playing(playing, fade_seconds)
    }

    /// 複数の Playing を `fade_seconds` かけて止める (ステージ終端の一括停止など)。
    /// 直接経路なのでコマンドリングを使わず、件数に上限はない。戻り値は止めた (生きていた) 件数。
    pub fn stop_playing_many(&mut self, playings: &[PlayingId], fade_seconds: f32) -> usize {
        self.core().stop_playing_many(playings, fade_seconds)
    }

    /// Playing を一時停止する。再生位置は保持される。終わっていれば `false`。
    #[must_use]
    pub fn pause_playing(&mut self, playing: PlayingId) -> bool {
        self.core().pause_playing(playing)
    }

    /// 一時停止中の Playing を再開する (Event の `Pause` で止まったボイスも戻る)。
    /// エミッターが一時停止中なら、そのボイスは止まったまま。終わっていれば `false`。
    #[must_use]
    pub fn resume_playing(&mut self, playing: PlayingId) -> bool {
        self.core().resume_playing(playing)
    }

    /// エミッターで鳴っている音をすべて `fade_seconds` かけて止め、そのエミッターで呼ばれた
    /// 未実行の遅延付きアクションを捨てる。この呼び出しより後に鳴らした音は止めない。
    /// エミッターが無効なら `false`。
    pub fn stop_emitter(&mut self, emitter: EmitterId, fade_seconds: f32) -> bool {
        self.core().stop_emitter(emitter, fade_seconds)
    }

    /// エミッターを一時停止する。鳴っている音を止め、以後このエミッターで鳴らす音も
    /// 一時停止した状態で始まる (`resume_emitter` まで)。エミッターが無効なら `false`。
    #[must_use]
    pub fn pause_emitter(&mut self, emitter: EmitterId) -> bool {
        self.core().pause_emitter(emitter)
    }

    /// エミッターの一時停止を解く。Playing 単位で一時停止しているボイスは止まったまま。
    #[must_use]
    pub fn resume_emitter(&mut self, emitter: EmitterId) -> bool {
        self.core().resume_emitter(emitter)
    }

    /// 対象の指定チェーン末尾にエフェクトを追加する。
    ///
    /// 拒否されるケース (戻り値 `None`):
    /// - バスが無い / `EffectTarget::Playing` の Playing が終わっている
    /// - `EffectId` プール (`MAX_EFFECTS`) 枯渇
    /// - バスのチェーンが満杯 (`MAX_EFFECTS_PER_BUS`)
    /// - Reverb / Compressor (`EngineConfig::max_reverbs` / `max_compressors`) か Limiter の数が上限
    /// - Playing 対象の Reverb / Compressor / Limiter、`EffectPosition::Post`
    ///
    /// Playing 対象は ID をその場で返し、最初のボイスへの取り付けは `update()` で行う
    /// (そのときボイスが無ければ付けずに ID を返却する)。
    /// ボイスのチェーン満杯と LPF / HPF / PeakingEq の数の上限はサウンドスレッドで分かるため、
    /// そのときは ID を返したうえで、付けずに捨てる。
    ///
    /// Playing 対象 (ボイスに付く) + `EffectKind::Reverb` は Phase 2-3 時点での暫定制約として拒否される。
    /// Wwise / FMOD / Unity いずれも per-voice Reverb は技術的には可能だが、業界標準の運用は
    /// **Aux Bus + Send/Return で 1 個の Reverb を全ソースで共有**する形であり、per-voice は
    /// ほぼ使われない。NEZIA も Phase 3-3 で Send/Return が入った時点で同じ標準パターンが
    /// 組めるようになり、Source 単位 Reverb の直接挿入機能を別途追加する必要はない。
    ///
    /// `EffectPosition::Post` は Playing 対象では Phase 2-3 (PR 1) では未実装 (Post-Spatial chain
    /// の信号フロー統合は PR 2 で対応)。
    #[must_use]
    pub fn add_effect(
        &mut self,
        target: EffectTarget,
        kind: EffectKind,
        position: EffectPosition,
    ) -> Option<EffectId> {
        self.core().add_effect(target, kind, position)
    }

    /// 物理アルゴリズムを直接指定して追加する (手動オーバーライド用)。
    /// Phase 2-3 では各種別 1 アルゴリズムなので `algo` は常に 0。
    #[must_use]
    pub fn add_effect_with_algo(
        &mut self,
        target: EffectTarget,
        kind: EffectKind,
        algo: u8,
        position: EffectPosition,
    ) -> Option<EffectId> {
        self.core()
            .add_effect_with_algo(target, kind, algo, position)
    }

    /// エフェクトを削除する。
    #[must_use]
    pub fn remove_effect(&mut self, id: EffectId) -> bool {
        self.core().remove_effect(id)
    }

    /// エフェクトを enable / disable する (1 コールバックかけてつなぐ)。
    /// オフの間は処理を飛ばし、オンに戻すと残響などは残さずに始める。
    #[must_use]
    pub fn set_effect_enabled(&mut self, id: EffectId, enabled: bool) -> bool {
        self.core().set_effect_enabled(id, enabled)
    }

    /// 型安全なパラメータ設定。
    /// 例: `engine.set_effect_param(eff, LpfParam::Cutoff, 1000.0);`
    #[must_use]
    pub fn set_effect_param<P: EffectParamId>(
        &mut self,
        id: EffectId,
        param: P,
        value: f32,
    ) -> bool {
        self.core().set_effect_param(id, param, value)
    }

    /// グローバルエミッター (位置を持たない音のためのエミッター、スロット 0) を返す。
    #[must_use]
    pub fn global_emitter(&self) -> EmitterId {
        self.core().global_emitter()
    }

    /// エミッターを生成する。上限 (`EngineConfig::max_emitters`) なら `None`。
    /// 位置は原点・静止・+Z 向き、gain / pitch は 1 で始まる。
    #[must_use]
    pub fn create_emitter(&mut self) -> Option<EmitterId> {
        self.core().create_emitter()
    }

    /// エミッターを破棄する。`stop = true` なら鳴っている音を止め、`false` なら最後まで
    /// 鳴らす (撃ちっぱなしの再生は「生成 → 再生 → `destroy_emitter(id, false)`」で表す)。
    ///
    /// 破棄した時点で、そのエミッターへの再生・姿勢更新は受け付けなくなる。スロットは
    /// ボイスがすべて終わってから (`poll_notifications()` で) 再利用される。
    /// グローバルエミッター・無効な ID は `false`。
    pub fn destroy_emitter(&mut self, id: EmitterId, stop: bool) -> bool {
        self.core().destroy_emitter(id, stop)
    }

    /// エミッターの Source Override を置き換える (`EmitterOverride::default()` で解除)。
    ///
    /// 以後このエミッターで鳴らす音は、`Some` の項目だけ Clip の値の代わりに上書きの値を使う
    /// (鳴っている音は変わらない)。Inspector で値を変えたときに呼ぶ想定で、再生のたびに
    /// 渡す必要はない。エミッター・出力バス・カーブが無効なら `false`。
    pub fn set_emitter_override(&mut self, id: EmitterId, o: &EmitterOverride) -> bool {
        self.core().set_emitter_override(id, o)
    }

    /// エミッターが生きているか (破棄されていないか)。
    #[must_use]
    pub fn is_emitter_alive(&self, id: EmitterId) -> bool {
        self.core().is_emitter_alive(id)
    }

    /// 位置・速度・向きをまとめて更新する (毎フレーム用)。無効な ID の要素は無視する。
    pub fn batch_set_emitter_transforms(&mut self, transforms: &[EmitterTransform]) {
        self.core().batch_set_emitter_transforms(transforms)
    }

    /// 位置を更新する。無効な ID なら `false`。
    pub fn set_emitter_position(&mut self, id: EmitterId, position: [f32; 3]) -> bool {
        self.core().set_emitter_position(id, position)
    }

    /// 速度 (m/s、ドップラー用) を更新する。無効な ID なら `false`。
    pub fn set_emitter_velocity(&mut self, id: EmitterId, velocity: [f32; 3]) -> bool {
        self.core().set_emitter_velocity(id, velocity)
    }

    /// 向き (サウンドコーン用、正規化不要) を更新する。無効な ID なら `false`。
    pub fn set_emitter_forward(&mut self, id: EmitterId, forward: [f32; 3]) -> bool {
        self.core().set_emitter_forward(id, forward)
    }

    /// エミッター単位の音量倍率。そのエミッターのすべてのボイスに掛かる。
    pub fn set_emitter_gain(&mut self, id: EmitterId, gain: f32) -> bool {
        self.core().set_emitter_gain(id, gain)
    }

    /// エミッター単位のピッチ倍率。そのエミッターのすべてのボイスに掛かる。
    pub fn set_emitter_pitch(&mut self, id: EmitterId, pitch: f32) -> bool {
        self.core().set_emitter_pitch(id, pitch)
    }

    // ── ゲームパラメータ ──────────────────────────────────────
    /// 値の種類を登録する。定義が不正・上限 (`EngineConfig::max_game_params`) なら `None`。
    #[must_use]
    pub fn register_game_param(&mut self, def: &GameParamDef) -> Option<GameParamId> {
        self.core().register_game_param(def)
    }

    /// 登録を解除する。鳴っている音とバスのつなぎは、そのときの値のまま残る。
    pub fn unregister_game_param(&mut self, id: GameParamId) -> bool {
        self.core().unregister_game_param(id)
    }

    /// 名前から ID を引く。登録されていなければ `None`。
    #[must_use]
    pub fn find_game_param(&self, name: LogicalId) -> Option<GameParamId> {
        self.core().find_game_param(name)
    }

    /// 全体の値を書く。範囲外は丸める。無効な ID・自動の値・NaN なら `false`。
    pub fn set_game_param(&mut self, id: GameParamId, value: f32) -> bool {
        self.core().set_game_param(id, value)
    }

    /// 名前で指定して全体の値を書く。名前がなければ `false`。登録簿を探すので、毎フレーム多数書く
    /// なら、先に [`Self::find_game_param`] で引いた ID を使う。
    pub fn set_game_param_by_name(&mut self, name: LogicalId, value: f32) -> bool {
        self.core().set_game_param_by_name(name, value)
    }

    /// エミッターの値を書く (全体の値より優先する)。無効な ID・自動の値・NaN、または上書きの上限
    /// (`EngineConfig::max_param_overrides`) なら `false`。
    pub fn set_emitter_game_param(
        &mut self,
        emitter: EmitterId,
        id: GameParamId,
        value: f32,
    ) -> bool {
        self.core().set_emitter_game_param(emitter, id, value)
    }

    /// 名前で指定してエミッターの値を書く。名前がなければ `false`。
    pub fn set_emitter_game_param_by_name(
        &mut self,
        emitter: EmitterId,
        name: LogicalId,
        value: f32,
    ) -> bool {
        self.core()
            .set_emitter_game_param_by_name(emitter, name, value)
    }

    /// 多数のエミッターの値をまとめて書く (毎フレーム用)。書けた数を返す。
    pub fn batch_set_emitter_game_param(
        &mut self,
        id: GameParamId,
        values: impl IntoIterator<Item = (EmitterId, f32)>,
    ) -> usize {
        self.core().batch_set_emitter_game_param(id, values)
    }

    /// エミッターの値を外し、全体の値に戻す。上書きしていなければ `false`。
    pub fn clear_emitter_game_param(&mut self, emitter: EmitterId, id: GameParamId) -> bool {
        self.core().clear_emitter_game_param(emitter, id)
    }

    /// つなぎのカーブを作る。`points` は値の範囲に等間隔で並べた縦軸の値で、単位は `target` で
    /// 決まる。点が無い・有限でない値がある・上限 (`MAX_PARAM_CURVES`) なら `None`。
    #[must_use]
    pub fn create_game_param_curve(
        &mut self,
        target: GameParamTarget,
        points: &[f32],
    ) -> Option<GameParamCurveId> {
        self.core().create_game_param_curve(target, points)
    }

    /// カーブを破棄する。使っている Clip・バスのつなぎと、鳴っている音には影響しない。
    pub fn destroy_game_param_curve(&mut self, id: GameParamCurveId) -> bool {
        self.core().destroy_game_param_curve(id)
    }

    /// 値をバスの音量につなぐ。カーブ (`GameParamTarget::Volume`) の音量を、`set_bus_gain` や
    /// Snapshot で決まる音量に掛ける。同じバスに複数つなぐと、すべて掛ける。
    ///
    /// バスは全体の値だけを使う (エミッターの値は効かない。自動の値は `default` になる)。
    /// 無効な ID・カーブの種類違い・上限 (`MAX_BUS_PARAMS`、エフェクトと合計) なら `None`。
    /// バスを削除すると外れる。
    #[must_use]
    pub fn bind_bus_gain(
        &mut self,
        bus: EntityId,
        param: GameParamId,
        curve: GameParamCurveId,
    ) -> Option<GameParamBindingId> {
        self.core().bind_bus_gain(bus, param, curve)
    }

    /// 値をバスのエフェクトのパラメータにつなぐ。つないでいる間は、カーブ
    /// (`GameParamTarget::EffectParam`) の値が `set_effect_param` と Snapshot より優先する。
    ///
    /// 使う値と上限は [`Self::bind_bus_gain`] と同じ。バスに付いたエフェクトでない、種別が `P` と
    /// 違う、そのパラメータにつなぎがあるときも `None`。エフェクトを削除すると外れる。
    #[must_use]
    pub fn bind_effect_param<P: EffectParamId>(
        &mut self,
        effect: EffectId,
        effect_param: P,
        param: GameParamId,
        curve: GameParamCurveId,
    ) -> Option<GameParamBindingId> {
        self.core()
            .bind_effect_param(effect, effect_param, param, curve)
    }

    /// [`Self::bind_effect_param`] の、パラメータを番号で指定する版 (FFI などの統合層用)。番号の意味は
    /// エフェクトの種別で決まる (`LpfParam` などの値)。その種別にない番号なら `None`。
    #[must_use]
    pub fn bind_effect_param_index(
        &mut self,
        effect: EffectId,
        effect_param: u8,
        param: GameParamId,
        curve: GameParamCurveId,
    ) -> Option<GameParamBindingId> {
        self.core()
            .bind_effect_param_index(effect, effect_param, param, curve)
    }

    /// バスのつなぎを外す。音量は元に戻り、エフェクトのパラメータは最後の値のまま残る。
    pub fn unbind_game_param(&mut self, id: GameParamBindingId) -> bool {
        self.core().unbind_game_param(id)
    }

    /// Event を登録する。参照するサウンドオブジェクト・Snapshot・`PostEvent` の Event は
    /// 先に登録されていること。秒の値 (遅延・フェード・位置) が負や非有限、入れ子が
    /// [`MAX_EVENT_DEPTH`](crate::MAX_EVENT_DEPTH) 段を超える場合は `None`。
    #[must_use]
    pub fn register_event(&mut self, actions: &[EventAction]) -> Option<EventId> {
        self.core().register_event(actions)
    }

    /// Event の登録を解除する。実行中の Playing には影響しない。
    pub fn unregister_event(&mut self, id: EventId) -> bool {
        self.core().unregister_event(id)
    }

    /// エミッター上で Event を呼ぶ。Playing のハンドルを返す (捨ててよい)。
    ///
    /// アクションは `update()` で展開する。遅延は、この呼び出し時点の DSP 時刻からの
    /// 絶対フレームに確定するので、展開やサウンドスレッドの処理までの待ちに関係なく
    /// 「呼んだ時刻から N 秒後」になる。`Play` の先で Container が選ぶ子は展開時に決まる。
    ///
    /// エミッター・Event が無効、または Playing の上限 (`EngineConfig::max_playing`) なら `None`。
    /// 個々のアクションの失敗 (ボイス上限など) は Playing 全体の失敗にはしない。
    #[must_use]
    pub fn post_event(&mut self, event: EventId, emitter: EmitterId) -> Option<PlayingId> {
        self.core().post_event(event, emitter)
    }

    /// Event / サウンドオブジェクトに名前 (論理 ID) を付ける。Event とサウンドは 1 つの名前空間。
    ///
    /// アセットの読み込み単位でまとめて呼ぶこと (呼び出しごとに全体を 1 回ソートする)。
    /// 1 件でも失敗すれば何も登録しない。対象の登録を解除すると名前も使えなくなり、
    /// 別の対象に付け直せる。
    ///
    /// # Errors
    /// 名前が重複 (またはハッシュが衝突) していれば `Conflict`、対象が未登録なら `InvalidTarget`。
    pub fn register_names(
        &mut self,
        names: &[(LogicalId, NamedObject)],
    ) -> Result<(), RegisterNamesError> {
        self.core().register_names(names)
    }

    /// 名前が指す Event / サウンドオブジェクト。登録されていなければ `None`。
    #[must_use]
    pub fn find_name(&self, name: LogicalId) -> Option<NamedObject> {
        self.core().find_name(name)
    }

    /// 名前で呼ぶ。名前が Event なら [`post_event`](Self::post_event)、サウンドオブジェクトなら
    /// [`play_sound`](Self::play_sound) (音量・ピッチは 1.0 倍) と同じ。
    ///
    /// 名前は `update()` で引く。見つからなければ Playing に
    /// `EventFailed { reason: UnknownId }` が届き、続けて `EventEnded` で終わる。
    /// エミッターが無効、または Playing の上限なら `None`。
    #[must_use]
    pub fn post_event_by_name(&mut self, name: LogicalId, emitter: EmitterId) -> Option<PlayingId> {
        self.core().post_event_by_name(name, emitter)
    }

    /// Playing がまだ終わっていなければ `true`。
    #[must_use]
    pub fn is_playing_alive(&self, playing: PlayingId) -> bool {
        self.core().is_playing_alive(playing)
    }

    /// エンジン起動以降に audio thread が処理した累積フレーム数 (per-channel sample count)。
    ///
    /// Unity の `Time.time` / 動画フレーム位置と相関を取って、録音 PCM とビデオの
    /// 同期点を決めるのに使う。
    #[must_use]
    pub fn dsp_time_samples(&self) -> u64 {
        self.core().dsp_time_samples()
    }

    /// `dsp_time_samples()` を秒に換算した値。
    #[must_use]
    pub fn dsp_time_seconds(&self) -> f64 {
        self.core().dsp_time_seconds()
    }

    /// 今から `delay_seconds` 後の DSP frame (`play_sound_at_frame` の予約時刻)。
    /// `delay_seconds <= 0.0` は `0` (= 即時)。計算結果が `0` になる場合は `1` に繰り上げる。
    #[must_use]
    pub fn dsp_frame_after(&self, delay_seconds: f64) -> u64 {
        self.core().dsp_frame_after(delay_seconds)
    }

    /// 直近 audio callback の DSP CPU 計測値スナップショットを返す。
    #[must_use]
    pub fn dsp_stats(&self) -> DspStats {
        self.core().dsp_stats()
    }

    /// 直近 audio callback 末尾で観測された生存ソース数 (Playing/Pausing/Stopped 含む)。
    ///
    /// `poll_notifications()` 経由のスナップショットではなく、audio thread が atomic に
    /// 公開した最新値。ベンチマーク時に「実際にいま鳴っているボイス本数」を
    /// 計測するのに使う。`poll_notifications()` 不要。
    #[must_use]
    pub fn active_source_count(&self) -> u32 {
        self.core().active_source_count()
    }

    /// 直近 audio callback 末尾で virtualized (mix スキップ) 状態だったボイス数。
    #[must_use]
    pub fn virtualized_voice_count(&self) -> u32 {
        self.core().virtualized_voice_count()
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
        self.core().dropouts()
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
        self.core().memory_stats()
    }

    /// Playing のボイスの音量を設定する (Clip の音量を含めた最終値)。
    #[must_use]
    pub fn set_playing_volume(&mut self, playing: PlayingId, volume: f32) -> bool {
        self.core().set_playing_volume(playing, volume)
    }

    /// Playing のボイスのピッチを設定する (Clip のピッチを含めた最終値)。
    #[must_use]
    pub fn set_playing_pitch(&mut self, playing: PlayingId, pitch: f32) -> bool {
        self.core().set_playing_pitch(playing, pitch)
    }

    /// Playing のボイスの再生位置を移す (バッファのフレーム単位)。
    #[must_use]
    pub fn seek_playing(&mut self, playing: PlayingId, frame_offset: f32) -> bool {
        self.core().seek_playing(playing, frame_offset)
    }

    /// Playing のボイスのループを切り替える。
    #[must_use]
    pub fn set_playing_loop(&mut self, playing: PlayingId, looping: bool) -> bool {
        self.core().set_playing_loop(playing, looping)
    }

    /// Playing のボイスの優先度 (Voice Virtualization 用、`0..=255`、高いほど優先) を設定する。
    #[must_use]
    pub fn set_playing_priority(&mut self, playing: PlayingId, priority: u8) -> bool {
        self.core().set_playing_priority(playing, priority)
    }

    /// Playing のボイスの距離減衰を設定する。
    #[must_use]
    pub fn set_playing_spatial_params(
        &mut self,
        playing: PlayingId,
        model: AttenuationModel,
        min_distance: f32,
        max_distance: f32,
        rolloff: f32,
    ) -> bool {
        self.core()
            .set_playing_spatial_params(playing, model, min_distance, max_distance, rolloff)
    }

    /// Playing のボイスの 3D 処理を有効化・無効化する。
    #[must_use]
    pub fn set_playing_spatial_enabled(&mut self, playing: PlayingId, enabled: bool) -> bool {
        self.core().set_playing_spatial_enabled(playing, enabled)
    }

    /// Playing のボイスの Doppler レベル `[0.0, 1.0]` を設定する。
    #[must_use]
    pub fn set_playing_doppler_level(&mut self, playing: PlayingId, level: f32) -> bool {
        self.core().set_playing_doppler_level(playing, level)
    }

    /// Playing のボイスに Custom Attenuation Curve を割り当てる (`None` で外す)。
    /// `model = AttenuationModel::Custom` を併せて設定する (`set_playing_spatial_params`)。
    /// 無効なカーブは `false`。
    #[must_use]
    pub fn set_playing_attenuation_curve(
        &mut self,
        playing: PlayingId,
        curve: Option<AttenuationCurveId>,
    ) -> bool {
        self.core().set_playing_attenuation_curve(playing, curve)
    }

    /// Playing の再生位置 (バッファのフレーム単位、最初のボイス) を、`poll_notifications()` で
    /// 取り込んだ最新の状態から返す。ボイスがまだ取り込まれていない (直前の再生) か、
    /// 終わっていれば `None`。
    #[must_use]
    pub fn playing_position(&self, playing: PlayingId) -> Option<f32> {
        self.core().playing_position(playing)
    }

    /// 複数の Playing の生存を一括で判定する (`out_alive[i]` に 1 / 0)。
    pub fn batch_is_playing_alive(&self, playings: &[PlayingId], out_alive: &mut [u8]) {
        self.core().batch_is_playing_alive(playings, out_alive)
    }

    /// 複数の Playing の再生位置を一括で取得する (`playing_position` と同じ値)。
    /// 取れなければ `out_positions[i] = NaN`。`out_alive` は不要なら空でよい
    /// (`out_alive[i]` には位置が取れたら 1)。
    pub fn batch_playing_positions(
        &self,
        playings: &[PlayingId],
        out_positions: &mut [f32],
        out_alive: &mut [u8],
    ) {
        self.core()
            .batch_playing_positions(playings, out_positions, out_alive)
    }

    /// Playing 起点の Send (User-Defined Aux Send) を作る。Send は Playing の最初のボイスに
    /// 付き、そのボイスが終わると自動で解放される (暗黙の Play の Playing はボイスが 1 つ)。
    /// Playing が終わっている、`dst` が無効、プールが尽きたなら `None`。
    ///
    /// ID はその場で返し、付けるのは `update()` (同じフレームの `play_sound` の直後でよい)。
    /// そのときボイスが無ければ (発音に失敗した) 付けずに ID を返却する。ID への
    /// `set_send_gain` / `remove_send` は付ける前から受け付ける。
    pub fn add_playing_send(
        &mut self,
        playing: PlayingId,
        dst: EntityId,
        position: SendPosition,
        gain: f32,
    ) -> Option<SendId> {
        self.core().add_playing_send(playing, dst, position, gain)
    }

    /// Playing 起点の Compressor sidechain Send を作る (`add_playing_send` と同じく最初のボイスに付く)。
    pub fn add_playing_send_to_compressor(
        &mut self,
        playing: PlayingId,
        compressor: EffectId,
        position: SendPosition,
        gain: f32,
    ) -> Option<SendId> {
        self.core()
            .add_playing_send_to_compressor(playing, compressor, position, gain)
    }

    /// プロファイラの publish を有効/無効にする。
    ///
    /// 無効時のサウンドスレッド追加コストは atomic load 1 回のみ。
    /// 可視化ウィンドウを開いたときだけ有効にする運用を想定する。
    ///
    /// フレーム領域 (triple buffer) は初回の有効化時にメインスレッドで確保する。
    /// 一度も有効にしなければ確保しない。無効化しても解放はせず、再有効化で再利用する。
    pub fn set_profiling_enabled(&self, enabled: bool) {
        self.core().set_profiling_enabled(enabled)
    }

    /// プロファイラ publish が有効か。
    #[must_use]
    pub fn profiling_enabled(&self) -> bool {
        self.core().profiling_enabled()
    }

    /// バス → バスの Send を作成する。
    ///
    /// 失敗ケース (返り値 `None`):
    /// - `src` または `dst` が無効
    /// - `src` がマスターバス (マスターから出ていく Send は禁止)
    /// - サイクルが生じる
    /// - `MAX_SENDS` プール枯渇 / `MAX_SENDS_PER_BUS` 超過
    pub fn add_send(
        &mut self,
        src: EntityId,
        dst: EntityId,
        position: SendPosition,
        gain: f32,
    ) -> Option<SendId> {
        self.core().add_send(src, dst, position, gain)
    }

    /// バス → Compressor sidechain 入力の Send を作成する (Phase 3-3 PR2)。
    ///
    /// 内部的には Compressor の所属バスへの DAG エッジとしてサイクル検出 + topo sort に
    /// 反映される (sidechain trigger として src バスは Compressor 所属バスより先に処理される
    /// 必要があるため)。実際の信号は audio thread で `CompressorWorld.sidechain_buffer` に
    /// 加算ミックスされ、内部検波ではなくこの buffer が検波器入力に使われる
    /// (`use_sidechain` フラグが自動で true になる)。
    ///
    /// 失敗ケース (返り値 `None`):
    /// - `src` がマスターバスまたは無効
    /// - `compressor` が `EffectKind::Compressor` でない / 所属バスが追跡されていない
    /// - サイクルが生じる
    /// - `MAX_SENDS` プール枯渇 / `MAX_SENDS_PER_BUS` 超過
    pub fn add_send_to_compressor(
        &mut self,
        src: EntityId,
        compressor: EffectId,
        position: SendPosition,
        gain: f32,
    ) -> Option<SendId> {
        self.core()
            .add_send_to_compressor(src, compressor, position, gain)
    }

    /// Compressor の sidechain 駆動を on/off する。
    /// - `enabled = true`: 紐付けられた Send (`add_send_to_compressor` で貼ったもの) からの
    ///   信号を検波器入力に使う。
    /// - `enabled = false`: 内部検波 (自バスの post-fader 信号) に戻す。
    ///
    /// `add_send_to_compressor` は内部で自動的に sidechain を有効化するため、後から無効化
    /// したい場合や、Send は維持したまま一時的に内部検波へ切替たい場合に呼ぶ。
    #[must_use]
    pub fn bind_compressor_sidechain(&mut self, compressor: EffectId, enabled: bool) -> bool {
        self.core().bind_compressor_sidechain(compressor, enabled)
    }

    /// Send を削除する。stale な SendId なら `false`。
    #[must_use]
    pub fn remove_send(&mut self, id: SendId) -> bool {
        self.core().remove_send(id)
    }

    /// Send の gain を設定する。
    #[must_use]
    pub fn set_send_gain(&mut self, id: SendId, gain: f32) -> bool {
        self.core().set_send_gain(id, gain)
    }

    /// Send のタップ位置 (Pre-Fader / Post-Fader) を変更する。
    #[must_use]
    pub fn set_send_position(&mut self, id: SendId, position: SendPosition) -> bool {
        self.core().set_send_position(id, position)
    }

    /// Snapshot を破棄する。進行中の補間 (適用済み) には影響しない
    /// (`ActiveSnapshot` は apply 時に値を確定済みのため)。
    pub fn destroy_snapshot(&mut self, id: SnapshotId) -> bool {
        self.core().destroy_snapshot(id)
    }

    /// Snapshot を適用する。`fade_seconds` かけて現在値からターゲット値へ線形補間する。
    /// `fade_seconds = 0.0` で即時適用。
    /// 既に進行中の補間がある場合は中断され、現在値を新たな from としてフェードを再開する。
    /// 解決失敗 (destroy 済 ID) は false。
    #[must_use]
    pub fn apply_snapshot(&mut self, id: SnapshotId, fade_seconds: f32) -> bool {
        self.core().apply_snapshot(id, fade_seconds)
    }

    /// Clip を登録する。バッファ・出力バス・Send の送り先バスが無効なら `None`。
    #[must_use]
    pub fn register_clip(&mut self, params: &ClipParams) -> Option<SoundId> {
        self.core().register_clip(params)
    }

    /// Clip をまとめて登録する (定義表の公開は 1 回)。入力と同じ順で、無効な要素は `None`。
    /// アセットの読み込み単位でまとめて呼ぶと、表の差し替えが 1 回で済む。
    pub fn register_clips(&mut self, params: &[ClipParams]) -> Vec<Option<SoundId>> {
        self.core().register_clips(params)
    }

    /// Random Container を登録する。子は 1 個以上で、すべて登録済みであること
    /// (子は親より先に登録する決まりなので、構造上循環しない)。
    #[must_use]
    pub fn register_random(&mut self, children: &[SoundId]) -> Option<SoundId> {
        self.core().register_random(children)
    }

    /// Switch Container を登録する。再生のたびに、Switch Group の値に対応する子を鳴らす。
    ///
    /// `cases` は (値, 子)。どれにも当てはまらなければ `default` を鳴らし、`default` も無ければ
    /// 何も鳴らさない (失敗の通知は出ず、Playing はそのまま終わる)。値は再生を呼んだ時点のもので、
    /// 鳴っている途中で変わっても切り替わらない。
    ///
    /// Group・子が無効、値が重複、子が 1 つも無い場合は `None`。
    #[must_use]
    pub fn register_switch(
        &mut self,
        group: SwitchGroupId,
        cases: &[(u16, SoundId)],
        default: Option<SoundId>,
    ) -> Option<SoundId> {
        self.core().register_switch(group, cases, default)
    }

    /// Sequence Container (Step) を登録する。再生するたびに次の子を 1 つ鳴らし、最後まで行くと
    /// 先頭に戻る。進み具合は Container ごとに 1 つで、エミッターが違っても共有する。
    /// 子は 1 個以上で、すべて登録済みであること。
    #[must_use]
    pub fn register_sequence_step(&mut self, children: &[SoundId]) -> Option<SoundId> {
        self.core().register_sequence_step(children)
    }

    /// Sequence Container (Continuous) を登録する。再生すると子を順に続けて鳴らす
    /// (BGM のイントロ → ループ、環境音の連続再生)。つなぎ目はサンプル単位で合い、再生中に
    /// ピッチが変わってもずれない。
    ///
    /// - 入れ子の Random などは **再生した時点** で全部選ぶ (ループしても選び直さない)。
    /// - ループする Clip を子にすると、そこで止まって鳴り続ける (イントロ → ループの最後の子)。
    ///   `set_playing_loop(false)` で、今の回が終わったら抜ける。`true` は全体のループを有効にする。
    /// - 音量・ピッチ・3D・Send などの Playing の操作は、以後のすべての子に効く。
    /// - 1 回の再生がボイスを 2 つ使う (通知では 1 つとして扱う)。同時に再生できる数は
    ///   `EngineConfig::max_sequences`。
    ///
    /// 子は 1 個以上で、すべて登録済みであること。入れ子を平らにした子の数が
    /// `MAX_SEQUENCE_CHILDREN` を超える、または秒数が負・非有限なら `None`。
    #[must_use]
    pub fn register_sequence_continuous(
        &mut self,
        children: &[SoundId],
        params: &SequenceParams,
    ) -> Option<SoundId> {
        self.core().register_sequence_continuous(children, params)
    }

    /// Switch Group を登録する。`value` は全体の値の初期値。値の意味は呼び出し側が決める。
    #[must_use]
    pub fn register_switch_group(&mut self, value: u16) -> Option<SwitchGroupId> {
        self.core().register_switch_group(value)
    }

    /// Switch Group の登録を解除する。この Group を使う Switch Container は既定の子を鳴らす。
    pub fn unregister_switch_group(&mut self, group: SwitchGroupId) -> bool {
        self.core().unregister_switch_group(group)
    }

    /// Switch Group の全体の値を変える。上書きしていないすべてのエミッターに効く。
    /// 再生と同じ順に反映される (この後に呼んだ再生から新しい値を使う)。Group が無効なら `false`。
    pub fn set_switch(&mut self, group: SwitchGroupId, value: u16) -> bool {
        self.core().set_switch(group, value)
    }

    /// Switch Group の値を、このエミッターだけ上書きする。エミッターを破棄すると消える。
    /// 上書きは 1 エミッターにつき [`MAX_EMITTER_SWITCHES`](crate::MAX_EMITTER_SWITCHES) 件まで。
    /// 上限を超えるか、エミッター・Group が無効なら `false`。
    pub fn set_emitter_switch(
        &mut self,
        emitter: EmitterId,
        group: SwitchGroupId,
        value: u16,
    ) -> bool {
        self.core().set_emitter_switch(emitter, group, value)
    }

    /// エミッターの上書きを外し、全体の値に戻す (上書きが無ければ何もしない)。
    /// エミッター・Group が無効なら `false`。
    pub fn clear_emitter_switch(&mut self, emitter: EmitterId, group: SwitchGroupId) -> bool {
        self.core().clear_emitter_switch(emitter, group)
    }

    /// 登録を解除する。鳴っている音には影響しない (発音時に必要な値はボイスへ写してある)。
    /// 解除後の ID と、解除前に送ったが未処理の再生は失敗する。
    pub fn unregister_sound(&mut self, id: SoundId) -> bool {
        self.core().unregister_sound(id)
    }

    /// エミッター上でサウンドオブジェクトを再生する (即時)。「`Play` 1 つだけの Event」
    /// (暗黙の Play) として Event と同じ経路を通り、Playing のハンドルを返す。
    /// エミッター・サウンドが無効、Playing の上限なら `None`。
    ///
    /// 発音 (Container の子の選択・ボイスの発行) は `update()` で行う。そこで失敗した場合
    /// (バッファが解放済み・ボイスの上限) は、Playing がボイスを持たないまま
    /// 次の `poll_notifications()` で `EventEnded` になる。
    /// 終わりは `Notification::EventEnded { playing }` で届く。
    #[must_use]
    pub fn play_sound(
        &mut self,
        sound: SoundId,
        emitter: EmitterId,
        volume_scale: f32,
        pitch_scale: f32,
    ) -> Option<PlayingId> {
        self.core()
            .play_sound(sound, emitter, volume_scale, pitch_scale)
    }

    /// 絶対 DSP frame (`dsp_time_samples()` と同じ時計) を指定して予約再生する (サンプル精度)。
    /// `start_dsp_frame = 0` または過去の時刻なら即時再生。「N 秒後」は `dsp_frame_after` で作る。
    /// 予約中の再生は `stop_playing` で取り消せる。
    #[must_use]
    pub fn play_sound_at_frame(
        &mut self,
        sound: SoundId,
        emitter: EmitterId,
        start_dsp_frame: u64,
        volume_scale: f32,
        pitch_scale: f32,
    ) -> Option<PlayingId> {
        self.core()
            .play_sound_at_frame(sound, emitter, start_dsp_frame, volume_scale, pitch_scale)
    }

    /// すべてのボイスを停止し、未実行の遅延付きアクションを捨てる。
    ///
    /// 全ボイスが `VoiceEnded { reason: StopAll }` で終わり、すべての Playing が終わる。
    /// 要求として積むので、同じフレームでこれより前に呼んだ再生も止まり、後に呼んだ再生は鳴る。
    #[must_use]
    pub fn stop_all(&mut self) -> bool {
        self.core().stop_all()
    }

    /// リスナーの位置・向きを更新する（毎フレーム呼び出す）。
    ///
    /// triple buffer 経由で publish するため、リングバッファ詰まりで失敗しない。
    /// `forward` / `up` はメインスレッドで正規化してから受け渡す。
    pub fn set_listener(&mut self, position: [f32; 3], forward: [f32; 3], up: [f32; 3]) {
        self.core().set_listener(position, forward, up)
    }

    /// SP-10: リスナーの速度ベクトル (m/s) を更新する。Doppler 計算に使用される。
    ///
    /// `set_listener` と同じ triple buffer に乗るため、両者は順序を問わず
    /// 同フレーム内で呼び出して構わない。最後の publish で 1 回まとめて反映される。
    /// 既定値 `[0,0,0]` では Doppler 効果は発生しない。
    pub fn set_listener_velocity(&mut self, velocity: [f32; 3]) {
        self.core().set_listener_velocity(velocity)
    }

    /// SP-06: リスナーフォーカスを設定する（変更時のみ呼び出す）。
    ///
    /// `focus_point` はワールド空間の補助座標。
    /// `distance_focus_level` / `direction_focus_level` は `[0.0, 1.0]` 範囲で、
    /// それぞれ距離減衰計算とパンニング計算に使う仮想リスナー位置の補間係数。
    /// 0.0 でリスナー位置のみ使用（フォーカス無効）、1.0 でフォーカス点完全採用、
    /// 0.5 で中点。値域外は内部でクランプされる。
    ///
    /// 用途:
    /// - カメラはプレイヤー背後、聴取点はキャラクター寄りに引き寄せる
    /// - 距離はカメラ基準のまま、定位だけキャラクター基準にする（TPS 演出）
    #[must_use]
    pub fn set_listener_focus(
        &mut self,
        focus_point: [f32; 3],
        distance_focus_level: f32,
        direction_focus_level: f32,
    ) -> bool {
        self.core()
            .set_listener_focus(focus_point, distance_focus_level, direction_focus_level)
    }

    /// SP-10: 媒質中の音速 (m/s) を設定する。0 以下は無視される。既定値 343.0（Unity 互換）。
    ///
    /// 用途例: 水中シーンで 1480 m/s 等に変更すると Doppler 効果が弱まる
    /// （音速が大きいほど同じ相対速度でも周波数偏移が小さくなる）。
    #[must_use]
    pub fn set_sound_speed(&mut self, speed: f32) -> bool {
        self.core().set_sound_speed(speed)
    }

    /// Custom Attenuation Curve を作成してハンドルを返す。
    ///
    /// `points` は `[0.0, 1.0]` の正規化距離に対応する uniform sample。
    /// 例: `&[1.0, 0.5, 0.0]` で「near=1.0、mid=0.5、far=0.0」の 3 段階。
    /// 内部で 64 サンプル LUT に再サンプリングされる。
    /// `MAX_CURVES` 超過時は `None`。
    #[must_use]
    pub fn create_attenuation_curve(
        &mut self,
        points: &[f32],
    ) -> Option<crate::spatial::AttenuationCurveId> {
        self.core().create_attenuation_curve(points)
    }

    /// Custom Attenuation Curve を破棄する。
    /// 参照中のソースは `AttenuationModel::Custom` 指定のまま gain 0 (silent) フォールバックする。
    pub fn destroy_attenuation_curve(&mut self, id: crate::spatial::AttenuationCurveId) -> bool {
        self.core().destroy_attenuation_curve(id)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::audio::BufferStorage;

    fn async_engine() -> SoundEngine {
        SoundEngine::with_config(EngineConfig {
            update_mode: UpdateMode::Async,
            ..EngineConfig::default()
        })
        .unwrap()
    }

    fn wakes(engine: &SoundEngine) -> u32 {
        let control = engine.control.as_ref().unwrap();
        control.wakes.load(Ordering::Relaxed)
    }

    /// 要求が無ければ、何度 poll しても制御スレッドを起こさない。
    #[test]
    fn idle_polls_do_not_wake_the_control_thread() {
        let mut engine = async_engine();
        for _ in 0..100 {
            engine.poll_notifications(|_| {});
        }
        assert_eq!(wakes(&engine), 0);
        engine.update();
        assert_eq!(wakes(&engine), 1, "update() は常に起こす");
    }

    /// 未送信の要求があれば、poll が制御スレッドを起こす。
    #[test]
    fn polls_with_unsent_requests_wake_the_control_thread() {
        let mut engine = async_engine();
        let buffer = engine.load_from_pcm(&[0.0; 4800], 1, 48_000);
        let clip = engine.register_clip(&ClipParams::new(buffer)).unwrap();
        let emitter = engine.global_emitter();
        // 積んでから poll するまでに、制御スレッドの定期の処理が先に送ってしまうことがあるので繰り返す。
        let woke = (0..100).any(|_| {
            let _ = engine.play_sound(clip, emitter, 1.0, 1.0);
            engine.poll_notifications(|_| {});
            wakes(&engine) > 0
        });
        assert!(woke);
    }

    /// 長いロードの間も、制御スレッドはエンジンのロックを取れる。
    #[test]
    fn loading_does_not_hold_the_engine_lock() {
        let mut engine = async_engine();
        let core = Arc::clone(&engine.core);
        let done = Arc::new(AtomicBool::new(false));
        let probe = std::thread::spawn({
            let done = Arc::clone(&done);
            move || {
                let mut longest = Duration::ZERO;
                while !done.load(Ordering::Acquire) {
                    let start = Instant::now();
                    drop(lock(&core));
                    longest = longest.max(start.elapsed());
                    std::thread::yield_now();
                }
                longest
            }
        });
        let samples: Vec<f32> = (0..48_000 * 4).map(|i| (i as f32 * 0.03).sin()).collect();
        let start = Instant::now();
        let options = LoadOptions {
            storage: BufferStorage::Adpcm,
            ..LoadOptions::default()
        };
        let id = engine.load_from_pcm_with(&samples, 2, 48_000, options);
        let took = start.elapsed();
        done.store(true, Ordering::Release);
        let longest = probe.join().unwrap();
        assert!(engine.open_buffer_reader(id).is_some());
        assert!(
            longest < took / 2,
            "ロックを {longest:?} 待った (ロードは {took:?})"
        );
    }
}
