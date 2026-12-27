//! Event 層 (Event / Playing / 時刻付きアクション) の結合テスト。
//!
//! 実際に音を鳴らし、アクションの効き目・遅延・通知の順番 (原因 → `EventEnded`) を確かめる。
//! 実機オーディオデバイスが無い環境では early return で skip する。

use std::thread::sleep;
use std::time::{Duration, Instant};

use nezia::{
    ActionScope, ClipParams, EmitterId, EndReason, EventAction, EventId, Notification, PlayingId,
    SoundEngine, SoundId,
};

/// 届いた通知と、`start` (`dsp_now`) からの経過時間。
///
/// 時刻は DSP クロックで測る。出力バッファを埋めるための先読みで、壁時計では遅延より早く届きうる。
/// クロックはコールバックの最後に進むので、最大 1 ブロックぶん手前に見える (判定には 20 ms の余裕を持たせる)。
type Log = Vec<(Duration, Notification)>;

/// DSP クロックの現在時刻。
fn dsp_now(engine: &SoundEngine) -> Duration {
    Duration::from_secs_f64(engine.dsp_time_seconds())
}

/// `done` が満たされるまで (最大 `timeout`) poll を回す。
fn collect(
    engine: &mut SoundEngine,
    start: Duration,
    timeout: Duration,
    mut done: impl FnMut(&Log) -> bool,
) -> Log {
    let mut log = Log::new();
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let from = log.len();
        engine.poll_notifications(|n| log.push((Duration::ZERO, n)));
        let at = dsp_now(engine).saturating_sub(start);
        log[from..].iter_mut().for_each(|entry| entry.0 = at);
        if done(&log) {
            break;
        }
        sleep(Duration::from_millis(5));
    }
    log
}

fn ended(log: &Log, p: PlayingId) -> Option<usize> {
    log.iter()
        .position(|(_, n)| *n == Notification::EventEnded { playing: p })
}

fn user_tags(log: &Log) -> Vec<(Duration, u32)> {
    log.iter()
        .filter_map(|(t, n)| match *n {
            Notification::UserNotify { tag, .. } => Some((*t, tag)),
            _ => None,
        })
        .collect()
}

fn voice_end_reasons(log: &Log) -> Vec<EndReason> {
    log.iter()
        .filter_map(|(_, n)| match *n {
            Notification::VoiceEnded { reason, .. } => Some(reason),
            _ => None,
        })
        .collect()
}

struct Fixture {
    engine: SoundEngine,
    /// 20 ms の音。
    short: SoundId,
    /// 1 秒のループ。
    looping: SoundId,
    /// 1 秒のループ (別のサウンド)。
    looping_b: SoundId,
}

fn fixture() -> Option<Fixture> {
    let mut engine = SoundEngine::new().ok()?;
    let short_buf = engine.load_from_pcm(&[0.05_f32; 960], 1, 48_000);
    let long_buf = engine.load_from_pcm(&vec![0.05_f32; 48_000], 1, 48_000);
    let short = engine.register_clip(&ClipParams::new(short_buf))?;
    let looping = engine.register_clip(&ClipParams {
        looping: true,
        ..ClipParams::new(long_buf)
    })?;
    let looping_b = engine.register_clip(&ClipParams {
        looping: true,
        ..ClipParams::new(long_buf)
    })?;
    Some(Fixture {
        engine,
        short,
        looping,
        looping_b,
    })
}

fn post(engine: &mut SoundEngine, e: EventId, em: EmitterId) -> PlayingId {
    engine.post_event(e, em).expect("post_event")
}

