//! 音量を動かしても波形が跳ばないことの、出力サンプルによるテスト (デバイス不要)。
//!
//! 直流の素材を鳴らすので、出力の隣り合うサンプルの差がそのまま音量の段差になる。

use crate::bus::SendPosition;
use crate::config::EngineConfig;
use crate::emitter::EmitterId;
use crate::entity::EntityId;
use crate::event::PlayingId;
use crate::param::{ClipParam, GameParamDef, GameParamTarget};
use crate::sound_object::{ClipParams, ClipSpatial};
use crate::spatial::AttenuationModel;

use super::EngineCore;
use super::audio_thread::AudioThread;

const BLOCK: usize = 512;

struct Rig {
    core: EngineCore,
    audio: AudioThread,
    emitter: EmitterId,
    last: Option<f32>,
}

impl Rig {
    fn new() -> Self {
        let (mut core, audio) = EngineCore::build(&EngineConfig::default(), 48_000.0, 2);
        let emitter = core.create_emitter().unwrap();
        core.set_emitter_position(emitter, [0.0, 0.0, 5.0]);
        Self {
            core,
            audio,
            emitter,
            last: None,
        }
    }

    fn play(&mut self, channels: u16, edit: impl FnOnce(&mut ClipParams)) -> PlayingId {
        let buf = self.core.load_from_pcm(&[0.5; 9600], channels, 48_000);
        let mut p = ClipParams::new(buf);
        p.looping = true;
        edit(&mut p);
        let c = self.core.register_clip(&p).unwrap();
        self.core.play_sound(c, self.emitter, 1.0, 1.0).unwrap()
    }

    /// 1 コールバック描画し、(隣との差の最大, 最後の値) を返す。前のコールバックとの境目も含む。
    fn block(&mut self) -> (f32, f32) {
        let mut data = vec![0.0; BLOCK * 2];
        self.core.pump();
        self.audio.process(&mut data);
        let mut step = 0.0f32;
        for f in data.chunks(2) {
            if let Some(last) = self.last {
                step = step.max((f[0] - last).abs());
            }
            self.last = Some(f[0]);
        }
        (step, data[BLOCK * 2 - 2])
    }

    /// 音量が `want` へ、1 コールバックかけて跳ばずに動き、その後は動かない。
    #[track_caller]
    fn assert_glides_to(&mut self, want: f32) {
        let before = self.last.unwrap();
        let (step, end) = self.block();
        let even = (want - before).abs() / BLOCK as f32;
        assert!(
            step < even * 1.05 + 1e-6,
            "跳んだ: {step} (均等なら {even})"
        );
        assert!(step > even * 0.95, "動いていない: {step}");
        assert!((end - want).abs() < 1e-4, "{end} != {want}");
        let (step, _) = self.block();
        assert!(step < 1e-6, "止まっていない: {step}");
    }
}

fn spatial(model: AttenuationModel) -> Option<ClipSpatial> {
    Some(ClipSpatial {
        model,
        min_distance: 1.0,
        max_distance: 100.0,
        rolloff: 1.0,
        doppler_level: 0.0,
        curve: None,
        cone: None,
    })
}

#[test]
fn emitter_gain_and_playing_volume() {
    for channels in [1, 2] {
        let mut r = Rig::new();
        let p = r.play(channels, |_| {});
        assert_eq!(r.block(), (0.0, 0.5), "鳴り始めは最初から目標の音量");
        r.core.set_emitter_gain(r.emitter, 0.2);
        r.assert_glides_to(0.1);
        assert!(r.core.set_playing_volume(p, 0.5));
        r.assert_glides_to(0.05);
        r.core.set_emitter_gain(r.emitter, 1.0);
        r.assert_glides_to(0.25);
    }
}

#[test]
fn moving_in_3d() {
    let mut r = Rig::new();
    r.play(1, |p| {
        p.spatial = spatial(AttenuationModel::InverseDistance)
    });
    r.block();
    let near = r.last.unwrap();
    r.core.set_emitter_position(r.emitter, [0.0, 0.0, 10.0]);
    r.assert_glides_to(near * 0.5);
}

/// モノラルにしてから通す経路 (内蔵 LPF・Send)。
#[test]
fn voices_with_a_filter_or_a_send() {
    let mut r = Rig::new();
    let param = r
        .core
        .register_game_param(&GameParamDef::new(0.0, 1.0, 0.5))
        .unwrap();
    let curve = r
        .core
        .create_game_param_curve(GameParamTarget::LowPass, &[0.0, 1.0])
        .unwrap();
    r.play(1, |p| assert!(p.add_param(ClipParam { param, curve })));
    r.block();
    r.core.set_emitter_gain(r.emitter, 0.5);
    r.assert_glides_to(0.25);

    let mut r = Rig::new();
    let aux = r.core.create_bus(1.0).unwrap();
    let p = r.play(1, |_| {});
    r.core
        .add_playing_send(p, aux, SendPosition::Post, 0.5)
        .unwrap();
    r.block();
    assert_eq!(r.last, Some(0.75));
    r.core.set_emitter_gain(r.emitter, 0.5);
    r.assert_glides_to(0.375);
}

fn bus_rig() -> (Rig, EntityId) {
    let mut r = Rig::new();
    let bus = r.core.create_bus(0.5).unwrap();
    r.play(1, |p| p.output_bus = Some(bus));
    assert_eq!(r.block(), (0.0, 0.25), "作ったバスは最初から目標の音量");
    (r, bus)
}

#[test]
fn bus_gain_and_mute() {
    let (mut r, bus) = bus_rig();
    assert!(r.core.set_bus_gain(bus, 1.0));
    r.assert_glides_to(0.5);
    assert!(r.core.set_bus_muted(bus, true));
    r.assert_glides_to(0.0);
    assert!(r.core.set_bus_muted(bus, false));
    r.assert_glides_to(0.5);
}

#[test]
fn bus_send_gain() {
    for position in [SendPosition::Pre, SendPosition::Post] {
        let (mut r, bus) = bus_rig();
        let aux = r.core.create_bus(1.0).unwrap();
        let tap = match position {
            SendPosition::Pre => 0.5,
            SendPosition::Post => 0.25,
        };
        let old = r.core.add_send(bus, aux, position, 0.5).unwrap();
        r.block();
        r.block();
        assert_eq!(r.last, Some(0.25 + tap * 0.5));
        assert!(r.core.set_send_gain(old, 0.1));
        r.assert_glides_to(0.25 + tap * 0.1);
        // 同じ枠に入った別の Send は、前の Send の値からつながない。
        assert!(r.core.remove_send(old));
        r.core.add_send(bus, aux, position, 1.0).unwrap();
        r.block();
        assert_eq!(r.block(), (0.0, 0.25 + tap));
    }
}

/// フェードアウトは 0 まで下げ切ってから止まる。
#[test]
fn stopping_with_a_fade_reaches_silence() {
    let mut r = Rig::new();
    let p = r.play(1, |_| {});
    r.block();
    assert!(r.core.stop_playing(p, 0.1));
    let blocks = 4800 / BLOCK + 2;
    let steps: Vec<f32> = (0..blocks).map(|_| r.block().0).collect();
    let even = 0.5 / 4800.0;
    // 終わりがコールバックの途中に来ると、最後だけ少し緩やかになる。
    assert!(steps.iter().all(|s| *s < even * 1.05), "{steps:?} / {even}");
    assert_eq!(r.last, Some(0.0));
}
