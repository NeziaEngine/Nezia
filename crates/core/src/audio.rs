use std::borrow::Cow;
use std::fs::File;
use std::io::{Cursor, Read, Seek};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use crate::adpcm::{AdpcmData, AdpcmLayer, NZAD_MAGIC, NzadHeader};
use crate::buffer_pool::BufferKey;
use crate::streaming::StreamingState;

/// メモリでの持ち方。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BufferStorage {
    /// 層つき ADPCM。i16 の半分以下 (全層で 1/2.13、Base だけなら 1/4)。
    /// 9 チャンネル以上は、これを選んでも i16 で持つ。
    #[default]
    Adpcm,
    /// i16 のまま持つ。
    Pcm16,
}

/// ロードの設定。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LoadOptions {
    /// 入力が圧縮済みの `NZAD` なら、これによらず ADPCM のまま持つ。
    pub storage: BufferStorage,
    /// これより上の層は持たない。`Pcm16` で持つときは無視する。
    pub max_layer: AdpcmLayer,
}

/// オーディオバッファ。静的にデコード済みの PCM、または進行中のストリーミング供給を表す。
///
/// **公開 API は静的・streaming で同形** (`channels` / `sample_rate` / `frame_count` /
/// `is_streaming`)。内部表現は `AudioBufferInner` で分離する。
///
/// ## 静的バッファ
/// 全 PCM を **i16** のインターリーブ形式で保持する (f32 の半分のメモリ)。効果音など
/// フルロードするユースケース向け。ミックス時に f32 へ戻す係数 [`I16_TO_F32`] は
/// ゲイン側に畳み込むため、サンプルごとに増える処理は整数→浮動小数の変換 1 命令のみ。
/// 16bit より高精度な素材は読み込み時に TPDF ディザをかけて量子化する
/// (ロードマップ「横断テーマ — メモリ優位」)。
///
/// ## ストリーミングバッファ
/// 部分デコードされた PCM をミラーリングバッファ経由で供給する。
/// デコードはバックグラウンドワーカが担当 (`crate::streaming::worker`)。
/// 詳細は `docs/design/core/streaming.md` を参照。
pub struct AudioBuffer {
    /// チャンネル数 (1 = モノラル, 2 = ステレオ)。
    pub channels: u16,
    /// サンプルレート (Hz)。
    pub sample_rate: u32,
    /// 置かれている場所と世代 (`buffer_pool::BufferKey`)。プールに置くときに書く。
    pub(crate) key: BufferKey,
    inner: AudioBufferInner,
}

enum AudioBufferInner {
    /// インターリーブされた PCM サンプル (f32) を全保持。
    Static(Vec<i16>),
    /// 層つき ADPCM のまま保持し、ミックスの直前に展開する。
    Adpcm(AdpcmData),
    /// ストリーミング: ワーカが供給するミラーバッファへのハンドル。
    Streaming(Arc<StreamingState>),
}

impl AudioBuffer {
    /// 静的バッファ: 総フレーム数 (= samples.len() / channels)。
    /// ストリーミングバッファ: 0 を返す (総フレーム数は不明、worker 側で管理)。
    #[must_use]
    pub fn frame_count(&self) -> usize {
        match &self.inner {
            AudioBufferInner::Static(s) => {
                if self.channels == 0 {
                    0
                } else {
                    s.len() / self.channels as usize
                }
            }
            AudioBufferInner::Adpcm(d) => d.frame_count(),
            AudioBufferInner::Streaming(_) => 0,
        }
    }

    /// ストリーミングバッファかどうか。
    #[inline]
    #[must_use]
    pub fn is_streaming(&self) -> bool {
        matches!(self.inner, AudioBufferInner::Streaming(_))
    }

    /// バッファが保持する PCM (静的) / mirror リング (streaming) の実バイト数。
    /// `memory_stats` walker 用。`AudioBuffer` 自身のメタサイズは含まない。
    #[must_use]
    pub(crate) fn payload_bytes(&self) -> usize {
        match &self.inner {
            AudioBufferInner::Static(s) => s.capacity() * std::mem::size_of::<i16>(),
            AudioBufferInner::Adpcm(d) => d.byte_size(),
            AudioBufferInner::Streaming(state) => state.ring.byte_size(),
        }
    }

