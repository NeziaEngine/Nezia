//! エフェクトの上限と、削除で枠が戻ることのテスト (デバイス不要)。

use crate::config::{
    DEFAULT_MAX_BUSES, DEFAULT_MAX_COMPRESSORS, DEFAULT_MAX_REVERBS, EngineConfig,
};
use crate::effect::{
    EffectId, EffectKind, EffectPosition, EffectTarget, MAX_EFFECTS_PER_BUS, MAX_LIMITERS,
};
use crate::entity::EntityId;

use super::EngineCore;

fn core() -> EngineCore {
    EngineCore::build(&EngineConfig::default(), 48_000.0, 2).0
}

fn add(e: &mut EngineCore, bus: EntityId, kind: EffectKind) -> Option<EffectId> {
    e.add_effect(EffectTarget::Bus(bus), kind, EffectPosition::Pre)
}

/// `kind` を上限まで付け、付いた数を返す (1 バスに 1 個ずつ)。
fn fill(e: &mut EngineCore, kind: EffectKind) -> Vec<(EntityId, EffectId)> {
    let mut got = Vec::new();
    while let Some(bus) = e.create_bus(1.0) {
        match add(e, bus, kind) {
            Some(id) => got.push((bus, id)),
            None => break,
        }
    }
    got
}

#[test]
fn over_the_limit_is_refused_and_removal_makes_room() {
    let mut e = core();
    let got = fill(&mut e, EffectKind::Reverb);
    assert_eq!(got.len(), DEFAULT_MAX_REVERBS);
    let master = e.master_bus();
    assert!(add(&mut e, master, EffectKind::Reverb).is_none());
    assert!(e.remove_effect(got[0].1));
    assert!(add(&mut e, master, EffectKind::Reverb).is_some());
    assert!(add(&mut e, master, EffectKind::Reverb).is_none());
}

#[test]
fn destroying_a_bus_returns_its_effects() {
    let mut e = core();
    let got = fill(&mut e, EffectKind::Limiter);
    assert_eq!(got.len(), MAX_LIMITERS);
    assert!(e.destroy_bus(got[0].0));
    let master = e.master_bus();
    let id = add(&mut e, master, EffectKind::Limiter);
    assert!(id.is_some());
    // 消えたバスのエフェクトを後から外しても、枠を再利用した側には影響しない。
    let _ = e.remove_effect(got[0].1);
    assert!(add(&mut e, master, EffectKind::Limiter).is_none());
}

#[test]
fn a_full_chain_or_a_missing_bus_is_refused() {
    let mut e = core();
    let bus = e.create_bus(1.0).unwrap();
    for _ in 0..MAX_EFFECTS_PER_BUS {
        assert!(add(&mut e, bus, EffectKind::Lpf).is_some());
    }
    assert!(add(&mut e, bus, EffectKind::Lpf).is_none());
    let post = e.add_effect(
        EffectTarget::Bus(bus),
        EffectKind::Lpf,
        EffectPosition::Post,
    );
    assert!(post.is_some(), "Post は別のチェーン");
    assert!(e.destroy_bus(bus));
    assert!(add(&mut e, bus, EffectKind::Lpf).is_none());
}

/// ボイスに付けられない種別は、ID を発行せずに断る。
#[test]
fn bus_only_effects_are_refused_on_a_playing() {
    let mut e = core();
    let buffer = e.load_from_pcm(&[0.0; 480], 1, 48_000);
    let clip = e.register_clip(&crate::ClipParams::new(buffer)).unwrap();
    let emitter = e.global_emitter();
    let playing = e.play_sound(clip, emitter, 1.0, 1.0).unwrap();
    let mut on = |kind, position| e.add_effect(EffectTarget::Playing(playing), kind, position);
    for kind in [
        EffectKind::Reverb,
        EffectKind::Compressor,
        EffectKind::Limiter,
    ] {
        assert!(on(kind, EffectPosition::Pre).is_none());
    }
    assert!(on(EffectKind::Lpf, EffectPosition::Post).is_none());
    assert!(on(EffectKind::Lpf, EffectPosition::Pre).is_some());
}

