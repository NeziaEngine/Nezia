use crate::command::Command;
use crate::effect::{
    EffectHost, EffectId, EffectKind, EffectParamId, EffectPosition, EffectTarget,
};

use super::SoundEngine;
use super::control::PlayingOp;

impl SoundEngine {
    /// 対象の指定チェーン末尾にエフェクトを追加する。
    ///
    /// 拒否されるケース (戻り値 `None`):
    /// - `EffectTarget::Playing` の Playing が終わっている
    /// - `EffectId` プール (`MAX_EFFECTS`) 枯渇
    ///
    /// Playing 対象は ID をその場で返し、最初のボイスへの取り付けは `update()` で行う
    /// (そのときボイスが無ければ付けずに ID を返却する)。
    /// - サウンドスレッド側で対象が解決できない / チェーン満杯 / 種別 World 上限
    ///   (sound thread で発生した時点で silently drop され、main 視点では成功として返る)
    ///
    /// Playing 対象 (ボイスに付く) + `EffectKind::Reverb` は Phase 2-3 時点での暫定制約として拒否される。
    /// Wwise / FMOD / Unity いずれも per-voice Reverb は技術的には可能だが、業界標準の運用は
    /// **Aux Bus + Send/Return で 1 個の Reverb を全ソースで共有**する形であり、per-voice は
    /// ほぼ使われない。NEZIA も Phase 3-3 で Send/Return が入った時点で同じ標準パターンが
    /// 組めるようになり、Source 単位 Reverb の直接挿入機能を別途追加する必要はない。
    ///
    /// `EffectPosition::Post` は Playing 対象では Phase 2-3 (PR 1) では未実装 (Post-Spatial chain
    /// の信号フロー統合は PR 2 で対応)。
    #[must_use]
    pub fn add_effect(
        &mut self,
        target: EffectTarget,
        kind: EffectKind,
        position: EffectPosition,
    ) -> Option<EffectId> {
        self.add_effect_with_algo(target, kind, 0, position)
    }

    /// 物理アルゴリズムを直接指定して追加する (手動オーバーライド用)。
    /// Phase 2-3 では各種別 1 アルゴリズムなので `algo` は常に 0。
    #[must_use]
    pub fn add_effect_with_algo(
        &mut self,
        target: EffectTarget,
        kind: EffectKind,
        algo: u8,
        position: EffectPosition,
    ) -> Option<EffectId> {
        let bus = match target {
            EffectTarget::Bus(bus) => bus,
            EffectTarget::Playing(playing) => {
                // ボイスへの取り付けは `update()` で (同じフレームの再生の後に当たる)。
                if !self.playings.is_live(playing) {
                    return None;
                }
                let id = self.effect_slots.alloc()?;
                self.queue_playing(
                    playing,
                    PlayingOp::Effect {
                        id,
                        kind,
                        algo,
                        position,
                    },
                );
                return Some(id);
            }
        };
        let id = self.effect_slots.alloc()?;
        let cmd = Command::SpawnEffect {
            id,
            target: EffectHost::Bus(bus),
            kind,
            algo,
            position,
        };
        self.queue_command(cmd);
        // Phase 3-3 PR2: Compressor のオーナーバスを記録 (sidechain Send の DAG エッジ用)。
        if matches!(kind, EffectKind::Compressor) {
            self.compressor_owners.insert(id, bus);
        }
        Some(id)
    }

    /// エフェクトを削除する。
    #[must_use]
    pub fn remove_effect(&mut self, id: EffectId) -> bool {
        self.queue_command(Command::DespawnEffect { id });
        // Phase 3-3 PR2: Compressor だった場合 owner マップから除去。
        self.compressor_owners.remove(&id);
        // メインスレッド側 slot を即時解放 (audio thread からの delete 通知は出さない)。
        self.effect_slots.free(id);
        true
    }

    /// エフェクトを enable / disable する (状態は保持、apply_chain でスキップされる)。
    #[must_use]
    pub fn set_effect_enabled(&mut self, id: EffectId, enabled: bool) -> bool {
        self.queue_command(Command::SetEffectEnabled { id, enabled })
    }

    /// 型安全なパラメータ設定。
    /// 例: `engine.set_effect_param(eff, LpfParam::Cutoff, 1000.0);`
    #[must_use]
    pub fn set_effect_param<P: EffectParamId>(
        &mut self,
        id: EffectId,
        param: P,
        value: f32,
    ) -> bool {
        self.queue_command(Command::SetEffectParam {
            id,
            param: param.as_u8(),
            value,
        })
    }
}
