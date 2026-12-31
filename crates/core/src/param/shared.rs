//! 制御側とサウンドスレッドの間の受け渡し。

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use ringbuf::{
    HeapRb,
    traits::{Consumer, Split},
};

use super::ParamWorld;

/// 立てたビットを取り出す固定長のビット列 (サウンド → 制御)。
pub(crate) struct ReleaseBits(Box<[AtomicU64]>);

impl ReleaseBits {
    fn new(len: usize) -> Self {
        Self((0..len.div_ceil(64)).map(|_| AtomicU64::new(0)).collect())
    }

    #[inline]
    pub(super) fn mark(&self, i: u16) {
        // 使い終わったことが確定してから立てる (Release)。
        self.0[usize::from(i) / 64].fetch_or(1 << (i % 64), Ordering::Release);
    }

    pub(super) fn drain(&self, mut f: impl FnMut(u16)) {
        for (w, word) in self.0.iter().enumerate() {
            // ほとんどの poll では空。書き込みを避ける。
            if word.load(Ordering::Relaxed) == 0 {
                continue;
            }
            let mut m = word.swap(0, Ordering::Acquire);
            while m != 0 {
                f((w * 64) as u16 + m.trailing_zeros() as u16);
                m &= m - 1;
            }
        }
    }
}

/// 目標の値と、サウンドスレッドが使い終わった番号。
pub(crate) struct ParamShared {
    /// 範囲を 0〜1 に直した目標の値 (`f32` のビット)。値の番号で引く。
    targets: Box<[AtomicU32]>,
    pub(super) released_params: ReleaseBits,
    pub(super) released_overrides: ReleaseBits,
    pub(super) released_curves: ReleaseBits,
}

impl ParamShared {
    pub(super) fn new(max_params: usize, max_overrides: usize) -> Self {
        Self {
            targets: (0..max_params + max_overrides)
                .map(|_| AtomicU32::new(0))
                .collect(),
            released_params: ReleaseBits::new(max_params),
            released_overrides: ReleaseBits::new(max_overrides),
            released_curves: ReleaseBits::new(super::MAX_PARAM_CURVES),
        }
    }

    pub(super) fn memory_bytes(&self) -> usize {
        use crate::memory::boxed_slice_bytes;
        boxed_slice_bytes(&self.targets)
            + boxed_slice_bytes(&self.released_params.0)
            + boxed_slice_bytes(&self.released_overrides.0)
            + boxed_slice_bytes(&self.released_curves.0)
    }

    #[inline]
    pub(super) fn set_target(&self, value: u16, t: f32) {
        self.targets[usize::from(value)].store(t.to_bits(), Ordering::Relaxed);
    }

    #[inline]
    pub(super) fn target(&self, value: usize) -> f32 {
        f32::from_bits(self.targets[value].load(Ordering::Relaxed))
    }
}

/// 最初の登録で確保した [`ParamWorld`] を、サウンドスレッドが受け取る口。
pub(crate) struct ParamSink {
    install: ringbuf::HeapCons<Box<ParamWorld>>,
    world: Option<Box<ParamWorld>>,
}

impl ParamSink {
    /// 使っていなければ `None`。
    ///
    /// 制御側は確保したものを渡してから、それを使うコマンドを送る。コマンドの処理中に呼べば
    /// 必ず届いている。
    #[inline]
    pub(crate) fn world_mut(&mut self) -> Option<&mut ParamWorld> {
        if self.world.is_none() {
            self.world = self.install.try_pop();
        }
        self.world.as_deref_mut()
    }

    /// 受け取り済みのもの。
    #[inline]
    pub(crate) fn installed(&mut self) -> Option<&mut ParamWorld> {
        self.world.as_deref_mut()
    }
}

pub(crate) fn param_channel() -> (ringbuf::HeapProd<Box<ParamWorld>>, ParamSink) {
    let (tx, install) = HeapRb::new(1).split();
    (
        tx,
        ParamSink {
            install,
            world: None,
        },
    )
}
