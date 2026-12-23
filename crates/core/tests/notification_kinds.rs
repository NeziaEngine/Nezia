//! 項目 10-1 の通知 (`EventStarted` / `PlayFailed` / `ContainerPicked` /
//! `SnapshotFadeCompleted`) と購読マスクの結合テスト (`docs/design/core/notification.md`)。
//! 実機オーディオデバイスが無い環境では early return で skip する。

use std::thread::sleep;
use std::time::{Duration, Instant};

use nezia::{
    ClipParams, EndReason, EngineConfig, EventAction, Notification, NotificationKind,
    PlayFailReason, PlayingId, SoundEngine, SoundId,
};

struct Fixture {
    engine: SoundEngine,
    /// 10 ms のワンショット。
    short: SoundId,
}

fn fixture_with(config: EngineConfig) -> Option<Fixture> {
    let mut engine = SoundEngine::with_config(config).ok()?;
    let buf = engine.load_from_pcm(&[0.02_f32; 480], 1, 48_000);
    let short = engine.register_clip(&ClipParams::new(buf))?;
    Some(Fixture { engine, short })
}

fn fixture() -> Option<Fixture> {
    fixture_with(EngineConfig::default())
}

/// `cond` が真になるまで poll する (最大 `within`)。届いた通知を返す。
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

fn position(got: &[Notification], want: &Notification) -> Option<usize> {
    got.iter().position(|n| n == want)
}

fn failed(got: &[Notification], p: PlayingId) -> Option<PlayFailReason> {
    got.iter().find_map(|n| match *n {
        Notification::PlayFailed { playing, reason } if playing == p => Some(reason),
        _ => None,
    })
}

fn voice_ended(got: &[Notification], p: PlayingId) -> bool {
    got.iter()
        .any(|n| matches!(*n, Notification::VoiceEnded { playing, .. } if playing == p))
}

#[test]
fn event_started_comes_before_the_voice_and_event_ends() {
    let Some(mut f) = fixture() else { return };
    let g = f.engine.global_emitter();
    let p = f.engine.play_sound(f.short, g, 1.0, 1.0).unwrap();
    let got = poll_until(&mut f.engine, Duration::from_secs(2), |got| ended(got, p));
    let started = position(&got, &Notification::EventStarted { playing: p }).expect("始まった");
    let voice = position(
        &got,
        &Notification::VoiceEnded {
            playing: p,
            reason: EndReason::Finished,
        },
    )
    .expect("ボイスが終わった");
    let end = position(&got, &Notification::EventEnded { playing: p }).expect("終わった");
    assert!(started < voice && voice < end, "{got:?}");
    assert_eq!(
        got.iter()
            .filter(|n| **n == Notification::EventStarted { playing: p })
            .count(),
        1
    );
}

#[test]
fn a_play_without_its_buffer_fails_with_a_reason() {
    let Some(mut f) = fixture() else { return };
    let g = f.engine.global_emitter();
    let buf = f.engine.load_from_pcm(&[0.1_f32; 480], 1, 48_000);
    let clip = f.engine.register_clip(&ClipParams::new(buf)).unwrap();
    let p = f.engine.play_sound(clip, g, 1.0, 1.0).unwrap();
    assert!(f.engine.unload(buf));
    let got = poll_until(&mut f.engine, Duration::from_secs(1), |got| ended(got, p));
    assert_eq!(failed(&got, p), Some(PlayFailReason::BufferUnloaded));
    assert!(!voice_ended(&got, p), "ボイスは作られていない");
    let fail = position(
        &got,
        &Notification::PlayFailed {
            playing: p,
            reason: PlayFailReason::BufferUnloaded,
        },
    )
    .unwrap();
    let end = position(&got, &Notification::EventEnded { playing: p }).unwrap();
    assert!(fail < end, "原因 → 結果の順: {got:?}");
}

#[test]
fn a_play_of_an_unregistered_sound_fails_with_a_reason() {
    let Some(mut f) = fixture() else { return };
    let g = f.engine.global_emitter();
    let p = f.engine.play_sound(f.short, g, 1.0, 1.0).unwrap();
    assert!(f.engine.unregister_sound(f.short));
    let got = poll_until(&mut f.engine, Duration::from_secs(1), |got| ended(got, p));
    assert_eq!(failed(&got, p), Some(PlayFailReason::SoundUnavailable));
}

