//! エンジンからの通知 (Notification)。
//!
//! 設計は `docs/design/core/notification.md`。
//!
//! - **ボイスの終了** はリングではなく [`VoiceEndState`] (終了ビットセット + ボイスごとの
//!   終了理由) で共有する。サウンドスレッドは `fetch_or` でビットを立てるだけで、
//!   メインスレッドが `poll_notifications()` で `swap(0)` して取り出す。ボイスのスロットは
//!   メインスレッドが回収するまで再利用されないため、**終了は原理的に取りこぼさない**。
//! - 低頻度でペイロードを運ぶもの (`StreamingUnderrun` / `CaptureOverflow` / `FilteredVoiceOverflow` /
//!   `SnapshotFadeCompleted` / 遅延付きの `UserNotify` など) だけ小さい SPSC リング
//!   ([`NOTIFICATION_RING_CAPACITY`]) で送る。
//! - 種類ごとの購読は [`NotificationMask`] (サウンドスレッドと共有する `AtomicU64`)。

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU16, AtomicU64, Ordering};

use crate::buffer_pool::BufferId;
use crate::event::{EventFailReason, PlayingId};
use crate::loader::{LoadFailReason, LoadId};
use crate::snapshot::SnapshotId;

/// サウンドスレッド → メインスレッドの小リングの容量 (低頻度の通知専用)。
pub(crate) const NOTIFICATION_RING_CAPACITY: usize = 512;

/// ボイスが終わった理由。
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// バッファ末尾まで再生して自然終了した (参照バッファが無くなった場合も含む)。
    Finished = 0,
    /// `stop_playing` や Event の `Stop` などで停止された。
    Stopped = 1,
    /// `stop_all` で停止された。
    StopAll = 2,
    /// 発音できなかった (ボイス上限など)。
    Failed = 3,
}

impl EndReason {
    #[inline]
    fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Finished,
            1 => Self::Stopped,
            2 => Self::StopAll,
            _ => Self::Failed,
        }
    }
}

