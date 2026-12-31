//! 非同期ロードの結合テスト (`docs/design/core/async-load.md`)。
//!
//! 実機オーディオデバイスが無い環境では early return で skip する。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

use nezia::{
    AdpcmLayer, BufferId, EngineConfig, LoadFailReason, LoadId, LoadOptions, LoadSource,
    Notification, SoundEngine, UpdateMode, encode_adpcm,
};

const LONG: Duration = Duration::from_secs(20);

fn engine(update_mode: UpdateMode) -> Option<SoundEngine> {
    SoundEngine::with_config(EngineConfig {
        update_mode,
        ..EngineConfig::default()
    })
    .ok()
}

/// モノラル 48 kHz、16bit の WAV。
fn wav(frames: usize) -> Vec<u8> {
    let bytes = frames as u32 * 2;
    let mut out = b"RIFF".to_vec();
    out.extend((36 + bytes).to_le_bytes());
    out.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    out.extend(48_000_u32.to_le_bytes());
    out.extend(96_000_u32.to_le_bytes());
    out.extend(b"\x02\0\x10\0data");
    out.extend(bytes.to_le_bytes());
    out.extend((0..frames).flat_map(|i| ((i % 90 * 200) as i16).to_le_bytes()));
    out
}

/// 合図が来るまで読めない PCM。破棄された数を数える。
struct Gated {
    gate: Mutex<Receiver<()>>,
    reading: Sender<()>,
    samples: Vec<f32>,
    dropped: Arc<AtomicUsize>,
}

impl AsRef<[f32]> for Gated {
    fn as_ref(&self) -> &[f32] {
        let _ = self.reading.send(());
        let _ = self.gate.lock().unwrap().recv();
        &self.samples
    }
}

