//! 試聴用のゲームパラメータ。
//!
//! 定義は、使うところ (Clip・バス・エフェクト) と一緒に届く。名前で 1 つにまとめ、値は名前ごとに覚えておくので、
//! `SetGameParams` と定義のどちらが先に届いてもよい。値は全体に 1 つで、エミッターごとの値は持たない。
//!
//! すべてエンジンスレッドで呼ばれる。

use std::collections::HashMap;

use nezia_core::{
    ClipParam, ClipParams, GameParamCurveId, GameParamDef, GameParamId, GameParamTarget, LogicalId,
    MAX_CLIP_PARAMS, SoundEngine,
};

use crate::proto::v1 as pb;

#[derive(Default)]
pub struct Params {
    defined: HashMap<LogicalId, (GameParamDef, GameParamId)>,
    values: HashMap<LogicalId, f32>,
}

impl Params {
    /// 値を書く。まだ定義されていない名前なら `false` (定義が届いたときに使う)。
    pub fn set(&mut self, engine: &mut SoundEngine, name: &str, value: f32) -> bool {
        let name = LogicalId::from_name(name);
        self.values.insert(name, value);
        self.defined
            .get(&name)
            .is_some_and(|&(_, id)| engine.set_game_param(id, value))
    }

    /// 登録済みなら使い回す。定義が変わっていれば登録し直す (鳴っている音とロード済みのミキサーは、
    /// 前の定義のまま、そのときの値で止まる)。
    fn ensure(
        &mut self,
        engine: &mut SoundEngine,
        def: Option<&pb::GameParamDef>,
    ) -> Result<GameParamId, String> {
        let def = def.ok_or("param is required")?;
        if def.name.is_empty() {
            return Err("param name must not be empty".into());
        }
        let name = LogicalId::from_name(&def.name);
        let want = GameParamDef {
            rise_seconds: def.rise_seconds,
            fall_seconds: def.fall_seconds,
            ..GameParamDef::new(def.min, def.max, def.default_value)
        };
        let old = self.defined.get(&name).copied();
        if let Some((have, id)) = old
            && have == want
        {
            return Ok(id);
        }
        let id = engine.register_game_param(&want).ok_or_else(|| {
            format!(
                "param {:?}: invalid definition (min must be < max) or too many params",
                def.name
            )
        })?;
        if let Some((_, old)) = old {
            let _ = engine.unregister_game_param(old);
        }
        self.defined.insert(name, (want, id));
        if let Some(&v) = self.values.get(&name) {
            let _ = engine.set_game_param(id, v);
        }
        Ok(id)
    }

    /// 値を用意し、カーブを作る。カーブは、つないだらすぐ破棄してよい。
    pub fn connect(
        &mut self,
        engine: &mut SoundEngine,
        def: Option<&pb::GameParamDef>,
        target: GameParamTarget,
        points: &[f32],
    ) -> Result<(GameParamId, GameParamCurveId), String> {
        let id = self.ensure(engine, def)?;
        let curve = engine
            .create_game_param_curve(target, points)
            .ok_or("param curve needs 1 or more finite points")?;
        Ok((id, curve))
    }

    /// Clip のつなぎを `out` に書く。作ったカーブは `curves` に足す (失敗しても、呼び出し側が破棄する)。
    pub fn clip_links(
        &mut self,
        engine: &mut SoundEngine,
        clip: &pb::ClipParams,
        out: &mut ClipParams,
        curves: &mut Vec<GameParamCurveId>,
    ) -> Result<(), String> {
        if clip.params.len() > MAX_CLIP_PARAMS {
            return Err(format!("a clip can have at most {MAX_CLIP_PARAMS} params"));
        }
        for (i, link) in clip.params.iter().enumerate() {
            let target = match pb::GameParamTarget::try_from(link.target) {
                Ok(pb::GameParamTarget::Volume) => GameParamTarget::Volume,
                Ok(pb::GameParamTarget::Pitch) => GameParamTarget::Pitch,
                Ok(pb::GameParamTarget::LowPass) => GameParamTarget::LowPass,
                Err(_) => return Err(format!("clip params[{i}]: unknown target {}", link.target)),
            };
            let (param, curve) = self
                .connect(engine, link.param.as_ref(), target, &link.curve)
                .map_err(|e| format!("clip params[{i}]: {e}"))?;
            curves.push(curve);
            let _ = out.add_param(ClipParam { param, curve });
        }
        Ok(())
    }
}
