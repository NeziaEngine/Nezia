//! エフェクトの掛け始めと掛け終わりを、1 コールバックかけてつなぐ。

use crate::ramp::Ramp;

/// 前のコールバックでエフェクトを掛けたか。
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Applied {
    /// 追加してから、まだ一度も処理していない。
    New,
    No,
    Yes,
}

/// このコールバックでの掛け方。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fade {
    /// 追加した直後。最初から掛ける。
    Start,
    /// 終わりまで掛ける。
    Full,
    /// 掛け始める。止まっていた間の状態は古いので、消してから使う。
    In,
    /// 掛け終える。
    Out,
}

impl Fade {
    /// 掛ける (`on`) かどうかから、このコールバックでの掛け方を決める。`None` なら何もしない。
    pub(super) fn next(applied: &mut Applied, on: bool) -> Option<Self> {
        let now = if on { Applied::Yes } else { Applied::No };
        match (std::mem::replace(applied, now), on) {
            (Applied::New, true) => Some(Self::Start),
            (Applied::Yes, true) => Some(Self::Full),
            (Applied::No, true) => Some(Self::In),
            (Applied::Yes, false) => Some(Self::Out),
            (Applied::New | Applied::No, false) => None,
        }
    }

    /// エフェクトを通した音の割合。
    pub(super) fn mix(self, frames: usize) -> Ramp {
        match self {
            Self::Start | Self::Full => Ramp::flat(1.0),
            Self::In => Ramp::new(0.0, 1.0, frames),
            Self::Out => Ramp::new(1.0, 0.0, frames),
        }
    }
}
