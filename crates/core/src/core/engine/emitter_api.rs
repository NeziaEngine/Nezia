//! エミッター (音を出す主体) の公開 API。設計は `docs/design/core/emitter.md`。
//!
//! 位置・速度・向き・gain・pitch は共有 atomic SoA に直接書く (コマンドを使わない)。
//! 反映は次のオーディオコールバック。生成・破棄の通知もサウンドスレッドへは送らない
//! (サウンドスレッドには「鳴っているエミッター」しか存在しない)。

use crate::command::Command;
use crate::emitter::{EmitterId, EmitterOverride, EmitterTransform, Field, OverrideRow};
use crate::spatial::CURVE_INDEX_NONE;

use super::EngineCore;

impl EngineCore {
    /// グローバルエミッター (位置を持たない音のためのエミッター、スロット 0) を返す。
    #[must_use]
    pub fn global_emitter(&self) -> EmitterId {
        self.emitters.global()
    }

    /// エミッターを生成する。上限 (`EngineConfig::max_emitters`) なら `None`。
    /// 位置は原点・静止・+Z 向き、gain / pitch は 1 で始まる。
    #[must_use]
    pub fn create_emitter(&mut self) -> Option<EmitterId> {
        let id = self.emitters.alloc()?;
        self.emitter_shared.reset(id.index);
        self.direct.emitters.reset_paused(id.index);
        Some(id)
    }

    /// エミッターを破棄する。`stop = true` なら鳴っている音を止め、`false` なら最後まで
    /// 鳴らす (撃ちっぱなしの再生は「生成 → 再生 → `destroy_emitter(id, false)`」で表す)。
    ///
    /// 破棄した時点で、そのエミッターへの再生・姿勢更新は受け付けなくなる。スロットは
    /// ボイスがすべて終わってから (`poll_notifications()` で) 再利用される。
    /// グローバルエミッター・無効な ID は `false`。
    pub fn destroy_emitter(&mut self, id: EmitterId, stop: bool) -> bool {
        if !self.emitters.destroy(id) {
            return false;
        }
        // 破棄より前に積まれた再生には上書きが効くよう、外すのも要求の順に行う。
        if self.switches.release_all(id) {
            self.control
                .frame
                .push(super::control::Request::ClearEmitterSwitches {
                    emitter_slot: id.index,
                });
        }
        self.params.emitter_destroyed(id.index);
        self.queue_command(Command::ReleaseEmitter {
            slot: id.index,
            stop,
        });
        true
    }

    /// エミッターの Source Override を置き換える (`EmitterOverride::default()` で解除)。
    ///
    /// 以後このエミッターで鳴らす音は、`Some` の項目だけ Clip の値の代わりに上書きの値を使う
    /// (鳴っている音は変わらない)。Inspector で値を変えたときに呼ぶ想定で、再生のたびに
    /// 渡す必要はない。エミッター・出力バス・カーブが無効なら `false`。
    pub fn set_emitter_override(&mut self, id: EmitterId, o: &EmitterOverride) -> bool {
        if !self.emitters.is_live(id) {
            return false;
        }
        if o.output_bus
            .is_some_and(|b| self.bus_routing.resolve_dense(b).is_none())
        {
            return false;
        }
        let curve_index = match o.curve {
            Some(c) => match self.curve_registry.resolve(c) {
                Some(i) => i,
                None => return false,
            },
            None => CURVE_INDEX_NONE,
        };
        let row = OverrideRow::from_override(o, curve_index);
        self.queue_command(Command::SetEmitterOverride {
            slot: id.index,
            row,
        });
        self.emitters
            .set_spatial_override(id.index, o.spatial.map(|s| s.enabled));
        true
    }

    /// エミッターが生きているか (破棄されていないか)。
    #[must_use]
    pub fn is_emitter_alive(&self, id: EmitterId) -> bool {
        self.emitters.is_live(id)
    }

    /// 位置・速度・向きをまとめて更新する (毎フレーム用)。無効な ID の要素は無視する。
    pub fn batch_set_emitter_transforms(&mut self, transforms: &[EmitterTransform]) {
        let emitters = &self.emitters;
        self.emitter_shared.set_transforms(
            transforms
                .iter()
                .filter(|t| emitters.is_live(t.emitter))
                .map(|t| (t.emitter.index, t.position, t.velocity, t.forward)),
        );
    }

    /// 位置を更新する。無効な ID なら `false`。
    pub fn set_emitter_position(&mut self, id: EmitterId, position: [f32; 3]) -> bool {
        self.set_emitter_vec(id, Field::PosX, position)
    }

    /// 速度 (m/s、ドップラー用) を更新する。無効な ID なら `false`。
    pub fn set_emitter_velocity(&mut self, id: EmitterId, velocity: [f32; 3]) -> bool {
        self.set_emitter_vec(id, Field::VelX, velocity)
    }

    /// 向き (サウンドコーン用、正規化不要) を更新する。無効な ID なら `false`。
    pub fn set_emitter_forward(&mut self, id: EmitterId, forward: [f32; 3]) -> bool {
        self.set_emitter_vec(id, Field::FwdX, forward)
    }

    /// エミッター単位の音量倍率。そのエミッターのすべてのボイスに掛かる。
    pub fn set_emitter_gain(&mut self, id: EmitterId, gain: f32) -> bool {
        self.set_emitter_scalar(id, Field::Gain, gain.max(0.0))
    }

    /// エミッター単位のピッチ倍率。そのエミッターのすべてのボイスに掛かる。
    pub fn set_emitter_pitch(&mut self, id: EmitterId, pitch: f32) -> bool {
        self.set_emitter_scalar(id, Field::Pitch, pitch.max(0.0))
    }

    fn set_emitter_vec(&mut self, id: EmitterId, field: Field, v: [f32; 3]) -> bool {
        if !self.emitters.is_live(id) {
            return false;
        }
        self.emitter_shared.set_vec(id.index, field, v);
        true
    }

    fn set_emitter_scalar(&mut self, id: EmitterId, field: Field, v: f32) -> bool {
        if !self.emitters.is_live(id) {
            return false;
        }
        self.emitter_shared.set(id.index, field, v);
        true
    }
}
