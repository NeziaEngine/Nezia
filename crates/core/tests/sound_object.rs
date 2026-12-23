//! サウンドオブジェクト (Clip / Random) の結合テスト。
//!
//! 再生コマンドは「どの Clip を鳴らすか」だけを運び、鳴り方はサウンドスレッドが共有の
//! 定義表から読む。ここではループ設定が定義表から効いていること、解除・無効な入力の扱いを確かめる。
//! 実機オーディオデバイスが無い環境では early return で skip する。

use std::thread::sleep;
use std::time::{Duration, Instant};

use nezia::{
    BufferId, ClipEffect, ClipParams, ClipSend, ClipSendTarget, EmitterOverride, EndReason,
    EntityId, MAX_CLIP_EFFECTS, Notification, PlayingId, SendPosition, SoundEngine,
};

fn ended(engine: &mut SoundEngine, id: PlayingId, within: Duration) -> Option<EndReason> {
    let start = Instant::now();
    while start.elapsed() < within {
        let mut r = None;
        engine.poll_notifications(|n| {
            if let Notification::VoiceEnded {
                playing: voice,
                reason,
            } = n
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
    assert!(engine.stop_playing(b, 0.0));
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

    assert!(
        engine.register_random(&[]).is_none(),
        "子のない Container は作れない"
    );

    // 解除した ID は、同じスロットが再利用されても世代で弾かれる。
    assert!(engine.unregister_sound(rnd));
    assert!(engine.play_sound(rnd, g, 1.0, 1.0).is_none());
    let again = engine.register_random(&clips).expect("random again");
    assert_eq!(again.index, rnd.index);
    assert_ne!(again.generation, rnd.generation);
    assert!(engine.play_sound(rnd, g, 1.0, 1.0).is_none());
    assert!(engine.play_sound(again, g, 1.0, 1.0).is_some());
}

/// 全ボイスの終了通知 (`StopAll` を含む) を待つ。
fn wait_all_ended(engine: &mut SoundEngine, mut remaining: usize) {
    let start = Instant::now();
    while remaining > 0 && start.elapsed() < Duration::from_secs(3) {
        engine.poll_notifications(|n| {
            if let Notification::VoiceEnded { .. } = n {
                remaining -= 1;
            }
        });
        sleep(Duration::from_millis(5));
    }
    assert_eq!(remaining, 0, "ボイスが終わらない");
}

#[test]
fn clip_effects_come_from_pool_and_return_on_voice_end() {
    let Ok(mut engine) = SoundEngine::new() else {
        return;
    };
    let buf = engine.load_from_pcm(&[0.2_f32; 480], 1, 48_000);
    let aux = engine.create_bus(1.0).expect("aux bus");
    let mut p = ClipParams::new(buf);
    for _ in 0..MAX_CLIP_EFFECTS {
        assert!(p.add_effect(ClipEffect::Lpf {
            cutoff_hz: 2000.0,
            q: 0.7,
        }));
    }
    assert!(!p.add_effect(ClipEffect::Hpf {
        cutoff_hz: 100.0,
        q: 0.7
    }));
    assert!(p.add_send(ClipSend {
        target: ClipSendTarget::Bus(aux),
        gain: 0.5,
        position: SendPosition::Post,
    }));
    let once = engine.register_clip(&p).expect("clip");
    let looping = engine
        .register_clip(&ClipParams { looping: true, ..p })
        .expect("looping clip");
    let g = engine.global_emitter();

    // 64 ボイス × 4 段 = プール (256) ちょうど。終了で返却されるので何周しても尽きない。
    for _ in 0..3 {
        for _ in 0..64 {
            engine.play_sound(once, g, 1.0, 1.0).expect("play");
        }
        wait_all_ended(&mut engine, 64);
    }
    assert_eq!(engine.dropouts().dropped_clip_effects, 0);

    // 鳴り続けるボイスで 65 個目を出すと、そのボイスのエフェクトは付かない (音は鳴る)。
    for _ in 0..65 {
        engine
            .play_sound(looping, g, 1.0, 1.0)
            .expect("play looping");
    }
    engine.update(); // 積んだ再生をサウンドスレッドへ送る
    let start = Instant::now();
    while engine.dropouts().dropped_clip_effects < MAX_CLIP_EFFECTS as u64
        && start.elapsed() < Duration::from_secs(2)
    {
        sleep(Duration::from_millis(5));
    }
    assert_eq!(
        engine.dropouts().dropped_clip_effects,
        MAX_CLIP_EFFECTS as u64
    );

    // StopAll でも返却される。
    assert!(engine.stop_all());
    wait_all_ended(&mut engine, 65);
    for _ in 0..64 {
        engine.play_sound(once, g, 1.0, 1.0).expect("play");
    }
    wait_all_ended(&mut engine, 64);
    assert_eq!(
        engine.dropouts().dropped_clip_effects,
        MAX_CLIP_EFFECTS as u64
    );
}

#[test]
fn clip_with_send_to_missing_bus_is_rejected() {
    let Ok(mut engine) = SoundEngine::new() else {
        return;
    };
    let buf = engine.load_from_pcm(&[0.2_f32; 480], 1, 48_000);
    let mut p = ClipParams::new(buf);
    assert!(p.add_send(ClipSend {
        target: ClipSendTarget::Bus(EntityId {
            index: 77,
            generation: 0,
        }),
        gain: 1.0,
        position: SendPosition::Post,
    }));
    assert!(engine.register_clip(&p).is_none());
}

#[test]
fn emitter_override_applies_to_later_plays_and_resets_on_reuse() {
    let Ok(mut engine) = SoundEngine::new() else {
        return;
    };
    let buf = engine.load_from_pcm(&[0.2_f32; 480], 1, 48_000); // 10 ms
    let clip = engine.register_clip(&ClipParams::new(buf)).expect("clip");
    let em = engine.create_emitter().expect("emitter");

    // ループしない Clip でも、エミッターの上書きでループする (再生コマンドには載せない)。
    let looping = EmitterOverride {
        looping: Some(true),
        ..Default::default()
    };
    assert!(engine.set_emitter_override(em, &looping));
    let v = engine.play_sound(clip, em, 1.0, 1.0).expect("play");
    assert_eq!(ended(&mut engine, v, Duration::from_millis(150)), None);
    assert!(engine.stop_playing(v, 0.0));
    assert_eq!(
        ended(&mut engine, v, Duration::from_secs(2)),
        Some(EndReason::Stopped)
    );

    // 他のエミッターには効かない。
    let g = engine.global_emitter();
    let v = engine.play_sound(clip, g, 1.0, 1.0).expect("play global");
    assert_eq!(
        ended(&mut engine, v, Duration::from_secs(2)),
        Some(EndReason::Finished)
    );

    // 解除すると Clip の値に戻る。
    assert!(engine.set_emitter_override(em, &EmitterOverride::default()));
    let v = engine.play_sound(clip, em, 1.0, 1.0).expect("play");
    assert_eq!(
        ended(&mut engine, v, Duration::from_secs(2)),
        Some(EndReason::Finished)
    );

    // 破棄したエミッターのスロットが再利用されても、上書きは引き継がれない。
    assert!(engine.set_emitter_override(em, &looping));
    assert!(engine.destroy_emitter(em, true));
    assert!(!engine.set_emitter_override(em, &looping), "破棄後は不可");
    // 解放 (サウンドスレッドの通知 → poll) を待ってから作ると、同じスロットが返る。
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(200) {
        engine.poll_notifications(|_| {});
        sleep(Duration::from_millis(5));
    }
    let reused = engine.create_emitter().expect("emitter");
    assert_eq!(reused.index, em.index, "スロットが再利用される");
    let v = engine.play_sound(clip, reused, 1.0, 1.0).expect("play");
    assert_eq!(
        ended(&mut engine, v, Duration::from_secs(2)),
        Some(EndReason::Finished)
    );

    // 無効な出力バスは拒否する。
    let bad = EmitterOverride {
        output_bus: Some(EntityId {
            index: 77,
            generation: 0,
        }),
        ..Default::default()
    };
    assert!(!engine.set_emitter_override(reused, &bad));
}
