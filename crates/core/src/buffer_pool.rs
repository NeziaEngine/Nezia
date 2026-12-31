use std::sync::Arc;

use arc_swap::ArcSwap;

use crate::published::Published;

use crate::audio::AudioBuffer;
use crate::streaming::{StreamCmd, StreamingHandle};

/// バッファスロットの最大数。
const MAX_BUFFERS: usize = 1024;

/// AudioBuffer を識別するハンドル。
///
/// generation によってスロット再利用時の無効化を検出する。
/// ECS の EntityId とは独立した型。
///
/// `#[repr(C)]` は FFI 層 (`NeziaBufferId`) とのゼロコピー slice cast 用
/// (例: `nezia_container_create_random` が `&[NeziaBufferId]` をそのまま `&[BufferId]`
/// として core に渡すために必要)。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BufferId {
    pub index: u32,
    pub generation: u32,
}

/// サウンドスレッドが音源を指す番号。スロットの位置 (下位 20 bit) と世代の下位 12 bit を詰める。
///
/// 位置だけで指すと、解放された音源を使っていたボイスが、同じスロットに入った別の音源を鳴らす。
/// 照合する相手は `AudioBuffer` 側に持つので、ボイスのメモリも、読むキャッシュラインも増えない。
/// 世代は 4096 回で一周するが、ボイスは次のコールバックで終わるので問題にならない。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(transparent)]
pub(crate) struct BufferKey(u32);

impl BufferKey {
    const INDEX_BITS: u32 = 20;
    const INDEX_MASK: u32 = (1 << Self::INDEX_BITS) - 1;
    /// どの音源とも一致しない。
    pub(crate) const NONE: Self = Self(u32::MAX);

    #[must_use]
    pub(crate) fn new(id: BufferId) -> Self {
        if id.index >= Self::INDEX_MASK {
            return Self::NONE;
        }
        Self(id.generation << Self::INDEX_BITS | id.index)
    }

    /// `BufferId::index`。
    #[inline]
    #[must_use]
    pub(crate) fn index(self) -> u32 {
        self.0 & Self::INDEX_MASK
    }

    /// 音源を引く。解放されていれば、同じスロットに別の音源があっても `None`。
    #[inline]
    #[must_use]
    pub(crate) fn get(self, buffers: &[Option<Arc<AudioBuffer>>]) -> Option<&AudioBuffer> {
        buffers
            .get(self.index() as usize)?
            .as_deref()
            .filter(|b| b.key == self && self != Self::NONE)
    }
}

/// AudioBuffer のジェネレーション付きスロット管理。
///
/// スロットは安定したインデックスを持ち、削除しても詰めない。
/// generation によって古いハンドルの無効化を検出する。
/// ボイスプールのスパースセットと異なり dense packing は行わない。
/// バッファはランダムアクセスが主であり、一括イテレーションの
/// キャッシュ効率は不要なため。
pub struct AudioBufferPool {
    slots: Vec<BufferSlot>,
    buffers: Vec<Option<Arc<AudioBuffer>>>,
    shared: Published<Vec<Option<Arc<AudioBuffer>>>>,
    /// streaming スロットの worker handle (index = buffer slot index)。
    /// 静的バッファのスロットは None。`unload` 時に worker を join する。
    streaming_handles: Vec<Option<StreamingHandle>>,
    free_list: Vec<u32>,
    next_index: u32,
}

#[derive(Clone, Copy)]
struct BufferSlot {
    generation: u32,
    occupied: bool,
}

impl AudioBufferPool {
    pub fn new(shared: Arc<ArcSwap<Vec<Option<Arc<AudioBuffer>>>>>) -> Self {
        Self {
            slots: Vec::with_capacity(MAX_BUFFERS),
            buffers: Vec::with_capacity(MAX_BUFFERS),
            shared: Published::new(shared),
            streaming_handles: Vec::with_capacity(MAX_BUFFERS),
            free_list: Vec::new(),
            next_index: 0,
        }
    }

    /// プール全体のヒープ実バイト数 (`memory_stats` walker 用)。
    /// slot 管理 Vec + 各 `AudioBuffer` の PCM/リング実バイトを合算する。
    /// `Arc<AudioBuffer>` のメタ部分は 1 件あたり数十バイトなので無視。
    pub(crate) fn memory_bytes(&self) -> usize {
        use crate::memory::vec_cap_bytes;
        let mut total = vec_cap_bytes(&self.slots)
            + vec_cap_bytes(&self.buffers)
            + vec_cap_bytes(&self.streaming_handles)
            + vec_cap_bytes(&self.free_list);
        for b in self.buffers.iter().flatten() {
            total += b.payload_bytes();
        }
        total
    }

    /// 起動済みのデコードワーカーを、ストリーミングバッファとして登録する (Phase 2-4)。
    ///
    /// 静的バッファと同じ `BufferId` 空間のスロットに格納する。再生などの API は
    /// 静的・streaming の区別なく利用できる。
    /// 詳細は `docs/design/core/streaming.md` を参照。
    pub fn insert_streaming(&mut self, handle: StreamingHandle) -> BufferId {
        let buffer = AudioBuffer::from_streaming(
            Arc::clone(&handle.state),
            handle.channels,
            handle.sample_rate,
        );
        self.insert_with_streaming(buffer, Some(handle))
    }

