//! フレーム単位コマンドバッファと制御側の解決 (`update()`) の結合テスト
//! (`docs/design/core/threading.md`)。
//!
//! ゲーム側の API は要求を積むだけで、`update()` (または `poll_notifications()`) が積まれた順に
//! 解決してサウンドスレッドへ送る。
//! 実機オーディオデバイスが無い環境では early return で skip する。

use std::thread::sleep;
use std::time::{Duration, Instant};

use nezia::{ClipParams, EngineConfig, Notification, PlayingId, SoundEngine, SoundId};

struct Fixture {
    engine: SoundEngine,
    /// 1 秒のループ。
    looping: SoundId,
}

fn fixture_with(config: EngineConfig) -> Option<Fixture> {
    let mut engine = SoundEngine::with_config(config).ok()?;
    let buf = engine.load_from_pcm(&vec![0.02_f32; 48_000], 1, 48_000);
    let looping = engine.register_clip(&ClipParams {
        looping: true,
        ..ClipParams::new(buf)
    })?;
    Some(Fixture { engine, looping })
}

fn fixture() -> Option<Fixture> {
    fixture_with(EngineConfig::default())
}

/// `cond` が真になるまで poll する (最大 `within`)。届いた通知を返す。
fn poll_until(
    engine: &mut SoundEngine,
    within: Duration,
    mut cond: impl FnMut(&SoundEngine, &[Notification]) -> bool,
) -> Vec<Notification> {
    let mut got = Vec::new();
    let start = Instant::now();
    while start.elapsed() < within {
        engine.poll_notifications(|n| got.push(n));
        if cond(engine, &got) {
            break;
        }
        sleep(Duration::from_millis(5));
    }
    got
}

fn ended(got: &[Notification], p: PlayingId) -> bool {
    got.contains(&Notification::EventEnded { playing: p })
}

fn voice_ended(got: &[Notification], p: PlayingId) -> bool {
    got.iter()
        .any(|n| matches!(*n, Notification::VoiceEnded { playing, .. } if playing == p))
}

#[test]
fn nothing_is_sent_until_update() {
    let Some(mut f) = fixture() else { return };
    let g = f.engine.global_emitter();
    let p = f.engine.play_sound(f.looping, g, 1.0, 1.0).unwrap();
    assert_eq!(f.engine.pending_requests(), 1);
    sleep(Duration::from_millis(50));
    assert!(
        f.engine.is_playing_alive(p),
        "Playing は呼んだ時点で発行済み"
    );
    assert_eq!(f.engine.playing_position(p), None, "まだ送っていない");

    f.engine.update();
    assert_eq!(f.engine.pending_requests(), 0);
    poll_until(&mut f.engine, Duration::from_secs(1), |e, _| {
        e.playing_position(p).is_some_and(|pos| pos > 0.0)
    });
    assert!(f.engine.playing_position(p).is_some_and(|pos| pos > 0.0));
    assert!(f.engine.stop_playing(p, 0.0));
}

#[test]
fn playing_ops_in_the_same_frame_apply_after_the_voice_exists() {
    let Some(mut f) = fixture() else { return };
    let g = f.engine.global_emitter();
    let p = f.engine.play_sound(f.looping, g, 1.0, 1.0).unwrap();
    // ボイスはまだ無いが、操作は積まれて update でボイスに当たる。
    assert!(f.engine.seek_playing(p, 24_000.0));
    assert!(f.engine.set_playing_volume(p, 0.5));
    poll_until(&mut f.engine, Duration::from_secs(1), |e, _| {
        e.playing_position(p).is_some()
    });
    let pos = f.engine.playing_position(p).expect("鳴っている");
    assert!(pos >= 24_000.0, "seek が効いている: {pos}");
    assert!(f.engine.stop_playing(p, 0.0));
}

#[test]
fn a_full_ring_defers_instead_of_dropping() {
    let config = EngineConfig {
        max_sources: 512,
        max_physical_voices: 32,
        ..EngineConfig::default()
    };
    let Some(mut f) = fixture_with(config) else {
        return;
    };
    let g = f.engine.global_emitter();
    let before = f.engine.dropouts();
    // 1 フレームでリングの容量 (128) を超える再生を積む。
    let ids: Vec<PlayingId> = (0..300)
        .map(|_| f.engine.play_sound(f.looping, g, 1.0, 1.0).unwrap())
        .collect();
    let got = poll_until(&mut f.engine, Duration::from_secs(2), |e, _| {
        ids.iter().all(|&p| e.playing_position(p).is_some())
    });
    assert!(
        ids.iter().all(|&p| f.engine.playing_position(p).is_some()),
        "持ち越した分も次の update で送られ、すべて鳴る"
    );
    assert!(!ids.iter().any(|&p| ended(&got, p)), "落ちた再生は無い");
    let after = f.engine.dropouts();
    assert!(
        after.command_queue_full > before.command_queue_full,
        "リングは満杯になった (持ち越しを使った)"
    );
    assert_eq!(after.dropped_play_calls, before.dropped_play_calls);
    assert_eq!(f.engine.stop_playing_many(&ids, 0.0), ids.len());
}

#[test]
fn a_play_that_fails_to_resolve_ends_without_a_voice() {
    let Some(mut f) = fixture() else { return };
    let g = f.engine.global_emitter();
    let buf = f.engine.load_from_pcm(&[0.1_f32; 480], 1, 48_000);
    let clip = f.engine.register_clip(&ClipParams::new(buf)).unwrap();
    let p = f
        .engine
        .play_sound(clip, g, 1.0, 1.0)
        .expect("登録済みなので受け付ける");
    // 解決 (update) の前にバッファを解放すると、発音に失敗する。
    assert!(f.engine.unload(buf));
    let got = poll_until(&mut f.engine, Duration::from_secs(1), |_, got| {
        ended(got, p)
    });
    assert!(ended(&got, p), "ボイスを持たない Playing は終わる");
    assert!(!voice_ended(&got, p), "ボイスは作られていない");
}

#[test]
fn stop_all_keeps_call_order_with_plays() {
    let Some(mut f) = fixture() else { return };
    let g = f.engine.global_emitter();
    let before = f.engine.play_sound(f.looping, g, 1.0, 1.0).unwrap();
    assert!(f.engine.stop_all());
    let after = f.engine.play_sound(f.looping, g, 1.0, 1.0).unwrap();
    let got = poll_until(&mut f.engine, Duration::from_secs(1), |_, got| {
        ended(got, before)
    });
    assert!(ended(&got, before), "stop_all より前の再生は止まる");
    assert!(!ended(&got, after), "stop_all より後の再生は鳴る");
    assert!(f.engine.stop_playing(after, 0.0));
}
