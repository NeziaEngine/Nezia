//! 層つき ADPCM のバッファのミキシング (`docs/design/core/adpcm.md`)。
//!
//! 必要なブロックだけを作業領域に展開し、[`super::mix_static`] と同じ計算でミックスする。
//! 全体を展開して `mix_static` に渡した結果と、ビット単位で一致する。
//!
//! 展開は 8 ブロック単位なので、1 体ずつでは空きが出る。[`prepare`] がこの先のボイスのぶんも
//! まとめて展開する。ループの折り返しなど、足りなくなったぶんはその場で展開する。

use std::ops::Range;

use crate::adpcm::{AdpcmData, BLOCK_FRAMES, Block, BlockRef, LayerRamps, decode_refs};
use crate::audio::I16_TO_F32;
use crate::source::world::SourceWorld;

use super::lod::{AudioLod, VoiceLayers, VoiceLod};
use super::output::VoiceOutput;
use super::{MixCtx, advance_of, loudness};

/// まとめて展開するブロック数 (32 KB)。
const BATCH_BLOCKS: usize = 256;
/// ボイス 1 体が一度に使うブロック数の上限 (8 KB)。8 チャンネルでも 1 チャンネル 8 ブロック。
const VOICE_BLOCKS: usize = 64;

/// 展開するバッファの範囲。チャンネルごとに `blocks` 個を続けて置く。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Window {
    /// 最初のブロック。
    first: usize,
    /// 1 チャンネルのブロック数。バッファの終わりを含むときは、末尾に先頭のブロックを 1 つ足す
    /// (補間に使う「次のフレーム」を置く場所と、ループしたときの値)。
    blocks: usize,
    /// バッファの終わりを含む。
    tail: bool,
}

impl Window {
    /// `offset` から `frames` フレーム鳴らすのに要る範囲。多すぎるときは、最低 1 フレーム鳴らせる
    /// ところまでに区切る。
    fn new(data: &AdpcmData, offset: f32, advance: f32, frames: usize) -> Self {
        let max_blocks = VOICE_BLOCKS / data.channels() as usize - 1;
        let first = offset as usize / BLOCK_FRAMES;
        let start = first * BLOCK_FRAMES;
        // 補間の相手 1 フレームと、位置の丸めの余裕 1 フレーム。
        let end_at = |frames: usize| {
            let last = offset + advance * frames.saturating_sub(1) as f32;
            (last as usize).saturating_add(3).max(start + 1)
        };
        let mut end = end_at(frames);
        if end > start + max_blocks * BLOCK_FRAMES {
            // 使わないブロックまで展開しないよう、収まるフレーム数で決め直す。
            let room = ((max_blocks - 1) * BLOCK_FRAMES - 3) as f32;
            end = end_at(((room / advance) as usize).clamp(1, frames));
        }
        let end = end.min(data.frame_count());
        let blocks = (end.div_ceil(BLOCK_FRAMES) - first).min(max_blocks);
        let tail = first + blocks >= data.blocks();
        Self {
            first,
            blocks: blocks + usize::from(tail),
            tail,
        }
    }

    /// 全チャンネルのブロック数。
    fn len(&self, data: &AdpcmData) -> usize {
        self.blocks * data.channels() as usize
    }

    /// `slot` 番目に置くブロックの、層の中での番号。
    fn source(&self, data: &AdpcmData, slot: usize) -> usize {
        let (ch, i) = (slot / self.blocks, slot % self.blocks);
        let block = if self.tail && i + 1 == self.blocks {
            0
        } else {
            self.first + i
        };
        ch * data.blocks() + block
    }

    /// `slot` 番目に置くブロックを、層の割合とともに指す。`layers` は範囲の先頭からの割合。
    fn block<'a>(&self, data: &'a AdpcmData, slot: usize, layers: LayerRamps) -> BlockRef<'a> {
        BlockRef {
            data,
            index: self.source(data, slot),
            layers: layers.skip(slot % self.blocks * BLOCK_FRAMES),
        }
    }

    /// `offset` から鳴らすときの、範囲の先頭からの層の割合。
    fn ramps(&self, layers: &VoiceLayers, cursor: &Cursor, frames: usize) -> LayerRamps {
        let offset = cursor.offset - (self.first * BLOCK_FRAMES) as f32;
        layers.ramps(offset, cursor.advance, cursor.produced, frames)
    }

    /// 使うブロックの目盛りの最大値。
    fn max_step(&self, data: &AdpcmData) -> i32 {
        (0..self.len(data)).fold(0, |max, slot| {
            max.max(data.max_step(self.source(data, slot)))
        })
    }

    /// 補間に使う「最後の次のフレーム」を置く。ループなら先頭、そうでなければ最後のフレーム。
    fn close(&self, data: &AdpcmData, looping: bool, out: &mut [Block]) {
        if !self.tail {
            return;
        }
        let end = data.frame_count() - self.first * BLOCK_FRAMES;
        for ch in out.chunks_exact_mut(self.blocks) {
            let ch = ch.as_flattened_mut();
            ch[end] = if looping {
                ch[(self.blocks - 1) * BLOCK_FRAMES]
            } else {
                ch[end - 1]
            };
        }
    }

    /// 鳴らせる位置の終わり。
    fn end(&self, data: &AdpcmData) -> usize {
        if self.tail {
            data.frame_count()
        } else {
            (self.first + self.blocks) * BLOCK_FRAMES - 1
        }
    }
}