/// エンジンからの通知。`Copy`・16 B 以内 (FFI で一括コピーするため)。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Notification {
    /// Playing のボイスが 1 つ終わった (自然終了 / 停止 / StopAll / 発音失敗)。
    /// 暗黙の Play (`play_sound`) の Playing はボイスが 1 つなので、終わり方の理由はここで分かる。
    /// Sequence の Continuous も、子の数によらずボイス 1 つとして扱う (全体が終わったときに 1 回)。
    VoiceEnded {
        playing: PlayingId,
        reason: EndReason,
    },
    /// ストリーミングバッファでサウンドスレッドが必要量を読み出せなかった。
    /// 短時間 (1〜2 callback) なら自然解消。連続発火時はワーカが追いついていない。
    StreamingUnderrun { buffer: BufferId },
    /// マスター出力キャプチャのリングが満杯でサンプルがドロップされた。
    /// `dropped_samples` は今回のコールバックで捨てたインターリーブサンプル数。
    CaptureOverflow { dropped_samples: u32 },
    /// Event の Playing が終わった (ボイスも遅延付きのアクションもすべて片付いた)。
    /// 同じ poll の中では、その Playing のボイスの `VoiceEnded` / `UserNotify` より後に届く。
    EventEnded { playing: PlayingId },
    /// Event の `Notify` アクションが実行された。
    UserNotify { playing: PlayingId, tag: u32 },
    /// Event のアクションを実行できなかった。
    EventFailed {
        playing: PlayingId,
        reason: EventFailReason,
    },
    /// Playing の処理が始まった (`play_sound` / `post_event` の要求を制御側が解決した)。
    /// 受け付けた Playing には必ず 1 回届き、その後に必ず `EventEnded` が届く。
    EventStarted { playing: PlayingId },
    /// Playing の `Play` (暗黙の Play を含む) で、制御側がボイスを作れなかった。
    /// サウンドスレッドで発音に失敗した場合は `VoiceEnded { reason: Failed }` で届く。
    PlayFailed {
        playing: PlayingId,
        reason: PlayFailReason,
    },
    /// Container (Random / Switch / Sequence の Step) が子を選んだ。`index` は登録時の子の配列の何番目か。
    /// Container が入れ子なら、外側から順に 1 件ずつ届く。既定は購読しない。
    ///
    /// Switch が既定の子を選んだときは、登録した `cases` の件数。
    ContainerPicked { playing: PlayingId, index: u32 },
    /// Snapshot のフェードが終わった (即時適用を含む)。フェード中に別の Snapshot を
    /// 適用して中断した場合、中断された方には届かない。
    SnapshotFadeCompleted { snapshot: SnapshotId },
    /// 出力デバイスが失われた (抜かれた・無効になった)。以後は音が出ない。
    DeviceLost,
    /// Playing のボイスが鳴り始めた (最初のコールバックでミックスされた。仮想ボイスを含む)。
    /// 予約再生なら予約の時刻に、一時停止したまま始めたボイスなら再開したときに届く。
    /// 既定は購読しない。
    VoiceStarted { playing: PlayingId },
    /// Playing のボイスが仮想化された (ボイス数の上限で、ミックスされなくなった)。
    /// 既定は購読しない。
    VoiceVirtualized { playing: PlayingId },
    /// 仮想化されていたボイスが、またミックスされるようになった。既定は購読しない。
    VoiceRestored { playing: PlayingId },
    /// ループするボイスが先頭に戻った (Sequence の Continuous では、最後の子から先頭の子へ戻った
    /// ときも数える)。`count` は前回の poll から戻った回数。
    /// ストリーミングのボイスは対象外。既定は購読しない (購読したときに数える領域を確保する)。
    LoopWrapped { playing: PlayingId, count: u32 },
    /// コーン / 内蔵 LPF を同時に使えるボイスの上限 (`EngineConfig::max_filtered_voices`) を超え、
    /// コーンなしで鳴らしたボイスがある。`count` は今回のコールバックでの数 (Sequence は子ごとに数える)。
    FilteredVoiceOverflow { count: u32 },
    /// ゲームパラメータのカーブを同時に使えるボイスの上限 (`EngineConfig::max_param_voices`、
    /// ローパスのカーブは `max_filtered_voices` も) を超え、カーブなしで鳴らしたボイスがある。
    /// `count` の数え方は `FilteredVoiceOverflow` と同じ。
    ParamVoiceOverflow { count: u32 },
    /// 非同期ロード (`load_async`) が終わり、バッファを使えるようになった。
    ///
    /// 1 つのロードには、`BufferLoaded` か `LoadFailed` のどちらかが必ず 1 回だけ届く。届いたら、
    /// 渡した元データはもう読まれない。
    BufferLoaded { load: LoadId, buffer: BufferId },
    /// 非同期ロードが失敗した、またはキャンセルされた。
    LoadFailed {
        load: LoadId,
        reason: LoadFailReason,
    },
}

const _: () = assert!(std::mem::size_of::<Notification>() <= 16);

/// `PlayFailed` の理由。
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayFailReason {
    /// サウンドオブジェクトが解決時までに登録解除された (Container の子を含む)。
    SoundUnavailable = 0,
    /// サウンドが参照するバッファが解放済み。
    BufferUnloaded = 1,
    /// ボイスの上限 (`max_sources`)、または同時に再生できる Sequence の上限 (`max_sequences`)。
    VoiceLimit = 2,
}

/// 通知の種類。購読の切り替え (`set_notification_enabled`) と FFI の `kind` に使う。
/// 値は FFI の `NEZIA_NOTIFICATION_*` と同じ。
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NotificationKind {
    VoiceEnded = 0,
    StreamingUnderrun = 1,
    CaptureOverflow = 2,
    EventEnded = 3,
    UserNotify = 4,
    EventFailed = 5,
    EventStarted = 6,
    PlayFailed = 7,
    ContainerPicked = 8,
    SnapshotFadeCompleted = 9,
    DeviceLost = 10,
    VoiceStarted = 11,
    VoiceVirtualized = 12,
    VoiceRestored = 13,
    LoopWrapped = 14,
    FilteredVoiceOverflow = 15,
    ParamVoiceOverflow = 16,
    BufferLoaded = 17,
    LoadFailed = 18,
}

