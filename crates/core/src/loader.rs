//! 非同期ロード。デコードと圧縮を、NEZIA のロード用スレッド 1 本で行う。
//!
//! 設計は `docs/design/core/async-load.md`。
//!
//! - 登録する (`BufferId` を発行する) のは終わってから。「ロード中のバッファ」という状態は無い。
//! - すぐ終わるもの (圧縮済みの `NZAD`) が続く間は、登録をまとめて 1 回にする。
//! - 結果は、登録と同じロックの中で通知に積む。別の表は持たない。

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::audio::{self, AudioBuffer, LoadOptions};
use crate::buffer_pool::BufferId;
use crate::core::engine::EngineCore;

/// 登録をまとめる時間の上限。先に終わったロードを、これより長くは待たせない。
const BATCH_TIME: Duration = Duration::from_millis(5);

/// 非同期ロードの ID (`SoundEngine::load_async`)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LoadId(pub u32);

/// 非同期ロードが失敗した理由。
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadFailReason {
    /// 読めない、または対応していないデータ。ファイルを開けない場合も含む。
    Unreadable = 0,
    /// `cancel_load` でやめた。
    Cancelled = 1,
}

pub(crate) type LoadResult = Result<BufferId, LoadFailReason>;
type Decoded = (LoadId, Result<AudioBuffer, LoadFailReason>);

/// 非同期ロードの元データ。ロード用スレッドに渡し、読み終わったら (結果の通知より前に) 破棄する。
pub enum LoadSource {
    /// オーディオファイル。
    File(PathBuf),
    /// エンコード済みのバイト列 (`NZAD` を含む)。コピーしない。
    Bytes(Box<dyn AsRef<[u8]> + Send + Sync>),
    /// デコード済みの、インターリーブの PCM。コピーしない。
    Pcm {
        samples: Box<dyn AsRef<[f32]> + Send + Sync>,
        channels: u16,
        sample_rate: u32,
    },
}

/// `Box<dyn AsRef<[u8]>>` 自身は `AsRef<[u8]>` ではないので、デコーダに渡すために包む。
struct Bytes(Box<dyn AsRef<[u8]> + Send + Sync>);

impl AsRef<[u8]> for Bytes {
    fn as_ref(&self) -> &[u8] {
        (*self.0).as_ref()
    }
}

impl LoadSource {
    /// すぐ終わるか (検査とコピーだけで済むか)。
    fn is_quick(&self) -> bool {
        matches!(self, Self::Bytes(b) if audio::is_nzad((**b).as_ref()))
    }

    fn decode(self, options: LoadOptions, cancel: &AtomicBool) -> Option<AudioBuffer> {
        match self {
            Self::File(path) => audio::load_file_unless(&path, options, cancel).ok(),
            Self::Bytes(b) => audio::load_bytes_unless(Bytes(b), options, cancel).ok(),
            Self::Pcm {
                samples,
                channels,
                sample_rate,
            } => (channels != 0 && sample_rate != 0).then(|| {
                let samples = (*samples).as_ref();
                audio::load_pcm_unless(samples, channels, sample_rate, options, cancel)
            }),
        }
    }
}

pub(crate) struct Job {
    id: LoadId,
    source: LoadSource,
    options: LoadOptions,
    cancel: Arc<AtomicBool>,
}

impl Job {
    /// デコードして圧縮する。元データはここで破棄する。
    pub(crate) fn run(self) -> Decoded {
        let Self {
            id,
            source,
            options,
            cancel,
        } = self;
        // 壊れたデータでデコーダがパニックしても、ロード用スレッドは止めない。
        let decoded = catch_unwind(AssertUnwindSafe(|| source.decode(options, &cancel)));
        let result = if cancel.load(Ordering::Relaxed) {
            Err(LoadFailReason::Cancelled)
        } else {
            decoded.ok().flatten().ok_or(LoadFailReason::Unreadable)
        };
        (id, result)
    }
}

#[derive(Default)]
struct State {
    queue: VecDeque<Job>,
    /// ロード用スレッドが取り出し、まだ登録していないもの。
    active: Vec<(LoadId, Arc<AtomicBool>)>,
    /// 待っている人がいるので、まとめずに登録する。
    urgent: bool,
    stop: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    /// 仕事が来た (ロード用スレッドが待つ)。
    work: Condvar,
    /// `active` を登録し終えた (`wait` が待つ)。
    done: Condvar,
}

