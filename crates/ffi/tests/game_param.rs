//! FFI のゲームパラメータ API の結合テスト。
//!
//! 音への効き方は core のテストで確かめる。ここでは境界の変換と結果コードを見る。
//! オーディオデバイスがない環境では `nezia_engine_new` が NULL を返すので skip する。

use nezia::*;

const NONE: u32 = u32::MAX;

fn def(name: Option<u32>) -> NeziaGameParamDef {
    NeziaGameParamDef {
        min_value: 0.0,
        max_value: 100.0,
        default_value: 0.0,
        rise_seconds: 0.1,
        fall_seconds: 0.1,
        name: name.unwrap_or(0),
        has_name: u8::from(name.is_some()),
        source: NEZIA_GAME_PARAM_SOURCE_GAME,
        _pad: [0; 2],
    }
}

#[test]
fn values_and_names() {
    let engine = nezia_engine_new();
    if engine.is_null() {
        return;
    }
    unsafe {
        let rpm = 0x1234_5678;
        let p = nezia_game_param_register(engine, &def(Some(rpm)));
        assert_ne!(p.index, NONE);
        assert_eq!(nezia_game_param_find(engine, rpm), p);
        assert_eq!(nezia_game_param_find(engine, 0).index, NONE);
        let register = |d: &NeziaGameParamDef| nezia_game_param_register(engine, d).index;
        assert_eq!(register(&def(Some(rpm))), NONE, "名前の重複");
        let mut bad = def(None);
        bad.source = 9;
        assert_eq!(register(&bad), NONE, "知らない source");
        let null = nezia_game_param_register(engine, std::ptr::null());
        assert_eq!(null.index, NONE);
        let mut auto = def(None);
        auto.source = NEZIA_GAME_PARAM_SOURCE_DISTANCE;
        let auto = nezia_game_param_register(engine, &auto);
        assert_ne!(auto.index, NONE);

        use NeziaResult::{InvalidArgument, InvalidHandle, NullPointer, Ok};
        assert_eq!(nezia_game_param_set(engine, p, 50.0), Ok);
        assert_eq!(nezia_game_param_set(engine, p, f32::NAN), InvalidArgument);
        assert_eq!(nezia_game_param_set(engine, auto, 1.0), InvalidHandle);
        let null = nezia_game_param_set(std::ptr::null_mut(), p, 1.0);
        assert_eq!(null, NullPointer);
        assert_eq!(nezia_game_param_set_by_name(engine, rpm, 50.0), Ok);
        let unknown = nezia_game_param_set_by_name(engine, 1, 50.0);
        assert_eq!(unknown, InvalidHandle);

        let e = nezia_emitter_create(engine);
        let clear = || nezia_emitter_clear_game_param(engine, e, p);
        assert_eq!(clear(), InvalidHandle, "上書きしていない");
        assert_eq!(nezia_emitter_set_game_param(engine, e, p, 1.0), Ok);
        assert_eq!(clear(), Ok);
        let named = nezia_emitter_set_game_param_by_name(engine, e, rpm, 1.0);
        assert_eq!((named, clear()), (Ok, Ok));
        let dead = NeziaEmitterId {
            index: 9999,
            generation: 0,
        };
        let values = [(e, 1.0), (dead, 1.0), (e, f32::NAN)]
            .map(|(emitter, value)| NeziaEmitterGameParam { emitter, value });
        let batch = |ptr, n| nezia_emitter_batch_set_game_param(engine, p, ptr, n);
        assert_eq!(batch(values.as_ptr(), 3), 1);
        assert_eq!(batch(std::ptr::null(), 0), 0);
        assert_eq!(batch(std::ptr::null(), 1), -1);
        assert_eq!(clear(), Ok);

        assert_eq!(nezia_game_param_unregister(engine, p), Ok);
        assert_eq!(nezia_game_param_unregister(engine, p), InvalidHandle);
        assert_eq!(nezia_game_param_find(engine, rpm).index, NONE);
        assert_ne!(register(&def(Some(rpm))), NONE, "名前は使い直せる");
        nezia_engine_free(engine);
    }
}

#[test]
fn curves_and_bus_bindings() {
    let engine = nezia_engine_new();
    if engine.is_null() {
        return;
    }
    unsafe {
        let p = nezia_game_param_register(engine, &def(None));
        let points = [-40.0_f32, 0.0];
        let curve = |target| nezia_game_param_curve_create(engine, target, points.as_ptr(), 2);
        let volume = curve(NEZIA_GAME_PARAM_TARGET_VOLUME);
        let raw = curve(NEZIA_GAME_PARAM_TARGET_EFFECT_PARAM);
        assert_ne!((volume.index, raw.index), (NONE, NONE));
        assert_eq!(curve(9).index, NONE, "知らない target");
        let empty = nezia_game_param_curve_create(engine, 0, std::ptr::null(), 0);
        assert_eq!(empty.index, NONE);

        let bus = nezia_bus_create(engine, 1.0);
        let gain = nezia_bus_bind_gain(engine, bus, p, volume);
        assert_ne!(gain.index, NONE);
        assert_eq!(nezia_bus_bind_gain(engine, bus, p, raw).index, NONE);
        let ok = NeziaResult::Ok;
        assert_eq!(nezia_game_param_unbind(engine, gain), ok);
        let twice = nezia_game_param_unbind(engine, gain);
        assert_eq!(twice, NeziaResult::InvalidHandle);

        let lpf = nezia_effect_add(
            engine,
            NeziaEffectTargetKind::Bus,
            bus,
            NeziaEffectKind::Lpf,
            NeziaEffectPosition::Pre,
        );
        let bind = |i| nezia_effect_bind_param(engine, lpf, i, p, raw);
        let cutoff = bind(0);
        assert_ne!(cutoff.index, NONE);
        assert_eq!(bind(0).index, NONE, "つなぎ済み");
        assert_eq!(bind(2).index, NONE, "LPF にない番号");
        assert_eq!(nezia_bus_destroy(engine, bus), ok);
        let gone = nezia_game_param_unbind(engine, cutoff);
        assert_eq!(gone, NeziaResult::InvalidHandle);

        assert_eq!(nezia_game_param_curve_destroy(engine, raw), ok);
        assert_eq!(
            nezia_game_param_curve_destroy(engine, raw),
            NeziaResult::InvalidHandle
        );
        nezia_engine_free(engine);
    }
}
