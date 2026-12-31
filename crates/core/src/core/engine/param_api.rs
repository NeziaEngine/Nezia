//! ゲームパラメータの公開 API。設計は `docs/design/core/game-parameter.md`。
//!
//! 値の書き込みは共有 atomic に直接書く。登録・解除とエミッターの上書きの付け外しだけが、再生と
//! 同じ要求の列を通る (「値を設定 → 再生」の順が守られる)。

use crate::command::Command;
use crate::emitter::EmitterId;
use crate::param::{GameParamCurveId, GameParamDef, GameParamId, GameParamTarget, ParamLinks};

use super::EngineCore;

impl EngineCore {
    /// 値の種類を登録する。定義が不正・上限 (`EngineConfig::max_game_params`) なら `None`。
    #[must_use]
    pub fn register_game_param(&mut self, def: &GameParamDef) -> Option<GameParamId> {
        let (id, cmd) = self.params.register(def)?;
        self.queue_command(Command::Param(cmd));
        Some(id)
    }

    /// 登録を解除する。鳴っている音は、そのときの値のまま鳴り続ける。
    pub fn unregister_game_param(&mut self, id: GameParamId) -> bool {
        let Some(cmd) = self.params.unregister(id) else {
            return false;
        };
        if let Some(cmd) = cmd {
            self.queue_command(Command::Param(cmd));
        }
        true
    }

    /// 全体の値を書く。範囲外は丸める。無効な ID・自動の値・NaN なら `false`。
    pub fn set_game_param(&mut self, id: GameParamId, value: f32) -> bool {
        self.params.set_global(id, value)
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

    /// 多数のエミッターの値をまとめて書く (毎フレーム用)。書けた数を返す。
    pub fn batch_set_emitter_game_param(
        &mut self,
        id: GameParamId,
        values: &[(EmitterId, f32)],
    ) -> usize {
        values
            .iter()
            .filter(|&&(emitter, value)| self.set_emitter_game_param(emitter, id, value))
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

    /// カーブを破棄する。使っている Clip と鳴っている音には影響しない。
    pub fn destroy_game_param_curve(&mut self, id: GameParamCurveId) -> bool {
        let Some(cmd) = self.params.destroy_curve(id) else {
            return false;
        };
        if let Some(cmd) = cmd {
            self.queue_command(Command::Param(cmd));
        }
        true
    }

    pub(super) fn release_param_links(&mut self, links: &ParamLinks) {
        let mut cmds = Vec::new();
        self.params.release_links(links, |c| cmds.push(c));
        for c in cmds {
            self.queue_command(Command::Param(c));
        }
    }
}
