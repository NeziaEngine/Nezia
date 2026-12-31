use crate::command::Command;
use crate::effect::{
    EffectHost, EffectId, EffectKind, EffectParamId, EffectPosition, EffectTarget,
    MAX_EFFECTS_PER_BUS, MAX_LIMITERS,
};
use crate::entity::EntityId;
use crate::param::BusTarget;

use super::EngineCore;
use super::control::PlayingOp;

/// バスに付けたエフェクトの控え (制御側)。
#[derive(Debug, Clone, Copy)]
pub(crate) struct BusEffect {
    pub(super) kind: EffectKind,
    pub(super) bus: EntityId,
    pub(super) position: EffectPosition,
}

impl EngineCore {
    /// Compressor の所属バス。Compressor でなければ `None`。
    pub(super) fn compressor_bus(&self, id: EffectId) -> Option<EntityId> {
        self.bus_effects
            .get(&id)
            .filter(|e| e.kind == EffectKind::Compressor)
            .map(|e| e.bus)
    }

    /// バスのチェーンと、バス専用の種別の数に空きがあるか。バス専用の種別はボイスには
    /// 付かないので、控えの数がサウンドスレッドの数と一致する。
    fn has_bus_effect_room(&self, new: BusEffect) -> bool {
        let count =
            |f: &dyn Fn(&BusEffect) -> bool| self.bus_effects.values().filter(|e| f(e)).count();
        let limit = match new.kind {
            EffectKind::Reverb => self.max_reverbs,
            EffectKind::Compressor => self.max_compressors,
            EffectKind::Limiter => MAX_LIMITERS,
            EffectKind::Lpf | EffectKind::Hpf | EffectKind::PeakingEq => usize::MAX,
        };
        count(&|e| e.kind == new.kind) < limit
            && count(&|e| e.bus == new.bus && e.position == new.position) < MAX_EFFECTS_PER_BUS
    }

    /// バスに付いたエフェクトをすべて削除する (バスの削除の直前に呼ぶ)。
    pub(super) fn remove_bus_effects(&mut self, bus: EntityId) {
        let ids: Vec<EffectId> = self
            .bus_effects
            .iter()
            .filter(|(_, e)| e.bus == bus)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            let _ = self.remove_effect(id);
        }
    }

    /// 対象の指定チェーン末尾にエフェクトを追加する。
    ///
    /// 拒否されるケース (戻り値 `None`):
    /// - バスが無い / `EffectTarget::Playing` の Playing が終わっている
    /// - `EffectId` プール (`MAX_EFFECTS`) 枯渇
    /// - バスのチェーンが満杯 (`MAX_EFFECTS_PER_BUS`)
    /// - Reverb / Compressor (`EngineConfig::max_reverbs` / `max_compressors`) か Limiter の数が上限
    /// - Playing 対象の Reverb / Compressor / Limiter、`EffectPosition::Post`
    ///
    /// Playing 対象は ID をその場で返し、最初のボイスへの取り付けは `update()` で行う
    /// (そのときボイスが無ければ付けずに ID を返却する)。
    /// ボイスのチェーン満杯と LPF / HPF / PeakingEq の数の上限はサウンドスレッドで分かるため、
    /// そのときは ID を返したうえで、付けずに捨てる。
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
                if position == EffectPosition::Post
                    || matches!(
                        kind,
                        EffectKind::Reverb | EffectKind::Compressor | EffectKind::Limiter
                    )
                {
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
        self.bus_routing.resolve_dense(bus)?;
        let entry = BusEffect {
            kind,
            bus,
            position,
        };
        if !self.has_bus_effect_room(entry) {
            return None;
        }
        let id = self.effect_slots.alloc()?;
        let cmd = Command::SpawnEffect {
            id,
            target: EffectHost::Bus(bus),
            kind,
            algo,
            position,
        };
        self.queue_command(cmd);
        self.bus_effects.insert(id, entry);
        Some(id)
    }

    /// エフェクトを削除する。
    #[must_use]
    pub fn remove_effect(&mut self, id: EffectId) -> bool {
        self.unbind_param_targets(|t| matches!(t, BusTarget::Effect { id: e, .. } if e == id));
        self.queue_command(Command::DespawnEffect { id });
        self.bus_effects.remove(&id);
        // メインスレッド側 slot を即時解放 (audio thread からの delete 通知は出さない)。
        self.effect_slots.free(id);
        true
    }

    /// エフェクトを enable / disable する (1 コールバックかけてつなぐ)。
    /// オフの間は処理を飛ばし、オンに戻すと残響などは残さずに始める。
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