    /// streaming source の seek (worker に転送)。
    pub fn seek_streaming(&self, id: BufferId, frame_offset: u64) {
        let Some(index) = self.resolve(id) else {
            return;
        };
        if let Some(Some(h)) = self.streaming_handles.get(index as usize) {
            h.send(StreamCmd::Seek(frame_offset));
        }
    }

    /// streaming source のループ region を更新する。`looping=true` で全体ループ、
    /// `false` でループ無効。Phase 2-4 では全体ループのみ実装。
    pub fn set_streaming_loop(&self, id: BufferId, looping: bool) {
        let Some(index) = self.resolve(id) else {
            return;
        };
        if let Some(Some(h)) = self.streaming_handles.get(index as usize) {
            let region = if looping {
                Some(crate::streaming::LoopRegion {
                    start: 0,
                    end: u64::MAX,
                })
            } else {
                None
            };
            h.send(StreamCmd::SetLoopRegion(region));
        }
    }

    /// バッファをアンロードする。
    ///
    /// 再生中のボイスがこのバッファを参照していた場合、
    /// 次の update で自動的に despawn される (ループ・一時停止・予約中のものも)。
    /// streaming バッファの場合はワーカに Stop を送り join する (数十 ms ブロックする可能性あり)。
    pub fn unload(&mut self, id: BufferId) -> bool {
        // 検証 (slot 借用は最小範囲)。
        {
            let Some(slot) = self.slots.get(id.index as usize) else {
                return false;
            };
            if slot.generation != id.generation || !slot.occupied {
                return false;
            }
        }

        self.buffers[id.index as usize] = None;
        // streaming worker を停止 (取り出して shutdown 経由で join)。
        if let Some(slot) = self.streaming_handles.get_mut(id.index as usize)
            && let Some(handle) = slot.take()
        {
            handle.shutdown();
        }
        let slot = &mut self.slots[id.index as usize];
        slot.generation += 1;
        slot.occupied = false;
        self.free_list.push(id.index);
        self.sync_shared();
        true
    }

    /// 共有 buffers のスナップショットを取得する。
    ///
    /// `BufferReader` 等が任意スレッドから直接バッファを参照するために使う。
    /// 内部 `ArcSwap` のロード（lock-free）。
    pub fn shared_snapshot(&self) -> arc_swap::Guard<Arc<Vec<Option<Arc<AudioBuffer>>>>> {
        self.shared.load()
    }

    /// ハンドルを検証し、有効ならスロットインデックスを返す。
    pub fn resolve(&self, id: BufferId) -> Option<u32> {
        let slot = self.slots.get(id.index as usize)?;
        if slot.generation != id.generation || !slot.occupied {
            return None;
        }
        Some(id.index)
    }

    /// ロード済みのバッファをスロットに格納してハンドルを返す。
    pub fn insert(&mut self, buffer: AudioBuffer) -> BufferId {
        self.insert_with_streaming(buffer, None)
    }

    /// 複数のバッファをまとめて格納する。共有の表の差し替え (件数に比例するコピー) は 1 回で済む。
    pub(crate) fn insert_all(
        &mut self,
        buffers: impl IntoIterator<Item = AudioBuffer>,
    ) -> Vec<BufferId> {
        let ids: Vec<_> = buffers.into_iter().map(|b| self.place(b, None)).collect();
        if !ids.is_empty() {
            self.sync_shared();
        }
        ids
    }

    /// streaming worker handle 付きでバッファを格納する内部実装。
    fn insert_with_streaming(
        &mut self,
        buffer: AudioBuffer,
        streaming: Option<StreamingHandle>,
    ) -> BufferId {
        let id = self.place(buffer, streaming);
        self.sync_shared();
        id
    }

    /// スロットに置く。サウンドスレッドから見えるのは、次の `sync_shared` から。
    fn place(&mut self, mut buffer: AudioBuffer, streaming: Option<StreamingHandle>) -> BufferId {
        let (index, generation) = self.allocate_slot();
        let id = BufferId { index, generation };
        // streaming の場合、サウンドスレッドが Event::StreamingUnderrun 発火時に
        // 正しい BufferId (index + generation) を載せられるよう、状態に書き込んでおく。
        // sync_shared でサウンドスレッドから可視になる前にここで書き込むこと。
        if let Some(state) = buffer.streaming_state() {
            state.set_buffer_id(id);
        }
        buffer.key = BufferKey::new(id);
        self.buffers[index as usize] = Some(Arc::new(buffer));
        self.streaming_handles[index as usize] = streaming;
        id
    }

    fn allocate_slot(&mut self) -> (u32, u32) {
        if let Some(index) = self.free_list.pop() {
            let generation = self.slots[index as usize].generation;
            self.slots[index as usize] = BufferSlot {
                generation,
                occupied: true,
            };
            // 旧 streaming handle が残っていることはない (unload で take 済み) が念のため。
            self.streaming_handles[index as usize] = None;
            (index, generation)
        } else {
            let index = self.next_index;
            self.next_index += 1;
            self.slots.push(BufferSlot {
                generation: 0,
                occupied: true,
            });
            self.buffers.push(None);
            self.streaming_handles.push(None);
            (index, 0)
        }
    }

    fn sync_shared(&mut self) {
        self.shared.publish(self.buffers.clone());
    }

    /// 差し替えた古い表のうち、読み終わったものを解放する (`pump()` から呼ぶ)。
    pub(crate) fn collect_garbage(&mut self) {
        self.shared.collect_garbage();
    }
}