impl NotificationKind {
    /// すべての種類 (値の順)。
    pub const ALL: [Self; 19] = [
        Self::VoiceEnded,
        Self::StreamingUnderrun,
        Self::CaptureOverflow,
        Self::EventEnded,
        Self::UserNotify,
        Self::EventFailed,
        Self::EventStarted,
        Self::PlayFailed,
        Self::ContainerPicked,
        Self::SnapshotFadeCompleted,
        Self::DeviceLost,
        Self::VoiceStarted,
        Self::VoiceVirtualized,
        Self::VoiceRestored,
        Self::LoopWrapped,
        Self::FilteredVoiceOverflow,
        Self::ParamVoiceOverflow,
        Self::BufferLoaded,
        Self::LoadFailed,
    ];

    /// 値から種類を得る (範囲外は `None`)。
    #[must_use]
    pub fn from_u8(v: u8) -> Option<Self> {
        Self::ALL.get(usize::from(v)).copied()
    }

    /// 常に届く種類か。後始末 (ラッパーの表の掃除、非同期ロードの元データの解放など) に要るので、
    /// 購読をやめることはできない。
    #[must_use]
    pub const fn is_always_on(self) -> bool {
        matches!(
            self,
            Self::VoiceEnded | Self::EventEnded | Self::BufferLoaded | Self::LoadFailed
        )
    }

    /// 既定で購読する種類か。頻度の高いもの (`ContainerPicked` とボイスの状態 4 種) は
    /// 既定では購読しない。
    #[must_use]
    pub const fn is_default_enabled(self) -> bool {
        !matches!(
            self,
            Self::ContainerPicked
                | Self::VoiceStarted
                | Self::VoiceVirtualized
                | Self::VoiceRestored
                | Self::LoopWrapped
        )
    }

    #[inline]
    pub(crate) const fn bit(self) -> u64 {
        1u64 << self as u8
    }
}

impl Notification {
    /// 通知の種類。
    #[must_use]
    pub const fn kind(&self) -> NotificationKind {
        match self {
            Self::VoiceEnded { .. } => NotificationKind::VoiceEnded,
            Self::StreamingUnderrun { .. } => NotificationKind::StreamingUnderrun,
            Self::CaptureOverflow { .. } => NotificationKind::CaptureOverflow,
            Self::EventEnded { .. } => NotificationKind::EventEnded,
            Self::UserNotify { .. } => NotificationKind::UserNotify,
            Self::EventFailed { .. } => NotificationKind::EventFailed,
            Self::EventStarted { .. } => NotificationKind::EventStarted,
            Self::PlayFailed { .. } => NotificationKind::PlayFailed,
            Self::ContainerPicked { .. } => NotificationKind::ContainerPicked,
            Self::SnapshotFadeCompleted { .. } => NotificationKind::SnapshotFadeCompleted,
            Self::DeviceLost => NotificationKind::DeviceLost,
            Self::VoiceStarted { .. } => NotificationKind::VoiceStarted,
            Self::VoiceVirtualized { .. } => NotificationKind::VoiceVirtualized,
            Self::VoiceRestored { .. } => NotificationKind::VoiceRestored,
            Self::LoopWrapped { .. } => NotificationKind::LoopWrapped,
            Self::FilteredVoiceOverflow { .. } => NotificationKind::FilteredVoiceOverflow,
            Self::ParamVoiceOverflow { .. } => NotificationKind::ParamVoiceOverflow,
            Self::BufferLoaded { .. } => NotificationKind::BufferLoaded,
            Self::LoadFailed { .. } => NotificationKind::LoadFailed,
        }
    }
}

