//! バスの音量とエフェクトのパラメータへのつなぎ。素材は振幅 0.5 の直流か正弦波。

use super::*;
use crate::effect::{
    CompressorParam, EffectId, EffectKind, EffectParamId, EffectPosition, EffectTarget, HpfParam,
    LimiterParam, LpfParam, PeakingEqParam, ReverbParam,
};
use crate::entity::EntityId;
use crate::param::MAX_BUS_PARAMS;
use crate::snapshot::{BusGainEntry, EffectParamEntry, Snapshot, SnapshotEffectKind};

impl Rig {
    pub(super) fn effect(&mut self, bus: EntityId, kind: EffectKind) -> EffectId {
        self.core
            .add_effect(EffectTarget::Bus(bus), kind, EffectPosition::Pre)
            .unwrap()
    }

    pub(super) fn play_into(&mut self, bus: EntityId, samples: &[f32]) {
        let c = self.clip_of(samples, 1, &[], |p| p.output_bus = Some(bus));
        self.play(c);
    }

    fn snapshot(&mut self, s: Snapshot, seconds: f32) {
        let id = self.core.snapshot_registry.create(s).unwrap();
        assert!(self.core.apply_snapshot(id, seconds));
    }

    fn cutoff(&self, id: EffectId) -> f32 {
        self.audio.effect_param(id, LpfParam::Cutoff).unwrap()
    }
}

fn bus_gain(bus: EntityId, gain: f32) -> Snapshot {
    let mut s = Snapshot::new();
    s.bus_gains.push(BusGainEntry { bus, gain });
    s
}

/// 値はバスの音量に掛かる。`set_bus_gain`・Snapshot と互いに上書きしない。
#[test]
fn bus_volume_multiplies_the_fader_and_snapshots() {
    let mut r = Rig::new();
    let bus = r.core.create_bus(0.5).unwrap();
    let p = r.param(0.0, 0.1);
    let v = r.curve(GameParamTarget::Volume, &FADE);
    let id = r.core.bind_bus_gain(bus, p, v).unwrap();
    r.play_into(bus, &[0.5; 4800]);
    // 鳴り始めから、今の値の音量。
    near(r.block()[0], 0.5 * faded(0.0));
    assert!(r.core.set_game_param(p, 1.0));
    for i in 1..=10 {
        let out = r.block();
        near(out[BLOCK - 1], 0.5 * faded(i as f32 / 10.0));
        // コールバックの間も段差がない。
        let step = 0.5 * (faded(i as f32 / 10.0) - faded((i - 1) as f32 / 10.0));
        assert!(
            out.windows(2)
                .all(|w| (w[1] - w[0]).abs() < step / BLOCK as f32 * 1.1)
        );
    }
    assert!(r.core.set_bus_gain(bus, 1.0));
    near(r.level(), 0.5);
    r.snapshot(bus_gain(bus, 0.25), 0.05);
    assert!(r.core.set_game_param(p, 0.5));
    r.run(5);
    near(r.level(), 0.25 * faded(0.5));
    // 2 つ目をつなぐと両方が掛かり、外した分だけ戻る。
    let half = r.curve(GameParamTarget::Volume, &[-6.0]);
    let id2 = r.core.bind_bus_gain(bus, p, half).unwrap();
    near(r.level(), 0.25 * faded(0.5) * db(-6.0));
    assert!(r.core.unbind_game_param(id));
    near(r.level(), 0.125 * db(-6.0));
    assert!(r.core.unbind_game_param(id2));
    assert!(!r.core.unbind_game_param(id2));
    near(r.level(), 0.125);
}