    /// デコード済み PCM (interleaved **i16**) への読み取り専用アクセス。
    /// ADPCM と streaming のバッファでは None (PCM を持たないため)。
    /// f32 の値が必要なら各サンプルに [`I16_TO_F32`] を掛ける。
    ///
    /// エンジン外のツール層 (daemon の波形ピーク計算等) が、デコード結果を
    /// そのまま読むための窓口。エンジン内部は `static_samples` を使う。
    #[must_use]
    pub fn samples(&self) -> Option<&[i16]> {
        self.static_samples()
    }

    /// i16 で保持するバッファのサンプル列への参照。それ以外は None。
    ///
    /// ミキシングシステムが random access (looping wrap) を行うために使う。
    /// streaming は `streaming_state()` 経由でリングから読む。
    #[must_use]
    pub(crate) fn static_samples(&self) -> Option<&[i16]> {
        match &self.inner {
            AudioBufferInner::Static(s) => Some(s),
            AudioBufferInner::Adpcm(_) | AudioBufferInner::Streaming(_) => None,
        }
    }

    /// ストリーミング状態への参照。静的の場合は None。
    #[must_use]
    pub(crate) fn streaming_state(&self) -> Option<&Arc<StreamingState>> {
        match &self.inner {
            AudioBufferInner::Streaming(s) => Some(s),
            AudioBufferInner::Static(_) | AudioBufferInner::Adpcm(_) => None,
        }
    }

    /// 層つき ADPCM のデータ。それ以外の保持形式では None。
    #[must_use]
    pub(crate) fn adpcm(&self) -> Option<&AdpcmData> {
        match &self.inner {
            AudioBufferInner::Adpcm(d) => Some(d),
            _ => None,
        }
    }

    /// 層つき ADPCM のまま保持する `AudioBuffer` を構築する。
    #[must_use]
    pub fn from_adpcm(data: AdpcmData) -> Self {
        Self {
            channels: data.channels(),
            sample_rate: data.sample_rate(),
            key: BufferKey::default(),
            inner: AudioBufferInner::Adpcm(data),
        }
    }

    /// インターリーブの i16 PCM。ADPCM は展開する。ストリーミングでは None。
    #[must_use]
    pub fn to_pcm(&self) -> Option<Cow<'_, [i16]>> {
        match &self.inner {
            AudioBufferInner::Static(s) => Some(Cow::Borrowed(s)),
            AudioBufferInner::Adpcm(d) => Some(Cow::Owned(d.decode(AdpcmLayer::High))),
            AudioBufferInner::Streaming(_) => None,
        }
    }

    /// `options` の持ち方に変える。i16 → ADPCM だけを行い、圧縮できないもの
    /// (9 チャンネル以上など) とすでに ADPCM のものは、そのまま返す。
    #[must_use]
    fn stored(self, options: LoadOptions, cancel: &AtomicBool) -> Self {
        if options.storage == BufferStorage::Adpcm
            && let Some(pcm) = self.static_samples()
            && let Ok(data) = AdpcmData::encode_unless(
                pcm,
                self.channels,
                self.sample_rate,
                options.max_layer,
                cancel,
            )
        {
            return Self::from_adpcm(data);
        }
        self
    }

    /// 既にデコード済みの PCM サンプル列から `AudioBuffer` を構築する。
    ///
    /// Unity の `AudioClip.GetData()` 結果のような、ホスト側で既にデコード済みの
    /// データを Nezia バッファに取り込む経路で利用する。
    ///
    /// `samples` はインターリーブ形式 (ステレオなら `[L0, R0, L1, R1, ...]`)。
    /// `channels` は 1 以上、`sample_rate` も 1 以上を想定する。
    ///
    /// 内部では i16 に量子化して保持する。入力がすべて 16bit の格子上にある
    /// (= 元が 16bit 素材) なら誤差なしで変換し、そうでなければ TPDF ディザをかける。
    pub fn from_pcm(samples: &[f32], channels: u16, sample_rate: u32) -> Self {
        let dither = !is_on_i16_grid(samples);
        let mut out = Vec::with_capacity(samples.len());
        let mut q = Quantizer::new(dither);
        q.extend(&mut out, samples);
        Self::from_pcm_i16(out, channels, sample_rate)
    }

    /// i16 のインターリーブ PCM から `AudioBuffer` を構築する (量子化済みデータ用)。
    pub fn from_pcm_i16(samples: Vec<i16>, channels: u16, sample_rate: u32) -> Self {
        Self {
            channels,
            sample_rate,
            key: BufferKey::default(),
            inner: AudioBufferInner::Static(samples),
        }
    }

    /// ストリーミング用 `AudioBuffer` を構築する (内部 API)。
    pub(crate) fn from_streaming(
        state: Arc<StreamingState>,
        channels: u16,
        sample_rate: u32,
    ) -> Self {
        Self {
            channels,
            sample_rate,
            key: BufferKey::default(),
            inner: AudioBufferInner::Streaming(state),
        }
    }
}

