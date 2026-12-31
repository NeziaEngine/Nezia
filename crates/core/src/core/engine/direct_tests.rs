//! 直接経路の停止と、Playing のスロットの再利用のテスト。
//!
//! デバイスを使わず、制御側の `pump()` とサウンドスレッドの `process()` を交互に呼ぶ。

use crate::config::EngineConfig;
use crate::event::{EventAction, PlayingId};
use crate::notification::Notification;
use crate::sound_object::{ClipParams, SequenceJoin, SequenceParams, SoundId};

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

/// 音源を解放された音が残らないこと。Addressables などで、鳴っているまま外されるとこうなる。
#[test]
fn unloading_a_buffer_ends_every_voice_that_uses_it() {
    let mut r = Rig::new();
    let g = r.core.global_emitter();
    let buf = r.core.load_from_pcm(&[0.5; 48_000], 1, 48_000);
    let mut p = ClipParams::new(buf);
    let once = r.core.register_clip(&p).unwrap();
    p.looping = true;
    let looping = r.core.register_clip(&p).unwrap();
    let sequence = r
        .core
        .register_sequence_continuous(
            &[once, once],
            &SequenceParams {
                join: SequenceJoin::Gap(0.0),
                looping: true,
            },
        )
        .unwrap();
    let mut all = Vec::new();
    for sound in [once, looping, sequence] {
        all.push(r.play(sound));
        let paused = r.play(sound);
        r.poll();
        r.process();
        assert!(r.core.pause_playing(paused));
        all.push(paused);
        // 予約したまま、まだ始まっていない音。
        all.push(
            r.core
                .play_sound_at_frame(sound, g, 1 << 40, 1.0, 1.0)
                .unwrap(),
        );
    }
    r.poll();
    r.process();
    r.poll();
    assert!(all.iter().all(|&p| r.core.is_playing_alive(p)));

    assert!(r.core.unload(buf));
    for _ in 0..3 {
        r.process();
        r.poll();
    }
    let left: Vec<_> = all.iter().map(|&p| r.core.is_playing_alive(p)).collect();
    assert_eq!(left, vec![false; all.len()], "残った再生がある");
    assert_eq!(r.core.active_source_count(), 0);
}

/// 空いた場所に次の音源が入っても、前の音源を使っていた音がそれを鳴らさないこと。
#[test]
fn a_voice_never_plays_the_buffer_that_reused_its_slot() {
    let mut r = Rig::new();
    let old = r.core.load_from_pcm(&[0.25; 48_000], 1, 48_000);
    let mut p = ClipParams::new(old);
    p.looping = true;
    let sound = r.core.register_clip(&p).unwrap();
    let playing = r.play(sound);
    let paused = r.play(sound);
    r.poll();
    assert!(r.process() != 0.0);
    assert!(r.core.pause_playing(paused));
    r.poll();
    r.process();

    // サウンドスレッドが動く前に、同じ場所へ別の音源を読み込む。
    assert!(r.core.unload(old));
    let new = r.core.load_from_pcm(&[0.75; 48_000], 1, 48_000);
    assert_eq!(new.index, old.index, "同じ場所が使い回される");
    r.poll();
    assert_eq!(r.process(), 0.0, "別の音源を鳴らしている");
    r.poll();
    assert!(!r.core.is_playing_alive(playing));
    assert!(!r.core.is_playing_alive(paused));

    // 新しい音源は、普通に鳴る。
    let sound = r.core.register_clip(&ClipParams::new(new)).unwrap();
    r.play(sound);
    r.poll();
    assert!(r.process() != 0.0);
}

/// 解放した音源を指したままの Clip を子に持つ Sequence も、別の音源を鳴らさないこと。
#[test]
fn a_sequence_skips_a_child_whose_slot_was_reused() {
    let mut r = Rig::new();
    let kept = r.core.load_from_pcm(&[0.25; 256], 1, 48_000);
    let gone = r.core.load_from_pcm(&[0.5; 256], 1, 48_000);
    let children = [kept, gone].map(|b| r.core.register_clip(&ClipParams::new(b)).unwrap());
    let sequence = r
        .core
        .register_sequence_continuous(
            &children,
            &SequenceParams {
                join: SequenceJoin::Gap(0.0),
                looping: true,
            },
        )
        .unwrap();
    r.play(sequence);
    r.poll();
    assert!(r.core.unload(gone));
    let new = r.core.load_from_pcm(&[-0.75; 256], 1, 48_000);
    assert_eq!(new.index, gone.index);
    for _ in 0..4 {
        r.poll();
        assert!(r.process() > 0.0, "別の音源を鳴らしている");
    }
}
