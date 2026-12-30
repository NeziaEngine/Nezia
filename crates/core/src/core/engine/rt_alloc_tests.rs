//! サウンドスレッドが確保・解放をしないことのテスト (デバイス不要)。
//!
//! 検査そのものは `AudioThread::process` に組み込まれていて (`rt_check`)、確保・解放があれば
//! その場で panic する。ここでは、ほかのテストが通らない経路と、上限まで使った状態を通す。

use crate::bus::SendPosition;
use crate::config::EngineConfig;
use crate::effect::{CompressorParam, EffectId, EffectKind, EffectPosition, EffectTarget};
use crate::entity::EntityId;
use crate::event::{ActionScope, EventAction};
use crate::notification::NotificationKind;
use crate::snapshot::{
    BusGainEntry, BusMutedEntry, EffectParamEntry, SendGainEntry, Snapshot, SnapshotEffectKind,
};
use crate::sound_object::{
    ClipParams, ClipSend, ClipSendTarget, ClipSpatial, SequenceJoin, SequenceParams, SoundId,
};
use crate::spatial::AttenuationModel;

use super::EngineCore;
use super::audio_thread::AudioThread;

struct Rig {
    core: EngineCore,
    audio: AudioThread,
    out: Vec<f32>,
}

impl Rig {
    fn new(config: &EngineConfig) -> Self {
        let (core, audio) = EngineCore::build(config, 48_000.0, 2);
        Self {
            core,
            audio,
            out: vec![0.0; 1024],
        }
    }

    fn run(&mut self, callbacks: usize) {
        for _ in 0..callbacks {
            self.core.pump();
            self.audio.process(&mut self.out);
        }
    }

    fn clip(&mut self, edit: impl FnOnce(&mut ClipParams)) -> SoundId {
        let buf = self.core.load_from_pcm(&[0.5; 9600], 1, 48_000);
        let mut p = ClipParams::new(buf);
        p.looping = true;
        edit(&mut p);
        self.core.register_clip(&p).unwrap()
    }

    fn effect(&mut self, bus: EntityId, kind: EffectKind) -> Option<EffectId> {
        self.core
            .add_effect(EffectTarget::Bus(bus), kind, EffectPosition::Post)
    }
}

/// 上限を超えて鳴らす。どのボイスを間引くかのソートが、作業メモリを確保しないこと
/// (標準の安定ソートは、この型だと 512 件を超えると確保する)。
#[test]
fn choosing_voices_over_the_limit() {
    let mut r = Rig::new(&EngineConfig {
        max_sources: 1024,
        max_physical_voices: 16,
        ..EngineConfig::default()
    });
    let sound = r.clip(|_| {});
    let g = r.core.global_emitter();
    for i in 0..1024 {
        // 間引く順がばらけるように音量を散らす。
        let volume = ((i * 37) % 1024) as f32 / 1024.0;
        r.core.play_sound(sound, g, volume, 1.0).unwrap();
        if i % 64 == 0 {
            r.run(1);
        }
    }
    r.run(4);
}

/// バスを作っては消す。番号を使い回さないと、対応表が上限を超えて伸びる。
#[test]
fn creating_and_destroying_buses_many_times() {
    let config = EngineConfig::default();
    let mut r = Rig::new(&config);
    let mut buses = Vec::new();
    for round in 0..200 {
        while let Some(b) = r.core.create_bus(1.0) {
            assert!((b.index as usize) < config.max_buses, "{b:?}");
            buses.push(b);
        }
        r.run(1);
        for i in (0..buses.len()).rev().filter(|i| (i + round) % 3 != 0) {
            let b = buses.swap_remove(i);
            assert!(r.core.destroy_bus(b));
        }
        r.run(1);
    }
}

