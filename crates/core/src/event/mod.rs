//! Event 層 (Event / Playing / 時刻付きアクション)。設計は `docs/design/core/event.md`。
//!
//! - **Event** はゲームが呼ぶアクションのリスト。定義は [`EventWorld`] (登録簿) が持つ。
//! - **Playing** は `post_event` 1 回で生まれた実行中のインスタンス。[`PlayingWorld`] が
//!   生きているボイス数と未実行の時刻付きアクション数を数え、両方 0 になったら終わる。
//! - **時刻付きアクション** (遅延付きの Stop / Pause / Resume / Seek / ApplySnapshot / Notify) は
//!   サウンドスレッドの [`TimedActionWorld`] が DSP フレームを指定して実行する。
//!
//! 0.3.x の制御スレッド (9a) が入るまでは、制御スレッドの仕事 (展開・Playing の更新) を
//! メインスレッドが `post_event` / `poll_notifications` の中で行う (同期モード)。

mod playing;
mod timed;
mod world;

pub(crate) use playing::{PlayingShared, PlayingWorld};
pub(crate) use timed::{SoundAction, TimedAction, TimedActionWorld};
pub(crate) use world::{ActionDef, EventWorld};

use crate::snapshot::SnapshotId;
use crate::sound_object::SoundId;

/// Event から Event を呼ぶ入れ子の深さの上限 (呼ばれた Event 自身を 1 段と数える)。
pub const MAX_EVENT_DEPTH: u8 = 4;

/// サウンドスレッドが同時に抱えられる時刻付きアクションの数。溢れた分は捨てて
/// `EventFailed { reason: TimedActionOverflow }` を通知する。
pub const MAX_TIMED_ACTIONS: usize = 1024;

/// 登録した Event のハンドル。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EventId {
    pub index: u32,
    pub generation: u32,
}

/// `post_event` 1 回で生まれた実行中の Event のハンドル。
///
/// その再生だけを止める (`stop_playing`)、終了を知る (`Notification::EventEnded`) ときに使う。
/// 使わなければ捨ててよい。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PlayingId {
    pub index: u32,
    pub generation: u32,
}

/// `Stop` / `Pause` / `Resume` が効く範囲。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionScope {
    /// Event を呼んだエミッターのボイスだけ。
    Emitter,
    /// すべてのエミッターのボイス。
    Global,
}

/// Event のアクション (登録用の入力)。`delay` / `fade` は秒で、0 以上の有限値。
///
/// `sound: None` の `Stop` / `Pause` / `Resume` は、範囲内のすべてのボイスを対象にする。
/// `sound: Some(s)` なら、`s` を再生して生まれたボイスだけ (Container なら Container を指す)。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EventAction {
    /// 呼んだエミッター上でサウンドオブジェクトを鳴らす。遅延はサンプル単位で守る。
    Play { sound: SoundId, delay: f32 },
    /// 止める。`fade` 秒かけてフェードアウトする。停止の開始はサンプル単位。
    Stop {
        sound: Option<SoundId>,
        scope: ActionScope,
        fade: f32,
        delay: f32,
    },
    /// 一時停止する。
    Pause {
        sound: Option<SoundId>,
        scope: ActionScope,
        delay: f32,
    },
    /// 一時停止を解く。
    Resume {
        sound: Option<SoundId>,
        scope: ActionScope,
        delay: f32,
    },
    /// 呼んだエミッター上の `sound` のボイスを `position` 秒の位置へ移す。
    Seek {
        sound: SoundId,
        position: f32,
        delay: f32,
    },
    /// Snapshot を適用する (ミックスは全体のものなので常に全体に効く)。
    ApplySnapshot {
        snapshot: SnapshotId,
        fade: f32,
        delay: f32,
    },
    /// ゲームへ `Notification::UserNotify { tag }` を送る。
    Notify { tag: u32, delay: f32 },
    /// 別の Event を同じエミッターで呼ぶ (入れ子は `MAX_EVENT_DEPTH` 段まで)。
    PostEvent { event: EventId, delay: f32 },
}

impl EventAction {
    pub(crate) fn delay(&self) -> f32 {
        match *self {
            Self::Play { delay, .. }
            | Self::Stop { delay, .. }
            | Self::Pause { delay, .. }
            | Self::Resume { delay, .. }
            | Self::Seek { delay, .. }
            | Self::ApplySnapshot { delay, .. }
            | Self::Notify { delay, .. }
            | Self::PostEvent { delay, .. } => delay,
        }
    }
}

/// Event の実行に失敗した理由 (`Notification::EventFailed`)。
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventFailReason {
    /// サウンドスレッドの時刻付きアクションの表 (`MAX_TIMED_ACTIONS`) が満杯で、
    /// 遅延付きのアクションを捨てた。
    TimedActionOverflow = 0,
    /// `post_event_by_name` の名前が登録されていない (または対象の登録が解除された)。
    UnknownId = 1,
}
