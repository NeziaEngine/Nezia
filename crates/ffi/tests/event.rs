//! FFI の Event / Playing API の結合テスト。
//!
//! - `nezia_sound_play` が Playing を返し、Playing 単位の制御が効く / 終わった Playing は拒否される
//! - `nezia_event_register` / `nezia_event_post` で Event が動き、`USER_NOTIFY` → `EVENT_ENDED` の順に届く
//! - 不正なアクションは登録できない
//!
//! オーディオデバイスがない環境では `nezia_engine_new` が NULL を返すので skip する。

use std::thread::sleep;
use std::time::{Duration, Instant};

use nezia::*;

/// 無音の Clip を登録する。
unsafe fn clip(engine: *mut NeziaEngine, frames: usize, looping: bool) -> NeziaSoundId {
    let pcm = vec![0.0_f32; frames];
    let buf = unsafe { nezia_buffer_load_from_pcm(engine, pcm.as_ptr(), pcm.len(), 1, 48_000) };
    let params = NeziaClipParams {
        buffer: buf,
        volume: 1.0,
        pitch: 1.0,
        looping: u8::from(looping),
        priority: 128,
        has_output_bus: 0,
        spatial: 0,
        output_bus: NeziaEntityId {
            index: u32::MAX,
            generation: 0,
        },
        model: NeziaAttenuationModel::None,
        min_distance: 1.0,
        max_distance: 100.0,
        rolloff: 1.0,
        doppler_level: 1.0,
        curve: NeziaAttenuationCurveId {
            index: u32::MAX,
            generation: 0,
        },
        effect_start: 0,
        send_start: 0,
        effect_count: 0,
        send_count: 0,
        has_cone: 0,
        min_layer: 0,
        cone_inner_angle: 360.0,
        cone_outer_angle: 360.0,
        cone_outer_gain: 1.0,
        cone_outer_lpf: 0.0,
        param_start: 0,
        param_count: 0,
        _pad: [0; 3],
    };
    let mut id = NeziaSoundId {
        index: u32::MAX,
        generation: 0,
    };
    let n = unsafe {
        nezia_sound_register_clips(
            engine,
            &params,
            &mut id,
            1,
            std::ptr::null(),
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            0,
        )
    };
    assert_eq!(n, 1);
    id
}

fn action(kind: u8) -> NeziaEventAction {
    let none = |index| NeziaEventId {
        index,
        generation: 0,
    };
    NeziaEventAction {
        kind,
        scope: NEZIA_ACTION_SCOPE_EMITTER,
        has_sound: 0,
        _pad: 0,
        tag: 0,
        sound: NeziaSoundId {
            index: u32::MAX,
            generation: 0,
        },
        snapshot: NeziaSnapshotId {
            index: u32::MAX,
            generation: 0,
        },
        event: none(u32::MAX),
        delay: 0.0,
        fade: 0.0,
        position: 0.0,
    }
}

/// `pred` が真になるまで通知を取り出す (最大 2 秒)。届いた通知をすべて返す。
unsafe fn poll_until(
    engine: *mut NeziaEngine,
    mut pred: impl FnMut(&[NeziaNotification]) -> bool,
) -> Vec<NeziaNotification> {
    let mut got = Vec::new();
    let mut buf = [NeziaNotification::default(); 64];
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(2) {
        let n = unsafe { nezia_engine_poll_notifications(engine, buf.as_mut_ptr(), 64) };
        got.extend_from_slice(&buf[..n.max(0) as usize]);
        if pred(&got) {
            break;
        }
        sleep(Duration::from_millis(5));
    }
    got
}

fn position(got: &[NeziaNotification], kind: u8, p: NeziaPlayingId) -> Option<usize> {
    got.iter()
        .position(|n| n.kind == kind && n.a == p.index && n.b == p.generation)
}

