//! ゲームパラメータの公開 API。設計は `docs/design/core/game-parameter.md`。
//!
//! 値の書き込みは共有 atomic に直接書く。登録・解除とエミッターの上書きの付け外しだけが、再生と
//! 同じ要求の列を通る (「値を設定 → 再生」の順が守られる)。

use crate::command::Command;
use crate::dictionary::LogicalId;
use crate::effect::{EffectId, EffectParamId};
use crate::emitter::EmitterId;
use crate::entity::EntityId;
use crate::param::{
    BusTarget, GameParamBindingId, GameParamCurveId, GameParamDef, GameParamId, GameParamTarget,
    ParamCommand, ParamLinks,
};

use super::EngineCore;

impl EngineCore {
    /// 値の種類を登録する。定義が不正・上限 (`EngineConfig::max_game_params`) なら `None`。
    #[must_use]
    pub fn register_game_param(&mut self, def: &GameParamDef) -> Option<GameParamId> {
        let (id, cmd) = self.params.register(def)?;
        self.queue_command(Command::Param(cmd));
        Some(id)
    }

    /// 登録を解除する。鳴っている音とバスのつなぎは、そのときの値のまま残る。
    pub fn unregister_game_param(&mut self, id: GameParamId) -> bool {
        let Some(cmd) = self.params.unregister(id) else {
            return false;
        };
        if let Some(cmd) = cmd {
            self.queue_command(Command::Param(cmd));
        }
        true
    }

    /// 名前から ID を引く。登録されていなければ `None`。
    #[must_use]
    pub fn find_game_param(&self, name: LogicalId) -> Option<GameParamId> {
        self.params.find(name)
    }

    /// 全体の値を書く。範囲外は丸める。無効な ID・自動の値・NaN なら `false`。
    pub fn set_game_param(&mut self, id: GameParamId, value: f32) -> bool {
        self.params.set_global(id, value)
    }

    /// 名前で指定して全体の値を書く。名前がなければ `false`。登録簿を探すので、毎フレーム多数書く
    /// なら、先に [`Self::find_game_param`] で引いた ID を使う。
    pub fn set_game_param_by_name(&mut self, name: LogicalId, value: f32) -> bool {
        self.find_game_param(name)
            .is_some_and(|id| self.set_game_param(id, value))
    }

    /// エミッターの値を書く (全体の値より優先する)。無効な ID・自動の値・NaN、または上書きの上限
    /// (`EngineConfig::max_param_overrides`) なら `false`。
    pub fn set_emitter_game_param(
        &mut self,
        emitter: EmitterId,
        id: GameParamId,
        value: f32,
    ) -> bool {
        if !self.emitters.is_live(emitter) {
            return false;
        }
        match self.params.set_override(emitter.index, id, value) {
            Ok(cmd) => {
                if let Some(cmd) = cmd {
                    self.queue_command(Command::Param(cmd));
                }
                true
            }
            Err(()) => false,
        }
    }

    /// 名前で指定してエミッターの値を書く。名前がなければ `false`。
    pub fn set_emitter_game_param_by_name(
        &mut self,
        emitter: EmitterId,
        name: LogicalId,
        value: f32,
    ) -> bool {
        self.find_game_param(name)
            .is_some_and(|id| self.set_emitter_game_param(emitter, id, value))
    }

    /// 多数のエミッターの値をまとめて書く (毎フレーム用)。書けた数を返す。
    pub fn batch_set_emitter_game_param(
        &mut self,
        id: GameParamId,
        values: impl IntoIterator<Item = (EmitterId, f32)>,
    ) -> usize {
        values
            .into_iter()
            .filter(|&(emitter, value)| self.set_emitter_game_param(emitter, id, value))
            .count()
    }

    /// エミッターの値を外し、全体の値に戻す。上書きしていなければ `false`。
    pub fn clear_emitter_game_param(&mut self, emitter: EmitterId, id: GameParamId) -> bool {
        if !self.emitters.is_live(emitter) {
            return false;
        }
        let Some(cmd) = self.params.clear_override(emitter.index, id) else {
            return false;
        };
        self.queue_command(Command::Param(cmd))
    }

    /// つなぎのカーブを作る。`points` は値の範囲に等間隔で並べた縦軸の値で、単位は `target` で
    /// 決まる。点が無い・有限でない値がある・上限 (`MAX_PARAM_CURVES`) なら `None`。
    #[must_use]
    pub fn create_game_param_curve(
        &mut self,
        target: GameParamTarget,
        points: &[f32],
    ) -> Option<GameParamCurveId> {
        self.params.create_curve(target, points)
    }

