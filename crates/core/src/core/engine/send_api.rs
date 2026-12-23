//! Send (副ルート) 関連の公開 API。
//!
//! - `add_send`: バス → バスの Send (Phase 3-3 PR1)
//! - `add_send_to_compressor`: バス → Compressor sidechain 入力の Send (Phase 3-3 PR2)
//! - `bind_compressor_sidechain`: Compressor の sidechain 駆動を on/off

use crate::bus::{SendId, SendPosition};
use crate::command::{Command, SendDestination};
use crate::core::bus_routing::SendEdge;
use crate::effect::EffectId;
use crate::entity::EntityId;

use super::SoundEngine;

/// 取り付け先のボイスがまだ決まっていない Playing 起点 Send の印 (どのボイスとも一致しない)。
const PENDING_VOICE: EntityId = EntityId {
    index: u32::MAX,
    generation: u32::MAX,
};

impl SoundEngine {
    /// バス → バスの Send を作成する。
    ///
    /// 失敗ケース (返り値 `None`):
    /// - `src` または `dst` が無効
    /// - `src` がマスターバス (マスターから出ていく Send は禁止)
    /// - サイクルが生じる
    /// - `MAX_SENDS` プール枯渇 / `MAX_SENDS_PER_BUS` 超過
    pub fn add_send(
        &mut self,
        src: EntityId,
        dst: EntityId,
        position: SendPosition,
        gain: f32,
    ) -> Option<SendId> {
        if src == self.bus_routing.master_bus_id {
            return None;
        }
        if src == dst {
            return None;
        }
        let src_dense = self.bus_routing.resolve_dense(src)?;
        let dst_dense = self.bus_routing.resolve_dense(dst)?;

        if self
            .bus_routing
            .would_create_send_cycle(src.index, dst.index)
        {
            return None;
        }

        let send_id = self.send_slots.alloc()?;

        let edge = SendEdge {
            send_id,
            src_entity: src.index,
            dst_entity: dst.index,
        };
        if !self.bus_routing.add_send(edge) {
            self.send_slots.free(send_id);
            return None;
        }
        let order = self.bus_routing.compute_process_order();

        self.queue_command(Command::AddSend {
            id: send_id,
            src_dense,
            dst: SendDestination::Bus { dense: dst_dense },
            position,
            gain,
        });
        self.push_process_order(&order);

        Some(send_id)
    }

    /// バス → Compressor sidechain 入力の Send を作成する (Phase 3-3 PR2)。
    ///
    /// 内部的には Compressor の所属バスへの DAG エッジとしてサイクル検出 + topo sort に
    /// 反映される (sidechain trigger として src バスは Compressor 所属バスより先に処理される
    /// 必要があるため)。実際の信号は audio thread で `CompressorWorld.sidechain_buffer` に
    /// 加算ミックスされ、内部検波ではなくこの buffer が検波器入力に使われる
    /// (`use_sidechain` フラグが自動で true になる)。
    ///
    /// 失敗ケース (返り値 `None`):
    /// - `src` がマスターバスまたは無効
    /// - `compressor` が `EffectKind::Compressor` でない / 所属バスが追跡されていない
    /// - サイクルが生じる
    /// - `MAX_SENDS` プール枯渇 / `MAX_SENDS_PER_BUS` 超過
    pub fn add_send_to_compressor(
        &mut self,
        src: EntityId,
        compressor: EffectId,
        position: SendPosition,
        gain: f32,
    ) -> Option<SendId> {
        if src == self.bus_routing.master_bus_id {
            return None;
        }
        let owner_bus = self.compressor_owners.get(&compressor).copied()?;
        if src == owner_bus {
            return None;
        }
        let src_dense = self.bus_routing.resolve_dense(src)?;
        // owner_bus は dense は使わないが存在チェックのために resolve する。
        self.bus_routing.resolve_dense(owner_bus)?;

        if self
            .bus_routing
            .would_create_send_cycle(src.index, owner_bus.index)
        {
            return None;
        }

        let send_id = self.send_slots.alloc()?;

        let edge = SendEdge {
            send_id,
            src_entity: src.index,
            // sidechain Send は audio thread の信号フロー上は別チャネルだが、
            // topo sort 上は「src は owner_bus より先に処理される必要がある」ので owner_bus
            // への論理エッジとして登録する。
            dst_entity: owner_bus.index,
        };
        if !self.bus_routing.add_send(edge) {
            self.send_slots.free(send_id);
            return None;
        }
        let order = self.bus_routing.compute_process_order();

        self.queue_command(Command::AddSend {
            id: send_id,
            src_dense,
            dst: SendDestination::CompressorSidechain { effect: compressor },
            position,
            gain,
        });
        self.push_process_order(&order);

        Some(send_id)
    }

