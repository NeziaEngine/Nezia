//! 停止・一時停止の直接経路と順序柵の結合テスト (`docs/design/core/threading.md`)。
//!
//! 停止・一時停止はコマンドリングを通らず共有の atomic で届く。再生 (リング経由) との順序は
//! 順序柵で守られ、「停止より前に呼んだ再生」だけが止まる。
//! 実機オーディオデバイスが無い環境では early return で skip する。

use std::thread::sleep;
use std::time::{Duration, Instant};

use nezia::{
    ClipParams, EndReason, EngineConfig, EventAction, Notification, PlayingId, SoundEngine, SoundId,
};

struct Fixture {
    engine: SoundEngine,
    /// 1 秒のループ (止めない限り終わらない)。
    looping: SoundId,
    /// 20 ms の音。
    short: SoundId,
}

fn fixture() -> Option<Fixture> {
    fixture_with(EngineConfig::default())
}

fn fixture_with(config: EngineConfig) -> Option<Fixture> {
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

/// `within` のあいだ poll して届いた通知を返す (`done` で早く打ち切る)。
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

fn ended(got: &[Notification], p: PlayingId) -> bool {
    got.contains(&Notification::EventEnded { playing: p })
}

fn reason(got: &[Notification], p: PlayingId) -> Option<EndReason> {
    got.iter().find_map(|n| match *n {
        Notification::VoiceEnded { playing, reason } if playing == p => Some(reason),
        _ => None,
    })
}

#[test]
fn stop_emitter_stops_only_that_emitter() {
    let Some(mut f) = fixture() else { return };
    let a = f.engine.create_emitter().unwrap();
    let b = f.engine.create_emitter().unwrap();
    let pa = f.engine.play_sound(f.looping, a, 1.0, 1.0).unwrap();
    let pb = f.engine.play_sound(f.looping, b, 1.0, 1.0).unwrap();
    sleep(Duration::from_millis(30));
    assert!(f.engine.stop_emitter(a, 0.0));
    let got = collect(&mut f.engine, Duration::from_millis(300), |g| ended(g, pa));
    assert_eq!(reason(&got, pa), Some(EndReason::Stopped));
    assert!(!ended(&got, pb), "別のエミッターは止まらない");
    assert!(f.engine.is_playing_alive(pb));
    assert!(f.engine.stop_playing(pb, 0.0));
}

#[test]
fn fence_play_then_stop_stops_and_stop_then_play_keeps_playing() {
    let Some(mut f) = fixture() else { return };
    let e = f.engine.create_emitter().unwrap();
    // 同じフレーム (コールバックの前) に Play → Stop: 再生はリング、停止は直接経路で届くが、
    // 順序柵により止まる。
    let first = f.engine.play_sound(f.looping, e, 1.0, 1.0).unwrap();
    assert!(f.engine.stop_emitter(e, 0.0));
    // 続けて Stop → Play: 停止の後に呼んだ再生は止まらない (鳴らし直し)。
    let second = f.engine.play_sound(f.looping, e, 1.0, 1.0).unwrap();
    let got = collect(&mut f.engine, Duration::from_millis(400), |g| {
        ended(g, first)
    });
    assert!(ended(&got, first), "停止より前の再生は止まる");
    assert!(!ended(&got, second), "停止より後の再生は鳴り続ける");
    assert!(f.engine.is_playing_alive(second));
    assert!(f.engine.stop_playing(second, 0.0));
}

#[test]
fn stop_playing_then_replay_on_same_frame() {
    let Some(mut f) = fixture() else { return };
    let g = f.engine.global_emitter();
    let old = f.engine.play_sound(f.looping, g, 1.0, 1.0).unwrap();
    sleep(Duration::from_millis(30));
    // Unity の AudioSource.Play() の「止めてから鳴らし直す」。
    assert!(f.engine.stop_playing(old, 0.0));
    let new = f.engine.play_sound(f.looping, g, 1.0, 1.0).unwrap();
    let got = collect(&mut f.engine, Duration::from_millis(300), |g| ended(g, old));
    assert_eq!(reason(&got, old), Some(EndReason::Stopped));
    assert!(!ended(&got, new));
    assert!(f.engine.stop_playing(new, 0.0));
}

#[test]
fn pause_emitter_holds_current_and_new_voices() {
    let Some(mut f) = fixture() else { return };
    let e = f.engine.create_emitter().unwrap();
    let before = f.engine.play_sound(f.short, e, 1.0, 1.0).unwrap();
    assert!(f.engine.pause_emitter(e));
    // 一時停止中のエミッターで鳴らした音も、一時停止した状態で始まる。
    let after = f.engine.play_sound(f.short, e, 1.0, 1.0).unwrap();
    let got = collect(&mut f.engine, Duration::from_millis(250), |_| false);
    assert!(
        !ended(&got, before) && !ended(&got, after),
        "20 ms の音でも一時停止中は終わらない"
    );
    assert!(f.engine.resume_emitter(e));
    let got = collect(&mut f.engine, Duration::from_secs(2), |g| {
        ended(g, before) && ended(g, after)
    });
    assert_eq!(reason(&got, before), Some(EndReason::Finished));
    assert_eq!(reason(&got, after), Some(EndReason::Finished));
}

#[test]
fn resume_playing_undoes_an_event_pause() {
    let Some(mut f) = fixture() else { return };
    let ev = f
        .engine
        .register_event(&[
            EventAction::Play {
                sound: f.short,
                delay: 0.0,
            },
            EventAction::Pause {
                sound: None,
                scope: nezia::ActionScope::Emitter,
                delay: 0.0,
            },
        ])
        .unwrap();
    let e = f.engine.create_emitter().unwrap();
    let p = f.engine.post_event(ev, e).unwrap();
    let got = collect(&mut f.engine, Duration::from_millis(200), |_| false);
    assert!(!ended(&got, p), "Event の Pause で止まっている");
    // 直接経路の resume は状態が「一時停止していない」のままでも当て直す。
    assert!(f.engine.resume_playing(p));
    let got = collect(&mut f.engine, Duration::from_secs(2), |g| ended(g, p));
    assert_eq!(reason(&got, p), Some(EndReason::Finished));
}

#[test]
fn stop_emitter_drops_only_earlier_delayed_actions() {
    let Some(mut f) = fixture() else { return };
    let ev = f
        .engine
        .register_event(&[EventAction::Notify { tag: 1, delay: 0.1 }])
        .unwrap();
    let e = f.engine.create_emitter().unwrap();
    let before = f.engine.post_event(ev, e).unwrap();
    assert!(f.engine.stop_emitter(e, 0.0));
    let after = f.engine.post_event(ev, e).unwrap();
    let got = collect(&mut f.engine, Duration::from_secs(1), |g| {
        ended(g, before) && ended(g, after)
    });
    let tags_for = |p| {
        got.iter()
            .filter(|n| matches!(**n, Notification::UserNotify { playing, .. } if playing == p))
            .count()
    };
    assert_eq!(tags_for(before), 0, "停止より前の遅延アクションは捨てる");
    assert_eq!(tags_for(after), 1, "停止より後の遅延アクションは残す");
}

#[test]
fn stop_playing_many_does_not_use_the_command_ring() {
    let config = EngineConfig {
        max_sources: 512,
        max_physical_voices: 32,
        ..EngineConfig::default()
    };
    let Some(mut f) = fixture_with(config) else {
        return;
    };
    let g = f.engine.global_emitter();
    let mut ids = Vec::new();
    // 再生はリングを使うので、溢れないよう分けて送る。
    for _ in 0..8 {
        for _ in 0..50 {
            ids.extend(f.engine.play_sound(f.looping, g, 1.0, 1.0));
        }
        sleep(Duration::from_millis(30));
    }
    assert_eq!(ids.len(), 400);
    let queue_full = f.engine.dropouts().command_queue_full;
    assert_eq!(f.engine.stop_playing_many(&ids, 0.0), ids.len());
    assert_eq!(f.engine.dropouts().command_queue_full, queue_full);
    let got = collect(&mut f.engine, Duration::from_secs(2), |g| {
        ids.iter().all(|&p| ended(g, p))
    });
    assert!(ids.iter().all(|&p| ended(&got, p)));
}
