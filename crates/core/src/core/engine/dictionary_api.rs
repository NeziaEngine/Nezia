//! 名前 (論理 ID) の登録と、名前での呼び出し。設計は `docs/design/core/dictionary.md`。

use crate::dictionary::{LogicalId, NamedObject, RegisterNamesError};
use crate::emitter::EmitterId;
use crate::event::PlayingId;

use super::EngineCore;

impl EngineCore {
    fn is_object_live(&self, object: NamedObject) -> bool {
        match object {
            NamedObject::Event(e) => self.events.get(e).is_some(),
            NamedObject::Sound(s) => self.sound_objects.is_live(s),
        }
    }

    /// Event / サウンドオブジェクトに名前を付ける。
    pub fn register_names(
        &mut self,
        names: &[(LogicalId, NamedObject)],
    ) -> Result<(), RegisterNamesError> {
        let (events, sounds) = (&self.events, &self.sound_objects);
        self.dictionary.register(names, |o| match o {
            NamedObject::Event(e) => events.get(e).is_some(),
            NamedObject::Sound(s) => sounds.is_live(s),
        })
    }

    /// 名前が指す Event / サウンドオブジェクト。
    #[must_use]
    pub fn find_name(&self, name: LogicalId) -> Option<NamedObject> {
        self.dictionary
            .find(name)
            .filter(|&o| self.is_object_live(o))
    }

    /// 名前で Event を呼ぶ。検索は `update()` で行う。
    #[must_use]
    pub fn post_event_by_name(&mut self, name: LogicalId, emitter: EmitterId) -> Option<PlayingId> {
        if !self.emitters.is_live(emitter) {
            return None;
        }
        let playing = self.alloc_playing()?;
        let now = self.dsp_time_samples();
        self.control.frame.push(super::control::Request::PostName {
            playing,
            name,
            emitter,
            now,
            fence: self.fence,
        });
        Some(playing)
    }
}