    /// Compressor の sidechain 駆動を on/off する。
    /// - `enabled = true`: 紐付けられた Send (`add_send_to_compressor` で貼ったもの) からの
    ///   信号を検波器入力に使う。
    /// - `enabled = false`: 内部検波 (自バスの post-fader 信号) に戻す。
    ///
    /// `add_send_to_compressor` は内部で自動的に sidechain を有効化するため、後から無効化
    /// したい場合や、Send は維持したまま一時的に内部検波へ切替たい場合に呼ぶ。
    #[must_use]
    pub fn bind_compressor_sidechain(&mut self, compressor: EffectId, enabled: bool) -> bool {
        if !self.compressor_owners.contains_key(&compressor) {
            return false;
        }
        self.queue_command(Command::SetCompressorSidechainEnabled {
            id: compressor,
            enabled,
        })
    }

    /// Playing 起点 Send の ID を予約する (ゲーム側、`add_playing_send*`)。付ける先のボイスは
    /// `update()` で決まるが、予約した時点で `set_send_gain` / `remove_send` を受け付ける
    /// (それらの要求は取り付けより後に積まれるので、順番どおりに当たる)。
    pub(super) fn reserve_source_send(&mut self, id: SendId) {
        if let Some(slot) = self.source_sends.get_mut(id.index as usize) {
            *slot = Some((id, PENDING_VOICE));
        }
    }

    /// 予約した Send をボイスに付ける (制御側、`add_playing_send*` の解決)。`voice` が `None`
    /// (発音に失敗した・もう終わった) なら予約を解く。解決の前に `remove_send` 済みなら何もしない。
    /// `voice` が既に終わっていればサウンドスレッドが無視し、ボイス終了の経路で自動解放される。
    pub(super) fn attach_source_send(
        &mut self,
        id: SendId,
        voice: Option<EntityId>,
        dst: SendDestination,
        position: SendPosition,
        gain: f32,
    ) {
        if !self.is_source_send(id) {
            return;
        }
        let Some(src) = voice else {
            if let Some(slot) = self.source_sends.get_mut(id.index as usize) {
                *slot = None;
            }
            self.send_slots.free(id);
            return;
        };
        self.emit(Command::AddSourceSend {
            id,
            src_entity: src,
            dst,
            position,
            gain,
        });
        if let Some(slot) = self.source_sends.get_mut(id.index as usize) {
            *slot = Some((id, src));
        }
        self.mark_source_has_sends(src);
    }

    /// `id` がソース起点 Send (= `source_sends` ミラーに存在) か判定するヘルパ。
    fn is_source_send(&self, id: SendId) -> bool {
        self.source_sends
            .get(id.index as usize)
            .and_then(|s| s.as_ref())
            .map(|(sid, _)| sid.generation == id.generation)
            .unwrap_or(false)
    }

    /// Send を削除する。stale な SendId なら `false`。
    #[must_use]
    pub fn remove_send(&mut self, id: SendId) -> bool {
        // バス起点 → 既存ロジック (DAG 反映 + topo sort 再計算)。
        if self.bus_routing.send(id).is_some() {
            self.bus_routing.remove_send(id);
            let order = self.bus_routing.compute_process_order();

            self.queue_command(Command::RemoveSend { id });
            self.push_process_order(&order);
            self.send_slots.free(id);
            return true;
        }
        // ソース起点 → DAG / topo sort に絡まないので command + slot 解放のみ。
        if self.is_source_send(id) {
            self.queue_command(Command::RemoveSend { id });
            if let Some(slot) = self.source_sends.get_mut(id.index as usize) {
                *slot = None;
            }
            self.send_slots.free(id);
            return true;
        }
        false
    }

    /// Send の gain を設定する。
    #[must_use]
    pub fn set_send_gain(&mut self, id: SendId, gain: f32) -> bool {
        if self.bus_routing.send(id).is_none() && !self.is_source_send(id) {
            return false;
        }
        self.queue_command(Command::SetSendGain { id, gain })
    }

    /// Send のタップ位置 (Pre-Fader / Post-Fader) を変更する。
    #[must_use]
    pub fn set_send_position(&mut self, id: SendId, position: SendPosition) -> bool {
        if self.bus_routing.send(id).is_none() && !self.is_source_send(id) {
            return false;
        }
        self.queue_command(Command::SetSendPosition { id, position })
    }

    /// ボイスが Source 起点 Send を持つことを記録する (終了時の解放対象を絞るため)。
    fn mark_source_has_sends(&mut self, src: EntityId) {
        let i = src.index as usize;
        if let Some(w) = self.source_has_sends.get_mut(i / 64) {
            *w |= 1u64 << (i % 64);
        }
    }
}
