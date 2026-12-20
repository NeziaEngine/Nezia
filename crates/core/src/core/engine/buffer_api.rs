use std::path::Path;

use crate::buffer_pool::BufferId;
use crate::streaming::StreamingOpts;

use super::SoundEngine;
use super::buffer_reader::BufferReader;

impl SoundEngine {
    /// オーディオファイルをロードし、ハンドルを返す。
    pub fn load<P: AsRef<Path>>(
        &mut self,
        path: P,
    ) -> Result<BufferId, Box<dyn std::error::Error>> {
        self.buffer_pool.load(path)
    }

    /// メモリ上のエンコード済みバイト列からロードし、ハンドルを返す。
    ///
    /// 統合層からの主要ロード経路。`NeziaAudioClip` の保持バイト列、Addressables、
    /// `UnityWebRequest` などホスト側で取得したバイト列をそのままデコードする。
    pub fn load_from_memory(
        &mut self,
        bytes: &[u8],
    ) -> Result<BufferId, Box<dyn std::error::Error>> {
        self.buffer_pool.load_from_memory(bytes)
    }

    /// 既にデコード済みの PCM サンプル列からロードし、ハンドルを返す。
    ///
    /// Unity 標準 `AudioClip.GetData()` 結果のような、ホスト側で既に展開済みの
    /// PCM を Nezia バッファに取り込む経路（移行期間用ブリッジ）。
    /// `samples` はインターリーブ形式（ステレオなら `[L0, R0, L1, R1, ...]`）。
    /// 内部では i16 に量子化して保持する (16bit 格子上なら誤差なし、それ以外は TPDF ディザ)。
    pub fn load_from_pcm(&mut self, samples: &[f32], channels: u16, sample_rate: u32) -> BufferId {
        self.buffer_pool
            .load_from_pcm(samples, channels, sample_rate)
    }

    /// バッファをアンロードする。
    pub fn unload(&mut self, id: BufferId) -> bool {
        self.buffer_pool.unload(id)
    }

    /// オーディオファイルを **ストリーミング再生用** にロードする (Phase 2-4)。
    ///
    /// バックグラウンドのデコードワーカが起動し、再生位置に応じて部分デコードを行う。
    /// 戻り値の `BufferId` は静的バッファと同じ ID 空間で、`play_with_handle` 等の
    /// 既存 API がそのまま利用できる。長尺 BGM 用途を想定。
    pub fn load_streaming<P: AsRef<Path>>(
        &mut self,
        path: P,
        opts: StreamingOpts,
    ) -> Result<BufferId, Box<dyn std::error::Error>> {
        self.buffer_pool.load_streaming(path, opts)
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