/// オーディオファイルを読み込み、デコードして `AudioBuffer` を返す。
///
/// Symphonia が対応するフォーマット (MP3, WAV, FLAC, OGG Vorbis 等) を
/// 自動判別してデコードする。エンジンは要らないので、どのスレッドで呼んでもよい。
pub fn load_with<P: AsRef<Path>>(
    path: P,
    options: LoadOptions,
) -> Result<AudioBuffer, Box<dyn std::error::Error>> {
    load_file_unless(path.as_ref(), options, &AtomicBool::new(false))
}

/// `load_with` と同じ。`cancel` が立ったら途中でやめる (戻り値は使わないこと)。
pub(crate) fn load_file_unless(
    path: &Path,
    options: LoadOptions,
    cancel: &AtomicBool,
) -> Result<AudioBuffer, Box<dyn std::error::Error>> {
    let mut file = File::open(path)?;
    let mut magic = Vec::with_capacity(NZAD_MAGIC.len());
    (&mut file)
        .take(NZAD_MAGIC.len() as u64)
        .read_to_end(&mut magic)?;
    if magic == NZAD_MAGIC {
        return load_from_memory_with(&std::fs::read(path)?, options);
    }
    file.rewind()?;
    let extension_hint = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_string());
    Ok(decode(Box::new(file), extension_hint.as_deref(), cancel)?.stored(options, cancel))
}

/// オーディオデータをメモリ上のバイト列から読み込み、デコードして `AudioBuffer` を返す。
///
/// `Resources` / `Addressables` / `UnityWebRequest` 等で取得したエンコード済みバイト列や、
/// `NeziaAudioClip` が保持する元ファイルバイト列をそのままデコードする経路。
/// バイト列はコピーされるため、呼出後に `bytes` を解放してよい。
///
/// 圧縮済みの `NZAD` ([`AdpcmData::to_bytes`]) なら、ADPCM のまま保持する。
pub fn load_from_memory_with(
    bytes: &[u8],
    options: LoadOptions,
) -> Result<AudioBuffer, Box<dyn std::error::Error>> {
    if is_nzad(bytes) {
        return load_nzad(bytes, options);
    }
    // symphonia の MediaSource は 'static を要求する。`Vec<u8>` を所有させる。
    load_bytes_unless(bytes.to_vec(), options, &AtomicBool::new(false))
}

/// 圧縮済みの `NZAD` か。検査とコピーだけで済むので、ほかの形式よりずっと速くロードできる。
#[must_use]
pub(crate) fn is_nzad(bytes: &[u8]) -> bool {
    NzadHeader::peek(bytes).is_some()
}

fn load_nzad(
    bytes: &[u8],
    options: LoadOptions,
) -> Result<AudioBuffer, Box<dyn std::error::Error>> {
    let data = AdpcmData::from_bytes(bytes, options.max_layer)?;
    Ok(AudioBuffer::from_adpcm(data))
}

