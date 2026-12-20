//! サウンドスレッドと共有する定義表 (Clip の定義、エフェクト / Send の雛形)。
//! 256 件ずつのチャンクを `ArcSwap` で公開する。
//!
//! 表を丸ごと差し替えると、Clip を 1 件ずつ登録するたびに表全体をコピーすることになる
//! (5,000 件で合計約 1.6 GB)。そこで 256 件 (16 KB) ずつのチャンクに分け、登録・解除では
//! **変更のあったチャンクと目次だけ** を差し替える。
//!
//! 差し替えで不要になった古い目次は、メインスレッドの退避リストで一定時間保持してから
//! 解放する。サウンドスレッドが `load()` 中に差し替えが起きても、最後の参照が
//! サウンドスレッド側で落ちて解放 (dealloc) が起きないようにするため。

use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;

use super::{ChainDef, ClipDef};

pub(crate) const CHUNK: usize = 256;

/// 表の 1 件。未使用の件を埋める値を持つ。
pub(crate) trait TableEntry: Copy + Send + Sync + 'static {
    const EMPTY: Self;
}

impl TableEntry for ClipDef {
    const EMPTY: Self = ClipDef::EMPTY;
}

impl TableEntry for ChainDef {
    const EMPTY: Self = ChainDef::EMPTY;
}

type Chunk<T> = Arc<[T]>;
type Directory<T> = Vec<Chunk<T>>;

/// Clip の定義表 (メイン側)。
pub(crate) type ClipTable = ChunkTable<ClipDef>;
/// エフェクト / Send の雛形の表 (メイン側)。
pub(crate) type ChainTable = ChunkTable<ChainDef>;

/// 退避した古い目次を保持する時間。サウンドスレッドの 1 コールバック (数 ms) より十分長くする。
const RETIRE_GRACE: Duration = Duration::from_millis(200);

/// メインスレッド側 (書き手)。
pub(crate) struct ChunkTable<T: TableEntry> {
    shared: Arc<ArcSwap<Directory<T>>>,
    /// 現在公開している目次の手元コピー (Arc の参照だけ)。
    current: Directory<T>,
    retired: Vec<(Instant, Arc<Directory<T>>)>,
}

/// サウンドスレッド側 (読み手)。
#[derive(Clone)]
pub(crate) struct ChunkTableReader<T: TableEntry> {
    shared: Arc<ArcSwap<Directory<T>>>,
}

impl<T: TableEntry> ChunkTable<T> {
    pub(crate) fn new() -> (Self, ChunkTableReader<T>) {
        let shared = Arc::new(ArcSwap::from_pointee(Vec::new()));
        (
            Self {
                shared: Arc::clone(&shared),
                current: Vec::new(),
                retired: Vec::new(),
            },
            ChunkTableReader { shared },
        )
    }

    /// 確保済みのバイト数 (チャンク + 目次)。
    pub(crate) fn memory_bytes(&self) -> usize {
        self.current.len() * (CHUNK * std::mem::size_of::<T>() + std::mem::size_of::<Chunk<T>>())
    }

    /// 複数の定義をまとめて書き、1 回だけ公開する。変更のあったチャンクだけ複製する。
    pub(crate) fn set_many(&mut self, entries: impl IntoIterator<Item = (u32, T)>) {
        let mut next = self.current.clone();
        // 今回複製したチャンク (同じチャンクへの 2 件目以降は複製し直さない)。
        let mut owned: Vec<(usize, Vec<T>)> = Vec::new();
        for (index, def) in entries {
            let c = index as usize / CHUNK;
            while next.len() <= c {
                next.push(Arc::from(vec![T::EMPTY; CHUNK]));
            }
            let buf = match owned.iter_mut().find(|(k, _)| *k == c) {
                Some((_, b)) => b,
                None => {
                    owned.push((c, next[c].to_vec()));
                    &mut owned.last_mut().expect("just pushed").1
                }
            };
            buf[index as usize % CHUNK] = def;
        }
        for (c, buf) in owned {
            next[c] = Arc::from(buf);
        }
        self.current = next.clone();
        let old = self.shared.swap(Arc::new(next));
        self.retired.push((Instant::now(), old));
    }

    /// 猶予を過ぎた古い目次を解放する (メインスレッドで呼ぶ)。
    pub(crate) fn collect_garbage(&mut self) {
        let now = Instant::now();
        self.retired
            .retain(|(t, _)| now.duration_since(*t) < RETIRE_GRACE);
    }
}

impl<T: TableEntry> ChunkTableReader<T> {
    /// 1 件読む (サウンドスレッド)。範囲外は `None`。確保・解放はしない。
    #[inline]
    pub(crate) fn get(&self, index: u32) -> Option<T> {
        let dir = self.shared.load();
        let i = index as usize;
        dir.get(i / CHUNK).and_then(|c| c.get(i % CHUNK)).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(gen_: u32) -> ClipDef {
        ClipDef {
            generation: gen_,
            ..ClipDef::EMPTY
        }
    }

    #[test]
    fn set_many_publishes_and_grows_by_chunk() {
        let (mut t, r) = ClipTable::new();
        assert!(r.get(0).is_none());
        t.set_many([(3, def(7)), (300, def(9))]);
        assert_eq!(r.get(3).unwrap().generation, 7);
        assert_eq!(r.get(300).unwrap().generation, 9);
        assert_eq!(
            r.get(4).unwrap().generation,
            0,
            "同じチャンクの他の件は EMPTY"
        );
        assert!(r.get(600).is_none());
        assert_eq!(t.current.len(), 2);
    }

    #[test]
    fn untouched_chunks_are_shared_not_copied() {
        let (mut t, _r) = ClipTable::new();
        t.set_many([(1, def(1)), (257, def(2))]);
        let before = Arc::clone(&t.current[0]);
        t.set_many([(258, def(3))]);
        assert!(
            Arc::ptr_eq(&before, &t.current[0]),
            "変更のないチャンクは共有"
        );
    }
}