#[test]
fn play_event_ends_after_its_voice() {
    let Some(mut f) = fixture() else { return };
    let e = f
        .engine
        .register_event(&[EventAction::Play {
            sound: f.short,
            delay: 0.0,
        }])
        .unwrap();
    let g = f.engine.global_emitter();
    let p = post(&mut f.engine, e, g);
    assert!(f.engine.is_playing_alive(p));
    let log = collect(&mut f.engine, Duration::ZERO, Duration::from_secs(2), |l| {
        ended(l, p).is_some()
    });
    let end = ended(&log, p).expect("EventEnded");
    let voice = log
        .iter()
        .position(|(_, n)| matches!(n, Notification::VoiceEnded { .. }))
        .expect("VoiceEnded");
    assert!(voice < end, "原因 (ボイスの終了) が先に届く");
    assert_eq!(voice_end_reasons(&log), vec![EndReason::Finished]);
    assert!(!f.engine.is_playing_alive(p));
}

#[test]
fn notify_immediate_and_delayed_arrive_before_event_ended() {
    let Some(mut f) = fixture() else { return };
    let e = f
        .engine
        .register_event(&[
            EventAction::Notify { tag: 1, delay: 0.0 },
            EventAction::Notify {
                tag: 2,
                delay: 0.15,
            },
        ])
        .unwrap();
    let g = f.engine.global_emitter();
    let start = dsp_now(&f.engine);
    let p = post(&mut f.engine, e, g);
    let log = collect(&mut f.engine, start, Duration::from_secs(2), |l| {
        ended(l, p).is_some()
    });
    let tags = user_tags(&log);
    assert_eq!(tags.iter().map(|t| t.1).collect::<Vec<_>>(), vec![1, 2]);
    assert!(
        tags[1].0 >= Duration::from_millis(130),
        "遅延 0.15 秒より早く届いた: {:?}",
        tags[1].0
    );
    let last_notify = log
        .iter()
        .rposition(|(_, n)| matches!(n, Notification::UserNotify { .. }))
        .unwrap();
    assert!(last_notify < ended(&log, p).expect("EventEnded"));
}

#[test]
fn delayed_play_waits_and_nested_delays_add_up() {
    let Some(mut f) = fixture() else { return };
    let child = f
        .engine
        .register_event(&[EventAction::Notify { tag: 7, delay: 0.1 }])
        .unwrap();
    let parent = f
        .engine
        .register_event(&[
            EventAction::Play {
                sound: f.short,
                delay: 0.2,
            },
            EventAction::PostEvent {
                event: child,
                delay: 0.1,
            },
        ])
        .unwrap();
    let g = f.engine.global_emitter();
    let start = dsp_now(&f.engine);
    let p = post(&mut f.engine, parent, g);
    let log = collect(&mut f.engine, start, Duration::from_secs(2), |l| {
        ended(l, p).is_some()
    });
    let voice_end = log
        .iter()
        .find(|(_, n)| matches!(n, Notification::VoiceEnded { .. }))
        .expect("VoiceEnded")
        .0;
    assert!(
        voice_end >= Duration::from_millis(200),
        "0.2 秒遅れて鳴り始め 20 ms 鳴る: {voice_end:?}"
    );
    let tags = user_tags(&log);
    assert_eq!(tags.len(), 1);
    assert!(
        tags[0].0 >= Duration::from_millis(180),
        "遅延は足し合わさる"
    );
    assert!(ended(&log, p).is_some());
}