/// `load_from_memory_with` と同じだが、バイト列を所有するのでコピーしない。
/// `cancel` が立ったら途中でやめる (戻り値は使わないこと)。
pub(crate) fn load_bytes_unless<T: AsRef<[u8]> + Send + Sync + 'static>(
    bytes: T,
    options: LoadOptions,
    cancel: &AtomicBool,
) -> Result<AudioBuffer, Box<dyn std::error::Error>> {
    if is_nzad(bytes.as_ref()) {
        return load_nzad(bytes.as_ref(), options);
    }
    Ok(decode(Box::new(Cursor::new(bytes)), None, cancel)?.stored(options, cancel))
}

/// 既にデコード済みの PCM サンプル列から、`options` の持ち方の `AudioBuffer` を作る。
#[must_use]
pub fn load_from_pcm_with(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    options: LoadOptions,
) -> AudioBuffer {
    load_pcm_unless(
        samples,
        channels,
        sample_rate,
        options,
        &AtomicBool::new(false),
    )
}

/// `load_from_pcm_with` と同じ。`cancel` が立ったら途中でやめる (戻り値は使わないこと)。
pub(crate) fn load_pcm_unless(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    options: LoadOptions,
    cancel: &AtomicBool,
) -> AudioBuffer {
    AudioBuffer::from_pcm(samples, channels, sample_rate).stored(options, cancel)
}

/// エンコード済みのバイト列を、圧縮済みの `NZAD` に変える (インポーター用)。
///
/// 入力が `NZAD` なら、`max_layer` より上の層を取り除く。9 チャンネル以上は `Err`。
pub fn encode_adpcm(
    bytes: &[u8],
    max_layer: AdpcmLayer,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    if NzadHeader::peek(bytes).is_some() {
        return Ok(AdpcmData::from_bytes(bytes, max_layer)?.to_bytes());
    }
    let cancel = AtomicBool::new(false);
    let buffer = decode(Box::new(Cursor::new(bytes.to_vec())), None, &cancel)?;
    let pcm = buffer.static_samples().unwrap_or_default();
    Ok(AdpcmData::encode(pcm, buffer.channels, buffer.sample_rate, max_layer)?.to_bytes())
}

/// オーディオファイルのメタデータ。
#[derive(Debug, Clone, Copy)]
pub struct AudioMetadata {
    pub sample_rate: u32,
    pub channels: u16,
    /// 総フレーム数 (チャンネル数で割る前のサンプル数)。
    /// コンテナがフレーム数を持たない場合は 0。
    pub total_frames: u64,
}

/// メモリ上のバイト列からオーディオメタデータのみを取得する (フルデコードしない)。
///
/// `NeziaAudioImporter` が ScriptableObject 化する際に sample rate / channels /
/// total frames を埋めるために使う。`AudioBuffer::create_audio_clip_proxy()` 相当の
/// API も同じメタデータでサイズが決まる。
pub fn peek_metadata(bytes: &[u8]) -> Result<AudioMetadata, Box<dyn std::error::Error>> {
    if let Some(header) = NzadHeader::peek(bytes) {
        let h = header?;
        return Ok(AudioMetadata {
            sample_rate: h.sample_rate,
            channels: h.channels,
            total_frames: h.frame_count,
        });
    }
    let cursor = Cursor::new(bytes.to_vec());
    let mss = MediaSourceStream::new(Box::new(cursor), Default::default());

    let probed = symphonia::default::get_probe().format(
        &Hint::new(),
        mss,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    )?;

    let track = probed
        .format
        .default_track()
        .ok_or("no audio track found")?;
    let codec = &track.codec_params;

    Ok(AudioMetadata {
        sample_rate: codec.sample_rate.unwrap_or(0),
        channels: codec.channels.map(|c| c.count() as u16).unwrap_or(0),
        total_frames: codec.n_frames.unwrap_or(0),
    })
}