    /// カーブを破棄する。使っている Clip・バスのつなぎと、鳴っている音には影響しない。
    pub fn destroy_game_param_curve(&mut self, id: GameParamCurveId) -> bool {
        let Some(cmd) = self.params.destroy_curve(id) else {
            return false;
        };
        if let Some(cmd) = cmd {
            self.queue_command(Command::Param(cmd));
        }
        true
    }

    /// 値をバスの音量につなぐ。カーブ (`GameParamTarget::Volume`) の音量を、`set_bus_gain` や
    /// Snapshot で決まる音量に掛ける。同じバスに複数つなぐと、すべて掛ける。
    ///
    /// バスは全体の値だけを使う (エミッターの値は効かない。自動の値は `default` になる)。
    /// 無効な ID・カーブの種類違い・上限 (`MAX_BUS_PARAMS`、エフェクトと合計) なら `None`。
    /// バスを削除すると外れる。
    #[must_use]
    pub fn bind_bus_gain(
        &mut self,
        bus: EntityId,
        param: GameParamId,
        curve: GameParamCurveId,
    ) -> Option<GameParamBindingId> {
        self.bus_routing.resolve_dense(bus)?;
        self.bind_bus(BusTarget::Gain(bus), param, curve)
    }

    /// 値をバスのエフェクトのパラメータにつなぐ。つないでいる間は、カーブ
    /// (`GameParamTarget::EffectParam`) の値が `set_effect_param` と Snapshot より優先する。
    ///
    /// 使う値と上限は [`Self::bind_bus_gain`] と同じ。バスに付いたエフェクトでない、種別が `P` と
    /// 違う、そのパラメータにつなぎがあるときも `None`。エフェクトを削除すると外れる。
    #[must_use]
    pub fn bind_effect_param<P: EffectParamId>(
        &mut self,
        effect: EffectId,
        effect_param: P,
        param: GameParamId,
        curve: GameParamCurveId,
    ) -> Option<GameParamBindingId> {
        self.bus_effects
            .get(&effect)
            .filter(|e| e.kind == P::KIND)?;
        self.bind_effect_param_index(effect, effect_param.as_u8(), param, curve)
    }

    /// [`Self::bind_effect_param`] の、パラメータを番号で指定する版 (FFI などの統合層用)。番号の意味は
    /// エフェクトの種別で決まる (`LpfParam` などの値)。その種別にない番号なら `None`。
    #[must_use]
    pub fn bind_effect_param_index(
        &mut self,
        effect: EffectId,
        effect_param: u8,
        param: GameParamId,
        curve: GameParamCurveId,
    ) -> Option<GameParamBindingId> {
        self.bus_effects
            .get(&effect)
            .filter(|e| effect_param < e.kind.param_count())?;
        let target = BusTarget::Effect {
            id: effect,
            param: effect_param,
        };
        self.bind_bus(target, param, curve)
    }

    fn bind_bus(
        &mut self,
        target: BusTarget,
        param: GameParamId,
        curve: GameParamCurveId,
    ) -> Option<GameParamBindingId> {
        let (id, cmd) = self.params.bind_bus(target, param, curve)?;
        self.queue_command(Command::Param(cmd));
        Some(id)
    }

    /// バスのつなぎを外す。音量は元に戻り、エフェクトのパラメータは最後の値のまま残る。
    pub fn unbind_game_param(&mut self, id: GameParamBindingId) -> bool {
        let mut cmds = Vec::new();
        let ok = self.params.unbind_bus(id, |c| cmds.push(c));
        self.queue_param_commands(cmds);
        ok
    }

    pub(super) fn unbind_param_targets(&mut self, gone: impl Fn(BusTarget) -> bool) {
        let mut cmds = Vec::new();
        self.params.unbind_targets(gone, |c| cmds.push(c));
        self.queue_param_commands(cmds);
    }

    fn queue_param_commands(&mut self, cmds: Vec<ParamCommand>) {
        for c in cmds {
            self.queue_command(Command::Param(c));
        }
    }

    pub(super) fn release_param_links(&mut self, links: &ParamLinks) {
        let mut cmds = Vec::new();
        self.params.release_links(links, |c| cmds.push(c));
        self.queue_param_commands(cmds);
    }
}