/// つないでいる間は、`set_effect_param` と Snapshot より優先する。外すと最後の値が残り、
/// どちらも効くようになる。
#[test]
fn effect_binding_wins_over_commands_and_snapshots() {
    let mut r = Rig::new();
    let bus = r.core.create_bus(1.0).unwrap();
    let lpf = r.effect(bus, EffectKind::Lpf);
    let p = r.param(0.0, 0.1);
    let c = r.curve(GameParamTarget::EffectParam, &[20_000.0, 200.0]);
    let at = |t: f32| 20_000.0 - 19_800.0 * t;
    let id = r
        .core
        .bind_effect_param(lpf, LpfParam::Cutoff, p, c)
        .unwrap();
    r.run(1);
    near(r.cutoff(lpf), at(0.0));
    assert!(r.core.set_effect_param(lpf, LpfParam::Cutoff, 1000.0));
    assert!(r.core.set_effect_param(lpf, LpfParam::Q, 2.0));
    r.run(1);
    near(r.cutoff(lpf), at(0.0));
    // つないでいないパラメータには、これまでどおり効く。
    assert_eq!(r.audio.effect_param(lpf, LpfParam::Q), Some(2.0));

    let mut s = bus_gain(bus, 0.5);
    for (param, value) in [(LpfParam::Cutoff, 3000.0), (LpfParam::Q, 1.0)] {
        s.effect_params.push(EffectParamEntry {
            effect: lpf,
            kind: SnapshotEffectKind::Lpf,
            param: param as u8,
            value,
        });
    }
    r.snapshot(s, 0.05);
    assert!(r.core.set_game_param(p, 1.0));
    for i in 1..=10 {
        r.run(1);
        near(r.cutoff(lpf), at(i as f32 / 10.0));
    }
    assert_eq!(r.audio.effect_param(lpf, LpfParam::Q), Some(1.0));

    assert!(r.core.unbind_game_param(id));
    assert!(r.core.set_game_param(p, 0.0));
    r.run(5);
    near(r.cutoff(lpf), at(1.0));
    assert!(r.core.set_effect_param(lpf, LpfParam::Cutoff, 1000.0));
    r.run(1);
    assert_eq!(r.cutoff(lpf), 1000.0);
}

/// 「水中に入ると全体がこもる」: マスターの LPF を値で動かすと、実際に高い音が消える。
#[test]
fn a_master_low_pass_muffles_everything() {
    let mut r = Rig::new();
    let master = r.core.master_bus();
    let lpf = r.effect(master, EffectKind::Lpf);
    let depth = r.param(0.0, 0.0);
    let c = r.curve(GameParamTarget::EffectParam, &[20_000.0, 300.0]);
    assert!(
        r.core
            .bind_effect_param(lpf, LpfParam::Cutoff, depth, c)
            .is_some()
    );
    r.play_into(master, &sine(4800, 6000.0));
    r.run(4);
    assert!(peak(&r.block()) > 0.4);
    assert!(r.core.set_game_param(depth, 1.0));
    r.run(4);
    assert!(peak(&r.block()) < 0.01);
}

/// バスは全体の値だけを使う。エミッターの値は効かず、自動の値は初期値になる。
#[test]
fn buses_use_the_global_value() {
    let mut r = Rig::new();
    let bus = r.core.create_bus(1.0).unwrap();
    let p = r.param(1.0, 0.0);
    let v = r.curve(GameParamTarget::Volume, &FADE);
    assert!(r.core.bind_bus_gain(bus, p, v).is_some());
    let auto = r
        .core
        .register_game_param(&GameParamDef {
            source: GameParamSource::Distance,
            ..GameParamDef::new(0.0, 100.0, 50.0)
        })
        .unwrap();
    assert!(r.core.bind_bus_gain(bus, auto, v).is_some());
    assert!(r.core.set_emitter_game_param(r.emitter, p, 0.0));
    r.play_into(bus, &[0.5; 4800]);
    near(r.level(), faded(0.5));
}