#[test]
fn delayed_stop_targets_only_the_named_sound_on_the_emitter() {
    let Some(mut f) = fixture() else { return };
    let play_a = f
        .engine
        .register_event(&[EventAction::Play {
            sound: f.looping,
            delay: 0.0,
        }])
        .unwrap();
    let play_b = f
        .engine
        .register_event(&[EventAction::Play {
            sound: f.looping_b,
            delay: 0.0,
        }])
        .unwrap();
    let stop_a = f
        .engine
        .register_event(&[EventAction::Stop {
            sound: Some(f.looping),
            scope: ActionScope::Emitter,
            fade: 0.0,
            delay: 0.1,
        }])
        .unwrap();
    let em = f.engine.create_emitter().unwrap();
    let other = f.engine.create_emitter().unwrap();
    let pa = post(&mut f.engine, play_a, em);
    let pb = post(&mut f.engine, play_b, em);
    let pa_other = post(&mut f.engine, play_a, other);
    let start = dsp_now(&f.engine);
    let ps = post(&mut f.engine, stop_a, em);

    let log = collect(&mut f.engine, start, Duration::from_secs(2), |l| {
        ended(l, pa).is_some() && ended(l, ps).is_some()
    });
    assert!(ended(&log, pa).is_some(), "em の A は止まる");
    assert!(ended(&log, pb).is_none(), "em の B は止まらない");
    assert!(
        ended(&log, pa_other).is_none(),
        "別エミッターの A は止まらない"
    );
    let stop_at = log
        .iter()
        .find(|(_, n)| matches!(n, Notification::VoiceEnded { .. }))
        .unwrap()
        .0;
    assert!(
        stop_at >= Duration::from_millis(80),
        "遅延 0.1 秒: {stop_at:?}"
    );
    assert_eq!(voice_end_reasons(&log), vec![EndReason::Stopped]);

    // 全体の Stop は残りすべてを止める。
    let stop_all = f
        .engine
        .register_event(&[EventAction::Stop {
            sound: None,
            scope: ActionScope::Global,
            fade: 0.0,
            delay: 0.0,
        }])
        .unwrap();
    let g = f.engine.global_emitter();
    let _ = post(&mut f.engine, stop_all, g);
    let log = collect(&mut f.engine, Duration::ZERO, Duration::from_secs(2), |l| {
        ended(l, pb).is_some() && ended(l, pa_other).is_some()
    });
    assert!(ended(&log, pb).is_some() && ended(&log, pa_other).is_some());
}

#[test]
fn stop_with_fade_takes_the_fade_time() {
    let Some(mut f) = fixture() else { return };
    let play = f
        .engine
        .register_event(&[EventAction::Play {
            sound: f.looping,
            delay: 0.0,
        }])
        .unwrap();
    let stop = f
        .engine
        .register_event(&[EventAction::Stop {
            sound: None,
            scope: ActionScope::Emitter,
            fade: 0.3,
            delay: 0.0,
        }])
        .unwrap();
    let em = f.engine.create_emitter().unwrap();
    let p = post(&mut f.engine, play, em);
    sleep(Duration::from_millis(50));
    let start = dsp_now(&f.engine);
    let _ = post(&mut f.engine, stop, em);
    let log = collect(&mut f.engine, start, Duration::from_secs(2), |l| {
        ended(l, p).is_some()
    });
    let t = log
        .iter()
        .find(|(_, n)| matches!(n, Notification::VoiceEnded { .. }))
        .expect("VoiceEnded")
        .0;
    assert!(t >= Duration::from_millis(250), "フェード 0.3 秒: {t:?}");
    assert!(
        t < Duration::from_millis(900),
        "フェードの後に止まる: {t:?}"
    );
}

#[test]
fn stop_playing_cancels_pending_actions() {
    let Some(mut f) = fixture() else { return };
    let e = f
        .engine
        .register_event(&[
            EventAction::Play {
                sound: f.looping,
                delay: 0.0,
            },
            EventAction::Play {
                sound: f.short,
                delay: 0.4,
            },
            EventAction::Notify { tag: 9, delay: 0.4 },
        ])
        .unwrap();
    let g = f.engine.global_emitter();
    let p = post(&mut f.engine, e, g);
    sleep(Duration::from_millis(50));
    assert!(f.engine.stop_playing(p, 0.0));
    let log = collect(&mut f.engine, Duration::ZERO, Duration::from_secs(2), |l| {
        ended(l, p).is_some()
    });
    assert!(ended(&log, p).is_some());
    assert!(user_tags(&log).is_empty(), "捨てた Notify は届かない");
    assert_eq!(
        voice_end_reasons(&log),
        vec![EndReason::Stopped, EndReason::Stopped],
        "予約中の Play も鳴らずに止まる"
    );
    // 終わった Playing はもう止められない。
    assert!(!f.engine.stop_playing(p, 0.0));
}

