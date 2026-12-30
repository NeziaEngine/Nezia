//! 制御側が書き、サウンドスレッドがロックなしで読む表。
//!
//! 表は丸ごと差し替える。差し替えた瞬間にサウンドスレッドが古い表を読んでいると、最後の参照を
//! 手放すのはサウンドスレッドになり、そこで解放 (`free`) が走る。音源の表なら、破棄した音源の
//! 数 MB の解放まで引き受けてしまう。
//!
//! そこで古い表は書き手が持っておき、ほかに参照がなくなってから書き手のスレッドで解放する。

use std::sync::Arc;

use arc_swap::{ArcSwap, Guard};

/// 書き手側。読み手は同じ `Arc<ArcSwap<T>>` を `load()` する。
pub(crate) struct Published<T> {
    shared: Arc<ArcSwap<T>>,
    /// 差し替えたが、まだ読まれているかもしれない古い表。
    retired: Vec<Arc<T>>,
}

impl<T> Published<T> {
    pub(crate) fn new(shared: Arc<ArcSwap<T>>) -> Self {
        Self {
            shared,
            retired: Vec::new(),
        }
    }

    pub(crate) fn load(&self) -> Guard<Arc<T>> {
        self.shared.load()
    }

    /// 新しい表に差し替える。古い表は、読んでいるスレッドがなければこの場で解放する。
    pub(crate) fn publish(&mut self, next: T) {
        let old = self.shared.swap(Arc::new(next));
        self.retired.push(old);
        self.collect_garbage();
    }

    /// 読み終わった古い表を解放する (`pump()` から毎回呼ぶ)。
    ///
    /// `swap` は、その時点の読み手の参照をすべて `Arc` の参照数に数えてから戻る。差し替え後は
    /// 新しい読み手も現れないので、参照数が 1 なら残りは `retired` だけと言い切れる。
    pub(crate) fn collect_garbage(&mut self) {
        self.retired.retain(|old| Arc::strong_count(old) > 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt_check::NoAllocGuard;

    #[test]
    fn a_reader_never_frees_the_old_table() {
        let shared = Arc::new(ArcSwap::from_pointee(vec![1u8; 1024]));
        let mut table = Published::new(Arc::clone(&shared));
        let old = Arc::downgrade(&shared.load_full());

        let reading = shared.load();
        table.publish(Vec::new());
        assert_eq!(reading.len(), 1024);
        {
            let _no_alloc = NoAllocGuard::new();
            drop(reading);
        }
        assert!(old.upgrade().is_some(), "読み手が解放した");
        table.collect_garbage();
        assert!(old.upgrade().is_none(), "書き手が解放していない");
    }

    #[test]
    fn an_unread_table_is_freed_at_once() {
        let shared = Arc::new(ArcSwap::from_pointee(vec![1u8; 1024]));
        let mut table = Published::new(Arc::clone(&shared));
        let old = Arc::downgrade(&shared.load_full());
        table.publish(Vec::new());
        assert!(old.upgrade().is_none());
    }
}