/// MediaSource からデコードする内部実装。
fn decode(
    source: Box<dyn MediaSource>,
    extension: Option<&str>,
    cancel: &AtomicBool,
) -> Result<AudioBuffer, Box<dyn std::error::Error>> {
    let mss = MediaSourceStream::new(source, Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = extension {
        hint.with_extension(ext);
    }

    let mut probed = symphonia::default::get_probe().format(
        &hint,
        mss,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    )?;

    // iTunSMPB タグを ID3v2 メタデータから読む (symphonia 0.5.5 は MP3 demuxer 内で
    // iTunSMPB を `delay`/`padding` に反映しないため、ここで補完する)。
    let itunsmpb = read_itunsmpb_from_probed(&mut probed);

    let mut format = probed.format;

    // format reader 側 (パケット読み込み中に出現する ID3v2) も念のため確認。
    let itunsmpb = itunsmpb.or_else(|| read_itunsmpb_from_format(&mut format));

    let track = format.default_track().ok_or("no audio track found")?;

    let channels = track
        .codec_params
        .channels
        .map(|ch| ch.count() as u16)
        .unwrap_or(2);
    let sample_rate = track.codec_params.sample_rate.unwrap_or(44100);
    let track_id = track.id;
    let mut delay_frames = track.codec_params.delay.unwrap_or(0) as usize;
    let mut padding_frames = track.codec_params.padding.unwrap_or(0) as usize;
    if let Some((priming, padding)) = itunsmpb {
        // タグ未指定の場合のみ iTunSMPB を採用 (LAME タグが優先)。
        if delay_frames == 0 {
            delay_frames = priming as usize;
        }
        if padding_frames == 0 {
            padding_frames = padding as usize;
        }
    }
    let n_frames_hint = track.codec_params.n_frames.map(|n| n as usize);

    // 16bit 以下の PCM 素材は 16bit 格子上にあるので誤差なしで量子化できる。
    // それ以外 (24/32bit PCM、Vorbis / MP3 などの浮動小数を出す非可逆コーデック) は
    // TPDF ディザをかける。
    let dither = !matches!(track.codec_params.bits_per_sample, Some(b) if b <= 16);

    let mut decoder =
        symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default())?;

    // f32 はパケット単位の作業バッファだけにし、全体は最初から i16 で溜める。
    // 全量を f32 で溜めてから変換する場合に比べ、読み込み時のピークメモリは半分以下になる。
    let mut all_samples: Vec<i16> = Vec::with_capacity(
        n_frames_hint
            .map(|n| n.saturating_mul(channels.max(1) as usize))
            .unwrap_or(0),
    );
    let mut quantizer = Quantizer::new(dither);
    let mut sample_buf: Option<SampleBuffer<f32>> = None;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(symphonia::core::errors::Error::IoError(ref e))
                if e.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(e) => return Err(e.into()),
        };

        if packet.track_id() != track_id {
            continue;
        }

        let decoded = decoder.decode(&packet)?;
        let spec = *decoded.spec();
        let duration = decoded.capacity() as u64;

        let buf = match &mut sample_buf {
            Some(b) if b.capacity() as u64 >= duration * spec.channels.count() as u64 => b,
            _ => sample_buf.insert(SampleBuffer::<f32>::new(duration, spec)),
        };
        buf.copy_interleaved_ref(decoded);
        quantizer.extend(&mut all_samples, buf.samples());
    }

    let trimmed = trim_priming_padding(
        all_samples,
        channels,
        delay_frames,
        padding_frames,
        n_frames_hint,
    );
    Ok(AudioBuffer::from_pcm_i16(trimmed, channels, sample_rate))
}