#[test]
fn sound_play_returns_playing_and_controls_it() {
    let engine = nezia_engine_new();
    if engine.is_null() {
        return;
    }
    unsafe {
        let c = clip(engine, 48_000, true);
        let g = nezia_engine_global_emitter(engine);
        let p = nezia_sound_play(engine, c, g, 0, 1.0, 1.0);
        assert_ne!(p.index, u32::MAX);
        assert_eq!(nezia_playing_is_alive(engine, p), 1);
        assert_eq!(nezia_playing_set_volume(engine, p, 0.5), NeziaResult::Ok);
        assert_eq!(nezia_playing_set_pitch(engine, p, 1.2), NeziaResult::Ok);
        assert_eq!(nezia_playing_pause(engine, p), NeziaResult::Ok);
        assert_eq!(nezia_playing_resume(engine, p), NeziaResult::Ok);

        assert_eq!(nezia_playing_stop(engine, p, 0.0), NeziaResult::Ok);
        let got = poll_until(engine, |g| {
            position(g, NEZIA_NOTIFICATION_EVENT_ENDED, p).is_some()
        });
        let v = position(&got, NEZIA_NOTIFICATION_VOICE_ENDED, p).expect("VOICE_ENDED");
        assert_eq!(got[v].reason, 1, "停止");
        assert!(v < position(&got, NEZIA_NOTIFICATION_EVENT_ENDED, p).unwrap());

        // 終わった Playing は拒否される。
        assert_eq!(nezia_playing_is_alive(engine, p), 0);
        assert_eq!(
            nezia_playing_set_volume(engine, p, 1.0),
            NeziaResult::InvalidHandle
        );
        nezia_engine_free(engine);
    }
}

#[test]
fn event_post_delivers_notify_then_event_ended() {
    let engine = nezia_engine_new();
    if engine.is_null() {
        return;
    }
    unsafe {
        let c = clip(engine, 480, false);
        let mut play = action(NEZIA_EVENT_ACTION_PLAY);
        play.sound = c;
        let mut notify = action(NEZIA_EVENT_ACTION_NOTIFY);
        notify.tag = 42;
        notify.delay = 0.05;
        let actions = [play, notify];
        let ev = nezia_event_register(engine, actions.as_ptr(), actions.len());
        assert_ne!(ev.index, u32::MAX);

        let g = nezia_engine_global_emitter(engine);
        let p = nezia_event_post(engine, ev, g);
        assert_ne!(p.index, u32::MAX);
        let got = poll_until(engine, |g| {
            position(g, NEZIA_NOTIFICATION_EVENT_ENDED, p).is_some()
        });
        let n = position(&got, NEZIA_NOTIFICATION_USER_NOTIFY, p).expect("USER_NOTIFY");
        assert_eq!(got[n].c, 42);
        assert!(n < position(&got, NEZIA_NOTIFICATION_EVENT_ENDED, p).unwrap());

        assert_eq!(nezia_event_unregister(engine, ev), NeziaResult::Ok);
        assert_eq!(
            nezia_event_unregister(engine, ev),
            NeziaResult::InvalidHandle
        );
        nezia_engine_free(engine);
    }
}

#[test]
fn invalid_actions_are_rejected() {
    let engine = nezia_engine_new();
    if engine.is_null() {
        return;
    }
    unsafe {
        let bad_kind = [action(99)];
        assert_eq!(
            nezia_event_register(engine, bad_kind.as_ptr(), 1).index,
            u32::MAX
        );
        let mut bad_scope = action(NEZIA_EVENT_ACTION_STOP);
        bad_scope.scope = 7;
        assert_eq!(nezia_event_register(engine, &bad_scope, 1).index, u32::MAX);
        let mut bad_delay = action(NEZIA_EVENT_ACTION_NOTIFY);
        bad_delay.delay = -1.0;
        assert_eq!(nezia_event_register(engine, &bad_delay, 1).index, u32::MAX);
        // 空の Event は登録できる (呼ぶとすぐ終わる)。
        assert_ne!(
            nezia_event_register(engine, std::ptr::null(), 0).index,
            u32::MAX
        );
        nezia_engine_free(engine);
    }
}

#[test]
fn emitter_stop_and_pause() {
    let engine = nezia_engine_new();
    if engine.is_null() {
        return;
    }
    unsafe {
        let c = clip(engine, 48_000, true);
        let e = nezia_emitter_create(engine);
        let p = nezia_sound_play(engine, c, e, 0, 1.0, 1.0);
        assert_ne!(p.index, u32::MAX);
        assert_eq!(nezia_emitter_pause(engine, e), NeziaResult::Ok);
        assert_eq!(nezia_emitter_resume(engine, e), NeziaResult::Ok);
        assert_eq!(nezia_emitter_stop(engine, e, 0.0), NeziaResult::Ok);
        let got = poll_until(engine, |g| {
            position(g, NEZIA_NOTIFICATION_EVENT_ENDED, p).is_some()
        });
        assert!(position(&got, NEZIA_NOTIFICATION_EVENT_ENDED, p).is_some());

        assert_eq!(nezia_emitter_destroy(engine, e, 1), NeziaResult::Ok);
        assert_eq!(
            nezia_emitter_stop(engine, e, 0.0),
            NeziaResult::InvalidHandle,
            "破棄したエミッター"
        );
        nezia_engine_free(engine);
    }
}