impl Drop for Gated {
    fn drop(&mut self) {
        self.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

/// ロード用スレッドを、`open` に送る (か、捨てる) まで止める。
struct Blocker {
    id: LoadId,
    open: Sender<()>,
    dropped: Arc<AtomicUsize>,
}

/// 読み始めるまで待ってから返す。
fn block(engine: &mut SoundEngine, frames: usize) -> Blocker {
    let (open, gate) = channel();
    let (reading, started) = channel();
    let dropped = Arc::new(AtomicUsize::new(0));
    let samples = (0..frames).map(|i| (i as f32 * 0.05).sin() * 0.5).collect();
    let source = LoadSource::Pcm {
        samples: Box::new(Gated {
            gate: Mutex::new(gate),
            reading,
            samples,
            dropped: Arc::clone(&dropped),
        }),
        channels: 1,
        sample_rate: 48_000,
    };
    let id = engine.load_async(source, LoadOptions::default()).unwrap();
    started.recv_timeout(LONG).unwrap();
    Blocker { id, open, dropped }
}

fn load_bytes(engine: &mut SoundEngine, bytes: Vec<u8>) -> LoadId {
    engine
        .load_async(LoadSource::Bytes(Box::new(bytes)), LoadOptions::default())
        .unwrap()
}

type Done = (LoadId, Result<BufferId, LoadFailReason>);

/// 結果の通知が `count` 件届くまで poll し、余分に届かないことも確かめる。
fn results(engine: &mut SoundEngine, count: usize) -> Vec<Done> {
    let mut got = Vec::new();
    let start = Instant::now();
    let mut extra = 0;
    while start.elapsed() < LONG && extra < 5 {
        engine.poll_notifications(|n| match n {
            Notification::BufferLoaded { load, buffer } => got.push((load, Ok(buffer))),
            Notification::LoadFailed { load, reason } => got.push((load, Err(reason))),
            _ => {}
        });
        if got.len() >= count {
            extra += 1;
        }
        sleep(Duration::from_millis(5));
    }
    assert_eq!(got.len(), count, "{got:?}");
    got
}

fn pcm(engine: &SoundEngine, id: BufferId) -> Vec<f32> {
    let reader = engine.open_buffer_reader(id).unwrap();
    let mut out = vec![0.0; reader.total_frames() * reader.channels() as usize];
    reader.read_frames(0, &mut out);
    out
}

#[test]
fn every_source_matches_the_blocking_load() {
    for mode in [UpdateMode::Sync, UpdateMode::Async] {
        let Some(mut engine) = engine(mode) else {
            return;
        };
        let bytes = wav(4_800);
        let nzad = encode_adpcm(&bytes, AdpcmLayer::High).unwrap();
        let samples: Vec<f32> = (0..4_800).map(|i| (i % 90) as f32 / 256.0).collect();
        let path = std::env::temp_dir().join(format!("nezia-load-{}.wav", std::process::id()));
        std::fs::write(&path, &bytes).unwrap();

        let want = [
            engine.load_from_memory(&bytes).unwrap(),
            engine.load_from_memory(&nzad).unwrap(),
            engine.load_from_pcm(&samples, 1, 48_000),
            engine.load(&path).unwrap(),
        ];
        let sources = [
            LoadSource::Bytes(Box::new(bytes)),
            LoadSource::Bytes(Box::new(nzad)),
            LoadSource::Pcm {
                samples: Box::new(samples),
                channels: 1,
                sample_rate: 48_000,
            },
            LoadSource::File(path.clone()),
        ];
        let ids = sources.map(|s| engine.load_async(s, LoadOptions::default()).unwrap());
        let got = results(&mut engine, ids.len());
        for ((id, want), (load, result)) in ids.iter().zip(want).zip(got) {
            assert_eq!(load, *id, "頼んだ順に届く");
            assert_eq!(pcm(&engine, result.unwrap()), pcm(&engine, want));
        }
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn bad_data_fails_without_stopping_the_loader() {
    struct Panics;
    impl AsRef<[f32]> for Panics {
        fn as_ref(&self) -> &[f32] {
            panic!("テスト用のパニック")
        }
    }
    let Some(mut engine) = engine(UpdateMode::Sync) else {
        return;
    };
    let mut broken = encode_adpcm(&wav(480), AdpcmLayer::High).unwrap();
    broken.pop();
    let bad = [
        LoadSource::Bytes(Box::new(b"not audio".to_vec())),
        LoadSource::Bytes(Box::new(broken)),
        LoadSource::File("/no/such/file.wav".into()),
        LoadSource::Pcm {
            samples: Box::new(Panics),
            channels: 1,
            sample_rate: 48_000,
        },
        LoadSource::Pcm {
            samples: Box::new(vec![0.0]),
            channels: 0,
            sample_rate: 48_000,
        },
    ];
    let count = bad.len();
    for source in bad {
        engine.load_async(source, LoadOptions::default()).unwrap();
    }
    let good = load_bytes(&mut engine, wav(480));
    let got = results(&mut engine, count + 1);
    for (_, result) in &got[..count] {
        assert_eq!(*result, Err(LoadFailReason::Unreadable));
    }
    assert!(matches!(got[count], (id, Ok(_)) if id == good));
}

/// 順番待ちのロードを待つと、前のロードが終わらなくても、その場で終わる。
#[test]
fn waiting_for_a_queued_load_skips_the_queue() {
    let Some(mut engine) = engine(UpdateMode::Sync) else {
        return;
    };
    let blocker = block(&mut engine, 480);
    let queued = load_bytes(&mut engine, wav(480));

    let buffer = engine.wait_load(queued).unwrap().unwrap();
    assert_eq!(pcm(&engine, buffer).len(), 480);
    assert_eq!(
        engine.wait_load(queued),
        Some(Ok(buffer)),
        "poll するまでは何度でも"
    );
    assert_eq!(results(&mut engine, 1), [(queued, Ok(buffer))]);
    assert_eq!(engine.wait_load(queued), None, "通知を受け取った後");

    drop(blocker.open);
    assert_eq!(results(&mut engine, 1)[0].0, blocker.id);
}

#[test]
fn waiting_for_a_running_load_blocks_until_it_is_registered() {
    let Some(mut engine) = engine(UpdateMode::Async) else {
        return;
    };
    let blocker = block(&mut engine, 480);
    let open = blocker.open;
    let opener = std::thread::spawn(move || {
        sleep(Duration::from_millis(50));
        drop(open);
    });
    let start = Instant::now();
    let buffer = engine.wait_load(blocker.id).unwrap().unwrap();
    assert!(start.elapsed() >= Duration::from_millis(40));
    assert_eq!(pcm(&engine, buffer).len(), 480);
    opener.join().unwrap();
    assert_eq!(results(&mut engine, 1), [(blocker.id, Ok(buffer))]);
}

#[test]
fn cancelled_loads_report_once_and_release_their_source() {
    let Some(mut engine) = engine(UpdateMode::Sync) else {
        return;
    };
    let running = block(&mut engine, 48_000);
    let queued = load_bytes(&mut engine, wav(480));
    assert!(engine.cancel_load(queued));
    assert!(engine.cancel_load(running.id));
    assert_eq!(
        results(&mut engine, 1),
        [(queued, Err(LoadFailReason::Cancelled))]
    );
    drop(running.open);
    assert_eq!(
        results(&mut engine, 1),
        [(running.id, Err(LoadFailReason::Cancelled))]
    );
    assert_eq!(running.dropped.load(Ordering::SeqCst), 1);
    assert!(!engine.cancel_load(running.id));
    assert!(!engine.cancel_load(LoadId(999)));
}

/// 結果の通知が見えたときには、元データはもう破棄されている。
#[test]
fn the_source_is_released_before_the_result_is_visible() {
    let Some(mut engine) = engine(UpdateMode::Sync) else {
        return;
    };
    for _ in 0..50 {
        let load = block(&mut engine, 64);
        drop(load.open);
        let mut done = false;
        while !done {
            engine.poll_notifications(|n| {
                if matches!(n, Notification::BufferLoaded { .. }) {
                    assert_eq!(load.dropped.load(Ordering::SeqCst), 1);
                    done = true;
                }
            });
        }
    }
}

/// エンジンの破棄は処理中のロードを打ち切り、戻った後は元データを読まない。
#[test]
fn dropping_the_engine_stops_the_loader() {
    // 圧縮に秒単位でかかる長さ (デバッグビルド)。
    const FRAMES: usize = 48_000 * 120;
    let Some(mut engine) = engine(UpdateMode::Async) else {
        return;
    };
    let running = block(&mut engine, FRAMES);
    let kept = Arc::new(wav(480));
    #[derive(Clone)]
    struct Shared(Arc<Vec<u8>>);
    impl AsRef<[u8]> for Shared {
        fn as_ref(&self) -> &[u8] {
            &self.0
        }
    }
    for _ in 0..10 {
        let source = LoadSource::Bytes(Box::new(Shared(Arc::clone(&kept))));
        engine.load_async(source, LoadOptions::default()).unwrap();
    }
    drop(running.open);
    drop(engine);
    assert_eq!(running.dropped.load(Ordering::SeqCst), 1);
    assert_eq!(Arc::strong_count(&kept), 1);
}

#[test]
fn many_small_loads_all_arrive() {
    let Some(mut engine) = engine(UpdateMode::Async) else {
        return;
    };
    let nzad = encode_adpcm(&wav(480), AdpcmLayer::High).unwrap();
    let ids: Vec<_> = (0..1_000)
        .map(|_| load_bytes(&mut engine, nzad.clone()))
        .collect();
    // 途中のものを待っても、順番や件数は崩れない。
    assert!(engine.wait_load(ids[700]).is_some_and(|r| r.is_ok()));
    let got = results(&mut engine, ids.len());
    let mut loads: Vec<_> = got.iter().map(|g| g.0.0).collect();
    loads.sort_unstable();
    assert_eq!(loads, ids.iter().map(|i| i.0).collect::<Vec<_>>());
    let mut buffers: Vec<_> = got.iter().map(|g| g.1.unwrap().index).collect();
    buffers.sort_unstable();
    buffers.dedup();
    assert_eq!(buffers.len(), ids.len(), "同じバッファを 2 回発行した");
}