/// iTunSMPB タグ (Apple iTunes/Music が MP3 に書き込む gapless 再生用メタデータ) から
/// `(priming_frames, padding_frames)` を読み出す。
///
/// iTunSMPB は ID3v2 COMM フレームに格納された 12 個のスペース区切り 8/16 桁 hex 値で、
/// 2 番目のフィールドが encoder delay (priming)、3 番目が encoder padding。例:
///
/// ```text
/// " 00000000 00000210 0000087C 000000000008BF74 ..."
///              ^priming  ^padding
/// ```
///
/// symphonia 0.5.5 は MP3 demuxer 内で iTunSMPB を `CodecParameters::{delay, padding}` に
/// 反映しないため (LAME タグのみ対応)、ここで補完して Apple Music 互換の seamless 再生を
/// 実現する。
fn read_itunsmpb_from_probed(
    probed: &mut symphonia::core::probe::ProbeResult,
) -> Option<(u32, u32)> {
    let metadata = probed.metadata.get()?;
    let rev = metadata.current()?;
    find_itunsmpb_in_revision(rev)
}

fn read_itunsmpb_from_format(
    format: &mut Box<dyn symphonia::core::formats::FormatReader>,
) -> Option<(u32, u32)> {
    let metadata = format.metadata();
    let rev = metadata.current()?;
    find_itunsmpb_in_revision(rev)
}

fn find_itunsmpb_in_revision(rev: &symphonia::core::meta::MetadataRevision) -> Option<(u32, u32)> {
    use symphonia::core::meta::Value;
    // symphonia 0.5.5 の ID3v2 reader は COMM フレームの description フィールド
    // ("iTunSMPB" 等の識別子) を捨てるため、key 一致では判別できない。代わりに
    // value の形式 (12 個のスペース区切り hex、4 番目が 16 桁) で識別する。
    for tag in rev.tags() {
        let s = match &tag.value {
            Value::String(s) => s.as_str(),
            _ => continue,
        };
        if let Some(result) = parse_itunsmpb(s) {
            return Some(result);
        }
    }
    None
}

/// iTunSMPB の文字列表現から `(priming, padding)` を解析する。
///
/// iTunSMPB は 12 個のスペース区切り hex フィールドからなり、ユニークな署名:
/// - フィールド 0..3, 4..12: 8 桁 hex
/// - フィールド 3: 16 桁 hex (元音声の総サンプル数)
///
/// この形式に厳密一致しない文字列 (iTunNORM, 通常コメント等) は弾く。
fn parse_itunsmpb(s: &str) -> Option<(u32, u32)> {
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() != 12 {
        return None;
    }
    // 形式署名チェック: 4 番目だけが 16 桁、残りは 8 桁。
    if parts[3].len() != 16 {
        return None;
    }
    if parts
        .iter()
        .enumerate()
        .any(|(i, p)| i != 3 && p.len() != 8)
    {
        return None;
    }
    if parts
        .iter()
        .any(|p| !p.chars().all(|c| c.is_ascii_hexdigit()))
    {
        return None;
    }
    let priming = u32::from_str_radix(parts[1], 16).ok()?;
    let padding = u32::from_str_radix(parts[2], 16).ok()?;
    Some((priming, padding))
}

/// i16 → f32 の変換係数。ミックス時はこれをゲインに畳み込む。
pub const I16_TO_F32: f32 = 1.0 / 32768.0;

/// すべてのサンプルが 16bit の格子上 (`x * 32768` が整数) にあるか。
///
/// 元が 16bit 素材の f32 (Unity の `AudioClip.GetData()` など) を誤差なしで
/// 戻すための判定。範囲外 (|x| > 1) は量子化時にクランプされる。
fn is_on_i16_grid(samples: &[f32]) -> bool {
    samples.iter().all(|&x| {
        let v = x * 32768.0;
        v == v.trunc()
    })
}

/// f32 → i16 の量子化器。`dither` が true なら TPDF ディザ (±1 LSB の三角分布ノイズ)
/// を加えてから丸める。読み込み時に 1 回だけ使うので、実行時のコストはない。
///
/// 乱数は xorshift32 (固定シード) で、同じ入力からは常に同じ出力が得られる。
struct Quantizer {
    dither: bool,
    rng: u32,
}

impl Quantizer {
    fn new(dither: bool) -> Self {
        Self {
            dither,
            rng: 0x9E37_79B9,
        }
    }

