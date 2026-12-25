//! Switch / Sequence (Step) Container の結合テスト (`docs/design/core/container.md`)。
//!
//! 選ばれた子は `ContainerPicked` で確かめる。
//! 実機オーディオデバイスが無い環境では early return で skip する。

use std::thread::sleep;
use std::time::{Duration, Instant};

use nezia::{
    ClipParams, EngineConfig, EventAction, Notification, NotificationKind, PlayingId, SoundEngine,
    SoundId, UpdateMode,
};

fn fixture(update_mode: UpdateMode) -> Option<(SoundEngine, [SoundId; 3])> {
    let mut engine = SoundEngine::with_config(EngineConfig {
        update_mode,
        ..EngineConfig::default()
    })
    .ok()?;
    engine.set_notification_enabled(NotificationKind::ContainerPicked, true);
    let buf = engine.load_from_pcm(&[0.0_f32; 480], 1, 48_000);
    let clips = [(); 3].map(|()| engine.register_clip(&ClipParams::new(buf)).unwrap());
    Some((engine, clips))
}

/// すべての Playing が終わるまで poll し、Playing ごとに選ばれた子 (無ければ `None`) を返す。
/// 発音の失敗が届いたら panic する。
fn picks(engine: &mut SoundEngine, playings: &[Option<PlayingId>]) -> Vec<Option<u32>> {
    let mut got = Vec::new();
    let start = Instant::now();
    let ended = |got: &[Notification], p| got.contains(&Notification::EventEnded { playing: p });
    while !playings.iter().all(|p| ended(&got, p.unwrap())) {
        assert!(start.elapsed() < Duration::from_secs(2), "{got:?}");
        engine.poll_notifications(|n| got.push(n));
        sleep(Duration::from_millis(5));
    }
    assert!(
        !got.iter()
            .any(|n| matches!(n, Notification::PlayFailed { .. })),
        "{got:?}"
    );
    playings
        .iter()
        .map(|p| {
            got.iter().find_map(|n| match *n {
                Notification::ContainerPicked { playing, index } if Some(playing) == *p => {
                    Some(index)
                }
                _ => None,
            })
        })
        .collect()
}

#[test]
fn switch_uses_the_value_at_the_time_of_the_call() {
    for mode in [UpdateMode::Sync, UpdateMode::Async] {
        let Some((mut e, c)) = fixture(mode) else {
            return;
        };
        let g = e.register_switch_group(10).unwrap();
        let s = e
            .register_switch(g, &[(10, c[0]), (20, c[1])], None)
            .unwrap();
        let play = e
            .register_event(&[EventAction::Play {
                sound: s,
                delay: 0.05,
            }])
            .unwrap();
        let em = e.global_emitter();
        // 1 フレームの中で値を変えても、それぞれ呼んだ時点の値で鳴る。
        let mut p = vec![e.play_sound(s, em, 1.0, 1.0), e.post_event(play, em)];
        assert!(e.set_switch(g, 20));
        p.push(e.play_sound(s, em, 1.0, 1.0));
        assert!(e.set_switch(g, 30));
        p.push(e.play_sound(s, em, 1.0, 1.0));
        assert_eq!(picks(&mut e, &p), [Some(0), Some(0), Some(1), None]);
    }
}

#[test]
fn emitter_override_is_local_and_ends_with_the_emitter() {
    let Some((mut e, c)) = fixture(UpdateMode::Sync) else {
        return;
    };
    let g = e.register_switch_group(0).unwrap();
    let s = e.register_switch(g, &[(1, c[0])], Some(c[1])).unwrap();
    let a = e.create_emitter().unwrap();
    let b = e.create_emitter().unwrap();
    assert!(e.set_emitter_switch(a, g, 1));
    let mut p = vec![
        e.play_sound(s, a, 1.0, 1.0),
        e.play_sound(s, b, 1.0, 1.0), // 既定の子 = cases の件数 (1)
    ];
    assert!(e.clear_emitter_switch(a, g));
    p.push(e.play_sound(s, a, 1.0, 1.0));
    // 撃ちっぱなし: 破棄より前に呼んだ再生には上書きが効く。
    assert!(e.set_emitter_switch(a, g, 1));
    p.push(e.play_sound(s, a, 1.0, 1.0));
    assert!(e.destroy_emitter(a, false));
    assert!(!e.set_emitter_switch(a, g, 1));
    assert_eq!(picks(&mut e, &p), [Some(0), Some(1), Some(1), Some(0)]);

    // 同じスロットを使う新しいエミッターには残らない。
    let start = Instant::now();
    let reused = loop {
        e.poll_notifications(|_| {});
        let n = e.create_emitter().unwrap();
        if n.index == a.index {
            break n;
        }
        assert!(start.elapsed() < Duration::from_secs(2));
        e.destroy_emitter(n, true);
        sleep(Duration::from_millis(10));
    };
    let p = [e.play_sound(s, reused, 1.0, 1.0)];
    assert_eq!(picks(&mut e, &p), [Some(1)]);
}

#[test]
fn an_unregistered_group_falls_back_to_the_default() {
    let Some((mut e, c)) = fixture(UpdateMode::Sync) else {
        return;
    };
    let g = e.register_switch_group(1).unwrap();
    let s = e.register_switch(g, &[(1, c[0])], Some(c[1])).unwrap();
    assert!(e.unregister_switch_group(g));
    assert!(!e.set_switch(g, 1));
    assert!(e.register_switch(g, &[(1, c[0])], None).is_none());
    let em = e.global_emitter();
    let p = [e.play_sound(s, em, 1.0, 1.0)];
    assert_eq!(picks(&mut e, &p), [Some(1)]);
}

#[test]
fn sequence_step_is_shared_between_emitters() {
    let Some((mut e, c)) = fixture(UpdateMode::Sync) else {
        return;
    };
    let q = e.register_sequence_step(&c).unwrap();
    let g = e.global_emitter();
    let a = e.create_emitter().unwrap();
    let p: Vec<_> = [g, a, g, a]
        .map(|em| e.play_sound(q, em, 1.0, 1.0))
        .to_vec();
    assert_eq!(picks(&mut e, &p), [Some(0), Some(1), Some(2), Some(0)]);
}
