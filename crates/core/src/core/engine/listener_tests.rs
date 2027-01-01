//! リスナーの位置と速度が、送る順序や回数によらずサウンドスレッドへ届くことのテスト。

use crate::config::EngineConfig;

use super::EngineCore;
use super::audio_thread::AudioThread;

const FORWARD: [f32; 3] = [0.0, 0.0, 1.0];
const UP: [f32; 3] = [0.0, 1.0, 0.0];

fn rig() -> (EngineCore, AudioThread) {
    EngineCore::build(&EngineConfig::default(), 48_000.0, 2)
}

fn callback(audio: &mut AudioThread) -> ([f32; 3], [f32; 3]) {
    audio.process(&mut [0.0; 128]);
    let l = &audio.spatial_world().listener;
    (l.position, l.velocity)
}

/// Unity のラッパーは、毎フレーム位置と速度を続けて送る。
#[test]
fn position_survives_a_velocity_update() {
    let (mut core, mut audio) = rig();
    for frame in 1..=20 {
        let p = [frame as f32, 2.0, 3.0];
        let v = [0.0, 0.0, frame as f32];
        core.set_listener(p, FORWARD, UP);
        core.set_listener_velocity(v);
        assert_eq!(callback(&mut audio), (p, v), "{frame} フレーム目");
    }
}

/// 速度、位置の順でも、片方だけ送っても、もう片方は最後の値のまま。
#[test]
fn each_setter_keeps_the_other_value() {
    let (mut core, mut audio) = rig();
    core.set_listener_velocity([5.0, 0.0, 0.0]);
    core.set_listener([1.0, 0.0, 0.0], FORWARD, UP);
    assert_eq!(callback(&mut audio), ([1.0, 0.0, 0.0], [5.0, 0.0, 0.0]));
    core.set_listener_velocity([6.0, 0.0, 0.0]);
    assert_eq!(callback(&mut audio), ([1.0, 0.0, 0.0], [6.0, 0.0, 0.0]));
    core.set_listener([2.0, 0.0, 0.0], FORWARD, UP);
    assert_eq!(callback(&mut audio), ([2.0, 0.0, 0.0], [6.0, 0.0, 0.0]));
}
