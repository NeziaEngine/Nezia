//! 項目 10-2 のボイスの状態の通知 (`VoiceStarted` / `VoiceVirtualized` / `VoiceRestored` /
//! `LoopWrapped`) の結合テスト (`docs/design/core/notification.md`)。
//! 実機オーディオデバイスが無い環境では early return で skip する。

use std::thread::sleep;
use std::time::{Duration, Instant};

use nezia::{
    ClipParams, EngineConfig, Notification, NotificationKind, PlayingId, SoundEngine, SoundId,
};

fn engine_with(config: EngineConfig) -> Option<SoundEngine> {
    SoundEngine::with_config(config).ok()
}

fn clip(engine: &mut SoundEngine, frames: usize, looping: bool) -> SoundId {
    let buf = engine.load_from_pcm(&vec![0.02_f32; frames], 1, 48_000);
    engine
        .register_clip(&ClipParams {
            looping,
            ..ClipParams::new(buf)
        })
        .unwrap()
}

fn poll_for(engine: &mut SoundEngine, d: Duration, got: &mut Vec<Notification>) {
    let start = Instant::now();
    while start.elapsed() < d {
        engine.poll_notifications(|n| got.push(n));
        sleep(Duration::from_millis(5));
    }
}

fn poll_until(
    engine: &mut SoundEngine,
    within: Duration,
    mut cond: impl FnMut(&[Notification]) -> bool,
) -> Vec<Notification> {
    let mut got = Vec::new();
    let start = Instant::now();
    while start.elapsed() < within {
        engine.poll_notifications(|n| got.push(n));
        if cond(&got) {
            break;
        }
        sleep(Duration::from_millis(5));
    }
    got
}

fn ended(got: &[Notification], p: PlayingId) -> bool {
    got.contains(&Notification::EventEnded { playing: p })
}

fn count(got: &[Notification], want: Notification) -> usize {
    got.iter().filter(|n| **n == want).count()
}

#[test]
fn voice_started_arrives_once_before_the_end_only_when_subscribed() {
    let Some(mut engine) = engine_with(EngineConfig::default()) else {
        return;
    };
    let short = clip(&mut engine, 480, false);
    let g = engine.global_emitter();

    let quiet = engine.play_sound(short, g, 1.0, 1.0).unwrap();
    let got = poll_until(&mut engine, Duration::from_secs(2), |got| ended(got, quiet));
    assert_eq!(
        count(&got, Notification::VoiceStarted { playing: quiet }),
        0,
        "既定では届かない"
    );

    assert!(engine.set_notification_enabled(NotificationKind::VoiceStarted, true));
    let p = engine.play_sound(short, g, 1.0, 1.0).unwrap();
    let got = poll_until(&mut engine, Duration::from_secs(2), |got| ended(got, p));
    let started = Notification::VoiceStarted { playing: p };
    assert_eq!(count(&got, started), 1, "{got:?}");
    let s = got.iter().position(|n| *n == started).unwrap();
    let v = got
        .iter()
        .position(|n| matches!(*n, Notification::VoiceEnded { playing, .. } if playing == p))
        .unwrap();
    assert!(s < v, "鳴り始め → 終わりの順: {got:?}");
}

#[test]
fn a_scheduled_voice_starts_at_its_time() {
    let Some(mut engine) = engine_with(EngineConfig::default()) else {
        return;
    };
    assert!(engine.set_notification_enabled(NotificationKind::VoiceStarted, true));
    let short = clip(&mut engine, 480, false);
    let g = engine.global_emitter();
    let at = engine.dsp_frame_after(0.4);
    let p = engine.play_sound_at_frame(short, g, at, 1.0, 1.0).unwrap();
    let started = Notification::VoiceStarted { playing: p };

    let mut got = Vec::new();
    poll_for(&mut engine, Duration::from_millis(150), &mut got);
    assert_eq!(count(&got, started), 0, "予約の時刻より前には届かない");

    let got = poll_until(&mut engine, Duration::from_secs(2), |got| ended(got, p));
    assert_eq!(count(&got, started), 1, "{got:?}");
}

#[test]
fn loop_wraps_are_counted_between_polls() {
    let Some(mut engine) = engine_with(EngineConfig::default()) else {
        return;
    };
    assert!(engine.set_notification_enabled(NotificationKind::LoopWrapped, true));
    // 10 ms のループを 300 ms 鳴らすと、約 30 回先頭に戻る。
    let looping = clip(&mut engine, 480, true);
    let g = engine.global_emitter();
    let p = engine.play_sound(looping, g, 1.0, 1.0).unwrap();
    let mut got = Vec::new();
    poll_for(&mut engine, Duration::from_millis(300), &mut got);
    assert!(engine.stop_playing(p, 0.0));
    got.extend(poll_until(&mut engine, Duration::from_secs(1), |got| {
        ended(got, p)
    }));
    let total: u32 = got
        .iter()
        .filter_map(|n| match *n {
            Notification::LoopWrapped { playing, count } if playing == p => Some(count),
            _ => None,
        })
        .sum();
    assert!((10..=60).contains(&total), "戻った回数: {total}");
    let last_loop = got
        .iter()
        .rposition(|n| matches!(*n, Notification::LoopWrapped { playing, .. } if playing == p))
        .unwrap();
    let end = got
        .iter()
        .position(|n| matches!(*n, Notification::VoiceEnded { playing, .. } if playing == p))
        .unwrap();
    assert!(last_loop < end, "終わりより後にループの通知は来ない");
}

#[test]
fn a_quiet_voice_is_virtualized_and_restored() {
    let config = EngineConfig {
        max_physical_voices: 1,
        ..EngineConfig::default()
    };
    let Some(mut engine) = engine_with(config) else {
        return;
    };
    assert!(engine.set_notification_enabled(NotificationKind::VoiceVirtualized, true));
    assert!(engine.set_notification_enabled(NotificationKind::VoiceRestored, true));
    let looping = clip(&mut engine, 48_000, true);
    let g = engine.global_emitter();
    let loud = engine.play_sound(looping, g, 1.0, 1.0).unwrap();
    let quiet = engine.play_sound(looping, g, 0.05, 1.0).unwrap();
    let virtualized = Notification::VoiceVirtualized { playing: quiet };
    let got = poll_until(&mut engine, Duration::from_secs(2), |got| {
        got.contains(&virtualized)
    });
    assert!(got.contains(&virtualized), "{got:?}");
    assert!(!got.contains(&Notification::VoiceVirtualized { playing: loud }));

    // 大きい方を止めると、小さい方がまたミックスされる。
    assert!(engine.stop_playing(loud, 0.0));
    let restored = Notification::VoiceRestored { playing: quiet };
    let got = poll_until(&mut engine, Duration::from_secs(2), |got| {
        got.contains(&restored)
    });
    assert!(got.contains(&restored), "{got:?}");
    assert!(engine.stop_playing(quiet, 0.0));
    let got = poll_until(&mut engine, Duration::from_secs(1), |got| ended(got, quiet));
    assert!(
        !got.iter().any(|n| matches!(
            n,
            Notification::VoiceVirtualized { .. } | Notification::VoiceRestored { .. }
        )),
        "止めたボイスに仮想化 / 復帰は届かない: {got:?}"
    );
}