/// 使い回した番号でも、前のバスの ID は新しいバスに効かない。
#[test]
fn an_old_bus_id_does_not_reach_the_bus_that_reused_its_index() {
    let mut r = Rig::new(&EngineConfig::default());
    let old = r.core.create_bus(1.0).unwrap();
    r.run(1);
    assert!(r.core.destroy_bus(old));
    let new = r.core.create_bus(1.0).unwrap();
    assert_eq!(new.index, old.index);
    assert_ne!(new, old);
    let _ = r.core.set_bus_gain(old, 0.0);
    let _ = r.core.set_bus_muted(old, true);
    assert!(!r.core.destroy_bus(old));
    assert!(r.core.create_bus_routed(1.0, old).is_none());

    let sound = r.clip(|p| p.output_bus = Some(new));
    let g = r.core.global_emitter();
    r.core.play_sound(sound, g, 1.0, 1.0).unwrap();
    r.run(8);
    assert!((r.out[1000] - 0.5).abs() < 1e-3, "{}", r.out[1000]);
}

/// 指定できるものをすべて入れた Snapshot を適用する。
#[test]
fn applying_the_largest_snapshot() {
    let config = EngineConfig {
        max_buses: crate::bus::MAX_BUSES,
        ..EngineConfig::default()
    };
    let mut r = Rig::new(&config);
    let mut s = Snapshot::new();
    let master = r.core.master_bus();
    let mut buses = vec![master];
    while let Some(b) = r.core.create_bus(1.0) {
        buses.push(b);
    }
    for &bus in &buses {
        s.bus_gains.push(BusGainEntry { bus, gain: 0.5 });
        s.bus_muted.push(BusMutedEntry { bus, muted: false });
    }
    'sends: for (i, &src) in buses.iter().enumerate().skip(1) {
        for &dst in buses.iter().skip(i + 1).take(4) {
            let Some(send) = r.core.add_send(src, dst, SendPosition::Post, 0.1) else {
                continue 'sends;
            };
            s.send_gains.push(SendGainEntry { send, gain: 0.2 });
        }
    }
    assert_eq!(s.send_gains.len(), crate::bus::MAX_SENDS);
    let mut kinds = [
        (EffectKind::Compressor, SnapshotEffectKind::Compressor, 6),
        (EffectKind::Reverb, SnapshotEffectKind::Reverb, 5),
        (EffectKind::PeakingEq, SnapshotEffectKind::PeakingEq, 3),
        (EffectKind::Limiter, SnapshotEffectKind::Limiter, 2),
        (EffectKind::Lpf, SnapshotEffectKind::Lpf, 2),
        (EffectKind::Hpf, SnapshotEffectKind::Hpf, 2),
    ]
    .into_iter();
    let mut kind = kinds.next();
    let mut effects = 0;
    'effects: for &bus in &buses {
        for _ in 0..crate::effect::MAX_EFFECTS_PER_BUS {
            let (id, snapshot_kind, params) = loop {
                let Some((k, sk, n)) = kind else {
                    break 'effects;
                };
                match r.effect(bus, k) {
                    Some(id) => break (id, sk, n),
                    None => kind = kinds.next(),
                }
            };
            effects += 1;
            s.effect_params
                .extend((0..params).map(|param| EffectParamEntry {
                    effect: id,
                    kind: snapshot_kind,
                    param,
                    value: 1.0,
                }));
        }
    }
    assert!(effects > 16, "{effects}");
    r.run(2);
    let id = r.core.snapshot_registry.create(s).unwrap();
    assert!(r.core.apply_snapshot(id, 0.05));
    r.run(8);
    assert!(r.core.apply_snapshot(id, 0.0));
    r.run(2);
}

/// 音源・カーブ・Snapshot・Clip の登録と破棄を、鳴らしながら繰り返す。
#[test]
fn replacing_shared_tables_while_playing() {
    let mut r = Rig::new(&EngineConfig::default());
    let g = r.core.global_emitter();
    for _ in 0..50 {
        let buffer = r.core.load_from_pcm(&[0.5; 9600], 1, 48_000);
        let curve = r.core.create_attenuation_curve(&[1.0, 0.0]).unwrap();
        let mut p = ClipParams::new(buffer);
        p.spatial = Some(ClipSpatial {
            model: AttenuationModel::Custom,
            min_distance: 1.0,
            max_distance: 100.0,
            rolloff: 1.0,
            doppler_level: 1.0,
            curve: Some(curve),
            cone: None,
        });
        let sound = r.core.register_clip(&p).unwrap();
        r.core.play_sound(sound, g, 1.0, 1.0).unwrap();
        r.run(1);
        assert!(r.core.unload(buffer));
        assert!(r.core.destroy_attenuation_curve(curve));
        r.run(1);
        assert!(r.core.unregister_sound(sound));
        r.run(1);
    }
}