#[test]
fn pause_and_resume_hold_the_voice() {
    let Some(mut f) = fixture() else { return };
    let play = f
        .engine
        .register_event(&[
            EventAction::Play {
                sound: f.short,
                delay: 0.0,
            },
            EventAction::Pause {
                sound: None,
                scope: ActionScope::Emitter,
                delay: 0.0,
            },
        ])
        .unwrap();
    let resume = f
        .engine
        .register_event(&[EventAction::Resume {
            sound: Some(f.short),
            scope: ActionScope::Emitter,
            delay: 0.0,
        }])
        .unwrap();
    let em = f.engine.create_emitter().unwrap();
    let p = post(&mut f.engine, play, em);
    // 20 ms の音でも、一時停止中は終わらない。
    let log = collect(
        &mut f.engine,
        Duration::ZERO,
        Duration::from_millis(200),
        |_| false,
    );
    assert!(voice_end_reasons(&log).is_empty(), "一時停止中に終わった");
    let _ = post(&mut f.engine, resume, em);
    let log = collect(&mut f.engine, Duration::ZERO, Duration::from_secs(2), |l| {
        ended(l, p).is_some()
    });
    assert_eq!(voice_end_reasons(&log), vec![EndReason::Finished]);
}

#[test]
fn invalid_posts_and_registrations_are_rejected() {
    let Some(mut f) = fixture() else { return };
    let e = f
        .engine
        .register_event(&[EventAction::Play {
            sound: f.short,
            delay: 0.0,
        }])
        .unwrap();
    let em = f.engine.create_emitter().unwrap();
    assert!(f.engine.destroy_emitter(em, true));
    assert!(f.engine.post_event(e, em).is_none(), "破棄したエミッター");

    assert!(f.engine.unregister_event(e));
    let g = f.engine.global_emitter();
    assert!(f.engine.post_event(e, g).is_none(), "解除した Event");

    assert!(f.engine.unregister_sound(f.short));
    assert!(
        f.engine
            .register_event(&[EventAction::Play {
                sound: f.short,
                delay: 0.0
            }])
            .is_none(),
        "解除したサウンドを参照する Event は登録できない"
    );
}

#[test]
fn destroying_the_emitter_drops_its_pending_actions() {
    let Some(mut f) = fixture() else { return };
    let e = f
        .engine
        .register_event(&[EventAction::Notify { tag: 3, delay: 0.2 }])
        .unwrap();
    let em = f.engine.create_emitter().unwrap();
    let p = post(&mut f.engine, e, em);
    assert!(f.engine.destroy_emitter(em, false));
    let log = collect(&mut f.engine, Duration::ZERO, Duration::from_secs(2), |l| {
        ended(l, p).is_some()
    });
    assert!(ended(&log, p).is_some());
    assert!(
        user_tags(&log).is_empty(),
        "破棄したエミッターのアクションは実行しない"
    );
}

#[test]
fn playing_controls_reach_every_voice_of_the_playing() {
    let Some(mut f) = fixture() else { return };
    // ボイスが 2 つの Playing (別々のサウンド)。
    let two = f
        .engine
        .register_event(&[
            EventAction::Play {
                sound: f.short,
                delay: 0.0,
            },
            EventAction::Play {
                sound: f.looping,
                delay: 0.0,
            },
        ])
        .unwrap();
    let g = f.engine.global_emitter();
    let p = post(&mut f.engine, two, g);
    // 一時停止はどちらのボイスにも効く: 20 ms の音も終わらない。
    assert!(f.engine.pause_playing(p));
    let log = collect(
        &mut f.engine,
        Duration::ZERO,
        Duration::from_millis(200),
        |_| false,
    );
    assert!(voice_end_reasons(&log).is_empty(), "一時停止中に終わった");
    assert!(f.engine.set_playing_volume(p, 0.5));
    assert!(f.engine.resume_playing(p));

    // 停止もどちらのボイスにも効き、Playing が終わる。
    sleep(Duration::from_millis(100));
    assert!(f.engine.stop_playing(p, 0.0));
    let log = collect(&mut f.engine, Duration::ZERO, Duration::from_secs(2), |l| {
        ended(l, p).is_some()
    });
    let mut reasons = voice_end_reasons(&log);
    reasons.sort_by_key(|r| *r as u8);
    assert_eq!(reasons, vec![EndReason::Finished, EndReason::Stopped]);
    assert!(log.iter().all(|(_, n)| match *n {
        Notification::VoiceEnded { playing, .. } => playing == p,
        _ => true,
    }));

    // 終わった Playing への操作は何もしない。
    assert!(!f.engine.set_playing_volume(p, 1.0));
    assert!(!f.engine.pause_playing(p));
    assert!(!f.engine.stop_playing(p, 0.0));
}