    #[inline]
    fn next_unit(&mut self) -> f32 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.rng = x;
        // 上位 24bit を [0, 1) に写す。
        (x >> 8) as f32 * (1.0 / 16_777_216.0)
    }

    fn extend(&mut self, out: &mut Vec<i16>, samples: &[f32]) {
        out.reserve(samples.len());
        if self.dither {
            for &x in samples {
                let noise = self.next_unit() - self.next_unit();
                out.push(quantize(x * 32768.0 + noise));
            }
        } else {
            out.extend(samples.iter().map(|&x| quantize(x * 32768.0)));
        }
    }
}

#[inline]
fn quantize(v: f32) -> i16 {
    v.round().clamp(i16::MIN as f32, i16::MAX as f32) as i16
}

/// コーデックがデコード結果に挿入する priming (先頭) / padding (末尾) サンプルを取り除く。
///
/// MDCT overlap-add やフレーム長境界揃えのための無音であり、`CodecParameters::{delay, padding}`
/// の指示通り再生時にスキップする責務は呼出側にある。trim しないとループ再生時に
/// 「本来音 → 末尾無音 → 先頭無音 → 本来音」となり、ループ境界でクリック音が発生する
/// (静的バッファのギャップレス再生問題)。
///
/// 業界標準 (Unity / Wwise / FMOD) と同じく **コーデックのメタデータに従った範囲のみ trim** する。
/// シームレスループには loop-ready な形式 (Vorbis / WAV / Opus) と適切な authoring が必要で、
/// 任意 MP3 を seamless にする処理 (silence 検出, crossfade) は意図的に行わない。
///
/// 1. **タグベース trim** — `delay`/`padding` が指定されていれば仕様通り削る (LAME-tagged MP3 等)。
/// 2. **n_frames ベース truncation** — タグが無くても symphonia が「再生すべき総フレーム数」を
///    `n_frames` に格納していれば、それを超える末尾余剰 (encoder padding) を切り詰める。
fn trim_priming_padding<T>(
    mut samples: Vec<T>,
    channels: u16,
    delay_frames: usize,
    padding_frames: usize,
    n_frames_hint: Option<usize>,
) -> Vec<T> {
    let ch = channels.max(1) as usize;

    // Step 1: タグから読み取れた値を優先して trim。
    let head = delay_frames.saturating_mul(ch).min(samples.len());
    if head > 0 {
        samples.drain(..head);
    }
    let tail = padding_frames.saturating_mul(ch).min(samples.len());
    if tail > 0 {
        samples.truncate(samples.len() - tail);
    }

    // Step 2: `n_frames` が示す長さを超える分は末尾余剰 (encoder padding) として切り詰める。
    if let Some(target_frames) = n_frames_hint {
        let target_samples = target_frames.saturating_mul(ch);
        if samples.len() > target_samples {
            samples.truncate(target_samples);
        }
    }

    samples
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_values_round_trip_exactly() {
        // 16bit 格子上の値 (元が 16bit 素材) は誤差なしで往復する。
        let src: Vec<f32> = [-32768i32, -12345, -1, 0, 1, 16384, 32767]
            .iter()
            .map(|&v| v as f32 / 32768.0)
            .collect();
        let buf = AudioBuffer::from_pcm(&src, 1, 48_000);
        let out: Vec<f32> = buf
            .samples()
            .expect("static")
            .iter()
            .map(|&s| s as f32 * I16_TO_F32)
            .collect();
        assert_eq!(out, src);
    }

    #[test]
    fn off_grid_values_are_dithered_within_two_lsb() {
        let src: Vec<f32> = (0..4096).map(|i| (i as f32 * 0.37).sin() * 0.9).collect();
        assert!(!is_on_i16_grid(&src));
        let buf = AudioBuffer::from_pcm(&src, 1, 48_000);
        let samples = buf.samples().expect("static");
        let mut sum_err = 0.0f64;
        for (&q, &x) in samples.iter().zip(&src) {
            let err = q as f32 * I16_TO_F32 - x;
            assert!(err.abs() <= 2.0 / 32768.0, "err {err}");
            sum_err += err as f64;
        }
        // TPDF ディザは平均 0 (直流成分を持ち込まない)。
        let mean = sum_err / src.len() as f64;
        assert!(mean.abs() < 0.1 / 32768.0, "mean {mean}");
    }

    #[test]
    fn out_of_range_values_are_clamped() {
        let buf = AudioBuffer::from_pcm(&[1.0, -1.0, 2.0, -2.0], 1, 48_000);
        assert_eq!(
            buf.samples().expect("static"),
            &[32767, -32768, 32767, -32768]
        );
    }

    #[test]
    fn static_payload_is_half_of_f32() {
        let buf = AudioBuffer::from_pcm(&[0.0f32; 1000], 2, 48_000);
        assert_eq!(buf.frame_count(), 500);
        assert_eq!(buf.payload_bytes(), 1000 * std::mem::size_of::<i16>());
    }

    #[test]
    fn quantizer_is_deterministic() {
        let src: Vec<f32> = (0..256).map(|i| i as f32 * 1e-4).collect();
        let a = AudioBuffer::from_pcm(&src, 1, 48_000);
        let b = AudioBuffer::from_pcm(&src, 1, 48_000);
        assert_eq!(a.samples(), b.samples());
    }

    fn options(storage: BufferStorage, max_layer: AdpcmLayer) -> LoadOptions {
        LoadOptions { storage, max_layer }
    }

    #[test]
    fn storage_and_layers_decide_the_size() {
        let pcm: Vec<f32> = (0..1280).map(|i| (i as f32 * 0.05).sin() * 0.5).collect();
        // ステレオ 640 フレーム = 10 ブロック × 2。
        for (storage, layer, bytes) in [
            (BufferStorage::Pcm16, AdpcmLayer::Base, 2560),
            (BufferStorage::Adpcm, AdpcmLayer::Base, 20 * 32),
            (BufferStorage::Adpcm, AdpcmLayer::Mid, 20 * 40),
            (BufferStorage::Adpcm, AdpcmLayer::High, 20 * 60),
        ] {
            let b = load_from_pcm_with(&pcm, 2, 48_000, options(storage, layer));
            assert_eq!(b.payload_bytes(), bytes, "{storage:?} {layer:?}");
            assert_eq!(b.frame_count(), 640);
            assert_eq!(b.to_pcm().unwrap().len(), 1280);
        }
    }

    #[test]
    fn unsupported_channel_counts_stay_uncompressed() {
        let b = load_from_pcm_with(
            &[0.5; 90],
            9,
            48_000,
            options(BufferStorage::Adpcm, AdpcmLayer::High),
        );
        assert_eq!(b.samples().map(<[i16]>::len), Some(90));
    }

    #[test]
    fn encoded_files_stay_compressed_whatever_the_storage() {
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + 2000_u32).to_le_bytes());
        wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
        wav.extend(44_100_u32.to_le_bytes());
        wav.extend(88_200_u32.to_le_bytes());
        wav.extend(b"\x02\0\x10\0data");
        wav.extend(2000_u32.to_le_bytes());
        wav.extend((0..1000_i16).flat_map(|i| (i % 50 * 100).to_le_bytes()));

        let full = encode_adpcm(&wav, AdpcmLayer::High).unwrap();
        let b = load_from_memory_with(&full, options(BufferStorage::Pcm16, AdpcmLayer::High));
        assert_eq!(b.unwrap().payload_bytes(), 16 * 60);
        // 圧縮済みのファイルからは、上の層を取り除くだけ。作り直したものと一致する。
        let mid = encode_adpcm(&full, AdpcmLayer::Mid).unwrap();
        assert_eq!(mid, encode_adpcm(&wav, AdpcmLayer::Mid).unwrap());
        let b = load_from_memory_with(&full, options(BufferStorage::Pcm16, AdpcmLayer::Base));
        assert_eq!(b.unwrap().payload_bytes(), 16 * 32);
        assert!(encode_adpcm(b"not audio", AdpcmLayer::High).is_err());
    }
}
