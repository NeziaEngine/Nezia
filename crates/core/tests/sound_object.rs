//! サウンドオブジェクト (Clip / Random) の結合テスト。
//!
//! 再生コマンドは「どの Clip を鳴らすか」だけを運び、鳴り方はサウンドスレッドが共有の
//! 定義表から読む。ここではループ設定が定義表から効いていること、解除・無効な入力の扱いを確かめる。
//! 実機オーディオデバイスが無い環境では early return で skip する。

use std::thread::sleep;
use std::time::{Duration, Instant};

use nezia::{BufferId, ClipParams, EndReason, EntityId, Notification, SoundEngine};

fn ended(engine: &mut SoundEngine, id: EntityId, within: Duration) -> Option<EndReason> {
    let start = Instant::now();
    while start.elapsed() < within {
        let mut r = None;
        engine.poll_notifications(|n| {
            if let Notification::VoiceEnded { voice, reason } = n
                && voice == id
            {
                r = Some(reason);
            }
        });
        if r.is_some() {
            return r;
        }
        sleep(Duration::from_millis(5));
    }
    None
}

#[test]
fn clip_plays_and_looping_comes_from_definition() {
    let Ok(mut engine) = SoundEngine::new() else {
        return;
    };
    let buf = engine.load_from_pcm(&[0.2_f32; 480], 1, 48_000); // 10 ms
    let once = engine.register_clip(&ClipParams::new(buf)).expect("clip");
    let looping = engine
        .register_clip(&ClipParams {
            looping: true,
            ..ClipParams::new(buf)
        })
        .expect("looping clip");
    let g = engine.global_emitter();

    let a = engine.play_sound(once, g, 1.0, 1.0).expect("play once");
    assert_eq!(
        ended(&mut engine, a, Duration::from_secs(2)),
        Some(EndReason::Finished)
    );

    // ループ設定はコマンドではなく定義表から読まれる。10 ms のバッファでも終わらない。
    let b = engine
        .play_sound(looping, g, 1.0, 1.0)
        .expect("play looping");
    assert_eq!(ended(&mut engine, b, Duration::from_millis(150)), None);
    assert!(engine.stop_source(b));
    assert_eq!(
        ended(&mut engine, b, Duration::from_secs(2)),
        Some(EndReason::Stopped)
    );
}

#[test]
fn invalid_inputs_and_unregister() {
    let Ok(mut engine) = SoundEngine::new() else {
        return;
    };
    let buf = engine.load_from_pcm(&[0.2_f32; 480], 1, 48_000);
    let bad = BufferId {
        index: 999,
        generation: 0,
    };
    let ids = engine.register_clips(&[ClipParams::new(buf), ClipParams::new(bad)]);
    assert!(ids[0].is_some());
    assert!(ids[1].is_none(), "無効なバッファは登録しない");

    let clip = ids[0].unwrap();
    let g = engine.global_emitter();
    assert!(engine.unregister_sound(clip));
    assert!(!engine.unregister_sound(clip));
    assert!(
        engine.play_sound(clip, g, 1.0, 1.0).is_none(),
        "解除後は鳴らない"
    );

    // 破棄したエミッターでは鳴らない。
    let clip = engine.register_clip(&ClipParams::new(buf)).unwrap();
    let em = engine.create_emitter().unwrap();
    assert!(engine.destroy_emitter(em, true));
    assert!(engine.play_sound(clip, em, 1.0, 1.0).is_none());
}

#[test]
fn random_container_plays_a_child() {
    let Ok(mut engine) = SoundEngine::new() else {
        return;
    };
    let b1 = engine.load_from_pcm(&[0.2_f32; 480], 1, 48_000);
    let b2 = engine.load_from_pcm(&[0.1_f32; 480], 1, 48_000);
    let clips: Vec<_> = engine
        .register_clips(&[ClipParams::new(b1), ClipParams::new(b2)])
        .into_iter()
        .map(Option::unwrap)
        .collect();
    let rnd = engine.register_random(&clips).expect("random");
    let g = engine.global_emitter();
    for _ in 0..4 {
        let v = engine.play_sound(rnd, g, 1.0, 1.0).expect("play child");
        assert_eq!(
            ended(&mut engine, v, Duration::from_secs(2)),
            Some(EndReason::Finished)
        );
    }
}
