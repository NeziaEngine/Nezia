//! Switch Group の公開 API。設計は `docs/design/core/container.md`。

use crate::emitter::EmitterId;
use crate::switch::SwitchGroupId;

use super::EngineCore;
use super::control::Request;

impl EngineCore {
    #[must_use]
    pub fn register_switch_group(&mut self, value: u16) -> Option<SwitchGroupId> {
        self.switches.register(value)
    }

    pub fn unregister_switch_group(&mut self, group: SwitchGroupId) -> bool {
        self.switches.unregister(group)
    }

    pub fn set_switch(&mut self, group: SwitchGroupId, value: u16) -> bool {
        if !self.switches.is_live(group) {
            return false;
        }
        self.control.frame.push(Request::Switch { group, value });
        true
    }

    pub fn set_emitter_switch(
        &mut self,
        emitter: EmitterId,
        group: SwitchGroupId,
        value: u16,
    ) -> bool {
        if !self.emitters.is_live(emitter) || !self.switches.is_live(group) {
            return false;
        }
        let Some(slot) = self.switches.reserve(emitter, group) else {
            return false;
        };
        self.control.frame.push(Request::EmitterSwitch {
            emitter_slot: emitter.index,
            slot,
            group,
            value: Some(value),
        });
        true
    }

    pub fn clear_emitter_switch(&mut self, emitter: EmitterId, group: SwitchGroupId) -> bool {
        if !self.emitters.is_live(emitter) || !self.switches.is_live(group) {
            return false;
        }
        if let Some(slot) = self.switches.release(emitter, group) {
            self.control.frame.push(Request::EmitterSwitch {
                emitter_slot: emitter.index,
                slot,
                group,
                value: None,
            });
        }
        true
    }
}