#[test]
fn rejects_what_cannot_be_bound() {
    let mut r = Rig::new();
    let bus = r.core.create_bus(1.0).unwrap();
    let lpf = r.effect(bus, EffectKind::Lpf);
    let p = r.param(0.0, 0.0);
    let v = r.curve(GameParamTarget::Volume, &FADE);
    let e = r.curve(GameParamTarget::EffectParam, &[100.0]);
    let q = r.curve(GameParamTarget::Pitch, &[0.0]);
    let cutoff = LpfParam::Cutoff;
    // カーブの種類が違う。
    for c in [e, q] {
        assert!(r.core.bind_bus_gain(bus, p, c).is_none());
    }
    for c in [v, q] {
        assert!(r.core.bind_effect_param(lpf, cutoff, p, c).is_none());
    }
    let buf = r.core.load_from_pcm(&[0.5; 480], 1, RATE as u32);
    let mut clip = ClipParams::new(buf);
    assert!(clip.add_param(ClipParam { param: p, curve: e }));
    assert!(r.core.register_clip(&clip).is_none());
    // エフェクトの種別が違う / 同じパラメータに 2 つ。
    assert!(
        r.core
            .bind_effect_param(lpf, HpfParam::Cutoff, p, e)
            .is_none()
    );
    assert!(r.core.bind_effect_param(lpf, cutoff, p, e).is_some());
    assert!(r.core.bind_effect_param(lpf, cutoff, p, e).is_none());
    assert!(r.core.bind_effect_param(lpf, LpfParam::Q, p, e).is_some());
    // ボイスに付いたエフェクト。
    let sound = r.clip(&[]);
    let playing = r.core.play_sound(sound, r.emitter, 1.0, 1.0).unwrap();
    let voice = r
        .core
        .add_effect(
            EffectTarget::Playing(playing),
            EffectKind::Lpf,
            EffectPosition::Pre,
        )
        .unwrap();
    assert!(r.core.bind_effect_param(voice, cutoff, p, e).is_none());
    // 消えたもの。
    let gone_bus = r.core.create_bus(1.0).unwrap();
    assert!(r.core.destroy_bus(gone_bus));
    assert!(r.core.bind_bus_gain(gone_bus, p, v).is_none());
    let gone_lpf = r.effect(bus, EffectKind::Lpf);
    assert!(r.core.remove_effect(gone_lpf));
    assert!(r.core.bind_effect_param(gone_lpf, cutoff, p, e).is_none());
    assert!(r.core.unregister_game_param(p));
    assert!(r.core.bind_bus_gain(bus, p, v).is_none());
    let p = r.param(0.0, 0.0);
    assert!(r.core.destroy_game_param_curve(v));
    assert!(r.core.bind_bus_gain(bus, p, v).is_none());
    // 上限。すでに 2 件ある。
    let v = r.curve(GameParamTarget::Volume, &FADE);
    let ids: Vec<_> = (2..MAX_BUS_PARAMS)
        .map(|_| r.core.bind_bus_gain(bus, p, v).unwrap())
        .collect();
    assert!(r.core.bind_bus_gain(bus, p, v).is_none());
    assert!(r.core.unbind_game_param(ids[5]));
    let again = r.core.bind_bus_gain(bus, p, v).unwrap();
    assert_eq!(again.index, ids[5].index);
    assert!(!r.core.unbind_game_param(ids[5]), "古い ID は効かない");
    r.run(4);
}

/// バスかエフェクトを消すとつなぎも外れ、枠が返る。残ったバスは自分の音量のまま。
#[test]
fn removing_the_target_releases_the_binding() {
    let mut r = Rig::new();
    let p = r.param(0.0, 0.0);
    let v = r.curve(GameParamTarget::Volume, &FADE);
    let e = r.curve(GameParamTarget::EffectParam, &[500.0]);
    let quiet = r.curve(GameParamTarget::Volume, &[-12.0]);
    let kept = [r.core.create_bus(1.0).unwrap()];
    assert!(r.core.bind_bus_gain(kept[0], p, quiet).is_some());
    for _ in 0..2 * MAX_BUS_PARAMS {
        let bus = r.core.create_bus(1.0).unwrap();
        // 消したバスの番号に移ってくる、つなぎのあるバスとないバス。
        let after = r.core.create_bus(1.0).unwrap();
        let bound = r.core.create_bus(1.0).unwrap();
        assert!(r.core.bind_bus_gain(bus, p, v).is_some());
        assert!(r.core.bind_bus_gain(bound, p, quiet).is_some());
        let lpf = r.effect(bus, EffectKind::Lpf);
        let master_lpf = r.effect(r.core.master_bus(), EffectKind::Lpf);
        for fx in [lpf, master_lpf] {
            let id = r.core.bind_effect_param(fx, LpfParam::Cutoff, p, e);
            assert!(id.is_some());
        }
        r.run(1);
        assert!(r.core.remove_effect(master_lpf));
        assert!(r.core.destroy_bus(bus));
        for (b, want) in [(after, 0.4), (bound, 0.4 * db(-12.0)), (kept[0], 0.1)] {
            r.play_into(b, &[0.4; 4800]);
            r.run(1);
            near(r.level(), want);
            r.stop();
        }
        assert!(r.core.destroy_bus(after) && r.core.destroy_bus(bound));
    }
}