/// 購読マスク (種類ごとに 1 ビット)。制御側が書き、サウンドスレッドはコールバックの
/// 最初に 1 回だけ読む (小リングに積む前に捨てる)。制御側も `outbox` に積む前に見る。
pub(crate) struct NotificationMask(AtomicU64);

impl NotificationMask {
    /// 既定: 頻度の高いもの (`ContainerPicked` とボイスの状態 4 種) 以外を購読する。
    pub(crate) const DEFAULT: u64 = !(NotificationKind::ContainerPicked.bit()
        | NotificationKind::VoiceStarted.bit()
        | NotificationKind::VoiceVirtualized.bit()
        | NotificationKind::VoiceRestored.bit()
        | NotificationKind::LoopWrapped.bit());

    /// 仮想化 / 復帰のどちらかを購読しているか。
    #[inline]
    pub(crate) fn wants_virtual(mask: u64) -> bool {
        mask & (NotificationKind::VoiceVirtualized.bit() | NotificationKind::VoiceRestored.bit())
            != 0
    }

    pub(crate) fn new() -> Self {
        Self(AtomicU64::new(Self::DEFAULT))
    }

    #[inline]
    pub(crate) fn load(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    pub(crate) fn set(&self, kind: NotificationKind, enabled: bool) {
        if enabled {
            self.0.fetch_or(kind.bit(), Ordering::Relaxed);
        } else if !kind.is_always_on() {
            self.0.fetch_and(!kind.bit(), Ordering::Relaxed);
        }
    }
}

/// ボイスの状態の共有 (サウンドスレッドが書き、制御側が差分を取って通知にする)。
/// スロット index は `VoiceEndState` と同じ (`EntityId.index`)。
///
/// - `started`: 鳴り始めたボイスのビット (立ちっぱなし)。サウンド: `fetch_or` /
///   制御: `swap(0)`、終わったボイスは `fetch_and` で消す。
/// - `virtual_bits`: 今仮想化されているボイスのビット (状態)。サウンド: 変わった語だけ
///   `store` / 制御: 前回の値と比べる。
/// - `loops`: ボイスごとのループ回数 (スロットで通算、`wrapping`)。購読したときに制御側が
///   確保し、サウンドスレッドは確保済みのときだけ `fetch_add` する。
pub(crate) struct VoiceStateShared {
    pub(crate) started: Box<[AtomicU64]>,
    pub(crate) virtual_bits: Box<[AtomicU64]>,
    pub(crate) loops: OnceLock<Box<[AtomicU16]>>,
    max_sources: usize,
}

impl VoiceStateShared {
    pub(crate) fn new(max_sources: usize) -> Self {
        let words = max_sources.div_ceil(64).max(1);
        Self {
            started: (0..words).map(|_| AtomicU64::new(0)).collect(),
            virtual_bits: (0..words).map(|_| AtomicU64::new(0)).collect(),
            loops: OnceLock::new(),
            max_sources,
        }
    }

    pub(crate) fn words(&self) -> usize {
        self.started.len()
    }

    /// ループ回数の領域を確保する (制御側、購読したとき)。2 回目以降は何もしない。
    pub(crate) fn ensure_loops(&self) -> &[AtomicU16] {
        self.loops
            .get_or_init(|| (0..self.max_sources).map(|_| AtomicU16::new(0)).collect())
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        (self.started.len() + self.virtual_bits.len()) * std::mem::size_of::<AtomicU64>()
            + self
                .loops
                .get()
                .map_or(0, |l| l.len() * std::mem::size_of::<AtomicU16>())
    }
}

/// `mask` (`NotificationMask::load` の値) で `n` を届けるか。
#[inline]
pub(crate) fn wants(mask: u64, n: &Notification) -> bool {
    let kind = n.kind();
    kind.is_always_on() || mask & kind.bit() != 0
}

/// ボイス終了の共有状態 (サウンドスレッドが書き、メインスレッドが読む)。
///
/// スロット index は `EntityId.index` (メインスレッドの `SourceSlotAllocator` が
/// `[0, max_sources)` で発行する)。
pub(crate) struct VoiceEndState {
    bits: Box<[AtomicU64]>,
    reasons: Box<[AtomicU8]>,
}

impl VoiceEndState {
    pub(crate) fn new(max_sources: usize) -> Self {
        let words = max_sources.div_ceil(64).max(1);
        Self {
            bits: (0..words).map(|_| AtomicU64::new(0)).collect(),
            reasons: (0..max_sources).map(|_| AtomicU8::new(0)).collect(),
        }
    }

