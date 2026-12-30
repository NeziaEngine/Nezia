//! 直接経路の停止と、Playing のスロットの再利用のテスト。
//!
//! デバイスを使わず、制御側の `pump()` とサウンドスレッドの `process()` を交互に呼ぶ。

use crate::config::EngineConfig;
use crate::event::{EventAction, PlayingId};
use crate::notification::Notification;
use crate::sound_object::{ClipParams, SoundId};

use super::EngineCore;
use super::audio_thread::AudioThread;

const BLOCK: usize = 512;

struct Rig {
    core: EngineCore,
    audio: AudioThread,
    notes: Vec<Notification>,
}

impl Rig {
    fn new() -> Self {
        let (core, audio) = EngineCore::build(&EngineConfig::default(), 48_000.0, 2);
        Self {
            core,
            audio,
            notes: Vec::new(),
        }
    }

    fn clip(&mut self, frames: usize) -> SoundId {
        let buf = self.core.load_from_pcm(&vec![0.5; frames], 1, 48_000);
        self.core.register_clip(&ClipParams::new(buf)).unwrap()
    }

    fn play(&mut self, sound: SoundId) -> PlayingId {
        let g = self.core.global_emitter();
        self.core.play_sound(sound, g, 1.0, 1.0).unwrap()
    }

    fn poll(&mut self) {
        self.core.pump();
        let mut got = Vec::new();
        self.core.take_notifications(&mut got);
        self.notes.append(&mut got);
    }

    /// 1 コールバックぶん描画し、最後のフレームの左チャンネルを返す。
    fn process(&mut self) -> f32 {
        let mut data = vec![0.0; BLOCK * 2];
        self.audio.process(&mut data);
        data[BLOCK * 2 - 2]
    }

    /// サウンドスレッドでは鳴り終わったが、終わりの通知がまだ届いていない Playing を作る。
    fn finished_but_not_reported(&mut self) -> PlayingId {
        let short = self.clip(100);
        let old = self.play(short);
        self.poll();
        self.process();
        assert!(
            self.core.is_playing_alive(old),
            "通知を取り込むまでは生きている"
        );
        old
    }
}

#[test]
fn late_stop_does_not_stop_the_next_playing_on_the_same_slot() {
    // AudioSource.Play() の「止めてから鳴らし直す」が、ちょうど鳴り終わった音に当たった場合。
    let mut r = Rig::new();
    let long = r.clip(48_000);
    let old = r.finished_but_not_reported();
    assert!(r.core.stop_playing(old, 0.0));
    r.poll(); // 次のコールバックより先に終わりを取り込み、スロットが空く
    let new = r.play(long);
    assert_eq!(new.index, old.index, "同じスロットが使い回される");
    r.poll();
    assert!(r.process() != 0.0, "停止より後に呼んだ再生は鳴る");
    r.poll();
    assert!(r.core.is_playing_alive(new));
    // 新しい再生への停止は、これまでどおり効く。
    assert!(r.core.stop_playing(new, 0.0));
    r.process();
    assert_eq!(r.process(), 0.0);
    r.poll();
    assert!(!r.core.is_playing_alive(new));
}

#[test]
fn late_stop_does_not_cancel_timed_actions_of_the_next_playing() {
    let mut r = Rig::new();
    let old = r.finished_but_not_reported();
    let event = r
        .core
        .register_event(&[EventAction::Notify {
            tag: 7,
            delay: 0.05,
        }])
        .unwrap();
    assert!(r.core.stop_playing(old, 0.0));
    r.poll();
    let g = r.core.global_emitter();
    let new = r.core.post_event(event, g).unwrap();
    assert_eq!(new.index, old.index);
    for _ in 0..10 {
        r.poll();
        r.process();
    }
    r.poll();
    assert!(
        r.notes
            .iter()
            .any(|n| matches!(n, Notification::UserNotify { tag: 7, .. })),
        "{:?}",
        r.notes
    );
}
