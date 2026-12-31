//! ストリーミングバッファのミキシング (worker が loop / EOF を吸収済み、wrap 不要)。
//!
//! `MirrorRing` から peek した contiguous slice を線形補間で読みつつ bus_buf へ加算する。
//! リングはフレーム単位でしか読み進められないので、再生位置の端数はボイスごとの `phase` に残し、
//! 次のコールバックの先頭に足す (捨てると、コールバックごとに波形が跳び、曲が遅れていく)。

use crate::streaming::StreamingState;

use super::output::VoiceOutput;
use super::overshoot;

/// リングを読み進めた結果。
pub(super) struct Advanced {
    /// 消費したフレーム数 (`sample_offset` の進行量)。
    pub(super) consumed: usize,
    /// ファイルの終わりに着いた出力フレームと、行き過ぎた量 (出力フレーム)。
    pub(super) end: Option<(usize, f32)>,
}

/// 今のコールバックで読める範囲。
struct Reader {
    phase: f32,
    advance: f32,
    /// 補間しながら鳴らせるフレーム数。
    limit: usize,
    /// ファイルの終わりまで含んでいるか。
    last: bool,
    /// 実際に鳴らす出力フレーム数。`frames` より少なければ、途中で `limit` に着いた。
    produced: usize,
}

impl Reader {
    /// `available` はリングから読めるフレーム数。
    fn new(phase: f32, advance: f32, available: usize, last: bool, frames: usize) -> Self {
        // 最後の 1 フレームは補間の相手が無い。続きが来るなら次のコールバックに残し、ファイルの
        // 終わりなら自分自身と補間して鳴らし切る (残すとリングが空にならず、終わりを検出できない)。
        let limit = if last {
            available
        } else {
            available.saturating_sub(1)
        };
        let mut r = Self {
            phase,
            advance,
            limit,
            last,
            produced: 0,
        };
        r.produced = if phase >= limit as f32 {
            0
        } else if advance > 0.0 {
            let mut n = (((limit as f32 - phase) / advance).ceil() as usize).min(frames);
            // 割り算の丸めを、実際に読む位置に合わせる。
            while n > 0 && r.position(n - 1) as usize >= limit {
                n -= 1;
            }
            while n < frames && (r.position(n) as usize) < limit {
                n += 1;
            }
            n
        } else {
            frames
        };
        r
    }

    /// 出力フレーム `n` で読む位置。足し込まずに毎回計算し、丸め誤差をためない。
    #[inline(always)]
    fn position(&self, n: usize) -> f32 {
        self.phase + n as f32 * self.advance
    }

    /// 鳴らした分だけリングを読み進め、端数を `phase` に残す。
    fn finish(
        &self,
        stream: &StreamingState,
        available: usize,
        frames: usize,
        phase: &mut f32,
    ) -> Advanced {
        let end = self.position(self.produced);
        let consumed = (end as usize).min(available);
        stream.ring.advance_read(consumed);
        *phase = end - consumed as f32;
        Advanced {
            consumed,
            end: (self.last && self.produced < frames).then(|| {
                let over = overshoot(end.into(), self.limit as f64, self.advance.into());
                (self.produced, over)
            }),
        }
    }
}

/// 鳴らさずに、[`mix_streaming`] と同じだけリングを読み進める (仮想ボイス)。
pub(super) fn skip_streaming(
    stream: &StreamingState,
    phase: &mut f32,
    advance: f32,
    frames: usize,
) -> Advanced {
    // 終わりの判定は残量より先に読む (`mix_streaming` と同じ)。
    let complete = stream.is_complete();
    let available = stream.ring.read_available_frames();
    // 供給が足りないときは次のコールバックで続ける。聞こえないので、アンダーランとは数えない。
    Reader::new(*phase, advance.max(0.0), available, complete, frames)
        .finish(stream, available, frames, phase)
}

pub(super) fn mix_streaming(
    stream: &StreamingState,
    src_channels: usize,
    phase: &mut f32,
    advance: f32,
    out: &mut VoiceOutput<'_>,
) -> Advanced {
    let total_frames = out.frames;
    let advance = advance.max(0.0);
    // 終わりの判定は peek より先に読む (後で読むと、間に書かれた分を捨ててしまう)。
    let complete = stream.is_complete();
    // ring から最大限の contiguous slice を peek (lookahead +2 frame で線形補間用)。
    let needed = ((*phase + total_frames as f32 * advance).ceil() as usize).saturating_add(2);
    let window = stream.ring.peek(needed);
    let win_frames = window.len().checked_div(src_channels).unwrap_or(0);
    let last = complete && win_frames == stream.ring.read_available_frames();
    let reader = Reader::new(*phase, advance, win_frames, last, total_frames);
    let produced = reader.produced;
    if produced < total_frames && !last {
        // 足りない分は無音。worker の進捗を待つ。
        stream.mark_underrun();
    }
    if produced == 0 {
        return reader.finish(stream, win_frames, total_frames, phase);
    }

    if out.needs_mono() {
        let mono_scratch = &mut *out.mono;
        for (n, slot) in mono_scratch[..produced].iter_mut().enumerate() {
            let position = reader.position(n);
            let idx0 = position as usize;
            let frac = position - idx0 as f32;
            let idx1 = (idx0 + 1).min(win_frames - 1);
            let mut acc = 0.0_f32;
            for c in 0..src_channels {
                let s0 = window[idx0 * src_channels + c];
                let s1 = window[idx1 * src_channels + c];
                acc += s0 + (s1 - s0) * frac;
            }
            *slot = acc / src_channels as f32;
        }
        mono_scratch[produced..total_frames].fill(0.0);
        out.finish_mono();
        return reader.finish(stream, win_frames, total_frames, phase);
    }

    // 最速経路 (Pre-Spatial chain なし)。
    let mut gains = out.gains.walk(0, 1.0);
    let frames = out.bus.chunks_mut(out.device_channels).take(produced);
    for (n, frame) in frames.enumerate() {
        let position = reader.position(n);
        let idx0 = position as usize;
        let frac = position - idx0 as f32;
        let idx1 = (idx0 + 1).min(win_frames - 1);
        let [left_gain, right_gain] = gains.next().get();
        for (ch, out) in frame.iter_mut().enumerate() {
            let src_ch = ch % src_channels;
            let s0 = window[idx0 * src_channels + src_ch];
            let s1 = window[idx1 * src_channels + src_ch];
            let sample = s0 + (s1 - s0) * frac;
            let gain = match ch {
                0 => left_gain,
                1 => right_gain,
                _ => (left_gain + right_gain) * 0.5,
            };
            *out += sample * gain;
        }
    }
    reader.finish(stream, win_frames, total_frames, phase)
}

#[cfg(test)]
mod tests {
    use super::Reader;

    #[test]
    fn reader_stops_at_the_first_frame_past_the_limit() {
        for available in [0_usize, 1, 2, 63, 64, 471, 472, 2000] {
            for last in [false, true] {
                for advance in [0.0_f32, 0.25, 0.918_75, 1.0, 1.088_435_4, 1.5, 4.0] {
                    for phase in [0.0_f32, 0.4, 0.999_999, 3.5] {
                        for frames in [1_usize, 64, 512] {
                            let r = Reader::new(phase, advance, available, last, frames);
                            let expected = (0..frames)
                                .find(|&n| r.position(n) as usize >= r.limit)
                                .unwrap_or(frames);
                            assert_eq!(
                                r.produced, expected,
                                "{available} {last} x{advance} +{phase} {frames}"
                            );
                        }
                    }
                }
            }
        }
    }
}