#[test]
fn the_voice_limit_fails_with_a_reason() {
    let config = EngineConfig {
        max_sources: 2,
        ..EngineConfig::default()
    };
    let Some(mut f) = fixture_with(config) else {
        return;
    };
    let g = f.engine.global_emitter();
    let ids: Vec<PlayingId> = (0..3)
        .map(|_| f.engine.play_sound(f.short, g, 1.0, 1.0).unwrap())
        .collect();
    let got = poll_until(&mut f.engine, Duration::from_secs(2), |got| {
        ids.iter().all(|&p| ended(got, p))
    });
    assert_eq!(failed(&got, ids[2]), Some(PlayFailReason::VoiceLimit));
    assert_eq!(failed(&got, ids[0]), None);
}

#[test]
fn container_picks_are_reported_only_when_subscribed() {
    let Some(mut f) = fixture() else { return };
    let g = f.engine.global_emitter();
    let inner = f.engine.register_random(&[f.short, f.short]).unwrap();
    let outer = f.engine.register_random(&[inner]).unwrap();

    assert!(
        !f.engine
            .is_notification_enabled(NotificationKind::ContainerPicked)
    );
    let quiet = f.engine.play_sound(outer, g, 1.0, 1.0).unwrap();
    let got = poll_until(&mut f.engine, Duration::from_secs(1), |got| {
        ended(got, quiet)
    });
    assert!(
        !got.iter()
            .any(|n| matches!(n, Notification::ContainerPicked { .. })),
        "既定では届かない"
    );

    assert!(
        f.engine
            .set_notification_enabled(NotificationKind::ContainerPicked, true)
    );
    let p = f.engine.play_sound(outer, g, 1.0, 1.0).unwrap();
    let got = poll_until(&mut f.engine, Duration::from_secs(1), |got| ended(got, p));
    let picks: Vec<u32> = got
        .iter()
        .filter_map(|n| match *n {
            Notification::ContainerPicked { playing, index } if playing == p => Some(index),
            _ => None,
        })
        .collect();
    assert_eq!(picks.len(), 2, "外側と内側で 1 件ずつ: {got:?}");
    assert_eq!(picks[0], 0, "外側の子は 1 つだけ");
    assert!(picks[1] < 2);
}

#[test]
fn snapshot_fades_report_completion_unless_interrupted() {
    let Some(mut f) = fixture() else { return };
    let master = f.engine.master_bus();
    let first = f
        .engine
        .snapshot_builder()
        .set_bus_gain(master, 0.5)
        .commit()
        .unwrap();
    let second = f
        .engine
        .snapshot_builder()
        .set_bus_gain(master, 1.0)
        .commit()
        .unwrap();
    assert!(f.engine.apply_snapshot(first, 1.0));
    f.engine.update();
    sleep(Duration::from_millis(50));
    // フェード中に別の Snapshot を当てて中断する。
    assert!(f.engine.apply_snapshot(second, 0.05));
    let done = Notification::SnapshotFadeCompleted { snapshot: second };
    let got = poll_until(&mut f.engine, Duration::from_secs(2), |got| {
        got.contains(&done)
    });
    assert!(got.contains(&done), "{got:?}");
    assert!(
        !got.contains(&Notification::SnapshotFadeCompleted { snapshot: first }),
        "中断された方には届かない"
    );

    // Event の ApplySnapshot (即時) でも届く。
    let e = f
        .engine
        .register_event(&[EventAction::ApplySnapshot {
            snapshot: first,
            fade: 0.0,
            delay: 0.0,
        }])
        .unwrap();
    let g = f.engine.global_emitter();
    let _ = f.engine.post_event(e, g).unwrap();
    let done = Notification::SnapshotFadeCompleted { snapshot: first };
    let got = poll_until(&mut f.engine, Duration::from_secs(2), |got| {
        got.contains(&done)
    });
    assert!(got.contains(&done), "{got:?}");
}

#[test]
fn unsubscribed_kinds_are_dropped_but_lifecycle_kinds_stay() {
    let Some(mut f) = fixture() else { return };
    assert!(
        f.engine
            .set_notification_enabled(NotificationKind::EventStarted, false)
    );
    assert!(
        !f.engine
            .is_notification_enabled(NotificationKind::EventStarted)
    );
    assert!(
        !f.engine
            .set_notification_enabled(NotificationKind::EventEnded, false)
    );
    assert!(
        !f.engine
            .set_notification_enabled(NotificationKind::VoiceEnded, false)
    );
    assert!(
        f.engine
            .is_notification_enabled(NotificationKind::EventEnded)
    );

    let g = f.engine.global_emitter();
    let p = f.engine.play_sound(f.short, g, 1.0, 1.0).unwrap();
    let got = poll_until(&mut f.engine, Duration::from_secs(2), |got| ended(got, p));
    assert!(ended(&got, p));
    assert!(voice_ended(&got, p));
    assert!(!got.contains(&Notification::EventStarted { playing: p }));
}