#[test]
fn async_update_mode_runs_without_update_calls() {
    let mut cfg = std::mem::MaybeUninit::<NeziaEngineConfig>::uninit();
    unsafe {
        assert_eq!(
            nezia_engine_config_default(cfg.as_mut_ptr()),
            NeziaResult::Ok
        );
        let mut cfg = cfg.assume_init();
        assert_eq!(cfg.update_mode, NEZIA_UPDATE_MODE_SYNC, "既定は同期");
        cfg.update_mode = NEZIA_UPDATE_MODE_ASYNC;
        let engine = nezia_engine_new_with_config(&cfg);
        if engine.is_null() {
            return;
        }
        let c = clip(engine, 960, false);
        let g = nezia_engine_global_emitter(engine);
        let p = nezia_sound_play(engine, c, g, 0, 1.0, 1.0);
        assert_eq!(nezia_engine_update(engine), NeziaResult::Ok);
        // 制御スレッドが送り、終わりを処理する。poll は処理済みの通知を受け取るだけ。
        let got = poll_until(engine, |g| {
            position(g, NEZIA_NOTIFICATION_EVENT_ENDED, p).is_some()
        });
        let v = position(&got, NEZIA_NOTIFICATION_VOICE_ENDED, p).expect("VOICE_ENDED");
        assert_eq!(got[v].reason, 0, "自然終了");
        nezia_engine_free(engine);
    }
}

#[test]
fn notification_subscription_and_event_started() {
    let engine = nezia_engine_new();
    if engine.is_null() {
        return;
    }
    unsafe {
        // 常に届く種類は外せない。未知の種類は拒否する。
        assert_eq!(
            nezia_engine_set_notification_enabled(engine, NEZIA_NOTIFICATION_EVENT_ENDED, false),
            NeziaResult::InvalidArgument
        );
        assert_eq!(
            nezia_engine_set_notification_enabled(engine, 200, true),
            NeziaResult::InvalidArgument
        );

        let c = clip(engine, 480, false);
        let g = nezia_engine_global_emitter(engine);
        let p = nezia_sound_play(engine, c, g, 0, 1.0, 1.0);
        let got = poll_until(engine, |g| {
            position(g, NEZIA_NOTIFICATION_EVENT_ENDED, p).is_some()
        });
        let s = position(&got, NEZIA_NOTIFICATION_EVENT_STARTED, p).expect("EVENT_STARTED");
        assert!(s < position(&got, NEZIA_NOTIFICATION_EVENT_ENDED, p).unwrap());

        assert_eq!(
            nezia_engine_set_notification_enabled(engine, NEZIA_NOTIFICATION_EVENT_STARTED, false),
            NeziaResult::Ok
        );
        let p = nezia_sound_play(engine, c, g, 0, 1.0, 1.0);
        let got = poll_until(engine, |g| {
            position(g, NEZIA_NOTIFICATION_EVENT_ENDED, p).is_some()
        });
        assert!(position(&got, NEZIA_NOTIFICATION_EVENT_STARTED, p).is_none());
        nezia_engine_free(engine);
    }
}

#[test]
fn names_register_and_post() {
    let engine = nezia_engine_new();
    if engine.is_null() {
        return;
    }
    unsafe {
        let c = clip(engine, 480, false);
        let entry = NeziaNameEntry {
            name: 0x1234,
            kind: NEZIA_NAMED_SOUND,
            index: c.index,
            generation: c.generation,
        };
        let mut failed = 0;
        let null = std::ptr::null_mut();
        assert_eq!(
            nezia_names_register(engine, &entry, 1, null),
            NeziaResult::Ok
        );
        assert_eq!(
            nezia_names_register(engine, &entry, 1, &mut failed),
            NeziaResult::InvalidArgument
        );
        assert_eq!(failed, 0x1234);
        // サウンドのハンドルは Event としては無効。
        let wrong = NeziaNameEntry {
            name: 0x5678,
            kind: NEZIA_NAMED_EVENT,
            ..entry
        };
        assert_eq!(
            nezia_names_register(engine, &wrong, 1, &mut failed),
            NeziaResult::InvalidHandle
        );
        assert_eq!(failed, 0x5678);

        let g = nezia_engine_global_emitter(engine);
        let ok = nezia_event_post_by_name(engine, 0x1234, g);
        let unknown = nezia_event_post_by_name(engine, 0x9999, g);
        let got = poll_until(engine, |g| {
            [ok, unknown]
                .iter()
                .all(|&p| position(g, NEZIA_NOTIFICATION_EVENT_ENDED, p).is_some())
        });
        assert!(position(&got, NEZIA_NOTIFICATION_VOICE_ENDED, ok).is_some());
        assert!(position(&got, NEZIA_NOTIFICATION_EVENT_FAILED, ok).is_none());
        let f = position(&got, NEZIA_NOTIFICATION_EVENT_FAILED, unknown).expect("EVENT_FAILED");
        assert_eq!(got[f].reason, 1);
        nezia_engine_free(engine);
    }
}

