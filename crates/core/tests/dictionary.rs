//! Sound Dictionary (名前での呼び出し) の結合テスト (`docs/design/core/dictionary.md`)。
//!
//! 実機オーディオデバイスが無い環境では early return で skip する。

use std::thread::sleep;
use std::time::{Duration, Instant};

use nezia::{
    ClipParams, EndReason, EventAction, EventFailReason, LogicalId, NamedObject, Notification,
    PlayingId, RegisterNamesError, SoundEngine, SoundId,
};

fn fixture() -> Option<(SoundEngine, SoundId)> {
    let mut engine = SoundEngine::new().ok()?;
    let buf = engine.load_from_pcm(&vec![0.0_f32; 480], 1, 48_000);
    let clip = engine.register_clip(&ClipParams::new(buf))?;
    Some((engine, clip))
}

/// `p` が終わるまで poll し、届いた通知を返す (最大 2 秒)。
fn poll_to_end(engine: &mut SoundEngine, p: PlayingId) -> Vec<Notification> {
    let mut got = Vec::new();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(2) {
        engine.poll_notifications(|n| got.push(n));
        if got.contains(&Notification::EventEnded { playing: p }) {
            return got;
        }
        sleep(Duration::from_millis(5));
    }
    panic!("EventEnded が届かない: {got:?}");
}

#[test]
fn a_name_posts_an_event_or_plays_a_sound() {
    let Some((mut engine, clip)) = fixture() else {
        return;
    };
    let event = engine
        .register_event(&[
            EventAction::Play {
                sound: clip,
                delay: 0.0,
            },
            EventAction::Notify { tag: 7, delay: 0.0 },
        ])
        .unwrap();
    let ev_name = LogicalId::from_name("Play_Explosion");
    let snd_name = LogicalId::from_name("sfx/explosion");
    engine
        .register_names(&[
            (ev_name, NamedObject::Event(event)),
            (snd_name, NamedObject::Sound(clip)),
        ])
        .unwrap();
    let g = engine.global_emitter();
    let finished = |p| Notification::VoiceEnded {
        playing: p,
        reason: EndReason::Finished,
    };

    let p = engine
        .post_event_by_name(LogicalId::from_name("play_explosion"), g)
        .unwrap();
    let got = poll_to_end(&mut engine, p);
    assert!(got.contains(&Notification::UserNotify { playing: p, tag: 7 }));
    assert!(got.contains(&finished(p)));

    let p = engine
        .post_event_by_name(LogicalId::from_name("SFX/Explosion"), g)
        .unwrap();
    assert!(poll_to_end(&mut engine, p).contains(&finished(p)));
}

#[test]
fn an_unknown_name_fails_then_ends() {
    let Some((mut engine, _)) = fixture() else {
        return;
    };
    let g = engine.global_emitter();
    let p = engine
        .post_event_by_name(LogicalId::from_name("nope"), g)
        .unwrap();
    let got = poll_to_end(&mut engine, p);
    assert_eq!(
        got,
        [
            Notification::EventStarted { playing: p },
            Notification::EventFailed {
                playing: p,
                reason: EventFailReason::UnknownId
            },
            Notification::EventEnded { playing: p },
        ]
    );
}

#[test]
fn unregistering_the_object_frees_its_name() {
    let Some((mut engine, clip)) = fixture() else {
        return;
    };
    let name = LogicalId::from_name("sfx/a");
    let entry = [(name, NamedObject::Sound(clip))];
    engine.register_names(&entry).unwrap();
    assert_eq!(
        engine.register_names(&entry),
        Err(RegisterNamesError::Conflict(name))
    );
    assert!(engine.unregister_sound(clip));
    assert_eq!(engine.find_name(name), None);
    assert_eq!(
        engine.register_names(&entry),
        Err(RegisterNamesError::InvalidTarget(name))
    );
    // 同じ名前を別の対象 (Event) に付け直せる。
    let event = NamedObject::Event(engine.register_event(&[]).unwrap());
    engine.register_names(&[(name, event)]).unwrap();
    assert_eq!(engine.find_name(name), Some(event));
}