/// つないだまま値とカーブを解除しても、番号は外すまで使い回されない。
#[test]
fn numbers_stay_reserved_while_bound() {
    let mut r = Rig::with(EngineConfig {
        max_game_params: 1,
        ..EngineConfig::default()
    });
    let bus = r.core.create_bus(1.0).unwrap();
    let p = r.param(0.5, 0.0);
    let v = r.curve(GameParamTarget::Volume, &FADE);
    let id = r.core.bind_bus_gain(bus, p, v).unwrap();
    r.play_into(bus, &[0.5; 4800]);
    assert!(r.core.unregister_game_param(p));
    assert!(r.core.destroy_game_param_curve(v));
    r.run(3);
    let def = GameParamDef::new(0.0, 1.0, 0.0);
    assert!(r.core.register_game_param(&def).is_none());
    r.curve(GameParamTarget::Volume, &[-96.0]);
    near(r.level(), faded(0.5));
    assert!(r.core.unbind_game_param(id));
    r.run(2);
    near(r.level(), 0.5);
    assert!(r.core.register_game_param(&def).is_some());
}

/// 上限まで使って、すべての値を毎回動かしても、サウンドスレッドが確保しない。
#[test]
fn full_use_does_not_allocate() {
    let mut r = Rig::new();
    let p = r.param(0.0, 0.05);
    let v = r.curve(GameParamTarget::Volume, &[-20.0, 0.0]);
    let unit = r.curve(GameParamTarget::EffectParam, &[0.0, 1.0]);
    let bus = r.core.create_bus(1.0).unwrap();
    let reverb = r.effect(bus, EffectKind::Reverb);
    let peq = r.effect(bus, EffectKind::PeakingEq);
    for _ in 0..2 {
        let mut ids = vec![
            r.core
                .bind_effect_param(reverb, ReverbParam::Wet, p, unit)
                .unwrap(),
            r.core
                .bind_effect_param(peq, PeakingEqParam::GainDb, p, unit)
                .unwrap(),
        ];
        while let Some(id) = r.core.bind_bus_gain(bus, p, v) {
            ids.push(id);
        }
        assert_eq!(ids.len(), MAX_BUS_PARAMS);
        for k in 0..10 {
            assert!(r.core.set_game_param(p, (k / 5) as f32));
            r.run(1);
        }
        near(r.audio.effect_param(reverb, ReverbParam::Wet).unwrap(), 1.0);
        for id in ids {
            assert!(r.core.unbind_game_param(id));
        }
        r.run(1);
    }
}

/// `cargo test --release -p nezia --lib measure_bus -- --ignored --nocapture --test-threads=1`
#[test]
#[ignore = "計測用"]
fn measure_bus_param_cpu() {
    for (n, moving) in [(0, false), (8, false), (8, true), (64, false), (64, true)] {
        let mut r = Rig::new();
        let p = r.param(0.0, 0.0);
        let v = r.curve(GameParamTarget::Volume, &FADE);
        let c = r.curve(GameParamTarget::EffectParam, &[20_000.0, 200.0]);
        let mut effects = Vec::new();
        for i in 0..31 {
            let bus = r.core.create_bus(1.0).unwrap();
            for _ in 0..2 {
                effects.push(r.effect(bus, EffectKind::Lpf));
            }
            if i < n / 4 {
                assert!(r.core.bind_bus_gain(bus, p, v).is_some());
            }
        }
        for &e in effects.iter().take(n - (n / 4).min(31)) {
            assert!(
                r.core
                    .bind_effect_param(e, LpfParam::Cutoff, p, c)
                    .is_some()
            );
        }
        r.run(20);
        let mut data = vec![0.0; BLOCK * 2];
        let mut t: Vec<f32> = (0..6000)
            .map(|k| {
                if moving {
                    r.core.set_game_param(p, 0.25 + 0.5 * (k % 2) as f32);
                }
                r.core.pump();
                let s = std::time::Instant::now();
                r.audio.process(&mut data);
                s.elapsed().as_secs_f32() * 1e6
            })
            .collect();
        t.sort_by(f32::total_cmp);
        println!("つなぎ {n} 件 動く {moving}: {:.2} us", t[t.len() / 2]);
    }
}

