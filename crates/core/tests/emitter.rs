//! エミッター (音を出す主体) のライフサイクル結合テスト。
//!
//! - 破棄したエミッターへは再生できない
//! - `destroy(stop = false)` は鳴っている音を最後まで鳴らし、終わってからスロットを再利用する
//! - `destroy(stop = true)` は鳴っている音を止める
//!
//! 実機オーディオデバイスが無い環境では early return で skip する。

use std::thread::sleep;
use std::time::{Duration, Instant};

use nezia::{EndReason, EngineConfig, EntityId, Notification, SoundEngine, SpawnSpatialInit};

fn wait_end(engine: &mut SoundEngine, id: EntityId) -> Option<EndReason> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(2) {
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
fn destroyed_emitter_rejects_play_and_slot_waits_for_voice() {
    let config = EngineConfig {
        max_emitters: 2, // グローバル + 1
        ..EngineConfig::default()
    };
    let Ok(mut engine) = SoundEngine::with_config(config) else {
        return;
    };
    let bus = engine.master_bus();
    // 0.1 秒の音。
    let buf = engine.load_from_pcm(&[0.2_f32; 4_800], 1, 48_000);

    let em = engine.create_emitter().expect("emitter");
    assert!(engine.create_emitter().is_none(), "上限 (グローバル + 1)");
    let voice = engine
        .play_on_emitter(buf, em, 1.0, 1.0, bus, false, 128, SpawnSpatialInit::NONE)
        .expect("play");

    // 最後まで鳴らす破棄。破棄後は再生も姿勢更新も受け付けない。
    assert!(engine.destroy_emitter(em, false));
    assert!(!engine.is_emitter_alive(em));
    assert!(
        engine
            .play_on_emitter(buf, em, 1.0, 1.0, bus, false, 128, SpawnSpatialInit::NONE)
            .is_none()
    );
    assert!(!engine.set_emitter_position(em, [1.0, 0.0, 0.0]));

    // ボイスが鳴り終わるまでスロットは返らない。
    engine.poll_notifications(|_| {});
    assert!(
        engine.create_emitter().is_none(),
        "ボイスが残っている間は再利用しない"
    );

    assert_eq!(wait_end(&mut engine, voice), Some(EndReason::Finished));
    engine.poll_notifications(|_| {});
    let reused = engine
        .create_emitter()
        .expect("ボイスが尽きたので再利用できる");
    assert_eq!(reused.index, em.index);
    assert_eq!(reused.generation, em.generation + 1);
}

#[test]
fn destroy_with_stop_stops_voices() {
    let Ok(mut engine) = SoundEngine::new() else {
        return;
    };
    let bus = engine.master_bus();
    let buf = engine.load_from_pcm(&[0.2_f32; 48_000], 1, 48_000);
    let em = engine.create_emitter().expect("emitter");
    let a = engine
        .play_on_emitter(buf, em, 1.0, 1.0, bus, true, 128, SpawnSpatialInit::NONE)
        .expect("play a");
    let b = engine
        .play_on_emitter(buf, em, 1.0, 1.0, bus, true, 128, SpawnSpatialInit::NONE)
        .expect("play b");
    // グローバルエミッターのボイスは止まらない。
    let other = engine
        .play_with_handle(buf, 1.0, 1.0, bus, true, 128, SpawnSpatialInit::NONE)
        .expect("play other");
    sleep(Duration::from_millis(30));

    assert!(engine.destroy_emitter(em, true));
    // a / b は同じ poll で届きうるので、まとめて集める。
    let mut ended = Vec::new();
    let start = Instant::now();
    while ended.len() < 2 && start.elapsed() < Duration::from_secs(2) {
        engine.poll_notifications(|n| {
            if let Notification::VoiceEnded { voice, reason } = n {
                ended.push((voice, reason));
            }
        });
        sleep(Duration::from_millis(5));
    }
    assert!(ended.contains(&(a, EndReason::Stopped)));
    assert!(ended.contains(&(b, EndReason::Stopped)));
    assert!(engine.is_source_alive(other));
    assert!(
        !engine.destroy_emitter(engine.global_emitter(), true),
        "グローバルは破棄できない"
    );
}
