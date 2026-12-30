//! バスを削除しても、ほかのバスの音・Send・Snapshot が正しい相手に効き続けることのテスト
//! (デバイス不要)。
//!
//! サウンドスレッドはバスを密配列の番号で参照し、削除すると末尾のバスが空いた番号へ移る。
//! 素材は一定値 1.0 なので、出力の値がそのまま経路のゲインの積になる。

use crate::bus::SendPosition;
use crate::command::Command;
use crate::config::EngineConfig;
use crate::effect::{EffectKind, EffectPosition, EffectTarget, ReverbParam};
use crate::entity::EntityId;
use crate::snapshot::{
    BusGainEntry, BusMutedEntry, EffectParamEntry, SendGainEntry, Snapshot, SnapshotEffectKind,
};
use crate::sound_object::{ClipParams, ClipSend, ClipSendTarget};

use super::EngineCore;
use super::audio_thread::AudioThread;

const RATE: f32 = 48_000.0;
const BLOCK: usize = 64;

struct Rig {
    core: EngineCore,
    audio: AudioThread,
}

impl Rig {
    fn new() -> Self {
        let (core, audio) = EngineCore::build(&EngineConfig::default(), RATE, 2);
        Self { core, audio }
    }

    fn bus(&mut self, gain: f32) -> EntityId {
        self.core.create_bus(gain).expect("bus")
    }

    /// `volume` の一定値を `bus` で鳴らし続ける。
    fn play(&mut self, bus: EntityId, volume: f32, send: Option<ClipSendTarget>) {
        let buf = self.core.load_from_pcm(&[1.0; 4800], 1, RATE as u32);
        let mut p = ClipParams::new(buf);
        p.output_bus = Some(bus);
        p.volume = volume;
        p.looping = true;
        p.sends[0] = send.map(|target| ClipSend {
            target,
            gain: 1.0,
            position: SendPosition::Post,
        });
        let sound = self.core.register_clip(&p).expect("clip");
        let g = self.core.global_emitter();
        self.core.play_sound(sound, g, 1.0, 1.0).expect("play");
    }

    /// 少し進めてから、最後のフレームの左の値を返す。
    fn level(&mut self) -> f32 {
        let mut data = vec![0.0; BLOCK * 2];
        for _ in 0..32 {
            self.core.pump();
            self.audio.process(&mut data);
        }
        data[BLOCK * 2 - 2]
    }

    /// 0.1 秒 (4800 フレーム) のフェードを始め、途中 (2048 フレーム) まで進める。
    fn start_fade(&mut self, snapshot: Snapshot) {
        let id = self.core.snapshot_registry.create(snapshot).unwrap();
        assert!(self.core.apply_snapshot(id, 0.1));
        self.level();
    }

    #[track_caller]
    fn assert_level(&mut self, want: f32) {
        let got = self.level();
        assert!((got - want).abs() < 1e-3, "出力 {got} != {want}");
    }
}

#[test]
fn a_voice_stays_on_its_bus_when_another_bus_is_destroyed() {
    let mut r = Rig::new();
    let removed = r.bus(1.0);
    let _other = r.bus(1.0);
    let last = r.bus(0.5);
    r.play(last, 0.5, None);
    r.assert_level(0.25);
    assert!(r.core.destroy_bus(removed));
    r.assert_level(0.25);
}

#[test]
fn a_voice_does_not_move_to_a_bus_created_later() {
    let mut r = Rig::new();
    let removed = r.bus(1.0);
    let last = r.bus(0.5);
    r.play(last, 0.5, None);
    r.level();
    assert!(r.core.destroy_bus(removed));
    let _new = r.bus(0.1);
    r.assert_level(0.25);
}

#[test]
fn a_voice_on_the_destroyed_bus_goes_to_the_master() {
    let mut r = Rig::new();
    let removed = r.bus(0.5);
    let _last = r.bus(0.1);
    r.play(removed, 0.5, None);
    r.assert_level(0.25);
    assert!(r.core.destroy_bus(removed));
    r.assert_level(0.5);
}

#[test]
fn a_voice_send_follows_its_bus() {
    let mut r = Rig::new();
    let removed = r.bus(1.0);
    let dry = r.bus(0.0);
    let aux = r.bus(0.5);
    r.play(dry, 0.5, Some(ClipSendTarget::Bus(aux)));
    r.assert_level(0.25);
    assert!(r.core.destroy_bus(removed));
    r.assert_level(0.25);
}

#[test]
fn a_voice_send_to_the_destroyed_bus_is_dropped() {
    let mut r = Rig::new();
    let aux = r.bus(1.0);
    let dry = r.bus(0.0);
    let _last = r.bus(1.0);
    r.play(dry, 0.5, Some(ClipSendTarget::Bus(aux)));
    r.assert_level(0.5);
    assert!(r.core.destroy_bus(aux));
    r.assert_level(0.0);
}