/// 振幅 0.1 の直流を流し、`before` の設定で落ち着いてから `param` を変える。出力は 1 コールバック
/// かけて動き、段差が出ない。
#[track_caller]
fn assert_smooth<P: EffectParamId>(before: &[(P, f32)], param: P, value: f32) {
    let mut r = Rig::new();
    let bus = r.core.create_bus(1.0).unwrap();
    let fx = r.effect(bus, P::KIND);
    for &(p, v) in before {
        assert!(r.core.set_effect_param(fx, p, v));
    }
    r.play_into(bus, &[0.1; 4800]);
    r.run(200);
    let from = r.level();
    assert!(r.core.set_effect_param(fx, param, value));
    let out = r.block();
    let to = r.level();
    assert!((to - from).abs() > 0.01, "音量が変わる条件であること");
    let mut last = from;
    for v in &out {
        assert!(
            (v - last).abs() < 3.0 * (to - from).abs() / BLOCK as f32,
            "段差: {last} → {v} (全体で {from} → {to})"
        );
        last = *v;
    }
    assert!((last - to).abs() < 1e-4, "{last} != {to}");
}

#[test]
fn reverb_levels_move_smoothly() {
    use ReverbParam::{Dry, Wet};
    // wet 0 / dry 1 と ratio 1 は処理を飛ばすので、わずかに効かせておく (`bypass.rs` で別に調べる)。
    let base = [(Wet, 0.01), (Dry, 1.0)];
    assert_smooth(&base, Dry, 0.0);
    assert_smooth(&base, Wet, 1.0);
    assert_smooth(&[(Wet, 1.0), (Dry, 0.0)], Wet, 0.5);
}

#[test]
fn dynamics_levels_move_smoothly() {
    use CompressorParam::{KneeDb, MakeupDb, Ratio, ThresholdDb};
    assert_smooth(&[(ThresholdDb, 0.0)], MakeupDb, -12.0);
    // 素材は -20 dB。threshold と ceiling は、そこから下げると最初から均等に効く。
    let base = [(ThresholdDb, -20.0), (Ratio, 4.0), (KneeDb, 0.0)];
    assert_smooth(&base, ThresholdDb, -30.0);
    let base = [(ThresholdDb, -30.0), (Ratio, 1.01), (KneeDb, 0.0)];
    assert_smooth(&base, Ratio, 4.0);
    assert_smooth(&base, Ratio, f32::INFINITY);
    let base = [(ThresholdDb, -20.0), (Ratio, 4.0), (KneeDb, 0.0)];
    assert_smooth(&base, KneeDb, 20.0);
    assert_smooth(
        &[(LimiterParam::CeilingDb, -20.0)],
        LimiterParam::CeilingDb,
        -30.0,
    );
}

/// `cargo test --release -p nezia --lib measure_bus_effect_cpu -- --ignored --nocapture`
#[test]
#[ignore = "計測用"]
fn measure_bus_effect_cpu() {
    for kind in [
        EffectKind::Reverb,
        EffectKind::Compressor,
        EffectKind::Limiter,
    ] {
        let mut r = Rig::new();
        for _ in 0..4 {
            let bus = r.core.create_bus(1.0).unwrap();
            r.effect(bus, kind);
            r.play_into(bus, &sine(4800, 220.0));
        }
        r.run(20);
        let t = time_blocks(&mut r, 6000);
        println!("{kind:?} 4 個: {t:.2} us");
    }
}