/// 録音・プロファイラ・通知をすべて有効にし、Event・Sequence・Send・エフェクト・一時停止・
/// エミッターの生成と破棄を混ぜる。
#[test]
fn everything_at_once() {
    let mut r = Rig::new(&EngineConfig {
        max_sources: 128,
        max_physical_voices: 32,
        ..EngineConfig::default()
    });
    for kind in [
        NotificationKind::LoopWrapped,
        NotificationKind::VoiceStarted,
        NotificationKind::VoiceVirtualized,
        NotificationKind::VoiceRestored,
    ] {
        let _ = r.core.set_notification_enabled(kind, true);
    }
    r.core.set_profiling_enabled(true);
    let mut capture = r.core.enable_master_capture().unwrap();
    let mut captured = vec![0.0; 4096];

    let bus = r.core.create_bus(0.8).unwrap();
    let side = r.core.create_bus(0.8).unwrap();
    let comp = r.effect(bus, EffectKind::Compressor).unwrap();
    for kind in [EffectKind::Lpf, EffectKind::Hpf, EffectKind::PeakingEq] {
        assert!(r.effect(bus, kind).is_some());
    }
    assert!(r.effect(side, EffectKind::Reverb).is_some());
    let master = r.core.master_bus();
    assert!(r.effect(master, EffectKind::Limiter).is_some());
    assert!(
        r.core
            .add_send_to_compressor(side, comp, SendPosition::Pre, 1.0)
            .is_some()
    );

    let voice = r.clip(|p| {
        p.output_bus = Some(bus);
        assert!(p.add_send(ClipSend {
            target: ClipSendTarget::Bus(side),
            gain: 0.5,
            position: SendPosition::Post,
        }));
    });
    let short = r.clip(|p| p.looping = false);
    let seq = r
        .core
        .register_sequence_continuous(
            &[short, short],
            &SequenceParams {
                join: SequenceJoin::Gap(0.001),
                looping: true,
            },
        )
        .unwrap();
    let play = |sound, delay| EventAction::Play { sound, delay };
    let start = r
        .core
        .register_event(&[
            play(voice, 0.0),
            play(voice, 0.013),
            play(seq, 0.002),
            EventAction::Notify {
                tag: 1,
                delay: 0.01,
            },
        ])
        .unwrap();
    let scope = ActionScope::Emitter;
    let stop = r
        .core
        .register_event(&[
            EventAction::Pause {
                sound: Some(voice),
                scope,
                delay: 0.001,
            },
            EventAction::Resume {
                sound: Some(voice),
                scope,
                delay: 0.012,
            },
            EventAction::Seek {
                sound: voice,
                position: 0.05,
                delay: 0.013,
            },
            EventAction::Stop {
                sound: None,
                scope,
                fade: 0.01,
                delay: 0.02,
            },
        ])
        .unwrap();

    for round in 0..60 {
        let e = r.core.create_emitter().unwrap();
        let _ = r.core.set_emitter_position(e, [round as f32, 0.0, 1.0]);
        for _ in 0..3 {
            let _ = r.core.post_event(start, e);
        }
        let _ = r
            .core
            .set_effect_param(comp, CompressorParam::Ratio, 1.0 + round as f32);
        r.run(3);
        let _ = r.core.post_event(stop, e);
        r.run(2);
        assert!(r.core.destroy_emitter(e, round % 2 == 0));
        capture.read_interleaved(&mut captured);
    }
    r.run(4);
}
