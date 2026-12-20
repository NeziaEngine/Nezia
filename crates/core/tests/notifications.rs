//! Notification (ボイス終了ビットセット) の結合テスト。
//!
//! - 終了理由が正しく届く (自然終了 / 停止 / StopAll)
//! - コールバックは自然終了のときだけ呼ばれる
//! - 全ボイスが一度に終わってもスロットが漏れない (取りこぼしがない)
//!
//! 実機オーディオデバイスが無い環境では `SoundEngine::new()` が失敗するため
//! early return で skip する (既存テストと同じパターン)。

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

use nezia::{EndReason, EngineConfig, EntityId, Notification, SoundEngine, SpawnSpatialInit};

/// `pred` が満たされるまで poll を回す (最大 2 秒)。届いた通知をすべて返す。
fn poll_until(
    engine: &mut SoundEngine,
    mut done: impl FnMut(&[Notification]) -> bool,
) -> Vec<Notification> {
    let mut got = Vec::new();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(2) {
        engine.poll_notifications(|n| got.push(n));
        if done(&got) {
            break;
        }
        sleep(Duration::from_millis(5));
    }
    got
}

fn ended(got: &[Notification], id: EntityId) -> Option<EndReason> {
    got.iter().find_map(|n| match *n {
        Notification::VoiceEnded { voice, reason } if voice == id => Some(reason),
        _ => None,
    })
}

#[test]
fn natural_finish_invokes_callback_and_reports_finished() {
    let Ok(mut engine) = SoundEngine::new() else {
        return;
    };
    let buf = engine.load_from_pcm(&[0.5_f32; 64], 1, 48_000);
    let bus = engine.master_bus();
    let hits = Arc::new(AtomicU32::new(0));
    let h = Arc::clone(&hits);
    let id = engine
        .play_with_handle_and_callback(
            buf,
            1.0,
            1.0,
            bus,
            false,
            128,
            SpawnSpatialInit::NONE,
            move || {
                h.fetch_add(1, Ordering::Relaxed);
            },
        )
        .expect("spawn");
    let got = poll_until(&mut engine, |g| ended(g, id).is_some());
    assert_eq!(ended(&got, id), Some(EndReason::Finished));
    assert_eq!(hits.load(Ordering::Relaxed), 1);
}

#[test]
fn stop_reports_stopped_and_skips_callback() {
    let Ok(mut engine) = SoundEngine::new() else {
        return;
    };
    let buf = engine.load_from_pcm(&[0.5_f32; 48_000], 1, 48_000);
    let bus = engine.master_bus();
    let hits = Arc::new(AtomicU32::new(0));
    let h = Arc::clone(&hits);
    let id = engine
        .play_with_handle_and_callback(
            buf,
            1.0,
            1.0,
            bus,
            true,
            128,
            SpawnSpatialInit::NONE,
            move || {
                h.fetch_add(1, Ordering::Relaxed);
            },
        )
        .expect("spawn");
    sleep(Duration::from_millis(30));
    assert!(engine.stop_source(id));
    let got = poll_until(&mut engine, |g| ended(g, id).is_some());
    assert_eq!(ended(&got, id), Some(EndReason::Stopped));
    assert_eq!(hits.load(Ordering::Relaxed), 0);
}

#[test]
fn stop_all_releases_every_slot() {
    let config = EngineConfig {
        max_sources: 64,
        max_physical_voices: 64,
        ..EngineConfig::default()
    };
    let Ok(mut engine) = SoundEngine::with_config(config) else {
        return;
    };
    let buf = engine.load_from_pcm(&[0.5_f32; 48_000], 1, 48_000);
    let bus = engine.master_bus();

    // スロットを使い切る (コマンドリング容量 128 > 64 なので 1 回で送れる)。
    let ids: Vec<EntityId> = (0..64)
        .filter_map(|_| {
            engine.play_with_handle(buf, 0.1, 1.0, bus, true, 128, SpawnSpatialInit::NONE)
        })
        .collect();
    assert_eq!(ids.len(), 64);
    assert!(
        engine
            .play_with_handle(buf, 0.1, 1.0, bus, true, 128, SpawnSpatialInit::NONE)
            .is_none(),
        "スロット上限"
    );

    sleep(Duration::from_millis(30));
    assert!(engine.stop_all());
    let got = poll_until(&mut engine, |g| g.len() >= 64);
    for &id in &ids {
        assert_eq!(ended(&got, id), Some(EndReason::StopAll));
    }

    // 全スロットが回収され、再び 64 本発音できる (漏れがない)。
    let again = (0..64)
        .filter(|_| {
            engine
                .play_with_handle(buf, 0.1, 1.0, bus, true, 128, SpawnSpatialInit::NONE)
                .is_some()
        })
        .count();
    assert_eq!(again, 64);
}
