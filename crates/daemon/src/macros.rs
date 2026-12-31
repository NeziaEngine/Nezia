//! 意図マクロ (`nezia-authoring-core`) を proto に詰め替える。エンジンには触れない。

use nezia_authoring_core::macros::{EffectSetting, MACROS, find};
use nezia_core::EffectKind;

use crate::proto::v1::{self as pb, effect_def::Params};

const MAX_POINTS: u32 = 4096;

pub fn list() -> pb::ListMacrosResponse {
    pb::ListMacrosResponse {
        macros: MACROS
            .iter()
            .map(|m| pb::MacroInfo {
                name: m.name.into(),
                label: m.label.into(),
                description: m.description.into(),
                sound: m.on_sound,
                sound_low_pass_link: m.low_pass_link,
            })
            .collect(),
    }
}

pub fn resolve(req: &pb::ResolveMacroRequest) -> Result<pb::ResolveMacroResponse, String> {
    let m = find(&req.name).ok_or_else(|| {
        let names: Vec<_> = MACROS.iter().map(|m| m.name).collect();
        format!(
            "unknown macro {:?} (one of: {})",
            req.name,
            names.join(", ")
        )
    })?;
    if !(0.0..=1.0).contains(&req.amount) {
        return Err("amount must be in 0..=1".into());
    }
    if req.points == 1 || req.points > MAX_POINTS {
        return Err(format!("points must be 0 or 2..={MAX_POINTS}"));
    }
    Ok(pb::ResolveMacroResponse {
        effects: m
            .resolve(req.amount)
            .iter()
            .map(to_effect_def)
            .collect::<Result<_, _>>()?,
        curves: m
            .curves(req.points as usize)
            .into_iter()
            .map(|c| pb::MacroCurve {
                effect: c.effect as u32,
                effect_param: c.param.into(),
                curve: c.points,
            })
            .collect(),
    })
}

fn to_effect_def(e: &EffectSetting) -> Result<pb::EffectDef, String> {
    let params = match (e.kind, e.params.as_slice()) {
        (EffectKind::Lpf, &[cutoff, q]) => Params::LowPass(pb::LowPassParams { cutoff, q }),
        (EffectKind::Hpf, &[cutoff, q]) => Params::HighPass(pb::HighPassParams { cutoff, q }),
        (EffectKind::Reverb, &[room_size, damping, wet, dry, width]) => {
            Params::Reverb(pb::ReverbParams {
                room_size,
                damping,
                wet,
                dry,
                width,
            })
        }
        (kind, _) => return Err(format!("{kind:?} cannot be used from a macro yet")),
    };
    Ok(pb::EffectDef {
        // サウンドのエフェクトは Pre だけが鳴る。バスでも同じ設定を使えるように揃える。
        position: pb::ChainPosition::Pre as i32,
        enabled: true,
        params: Some(params),
        links: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(name: &str, amount: f32, points: u32) -> pb::ResolveMacroRequest {
        pb::ResolveMacroRequest {
            name: name.into(),
            amount,
            points,
        }
    }

    /// 同梱のマクロはすべて proto のエフェクトにでき、表の番号は実在する項目を指す。
    #[test]
    fn every_macro_converts() {
        for m in list().macros {
            let r = resolve(&request(&m.name, 0.5, 64)).unwrap();
            assert!(!r.effects.is_empty() && !r.curves.is_empty());
            for c in &r.curves {
                assert!((c.effect as usize) < r.effects.len());
                assert_eq!(c.curve.len(), 64);
            }
        }
    }

    #[test]
    fn values_land_in_the_named_fields() {
        let r = resolve(&request("distance", 1.0, 0)).unwrap();
        let Some(Params::Reverb(p)) = &r.effects[1].params else {
            panic!("{:?}", r.effects);
        };
        assert_eq!((p.wet, p.dry, p.width), (0.5, 0.35, 1.0));
        assert!(r.curves.is_empty());
    }

    #[test]
    fn rejects_bad_requests() {
        for (name, amount, points) in [
            ("nope", 0.5, 0),
            ("muffle", -0.1, 0),
            ("muffle", 1.1, 0),
            ("muffle", f32::NAN, 0),
            ("muffle", 0.5, 1),
            ("muffle", 0.5, MAX_POINTS + 1),
        ] {
            assert!(resolve(&request(name, amount, points)).is_err());
        }
    }
}