/// `LoadThread::wait` / `cancel` の結果。
pub(crate) enum Waited {
    /// 順番待ちだったので、列から外した。
    Queued(Job),
    /// もうロード用スレッドの手を離れた (`cancel` では、やめるように伝えた)。
    Finished,
}

pub(crate) struct LoadThread {
    shared: Arc<Shared>,
    handle: JoinHandle<()>,
}

impl LoadThread {
    pub(crate) fn spawn(core: Arc<Mutex<EngineCore>>) -> std::io::Result<Self> {
        let shared = Arc::new(Shared::default());
        let worker = Arc::clone(&shared);
        let handle = std::thread::Builder::new()
            .name("nezia-load".into())
            .spawn(move || run(&worker, &core))?;
        Ok(Self { shared, handle })
    }

    pub(crate) fn push(&self, id: LoadId, source: LoadSource, options: LoadOptions) {
        lock(&self.shared.state).queue.push_back(Job {
            id,
            source,
            options,
            cancel: Arc::default(),
        });
        self.shared.work.notify_one();
    }

    /// 順番待ちなら列から外して返す。処理中なら、登録が済むまで待つ。
    pub(crate) fn wait(&self, id: LoadId) -> Waited {
        let mut state = lock(&self.shared.state);
        if let Some(job) = take(&mut state.queue, id) {
            return Waited::Queued(job);
        }
        while state.active.iter().any(|a| a.0 == id) {
            state.urgent = true;
            state = self
                .shared
                .done
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        Waited::Finished
    }

    /// 順番待ちなら列から外して返す。処理中なら、やめるように伝える。どちらでもなければ `None`。
    pub(crate) fn cancel(&self, id: LoadId) -> Option<Waited> {
        let mut state = lock(&self.shared.state);
        if let Some(job) = take(&mut state.queue, id) {
            return Some(Waited::Queued(job));
        }
        let (_, cancel) = state.active.iter().find(|a| a.0 == id)?;
        cancel.store(true, Ordering::Relaxed);
        Some(Waited::Finished)
    }

    /// 処理中のロードを打ち切り、スレッドの終了を待つ。順番待ちのロードは捨てる。
    pub(crate) fn stop(self) {
        {
            let mut state = lock(&self.shared.state);
            state.stop = true;
            for (_, cancel) in &state.active {
                cancel.store(true, Ordering::Relaxed);
            }
        }
        self.shared.work.notify_one();
        let _ = self.handle.join();
    }
}

fn take(queue: &mut VecDeque<Job>, id: LoadId) -> Option<Job> {
    let at = queue.iter().position(|j| j.id == id)?;
    queue.remove(at)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

enum Next {
    Load(Job),
    Register,
}

/// 次にすることを決める。無ければ待つ。`None` は終了。
fn next(shared: &Shared, batch_since: Option<Instant>) -> Option<Next> {
    let mut state = lock(&shared.state);
    loop {
        if state.stop {
            return None;
        }
        let quick = state.queue.front().is_some_and(|j| j.source.is_quick());
        if let Some(since) = batch_since
            && (state.urgent || !quick || since.elapsed() >= BATCH_TIME)
        {
            return Some(Next::Register);
        }
        if let Some(job) = state.queue.pop_front() {
            state.active.push((job.id, Arc::clone(&job.cancel)));
            return Some(Next::Load(job));
        }
        state = shared
            .work
            .wait(state)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

fn run(shared: &Shared, core: &Mutex<EngineCore>) {
    let mut batch: Vec<Decoded> = Vec::new();
    let mut batch_since = None;
    while let Some(next) = next(shared, batch_since) {
        match next {
            Next::Load(job) => {
                batch.push(job.run());
                batch_since.get_or_insert_with(Instant::now);
            }
            Next::Register => {
                core.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .finish_loads(std::mem::take(&mut batch));
                batch_since = None;
                // 登録が見えるようになってから、待っている人を起こす。
                let mut state = lock(&shared.state);
                state.active.clear();
                state.urgent = false;
                drop(state);
                shared.done.notify_all();
            }
        }
    }
}
