//! 停止・一時停止の公開 API (直接経路)。設計は `docs/design/core/threading.md`。
//!
//! 停止・一時停止は解決が要らないので、コマンドリングを通さず共有の atomic に書く
//! (`crate::direct`)。サウンドスレッドは次のコールバックでコマンドを取り込んだ直後に読む。
//! リングを使わないので満杯で失敗することがなく、同じフレームに何度呼んでも 1 回にまとまる。
//!
//! 停止を呼ぶたびに順序柵の停止番号を 1 増やす。停止は「それより前に呼ばれた再生」にだけ効き、
//! 停止の後に呼んだ再生は止めない (同じフレームで Stop → Play と呼べば鳴り直す)。

use crate::emitter::EmitterId;
use crate::event::PlayingId;

use super::SoundEngine;

impl SoundEngine {
    /// Playing のスロットを確保し、前の持ち主の一時停止状態を消す。
    pub(super) fn alloc_playing(&mut self) -> Option<PlayingId> {
        let p = self.playings.alloc()?;
        self.direct.playings.reset_paused(p.index);
        Some(p)
    }

    /// 停止番号を 1 進めて返す。
    fn next_stop_seq(&mut self) -> u32 {
        self.fence = self.fence.wrapping_add(1);
        self.fence
    }

    /// Playing を止める。そのボイスを `fade_seconds` かけてフェードアウトし、まだ実行して
    /// いない遅延付きのアクションを捨てる。停止の開始はサンプル単位。Playing が終わっていれば `false`。
    pub fn stop_playing(&mut self, playing: PlayingId, fade_seconds: f32) -> bool {
        if !self.playings.is_live(playing) {
            return false;
        }
        let fade = self.seconds_to_frames(fade_seconds);
        let seq = self.next_stop_seq();
        self.direct.playings.request_stop(playing.index, seq, fade);
        true
    }

    /// 複数の Playing を `fade_seconds` かけて止める (ステージ終端の一括停止など)。
    /// 直接経路なのでコマンドリングを使わず、件数に上限はない。戻り値は止めた (生きていた) 件数。
    pub fn stop_playing_many(&mut self, playings: &[PlayingId], fade_seconds: f32) -> usize {
        let fade = self.seconds_to_frames(fade_seconds);
        let seq = self.next_stop_seq();
        let mut n = 0;
        for p in playings {
            if self.playings.is_live(*p) {
                self.direct.playings.request_stop(p.index, seq, fade);
                n += 1;
            }
        }
        n
    }

    /// Playing を一時停止する。再生位置は保持される。終わっていれば `false`。
    #[must_use]
    pub fn pause_playing(&mut self, playing: PlayingId) -> bool {
        self.set_playing_paused(playing, true)
    }

    /// 一時停止中の Playing を再開する (Event の `Pause` で止まったボイスも戻る)。
    /// エミッターが一時停止中なら、そのボイスは止まったまま。終わっていれば `false`。
    #[must_use]
    pub fn resume_playing(&mut self, playing: PlayingId) -> bool {
        self.set_playing_paused(playing, false)
    }

    fn set_playing_paused(&mut self, playing: PlayingId, paused: bool) -> bool {
        if !self.playings.is_live(playing) {
            return false;
        }
        self.direct.playings.set_paused(playing.index, paused);
        true
    }

    /// エミッターで鳴っている音をすべて `fade_seconds` かけて止め、そのエミッターで呼ばれた
    /// 未実行の遅延付きアクションを捨てる。この呼び出しより後に鳴らした音は止めない。
    /// エミッターが無効なら `false`。
    pub fn stop_emitter(&mut self, emitter: EmitterId, fade_seconds: f32) -> bool {
        if !self.emitters.is_live(emitter) {
            return false;
        }
        let fade = self.seconds_to_frames(fade_seconds);
        let seq = self.next_stop_seq();
        self.direct.emitters.request_stop(emitter.index, seq, fade);
        true
    }

    /// エミッターを一時停止する。鳴っている音を止め、以後このエミッターで鳴らす音も
    /// 一時停止した状態で始まる (`resume_emitter` まで)。エミッターが無効なら `false`。
    #[must_use]
    pub fn pause_emitter(&mut self, emitter: EmitterId) -> bool {
        self.set_emitter_paused(emitter, true)
    }

    /// エミッターの一時停止を解く。Playing 単位で一時停止しているボイスは止まったまま。
    #[must_use]
    pub fn resume_emitter(&mut self, emitter: EmitterId) -> bool {
        self.set_emitter_paused(emitter, false)
    }

    fn set_emitter_paused(&mut self, emitter: EmitterId, paused: bool) -> bool {
        if !self.emitters.is_live(emitter) {
            return false;
        }
        self.direct.emitters.set_paused(emitter.index, paused);
        true
    }
}
