//! エフェクトの上限と、削除で枠が戻ることのテスト (デバイス不要)。

use crate::config::EngineConfig;
use crate::effect::{
    EffectId, EffectKind, EffectPosition, EffectTarget, MAX_EFFECTS_PER_BUS, MAX_LIMITERS,
    MAX_REVERBS,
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
    assert_eq!(got.len(), MAX_REVERBS);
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