/// 端から端まで 0.1 秒で動かし、16 フレームごとに細かく動かした場合との差 (2 kHz より上) を、
/// 元の音に対する dB で出す。
#[test]
#[ignore = "計測用"]
fn measure_bus_effect_steps() {
    fn row<P: EffectParamId>(name: &str, param: P, points: &[f32]) {
        let render = |block: usize| {
            let mut r = Rig::new();
            let bus = r.core.create_bus(1.0).unwrap();
            let fx = r.effect(bus, P::KIND);
            let p = r.param(0.0, 0.1);
            let c = r.curve(GameParamTarget::EffectParam, points);
            assert!(r.core.bind_effect_param(fx, param, p, c).is_some());
            r.play_into(bus, &sine(48_000, 220.0));
            let mut out = Vec::new();
            let mut data = vec![0.0; block * 2];
            while out.len() < 4096 + 4800 + 1024 {
                if out.len() == 4096 {
                    assert!(r.core.set_game_param(p, 1.0));
                }
                r.core.pump();
                r.audio.process(&mut data);
                out.extend(data.chunks(2).map(|f| f[0]));
            }
            out
        };
        let fine = render(16);
        let db = [256, 512, 1024].map(|block| {
            let out = render(block);
            let a = 1.0 - (-std::f64::consts::TAU * 2000.0 / f64::from(RATE)).exp();
            let (mut low, mut noise, mut signal) = ([0f64; 2], 0f64, 0f64);
            for i in 4096..4096 + 4800 {
                let mut e = f64::from(out[i] - fine[i]);
                for l in &mut low {
                    *l += a * (e - *l);
                    e -= *l;
                }
                noise += e * e;
                signal += f64::from(fine[i] * fine[i]);
            }
            10.0 * (noise / signal).log10()
        });
        println!("{name}: {db:.1?} dB (256 / 512 / 1024)");
    }
    row("LPF 20k→200 Hz", LpfParam::Cutoff, &[20_000.0, 200.0]);
    row("HPF 20→2k Hz", HpfParam::Cutoff, &[20.0, 2000.0]);
    row("EQ 0→-24 dB", PeakingEqParam::GainDb, &[0.0, -24.0]);
    row("Reverb wet 0→1", ReverbParam::Wet, &[0.0, 1.0]);
    row("Reverb dry 1→0", ReverbParam::Dry, &[1.0, 0.0]);
    row("Reverb room 0→1", ReverbParam::RoomSize, &[0.0, 1.0]);
    row(
        "Compressor makeup 0→-24 dB",
        CompressorParam::MakeupDb,
        &[0.0, -24.0],
    );
    row(
        "Compressor threshold 0→-40 dB",
        CompressorParam::ThresholdDb,
        &[0.0, -40.0],
    );
    row(
        "Limiter ceiling 0→-24 dB",
        LimiterParam::CeilingDb,
        &[0.0, -24.0],
    );
}

/// 番号での指定は、種別ごとに持つパラメータだけを受け付ける。
#[test]
fn effect_params_by_index() {
    let mut r = Rig::new();
    let p = r.param(1.0, 0.0);
    let c = r.curve(GameParamTarget::EffectParam, &[100.0, 500.0]);
    let last = [
        (EffectKind::Lpf, LpfParam::Q.as_u8()),
        (EffectKind::Hpf, HpfParam::Q.as_u8()),
        (EffectKind::Reverb, ReverbParam::Width.as_u8()),
        (EffectKind::Compressor, CompressorParam::MakeupDb.as_u8()),
        (EffectKind::PeakingEq, PeakingEqParam::GainDb.as_u8()),
        (EffectKind::Limiter, LimiterParam::ReleaseMs.as_u8()),
    ];
    for (kind, last) in last {
        let bus = r.core.create_bus(1.0).unwrap();
        let e = r.effect(bus, kind);
        assert!(r.core.bind_effect_param_index(e, last, p, c).is_some());
        let over = r.core.bind_effect_param_index(e, last + 1, p, c);
        assert!(over.is_none(), "{kind:?}");
    }
    let bus = r.core.create_bus(1.0).unwrap();
    let e = r.effect(bus, EffectKind::Lpf);
    assert!(r.core.bind_effect_param_index(e, 0, p, c).is_some());
    r.run(2);
    near(r.cutoff(e) / 500.0, 1.0);
}