#[test]
fn play_sound_fails_cleanly_at_the_playing_limit() {
    let config = nezia::EngineConfig {
        max_playing: 2,
        ..nezia::EngineConfig::default()
    };
    let Ok(mut engine) = SoundEngine::with_config(config) else {
        return;
    };
    let buf = engine.load_from_pcm(&vec![0.0_f32; 48_000], 1, 48_000);
    let clip = engine
        .register_clip(&ClipParams {
            looping: true,
            ..ClipParams::new(buf)
        })
        .unwrap();
    let g = engine.global_emitter();
    let a = engine.play_sound(clip, g, 1.0, 1.0).expect("1");
    let b = engine.play_sound(clip, g, 1.0, 1.0).expect("2");
    let before = engine.dropouts().dropped_play_calls;
    assert!(engine.play_sound(clip, g, 1.0, 1.0).is_none(), "上限");
    assert_eq!(engine.dropouts().dropped_play_calls, before + 1);

    // 発音に失敗した再生は Playing を残さない (無効なサウンドでも上限を食わない)。
    // 解除前に再生を解決して送り (`update()`)、サウンドスレッドに届くまで待つ
    // (解決の前・届く前に解除すると発音失敗になる)。
    engine.update();
    sleep(Duration::from_millis(50));
    assert!(engine.unregister_sound(clip));
    assert!(engine.stop_playing(a, 0.0));
    let log = collect(&mut engine, Duration::ZERO, Duration::from_secs(2), |l| {
        ended(l, a).is_some()
    });
    assert!(ended(&log, a).is_some());
    assert!(engine.play_sound(clip, g, 1.0, 1.0).is_none(), "解除済み");
    let buf2 = engine.load_from_pcm(&[0.0_f32; 480], 1, 48_000);
    let short = engine.register_clip(&ClipParams::new(buf2)).unwrap();
    assert!(
        engine.play_sound(short, g, 1.0, 1.0).is_some(),
        "失敗した再生がスロットを残していない"
    );
    assert!(engine.stop_playing(b, 0.0));
}

#[test]
fn effects_attach_to_a_live_playing_only() {
    let Some(mut f) = fixture() else { return };
    let g = f.engine.global_emitter();
    let p = f.engine.play_sound(f.looping, g, 1.0, 1.0).unwrap();
    let eff = f.engine.add_effect(
        nezia::EffectTarget::Playing(p),
        nezia::EffectKind::Lpf,
        nezia::EffectPosition::Pre,
    );
    assert!(eff.is_some(), "鳴っている Playing には付く");
    assert!(f.engine.stop_playing(p, 0.0));
    let _ = collect(&mut f.engine, Duration::ZERO, Duration::from_secs(2), |l| {
        ended(l, p).is_some()
    });
    let late = f.engine.add_effect(
        nezia::EffectTarget::Playing(p),
        nezia::EffectKind::Lpf,
        nezia::EffectPosition::Pre,
    );
    assert!(late.is_none(), "終わった Playing には付かない");
}