#[test]
fn limits_follow_the_config() {
    let config = EngineConfig {
        max_buses: 6,
        max_reverbs: 0,
        max_compressors: 5,
        ..EngineConfig::default()
    };
    let mut e = EngineCore::build(&config, 48_000.0, 2).0;
    let master = e.master_bus();
    assert!(add(&mut e, master, EffectKind::Reverb).is_none());
    // マスターを含めて 6 本なので、作れるのは 5 本。
    assert_eq!(fill(&mut e, EffectKind::Compressor).len(), 5);
    assert!(e.create_bus(1.0).is_none());
    assert!(add(&mut e, master, EffectKind::Compressor).is_none());
}

#[test]
fn the_default_config_stays_within_its_memory_budget() {
    let config = EngineConfig::default();
    let budget = config.memory_budget(48_000, 2).unwrap();
    // 配列の大きさを桁で間違えるような事故を見つけるための、余裕のある上限。
    assert!(budget.fixed_bytes < 5_000_000, "{budget:?}");
    assert_eq!(budget.capture_bytes, 384_000);

    // 上限まで使っても、録音を有効にするまで増えない。
    // 要求の待ち列は 1 フレームの要求数に応じて伸びるので、毎フレーム送って小さく保つ。
    let (mut e, mut audio) = EngineCore::build(&config, 48_000.0, 2);
    let mut out = [0.0; 128];
    let mut frame = |e: &mut EngineCore| {
        e.pump();
        audio.process(&mut out);
    };
    let before = e.memory_stats().graph_bytes;
    for _ in 0..DEFAULT_MAX_COMPRESSORS {
        let bus = e.create_bus(1.0).unwrap();
        assert!(add(&mut e, bus, EffectKind::Compressor).is_some());
        assert!(add(&mut e, bus, EffectKind::Reverb).is_some());
        frame(&mut e);
    }
    while e.create_bus(1.0).is_some() {
        frame(&mut e);
    }
    assert_eq!(e.bus_routing.len(), DEFAULT_MAX_BUSES);
    let used = e.memory_stats().graph_bytes;
    assert!(used - before < 4 * 1024, "{}", used - before);
    assert!(e.enable_master_capture().is_some());
    let with_capture = e.memory_stats().graph_bytes;
    assert_eq!(with_capture - used, budget.capture_bytes);
}

/// 1 個増やしたときの増え方が、`EngineConfig` の説明と合っている。
#[test]
fn budget_grows_with_each_limit() {
    let base = EngineConfig::default();
    let bytes = |c: EngineConfig| c.memory_budget(48_000, 2).unwrap().fixed_bytes;
    let of = |c| bytes(c) - bytes(base);
    let bus = of(EngineConfig {
        max_buses: base.max_buses + 1,
        ..base
    });
    let reverb = of(EngineConfig {
        max_reverbs: base.max_reverbs + 1,
        ..base
    });
    let compressor = of(EngineConfig {
        max_compressors: base.max_compressors + 1,
        ..base
    });
    assert!((32_768..34_000).contains(&bus), "{bus}");
    assert!((101_000..103_500).contains(&reverb), "{reverb}");
    assert!((32_768..33_500).contains(&compressor), "{compressor}");
}

#[test]
#[ignore = "予算の表を書くときに手で流す"]
fn print_budgets() {
    let d = EngineConfig::default();
    let old = EngineConfig {
        max_buses: 64,
        max_reverbs: 16,
        max_compressors: 16,
        ..d
    };
    for (name, c) in [("default", d), ("64/16/16", old)] {
        println!("{name}: {:?}", c.memory_budget(48_000, 2).unwrap());
    }
}