#[test]
fn children_of_the_destroyed_bus_go_to_the_master() {
    let mut r = Rig::new();
    let parent = r.bus(0.5);
    let child = r.core.create_bus_routed(0.5, parent).unwrap();
    let grandchild = r.core.create_bus_routed(1.0, child).unwrap();
    r.play(grandchild, 1.0, None);
    r.assert_level(0.25);
    assert!(r.core.destroy_bus(parent));
    r.assert_level(0.5);
    // 親を失ったバスも、続けてつなぎ替えられる。
    let next = r.bus(0.5);
    assert!(r.core.set_bus_output(child, next));
    r.assert_level(0.25);
}

#[test]
fn buses_can_be_created_and_destroyed_many_times() {
    let mut r = Rig::new();
    for i in 0..500 {
        let bus = r.bus(0.5);
        r.play(bus, 0.5, None);
        let got = r.level();
        assert!((got - 0.25).abs() < 1e-3, "{i} 回目: 出力 {got}");
        assert!(r.core.stop_all());
        r.level();
        assert!(r.core.destroy_bus(bus));
    }
}

/// 「バスの削除」と「処理順の更新」は別のコマンドなので、間にコールバックが入ることがある。
#[test]
fn a_callback_between_the_removal_and_the_new_order_is_safe() {
    let mut r = Rig::new();
    let removed = r.bus(1.0);
    let parent = r.bus(0.5);
    let child = r.core.create_bus_routed(0.5, parent).unwrap();
    r.play(child, 0.5, None);
    r.assert_level(0.125);
    for (bus, want) in [(removed, 0.125), (parent, 0.25), (child, 0.5)] {
        assert!(r.core.destroy_bus(bus));
        // 処理順の更新だけ、まだ届いていないことにする。
        let request = r.core.control.frame.pop().unwrap();
        let order = r.core.control.commands.pop().unwrap();
        assert!(matches!(order, Command::UpdateProcessOrder { .. }));
        r.assert_level(want);
        r.core.control.frame.push(request);
        r.core.control.commands.push(order);
        r.assert_level(want);
    }
}

#[test]
fn a_stale_id_does_not_reach_a_newer_bus() {
    let mut r = Rig::new();
    let old = r.bus(1.0);
    assert!(r.core.destroy_bus(old));
    let new = r.bus(0.5);
    r.play(new, 0.5, None);
    r.assert_level(0.25);
    assert!(!r.core.destroy_bus(old));
    let _ = r.core.set_bus_gain(old, 0.0);
    r.assert_level(0.25);
}

/// フェードの途中でバスを削除する。`fade` はほかのバスの音に効き続け、消えた分だけが外れる。
#[test]
fn a_snapshot_fade_keeps_its_bus() {
    let mut r = Rig::new();
    let removed = r.bus(1.0);
    let other = r.bus(1.0);
    let last = r.bus(1.0);
    r.play(last, 0.5, None);
    r.play(other, 0.25, None);
    r.assert_level(0.75);
    let mut snap = Snapshot::new();
    snap.bus_gains = vec![
        BusGainEntry {
            bus: last,
            gain: 0.5,
        },
        BusGainEntry {
            bus: removed,
            gain: 0.0,
        },
    ];
    snap.bus_muted = vec![BusMutedEntry {
        bus: other,
        muted: true,
    }];
    r.start_fade(snap);
    assert!(r.core.destroy_bus(removed));
    r.level();
    r.assert_level(0.25);
}

#[test]
fn a_snapshot_fade_keeps_its_send() {
    let mut r = Rig::new();
    let removed = r.bus(1.0);
    let aux = r.bus(1.0);
    let src = r.bus(1.0);
    r.play(src, 0.25, None);
    let send = r.core.add_send(src, aux, SendPosition::Post, 1.0).unwrap();
    r.assert_level(0.5);
    let mut snap = Snapshot::new();
    snap.send_gains = vec![SendGainEntry { send, gain: 0.5 }];
    r.start_fade(snap);
    assert!(r.core.destroy_bus(removed));
    r.level();
    r.assert_level(0.375);
}

/// バスを削除すると、そのエフェクトも消えて、同じ種類のエフェクトの番号が詰まる。
#[test]
fn a_snapshot_fade_keeps_its_effect() {
    let mut r = Rig::new();
    let removed = r.bus(1.0);
    let wet = r.bus(1.0);
    let mut dry = |bus| {
        let fx = r
            .core
            .add_effect(
                EffectTarget::Bus(bus),
                EffectKind::Reverb,
                EffectPosition::Post,
            )
            .unwrap();
        assert!(r.core.set_effect_param(fx, ReverbParam::Wet, 0.0));
        assert!(r.core.set_effect_param(fx, ReverbParam::Dry, 1.0));
        fx
    };
    dry(removed);
    let fx = dry(wet);
    r.play(wet, 0.5, None);
    let full = r.level();
    assert!(full > 0.1);
    let mut snap = Snapshot::new();
    snap.effect_params = vec![EffectParamEntry {
        effect: fx,
        kind: SnapshotEffectKind::Reverb,
        param: ReverbParam::Dry as u8,
        value: 0.0,
    }];
    r.start_fade(snap);
    assert!(r.core.destroy_bus(removed));
    r.level();
    r.assert_level(0.0);
}
