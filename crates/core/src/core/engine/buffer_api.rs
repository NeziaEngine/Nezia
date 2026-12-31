use crate::audio::AudioBuffer;
use crate::buffer_pool::BufferId;
use crate::loader::{LoadId, LoadResult};
use crate::notification::Notification;
use crate::streaming::StreamingHandle;

use super::EngineCore;
use super::buffer_reader::BufferReader;

impl EngineCore {
    /// ロード済みのバッファを登録し、ハンドルを返す。
    ///
    /// デコードとエンコードは時間がかかるので、`EngineCore` をロックする前に済ませておく
    /// (`SoundEngine::load_with` など)。
    pub fn add_buffer(&mut self, buffer: AudioBuffer) -> BufferId {
        self.buffer_pool.insert(buffer)
    }

    /// 終わった非同期ロードをまとめて登録し、結果を通知に積む。
    pub(crate) fn finish_loads(
        &mut self,
        loads: Vec<(LoadId, Result<AudioBuffer, crate::LoadFailReason>)>,
    ) {
        let mut buffers = Vec::with_capacity(loads.len());
        let mut loaded = Vec::with_capacity(loads.len());
        for (load, result) in loads {
            match result {
                Ok(buffer) => {
                    loaded.push(load);
                    buffers.push(buffer);
                }
                Err(reason) => self.notify(Notification::LoadFailed { load, reason }),
            }
        }
        for (load, buffer) in loaded.into_iter().zip(self.buffer_pool.insert_all(buffers)) {
            self.notify(Notification::BufferLoaded { load, buffer });
        }
    }

    /// まだ取り出されていない通知から、非同期ロードの結果を探す。
    pub(crate) fn load_result(&self, id: LoadId) -> Option<LoadResult> {
        self.outbox
            .iter()
            .chain(&self.pending_notifications)
            .find_map(|n| match *n {
                Notification::BufferLoaded { load, buffer } if load == id => Some(Ok(buffer)),
                Notification::LoadFailed { load, reason } if load == id => Some(Err(reason)),
                _ => None,
            })
    }

    #[cfg(test)]
    pub fn load_from_memory(
        &mut self,
        bytes: &[u8],
    ) -> Result<BufferId, Box<dyn std::error::Error>> {
        let options = crate::audio::LoadOptions::default();
        crate::audio::load_from_memory_with(bytes, options).map(|b| self.add_buffer(b))
    }

    #[cfg(test)]
    pub fn load_from_pcm(&mut self, samples: &[f32], channels: u16, sample_rate: u32) -> BufferId {
        self.add_buffer(AudioBuffer::from_pcm(samples, channels, sample_rate))
    }

    /// バッファをアンロードする。
    pub fn unload(&mut self, id: BufferId) -> bool {
        self.buffer_pool.unload(id)
    }

    /// 起動済みのデコードワーカーを、ストリーミングバッファとして登録する (Phase 2-4)。
    pub(crate) fn add_streaming(&mut self, handle: StreamingHandle) -> BufferId {
        self.buffer_pool.insert_streaming(handle)
    }

    /// ストリーミングバッファをシークする (worker に転送)。
    ///
    /// 静的バッファ ID に対しては no-op。`seek_source(EntityId)` と異なり、
    /// streaming はデコーダ側の cursor を移動するためバッファ単位で指定する。
    pub fn seek_streaming(&self, id: BufferId, frame_offset: u64) {
        self.buffer_pool.seek_streaming(id, frame_offset);
    }

    /// ストリーミングバッファのループフラグを設定する (worker に転送)。
    ///
    /// `true` で worker が EOF 到達時にファイル先頭へ巻き戻す (全体ループ)。
    /// 部分ループ (loop start/end) は将来フェーズで対応。
    /// 静的バッファ ID に対しては no-op。
    pub fn set_streaming_loop(&self, id: BufferId, looping: bool) {
        self.buffer_pool.set_streaming_loop(id, looping);
    }

    /// 指定バッファに対する読み取り専用ハンドルを開く。
    ///
    /// `BufferReader` は内部で `Arc<AudioBuffer>` を保持するため、main thread が
    /// `unload(id)` してもハンドルが生きている間はバッファのメモリは解放されない。
    /// **任意のスレッドから `read_frames` を呼べる** のが特徴で、Unity の
    /// `AudioClip.Create(stream: true, pcmReadCallback)` のように、main thread と
    /// 別のスレッドから PCM をストリーム供給したいケース向け。
    pub fn open_buffer_reader(&self, id: BufferId) -> Option<BufferReader> {
        let index = self.buffer_pool.resolve(id)? as usize;
        let snapshot = self.buffer_pool.shared_snapshot();
        let buf = snapshot.get(index).and_then(|slot| slot.clone())?;
        Some(BufferReader { buffer: buf })
    }
}
