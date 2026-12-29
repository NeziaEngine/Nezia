//! 非同期モード (`UpdateMode::Async`: NEZIA の制御スレッドが制御側の処理を回す) の結合テスト
//! (`docs/design/core/threading.md`)。
//!
//! 実機オーディオデバイスが無い環境では early return で skip する。

use std::thread::sleep;
use std::time::{Duration, Instant};

use nezia::{
    ClipParams, EndReason, EngineConfig, Notification, PlayingId, SoundEngine, SoundId, UpdateMode,
};

struct Fixture {
    engine: SoundEngine,
    /// 1 秒のループ。
    looping: SoundId,
    /// 20 ms の音。
    short: SoundId,
}

fn fixture() -> Option<Fixture> {
    let config = EngineConfig {
        update_mode: UpdateMode::Async,
        ..EngineConfig::default()
    };
    let mut engine = SoundEngine::with_config(config).ok()?;
    let long = engine.load_from_pcm(&vec![0.02_f32; 48_000], 1, 48_000);
    let short_buf = engine.load_from_pcm(&[0.02_f32; 960], 1, 48_000);
    let looping = engine.register_clip(&ClipParams {
        looping: true,
        ..ClipParams::new(long)
    })?;
    let short = engine.register_clip(&ClipParams::new(short_buf))?;
    Some(Fixture {
        engine,
        looping,
        short,
    })
}

fn wait(within: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < within {
        if cond() {
            return true;
        }
        sleep(Duration::from_millis(2));
    }
    cond()
}

fn collect(
    engine: &mut SoundEngine,
    within: Duration,
    mut done: impl FnMut(&[Notification]) -> bool,
) -> Vec<Notification> {
    let mut got = Vec::new();
    let start = Instant::now();
    while start.elapsed() < within {
        engine.poll_notifications(|n| got.push(n));
        if done(&got) {
            break;
        }
        sleep(Duration::from_millis(5));
    }
    got
}

fn ended_at(got: &[Notification], p: PlayingId) -> Option<usize> {
    got.iter()
        .position(|n| *n == Notification::EventEnded { playing: p })
}

fn voice_ended_at(got: &[Notification], p: PlayingId) -> Option<(usize, EndReason)> {
    got.iter().enumerate().find_map(|(i, n)| match *n {
        Notification::VoiceEnded { playing, reason } if playing == p => Some((i, reason)),
        _ => None,
    })
}

#[test]
fn the_control_thread_sends_without_update_or_poll() {
    let Some(f) = fixture() else { return };
    assert_eq!(f.engine.update_mode(), UpdateMode::Async);
    let g = f.engine.global_emitter();
    let mut engine = f.engine;
    let p = engine.play_sound(f.looping, g, 1.0, 1.0).unwrap();
    // update() も poll も呼ばない: 制御スレッドが一定間隔で送り、状態も取り込む。
    assert!(
        wait(Duration::from_secs(1), || engine
            .playing_position(p)
            .is_some_and(|pos| pos > 0.0)),
        "制御スレッドが再生を送っている"
    );
    assert_eq!(engine.pending_requests(), 0);
    assert!(engine.stop_playing(p, 0.0));
}

#[test]
fn notifications_arrive_in_order_through_poll() {
    let Some(mut f) = fixture() else { return };
    let g = f.engine.global_emitter();
    let p = f.engine.play_sound(f.short, g, 1.0, 1.0).unwrap();
    f.engine.update(); // 制御スレッドを起こす (submit)
    let got = collect(&mut f.engine, Duration::from_secs(2), |g| {
        ended_at(g, p).is_some()
    });
    let (v, reason) = voice_ended_at(&got, p).expect("VoiceEnded");
    let e = ended_at(&got, p).expect("EventEnded");
    assert_eq!(reason, EndReason::Finished);
    assert!(v < e, "VoiceEnded → EventEnded の順");
    assert!(!f.engine.is_playing_alive(p));
}

/// 要求が無い poll は制御スレッドを起こさないが、ボイスの終わりは定期の処理が拾って届く。
#[test]
fn notifications_arrive_when_idle_polls_do_not_wake() {
    let Some(mut f) = fixture() else { return };
    let g = f.engine.global_emitter();
    let p = f.engine.play_sound(f.short, g, 1.0, 1.0).unwrap();
    // 送り終わるまで待つ。以後の poll には送るものが無い。
    let engine = &f.engine;
    assert!(wait(Duration::from_secs(1), || engine.pending_requests() == 0));
    let got = collect(&mut f.engine, Duration::from_secs(2), |g| {
        ended_at(g, p).is_some()
    });
    assert!(voice_ended_at(&got, p).is_some());
    assert!(ended_at(&got, p).is_some());
}

#[test]
fn playing_ops_and_fences_behave_like_sync_mode() {
    let Some(mut f) = fixture() else { return };
    let e = f.engine.create_emitter().unwrap();
    // 同じフレームの再生 → seek。
    let a = f.engine.play_sound(f.looping, e, 1.0, 1.0).unwrap();
    assert!(f.engine.seek_playing(a, 24_000.0));
    // 再生 → 停止 → 再生 (順序柵)。
    let b = f.engine.play_sound(f.looping, e, 1.0, 1.0).unwrap();
    assert!(f.engine.stop_playing(b, 0.0));
    let c = f.engine.play_sound(f.looping, e, 1.0, 1.0).unwrap();
    f.engine.update();
    let got = collect(&mut f.engine, Duration::from_secs(1), |g| {
        ended_at(g, b).is_some()
    });
    assert!(ended_at(&got, b).is_some(), "停止より前の再生は止まる");
    assert!(ended_at(&got, a).is_none() && ended_at(&got, c).is_none());
    let mut engine = f.engine;
    assert!(wait(Duration::from_secs(1), || engine
        .playing_position(a)
        .is_some_and(|pos| pos >= 24_000.0)));
    assert!(engine.stop_emitter(e, 0.0));
    let got = collect(&mut engine, Duration::from_secs(1), |g| {
        ended_at(g, a).is_some() && ended_at(g, c).is_some()
    });
    assert!(ended_at(&got, a).is_some() && ended_at(&got, c).is_some());
}

#[test]
fn dropping_the_engine_stops_the_control_thread() {
    // 生成と破棄を繰り返しても、制御スレッドが残ったり固まったりしない。
    for _ in 0..3 {
        let Some(mut f) = fixture() else { return };
        let g = f.engine.global_emitter();
        let _ = f.engine.play_sound(f.looping, g, 1.0, 1.0);
        f.engine.update();
        sleep(Duration::from_millis(20));
        let start = Instant::now();
        drop(f);
        assert!(start.elapsed() < Duration::from_secs(1));
    }
}
