//! Notification (ボイス終了ビットセット / Playing の終了) の結合テスト。
//!
//! - 終了理由が正しく届く (自然終了 / 停止 / StopAll)
//! - `EventEnded` はその Playing の `VoiceEnded` より後に届く
//! - 全ボイスが一度に終わってもスロットが漏れない (取りこぼしがない)
//!
//! 実機オーディオデバイスが無い環境では `SoundEngine::new()` が失敗するため
//! early return で skip する (既存テストと同じパターン)。

use std::thread::sleep;
use std::time::{Duration, Instant};

use nezia::{ClipParams, EndReason, EngineConfig, Notification, PlayingId, SoundEngine, SoundId};

fn clip(engine: &mut SoundEngine, frames: usize, looping: bool) -> SoundId {
    let buf = engine.load_from_pcm(&vec![0.5_f32; frames], 1, 48_000);
    engine
        .register_clip(&ClipParams {
            looping,
            volume: 0.1,
            ..ClipParams::new(buf)
        })
        .expect("clip")
}

/// `pred` が満たされるまで poll を回す (最大 2 秒)。届いた通知をすべて返す。
fn poll_until(
    engine: &mut SoundEngine,
    mut done: impl FnMut(&[Notification]) -> bool,
) -> Vec<Notification> {
    let mut got = Vec::new();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(2) {
        engine.poll_notifications(|n| got.push(n));
        if done(&got) {
            break;
        }
        sleep(Duration::from_millis(5));
    }
    got
}

fn ended(got: &[Notification], id: PlayingId) -> Option<EndReason> {
    got.iter().find_map(|n| match *n {
        Notification::VoiceEnded {
            playing: voice,
            reason,
        } if voice == id => Some(reason),
        _ => None,
    })
}

/// `id` の `EventEnded` の位置。
fn event_ended_at(got: &[Notification], id: PlayingId) -> Option<usize> {
    got.iter()
        .position(|n| matches!(*n, Notification::EventEnded { playing } if playing == id))
}

/// `id` の `VoiceEnded` の位置。
fn voice_ended_at(got: &[Notification], id: PlayingId) -> Option<usize> {
    got.iter()
        .position(|n| matches!(*n, Notification::VoiceEnded { playing, .. } if playing == id))
}

#[test]
fn natural_finish_reports_finished_then_event_ended() {
    let Ok(mut engine) = SoundEngine::new() else {
        return;
    };
    let c = clip(&mut engine, 64, false);
    let g = engine.global_emitter();
    let id = engine.play_sound(c, g, 1.0, 1.0).expect("spawn");
    assert!(engine.is_playing_alive(id));
    let got = poll_until(&mut engine, |g| event_ended_at(g, id).is_some());
    assert_eq!(ended(&got, id), Some(EndReason::Finished));
    assert!(voice_ended_at(&got, id) < event_ended_at(&got, id));
    assert!(!engine.is_playing_alive(id));
}

#[test]
fn stop_reports_stopped() {
    let Ok(mut engine) = SoundEngine::new() else {
        return;
    };
    let c = clip(&mut engine, 48_000, true);
    let g = engine.global_emitter();
    let id = engine.play_sound(c, g, 1.0, 1.0).expect("spawn");
    sleep(Duration::from_millis(30));
    assert!(engine.stop_playing(id, 0.0));
    let got = poll_until(&mut engine, |g| event_ended_at(g, id).is_some());
    assert_eq!(ended(&got, id), Some(EndReason::Stopped));
}

#[test]
fn stop_all_releases_every_slot() {
    let config = EngineConfig {
        max_sources: 64,
        max_physical_voices: 64,
        ..EngineConfig::default()
    };
    let Ok(mut engine) = SoundEngine::with_config(config) else {
        return;
    };
    let c = clip(&mut engine, 48_000, true);
    let g = engine.global_emitter();

    // スロットを使い切る (コマンドリング容量 128 > 64 なので 1 回で送れる)。
    let ids: Vec<PlayingId> = (0..64)
        .filter_map(|_| engine.play_sound(c, g, 1.0, 1.0))
        .collect();
    assert_eq!(ids.len(), 64);
    // ボイスの上限は解決 (`update()`) で分かる: Playing は返るが、ボイスを持たずに終わる。
    let dropped = engine.dropouts().dropped_play_calls;
    let over = engine
        .play_sound(c, g, 1.0, 1.0)
        .expect("Playing は発行される");
    engine.update();
    assert_eq!(
        engine.dropouts().dropped_play_calls,
        dropped + 1,
        "スロット上限"
    );

    sleep(Duration::from_millis(30));
    assert!(engine.stop_all());
    let got = poll_until(&mut engine, |g| {
        ids.iter().all(|&id| event_ended_at(g, id).is_some())
    });
    for &id in &ids {
        assert_eq!(ended(&got, id), Some(EndReason::StopAll));
    }
    assert!(
        event_ended_at(&got, over).is_some(),
        "ボイスの無い Playing も終わる"
    );
    assert_eq!(
        ended(&got, over),
        None,
        "ボイスが無いので VoiceEnded は無い"
    );

    // 全スロットが回収され、再び 64 本発音できる (漏れがない)。
    let dropped = engine.dropouts().dropped_play_calls;
    let again = (0..64)
        .filter(|_| engine.play_sound(c, g, 1.0, 1.0).is_some())
        .count();
    assert_eq!(again, 64);
    engine.update();
    assert_eq!(engine.dropouts().dropped_play_calls, dropped);
    assert!(engine.stop_all());
}