/// 展開済みのボイス。
#[derive(Debug, Clone, Copy)]
struct Prepared {
    row: usize,
    buffer: u32,
    window: Window,
    /// 展開領域の中の位置。
    at: usize,
    layers: VoiceLayers,
    ramps: LayerRamps,
}

impl Prepared {
    const EMPTY: Self = Self {
        row: 0,
        buffer: 0,
        window: Window {
            first: 0,
            blocks: 0,
            tail: false,
        },
        at: 0,
        layers: VoiceLayers::FULL,
        ramps: LayerRamps::up_to(crate::adpcm::AdpcmLayer::High),
    };
}

/// 展開の作業領域。すべて初期化時に確保する。
pub(crate) struct AdpcmWork {
    batch: Box<[Block]>,
    /// `batch` のブロックごとの、`prepared` の番号。
    batch_voice: Box<[u16]>,
    prepared: Box<[Prepared]>,
    prepared_len: usize,
    next: usize,
    /// この行より前は、展開が要るかどうかを調べ終えている。
    scanned: usize,
    voice: Box<[Block]>,
    pub(crate) lod: AudioLod,
}

impl AdpcmWork {
    pub(crate) fn new(lod: AudioLod) -> Self {
        Self {
            batch: vec![[0; BLOCK_FRAMES]; BATCH_BLOCKS].into_boxed_slice(),
            batch_voice: vec![0; BATCH_BLOCKS].into_boxed_slice(),
            prepared: vec![Prepared::EMPTY; BATCH_BLOCKS].into_boxed_slice(),
            prepared_len: 0,
            next: 0,
            scanned: 0,
            voice: vec![[0; BLOCK_FRAMES]; VOICE_BLOCKS].into_boxed_slice(),
            lod,
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        size_of_val(&*self.batch)
            + size_of_val(&*self.batch_voice)
            + size_of_val(&*self.prepared)
            + size_of_val(&*self.voice)
            + self.lod.memory_bytes()
    }

    pub(super) fn needs_prepare(&self, row: usize) -> bool {
        row >= self.scanned
    }

    /// まとめて展開したものを捨てる (コールバックごとに呼ぶ)。
    pub(super) fn reset(&mut self) {
        (self.prepared_len, self.next, self.scanned) = (0, 0, 0);
    }

    /// `row` のぶんが展開済みなら取り出す。行は昇順に取り出す。
    fn take(&mut self, row: usize) -> Option<Prepared> {
        while let Some(p) = self.prepared[..self.prepared_len].get(self.next) {
            if p.row > row {
                break;
            }
            self.next += 1;
            if p.row == row {
                return Some(*p);
            }
        }
        None
    }
}

/// `start` 以降のボイスが使うブロックを、作業領域がいっぱいになるまで集めて展開する。
/// `span` は、その行がこのコールバックで鳴らす区間 (鳴らさなければ `None`)。
pub(super) fn prepare(
    world: &SourceWorld,
    voice_lod: &mut [VoiceLod],
    ctx: &mut MixCtx<'_>,
    start: usize,
    span: impl Fn(usize) -> Option<Range<usize>>,
) {
    let work = &mut *ctx.adpcm;
    (work.prepared_len, work.next) = (0, 0);
    let mut used = 0;
    let mut row = start;
    while row < world.vol.len() {
        let buffer_index = world.audio_buffer_index[row];
        if !world.is_virtual[row]
            && let Some(span) = span(row)
            && !span.is_empty()
            && let Some(buffer) = ctx.buffers.get(buffer_index as usize)
            && let Some(buffer) = buffer.as_ref()
            && let Some(data) = buffer.adpcm()
        {
            let advance = advance_of(world, ctx.spatial, row, buffer, ctx.device_sample_rate);
            let offset = wrap(
                world.sample_offset[row],
                world.looping[row],
                data.frame_count(),
            );
            if (offset as usize) < data.frame_count() {
                let cursor = Cursor {
                    offset,
                    advance: forward(advance),
                    produced: 0,
                };
                let window = Window::new(data, offset, cursor.advance, span.len());
                let len = window.len(data);
                if used + len > BATCH_BLOCKS || work.prepared_len == work.prepared.len() {
                    break;
                }
                let layers = work.lod.layers(
                    &mut voice_lod[row],
                    data,
                    &window,
                    loudness(world, ctx.spatial, &work.lod, row),
                    span.len(),
                );
                work.batch_voice[used..used + len].fill(work.prepared_len as u16);
                work.prepared[work.prepared_len] = Prepared {
                    row,
                    buffer: buffer_index,
                    window,
                    at: used,
                    layers,
                    ramps: window.ramps(&layers, &cursor, span.len()),
                };
                work.prepared_len += 1;
                used += len;
            }
        }
        row += 1;
    }
    work.scanned = row;

    let (buffers, voice, prepared) = (ctx.buffers, &work.batch_voice, &work.prepared);
    decode_refs(used, &mut work.batch, |i| {
        let p = &prepared[voice[i] as usize];
        let data = buffers.get(p.buffer as usize)?.as_ref()?.adpcm()?;
        Some(p.window.block(data, i - p.at, p.ramps))
    });
}

impl AudioLod {
    /// これから `window` を鳴らすボイスの、層の割合を決める。
    fn layers(
        &self,
        voice: &mut VoiceLod,
        data: &AdpcmData,
        window: &Window,
        loudness: f32,
        frames: usize,
    ) -> VoiceLayers {
        if !self.enabled() {
            return VoiceLayers::FULL;
        }
        self.update(voice, window.max_step(data), loudness, frames)
    }
}

/// 進む量。0 以下や非有限なら進めない (その場のフレームを読み続ける)。
fn forward(advance: f32) -> f32 {
    if advance > 0.0 && advance.is_finite() {
        advance
    } else {
        0.0
    }
}

/// ループするボイスの位置を、バッファの中に戻す。
pub(super) fn wrap(offset: f32, looping: bool, frame_count: usize) -> f32 {
    let end = frame_count as f32;
    if !looping || offset < end {
        offset
    } else if end > 0.0 {
        offset.rem_euclid(end)
    } else {
        0.0
    }
}

/// 読む位置。
pub(super) struct Cursor {
    pub offset: f32,
    pub advance: f32,
    /// 鳴らしたフレーム数。
    pub produced: usize,
}

impl Cursor {
    /// `limit` フレームに着くか、位置が `end` に着くまで、`f(出力先, 位置, 補間の割合)` を呼ぶ。
    /// 位置は `base` からの相対。
    #[inline(always)]
    pub fn walk<T>(
        &mut self,
        out: impl Iterator<Item = T>,
        base: usize,
        end: usize,
        mut f: impl FnMut(T, usize, f32),
    ) {
        let mut offset = self.offset;
        let mut n = 0;
        for out in out {
            let at = offset as usize;
            if at >= end {
                break;
            }
            f(out, at - base, offset - offset.floor());
            offset += self.advance;
            n += 1;
        }
        self.offset = offset;
        self.produced += n;
    }
}

/// `at` と次のフレームの間を補間する。
#[inline(always)]
fn lerp(samples: &[i16], at: usize, frac: f32) -> f32 {
    let (s0, s1) = (samples[at] as f32, samples[at + 1] as f32);
    s0 + (s1 - s0) * frac
}

/// `loudness` は、マスターを出るまでの音量 (層を決めるのに使う)。
/// 戻り値は (次の再生位置, 鳴らしたフレーム数)。
#[allow(clippy::too_many_arguments)]
pub(super) fn mix_adpcm(
    data: &AdpcmData,
    row: usize,
    voice_lod: &mut VoiceLod,
    loudness: f32,
    initial_offset: f32,
    advance: f32,
    looping: bool,
    work: &mut AdpcmWork,
    out: &mut VoiceOutput<'_>,
) -> (f32, usize) {
    let mono = out.needs_mono();
    let frame_count = data.frame_count();
    let mut cursor = Cursor {
        offset: initial_offset,
        advance: forward(advance),
        produced: 0,
    };
    let mut ready = work.take(row);
    let mut layers = ready.map(|p| p.layers);
    while cursor.produced < out.frames {
        cursor.offset = wrap(cursor.offset, looping, frame_count);
        if cursor.offset as usize >= frame_count {
            break;
        }
        let (window, blocks) = match ready.take() {
            Some(p) => (p.window, &mut work.batch[p.at..][..p.window.len(data)]),
            None => {
                let left = out.frames - cursor.produced;
                let window = Window::new(data, cursor.offset, cursor.advance, left);
                let len = window.len(data);
                // 割合を決めるのは、コールバックにつき 1 回だけ。
                let layers = layers.get_or_insert_with(|| {
                    work.lod
                        .layers(voice_lod, data, &window, loudness, out.frames)
                });
                let ramps = window.ramps(layers, &cursor, out.frames);
                decode_refs(len, &mut work.voice, |i| Some(window.block(data, i, ramps)));
                (window, &mut work.voice[..len])
            }
        };
        window.close(data, looping, blocks);
        // 1 フレームも進まない範囲は作らないはずだが、万一のときに回り続けない。
        let before = cursor.produced;
        mix_window(data, window, blocks, looping, &mut cursor, mono, out);
        if cursor.produced == before {
            debug_assert!(false, "ADPCM の範囲が 1 フレームも進まない: {window:?}");
            break;
        }
    }
    if mono {
        out.mono[cursor.produced..out.frames].fill(0.0);
        out.finish_mono();
    }
    (cursor.offset, cursor.produced)
}

/// 展開済みの範囲を鳴らす。ループは入出力のチャンネル数で分け、中に分岐を置かない。
fn mix_window(
    data: &AdpcmData,
    window: Window,
    blocks: &[Block],
    looping: bool,
    cursor: &mut Cursor,
    mono: bool,
    out: &mut VoiceOutput<'_>,
) {
    let base = window.first * BLOCK_FRAMES;
    let mut end = window.end(data);
    if looping {
        // 折り返しは f32 で比べるので、丸めで小さくなったときに合わせる。
        end = end.min(data.frame_count() as f32 as usize);
    }
    let samples = blocks.as_flattened();
    let per_channel = window.blocks * BLOCK_FRAMES;
    let done = cursor.produced;

    if mono {
        // チャンネル平均と i16 → f32 変換を 1 回の乗算にまとめる。
        let scale = I16_TO_F32 / data.channels() as f32;
        let slots = out.mono[done..out.frames].iter_mut();
        match data.channels() {
            1 => cursor.walk(slots, base, end, |slot, at, frac| {
                *slot = lerp(samples, at, frac) * scale;
            }),
            2 => {
                let (l, r) = samples.split_at(per_channel);
                cursor.walk(slots, base, end, |slot, at, frac| {
                    *slot = (lerp(l, at, frac) + lerp(r, at, frac)) * scale;
                });
            }
            _ => cursor.walk(slots, base, end, |slot, at, frac| {
                let sum: f32 = samples
                    .chunks_exact(per_channel)
                    .fold(0.0, |acc, ch| acc + lerp(ch, at, frac));
                *slot = sum * scale;
            }),
        }
        return;
    }

    // i16 → f32 の係数はゲインに畳み込む。
    let left = out.left_gain * I16_TO_F32;
    let right = out.right_gain * I16_TO_F32;
    let bus = &mut out.bus[done * out.device_channels..];
    match (data.channels(), out.device_channels) {
        (1, 2) => {
            let frames = bus.as_chunks_mut::<2>().0.iter_mut();
            cursor.walk(frames, base, end, |frame, at, frac| {
                let s = lerp(samples, at, frac);
                frame[0] += s * left;
                frame[1] += s * right;
            });
        }
        (2, 2) => {
            let (l, r) = samples.split_at(per_channel);
            let frames = bus.as_chunks_mut::<2>().0.iter_mut();
            cursor.walk(frames, base, end, |frame, at, frac| {
                frame[0] += lerp(l, at, frac) * left;
                frame[1] += lerp(r, at, frac) * right;
            });
        }
        (channels, device_channels) => {
            let mid = (left + right) * 0.5;
            let frames = bus.chunks_exact_mut(device_channels);
            cursor.walk(frames, base, end, |frame, at, frac| {
                for (ch, out) in frame.iter_mut().enumerate() {
                    let src = ch % channels as usize;
                    let gain = match ch {
                        0 => left,
                        1 => right,
                        _ => mid,
                    };
                    *out += lerp(&samples[src * per_channel..], at, frac) * gain;
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::mix_static::mix_static;
    use super::*;
    use crate::adpcm::AdpcmLayer;
    use crate::effect::{EffectWorld, EffectWorlds};
    use crate::source::mixing::send_route::SendOutput;

    fn pcm(frames: usize, channels: usize) -> Vec<i16> {
        let mut seed = 12_345_u32;
        (0..frames * channels)
            .map(|i| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let tone = (i as f32 * 0.05).sin() * 12_000.0;
                tone as i16 + (seed >> 20) as i16
            })
            .collect()
    }

    /// 何回かのコールバックに分けて鳴らし、バス・Send・位置を返す。
    fn render(
        device_channels: usize,
        send: bool,
        mut mix: impl FnMut(f32, &mut VoiceOutput<'_>) -> (f32, usize),
    ) -> (Vec<f32>, Vec<f32>, Vec<(u32, usize)>) {
        let world = EffectWorld::new();
        let mut worlds = EffectWorlds::new();
        let (mut bus, mut sent, mut at) = (vec![], vec![], vec![]);
        let mut offset = 3.25;
        for frames in [128, 1, 77] {
            let mut part = vec![0.125; frames * device_channels];
            let mut dest = vec![0.0; frames * device_channels];
            let sends = [SendOutput {
                dest_ptr: dest.as_mut_ptr(),
                dest_len: dest.len(),
                gain: 0.5,
            }];
            let mut out = VoiceOutput {
                bus: &mut part,
                device_channels,
                frames,
                left_gain: 0.7,
                right_gain: 0.3,
                chain: &[],
                lpf: None,
                sends: if send { &sends } else { &[] },
                mono: &mut vec![9.0; frames],
                effect_world: &world,
                effect_worlds: &mut worlds,
            };
            let (next, produced) = mix(offset, &mut out);
            offset = next;
            at.push((next.to_bits(), produced));
            bus.extend(part);
            sent.extend(dest);
        }
        (bus, sent, at)
    }

    #[test]
    fn matches_mix_static_bit_for_bit() {
        let mut work = AdpcmWork::new(AudioLod::new(false, 0.0, 48_000.0));
        // ブロックの境目ちょうどと、その前後の長さ。
        for frames in [5, 63, 64, 65, 128, 3000] {
            for channels in [1, 2, 3, 8] {
                let data = AdpcmData::encode(
                    &pcm(frames, channels),
                    channels as u16,
                    48_000,
                    AdpcmLayer::High,
                )
                .unwrap();
                let full = data.decode(AdpcmLayer::High);
                for looping in [false, true] {
                    for advance in [0.0, 0.5, 0.918_75, 1.0, 2.0, 63.7, 100.0, 1e6, 1e30] {
                        // 出力のチャンネル数は位置の計算と関係ないので、1 つの速さだけで試す。
                        let devices: &[usize] = if advance == 0.5 { &[1, 2, 6] } else { &[2] };
                        for &device in devices {
                            for send in [false, true] {
                                let want = render(device, send, |offset, out| {
                                    mix_static(
                                        &full, channels, frames, offset, advance, looping, out,
                                    )
                                });
                                let got = render(device, send, |offset, out| {
                                    mix_adpcm(
                                        &data,
                                        0,
                                        &mut VoiceLod::new(AdpcmLayer::Base),
                                        1.0,
                                        offset,
                                        advance,
                                        looping,
                                        &mut work,
                                        out,
                                    )
                                });
                                assert!(
                                    want == got,
                                    "{frames} フレーム, {channels}ch → {device}ch, ループ {looping}, \
                                     advance {advance}, Send {send}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn invalid_advance_holds_the_position() {
        let data = AdpcmData::encode(&pcm(500, 1), 1, 48_000, AdpcmLayer::High).unwrap();
        let mut work = AdpcmWork::new(AudioLod::new(false, 0.0, 48_000.0));
        for advance in [-1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let (_, _, at) = render(2, false, |offset, out| {
                mix_adpcm(
                    &data,
                    0,
                    &mut VoiceLod::new(AdpcmLayer::Base),
                    1.0,
                    offset,
                    advance,
                    true,
                    &mut work,
                    out,
                )
            });
            assert!(at.iter().all(|&(o, _)| o == 3.25_f32.to_bits()));
        }
    }

    #[test]
    fn empty_data_and_positions_past_the_end_are_silent() {
        let mut work = AdpcmWork::new(AudioLod::new(false, 0.0, 48_000.0));
        for frames in [0, 2] {
            let data = AdpcmData::encode(&pcm(frames, 1), 1, 48_000, AdpcmLayer::High).unwrap();
            let (bus, _, at) = render(2, false, |offset, out| {
                mix_adpcm(
                    &data,
                    0,
                    &mut VoiceLod::new(AdpcmLayer::Base),
                    1.0,
                    offset,
                    1.0,
                    false,
                    &mut work,
                    out,
                )
            });
            assert!(bus.iter().all(|&v| v == 0.125));
            assert!(at.iter().all(|&(_, n)| n == 0));
        }
    }
}