    /// サウンドスレッド: ボイスの終了を記録する。理由を書いてからビットを立てる。
    #[inline]
    pub(crate) fn mark(&self, slot: u32, reason: EndReason) {
        let i = slot as usize;
        let (Some(r), Some(w)) = (self.reasons.get(i), self.bits.get(i / 64)) else {
            return;
        };
        r.store(reason as u8, Ordering::Relaxed);
        w.fetch_or(1u64 << (i % 64), Ordering::Release);
    }

    /// メインスレッド: 終了したスロットを取り出して `f(slot, reason)` を呼ぶ (スロット番号順)。
    pub(crate) fn drain(&self, mut f: impl FnMut(u32, EndReason)) {
        for (w, word) in self.bits.iter().enumerate() {
            let mut m = word.swap(0, Ordering::Acquire);
            while m != 0 {
                let b = m.trailing_zeros();
                m &= m - 1;
                let slot = (w * 64) as u32 + b;
                let reason =
                    EndReason::from_u8(self.reasons[slot as usize].load(Ordering::Relaxed));
                f(slot, reason);
            }
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        self.bits.len() * std::mem::size_of::<AtomicU64>()
            + self.reasons.len() * std::mem::size_of::<AtomicU8>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_returns_marked_slots_in_order_once() {
        let s = VoiceEndState::new(200);
        s.mark(130, EndReason::Stopped);
        s.mark(3, EndReason::Finished);
        s.mark(64, EndReason::Failed);
        let mut got = Vec::new();
        s.drain(|slot, r| got.push((slot, r)));
        assert_eq!(
            got,
            vec![
                (3, EndReason::Finished),
                (64, EndReason::Failed),
                (130, EndReason::Stopped)
            ]
        );
        let mut again = 0;
        s.drain(|_, _| again += 1);
        assert_eq!(again, 0);
    }

    #[test]
    fn kinds_round_trip_and_mask_keeps_always_on_kinds() {
        for (i, k) in NotificationKind::ALL.iter().enumerate() {
            assert_eq!(*k as usize, i);
            assert_eq!(NotificationKind::from_u8(i as u8), Some(*k));
        }
        assert_eq!(
            NotificationKind::from_u8(NotificationKind::ALL.len() as u8),
            None
        );
        for k in NotificationKind::ALL {
            assert_eq!(
                NotificationMask::DEFAULT & k.bit() != 0,
                k.is_default_enabled(),
                "{k:?}"
            );
        }

        let m = NotificationMask::new();
        let picked = Notification::ContainerPicked {
            playing: PlayingId {
                index: 0,
                generation: 0,
            },
            index: 1,
        };
        assert!(!wants(m.load(), &picked), "既定では購読しない");
        m.set(NotificationKind::ContainerPicked, true);
        assert!(wants(m.load(), &picked));

        m.set(NotificationKind::VoiceEnded, false);
        m.set(NotificationKind::EventEnded, false);
        m.set(NotificationKind::DeviceLost, false);
        let ended = Notification::EventEnded {
            playing: PlayingId {
                index: 0,
                generation: 0,
            },
        };
        assert!(wants(m.load(), &ended), "常に届く種類は外せない");
        assert!(!wants(m.load(), &Notification::DeviceLost));
    }

    #[test]
    fn out_of_range_slot_is_ignored() {
        let s = VoiceEndState::new(10);
        s.mark(10_000, EndReason::Finished);
        let mut n = 0;
        s.drain(|_, _| n += 1);
        assert_eq!(n, 0);
    }
}