#[test]
fn switch_and_sequence_containers() {
    let engine = nezia_engine_new();
    if engine.is_null() {
        return;
    }
    unsafe {
        assert_eq!(
            nezia_engine_set_notification_enabled(
                engine,
                NEZIA_NOTIFICATION_CONTAINER_PICKED,
                true
            ),
            NeziaResult::Ok
        );
        let (a, b) = (clip(engine, 480, false), clip(engine, 480, false));
        let group = nezia_switch_group_register(engine, 0);
        assert_ne!(group.index, u32::MAX);
        let case = NeziaSwitchCase {
            sound: a,
            value: 5,
            _pad: 0,
        };
        let sw = nezia_sound_register_switch(engine, group, &case, 1, b, 1);
        assert_ne!(sw.index, u32::MAX);
        let none = nezia_sound_register_switch(engine, group, std::ptr::null(), 0, b, 0);
        assert_eq!(none.index, u32::MAX, "子が 1 つも無い");

        let seq = nezia_sound_register_sequence_step(engine, [a, b].as_ptr(), 2);
        let g = nezia_engine_global_emitter(engine);
        let e = nezia_emitter_create(engine);
        let play = |s, e| nezia_sound_play(engine, s, e, 0, 1.0, 1.0);
        assert_eq!(
            nezia_emitter_set_switch(engine, e, group, 5),
            NeziaResult::Ok
        );
        let mut p = vec![(play(sw, g), 1), (play(sw, e), 0)];
        assert_eq!(
            nezia_emitter_clear_switch(engine, e, group),
            NeziaResult::Ok
        );
        p.push((play(sw, e), 1));
        assert_eq!(nezia_switch_set(engine, group, 5), NeziaResult::Ok);
        p.push((play(sw, e), 0));
        p.push((play(seq, g), 0));
        p.push((play(seq, g), 1));
        let got = poll_until(engine, |got| {
            p.iter()
                .all(|&(p, _)| position(got, NEZIA_NOTIFICATION_EVENT_ENDED, p).is_some())
        });
        for (i, &(p, want)) in p.iter().enumerate() {
            let at = position(&got, NEZIA_NOTIFICATION_CONTAINER_PICKED, p).expect("picked");
            assert_eq!(got[at].c, want, "{i}");
        }
        assert_eq!(
            nezia_switch_group_unregister(engine, group),
            NeziaResult::Ok
        );
        assert_eq!(
            nezia_switch_set(engine, group, 1),
            NeziaResult::InvalidHandle
        );
        nezia_engine_free(engine);
    }
}

/// Sequence (Continuous): 子を続けて鳴らし、ゲーム側にはボイス 1 つとして見える。
#[test]
fn sequence_continuous_ends_once() {
    let engine = nezia_engine_new();
    if engine.is_null() {
        return;
    }
    unsafe {
        let (a, b) = (clip(engine, 480, false), clip(engine, 480, false));
        let mut params = NeziaSequenceParams {
            join_seconds: 0.002,
            join: NEZIA_SEQUENCE_JOIN_CROSSFADE,
            looping: 0,
            _pad: [0; 2],
        };
        let register = |p: *const NeziaSequenceParams, n| {
            nezia_sound_register_sequence_continuous(engine, [a, b].as_ptr(), n, p)
        };
        let seq = register(&params, 2);
        assert_ne!(seq.index, u32::MAX);
        assert_eq!(register(std::ptr::null(), 2).index, u32::MAX);
        assert_eq!(register(&params, 0).index, u32::MAX);
        params.join = 9;
        assert_eq!(register(&params, 2).index, u32::MAX, "知らないつなぎ方");

        let g = nezia_engine_global_emitter(engine);
        let p = nezia_sound_play(engine, seq, g, 0, 1.0, 1.0);
        let got = poll_until(engine, |got| {
            position(got, NEZIA_NOTIFICATION_EVENT_ENDED, p).is_some()
        });
        let ends = got
            .iter()
            .filter(|n| n.kind == NEZIA_NOTIFICATION_VOICE_ENDED)
            .count();
        assert_eq!(ends, 1);
        nezia_engine_free(engine);
    }
}
