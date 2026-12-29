//! ストリーミングバッファのミキシング (worker が loop / EOF を吸収済み、wrap 不要)。
//!
//! `MirrorRing` から peek した contiguous slice を線形補間で読みつつ bus_buf へ加算する。
//! 戻り値は (ring から消費したフレーム数 = `sample_offset` の進行量, ファイルの終わりに
//! 着いた出力フレーム)。

use std::sync::Arc;

use crate::streaming::StreamingState;

use super::output::VoiceOutput;

/// 鳴らさずに、[`mix_streaming`] と同じだけリングを読み進める (仮想ボイス)。
pub(super) fn skip_streaming(
    stream: &StreamingState,
    advance: f32,
    frames: usize,
) -> (usize, Option<usize>) {
    // 終わりの判定は残量より先に読む (`mix_streaming` と同じ)。
    let complete = stream.is_complete();
    let available = stream.ring.read_available_frames();
    let limit = if complete {
        available
    } else {
        available.saturating_sub(1)
    };
    let (consumed, end) = skip_frames(limit, advance, frames);
    let consumed = consumed.min(available);
    stream.ring.advance_read(consumed);
    // 供給が足りないときは次のコールバックで続ける。聞こえないので、アンダーランとは数えない。
    (consumed, end.filter(|_| complete))
}

/// `limit` フレームの手前まで `advance` ずつ進んだときの、消費するフレーム数と、
/// `frames` の途中で届いた場合の出力フレーム。
fn skip_frames(limit: usize, advance: f32, frames: usize) -> (usize, Option<usize>) {
    let reached = if limit == 0 {
        0
    } else if advance > 0.0 {
        (limit as f32 / advance).ceil() as usize
    } else {
        usize::MAX
    };
    let n = reached.min(frames);
    let consumed = (n as f32 * advance) as usize;
    (consumed, (reached < frames).then_some(reached))
}

pub(super) fn mix_streaming(
    stream: &Arc<StreamingState>,
    src_channels: usize,
    advance: f32,
    out: &mut VoiceOutput<'_>,
) -> (usize, Option<usize>) {
    let total_frames = out.frames;
    // 終わりの判定は peek より先に読む (後で読むと、間に書かれた分を捨ててしまう)。
    let complete = stream.is_complete();
    // ring から最大限の contiguous slice を peek (lookahead +2 frame で線形補間用)。
    let needed = ((total_frames as f32 * advance.abs()).ceil() as usize).saturating_add(2);
    let window = stream.ring.peek(needed);
    let win_frames = if src_channels == 0 {
        0
    } else {
        window.len() / src_channels
    };

    if win_frames == 0 {
        // 完全アンダーラン: 出力は無加算 (静音)。worker 進捗待ち。
        if complete {
            return (0, Some(0));
        }
        stream.mark_underrun();
        return (0, None);
    }
    // 最後の 1 フレームは補間の相手が無い。続きが来るなら次のコールバックに残し、ファイルの
    // 終わりなら自分自身と補間して鳴らし切る (残すとリングが空にならず、終わりを検出できない)。
    let last_window =
        complete && window.len() == stream.ring.read_available_frames() * src_channels;
    let limit = if last_window {
        win_frames
    } else {
        win_frames - 1
    };

    // looping wrap は worker 責務なので静的版の `frame_count_f` 比較は不要。
    // 線形補間の上限を win_frames - 1 で守るだけ。

    if out.needs_mono() {
        let mono_scratch = &mut *out.mono;
        let mut local_offset = 0.0_f32;
        let mut underrun_at: Option<usize> = None;
        for (n, slot) in mono_scratch.iter_mut().take(total_frames).enumerate() {
            let frame_idx = local_offset as usize;
            if frame_idx >= limit {
                underrun_at = Some(n);
                break;
            }
            let frac = local_offset - frame_idx as f32;
            let idx1 = (frame_idx + 1).min(win_frames - 1);
            let mut acc = 0.0_f32;
            for c in 0..src_channels {
                let s0 = window[frame_idx * src_channels + c];
                let s1 = window[idx1 * src_channels + c];
                acc += s0 + (s1 - s0) * frac;
            }
            *slot = acc / src_channels.max(1) as f32;
            local_offset += advance;
        }
        if let Some(n) = underrun_at {
            for s in mono_scratch[n..total_frames].iter_mut() {
                *s = 0.0;
            }
            if !last_window {
                stream.mark_underrun();
            }
        }
        out.finish_mono();
        let consumed = (local_offset.floor() as usize).min(win_frames);
        stream.ring.advance_read(consumed);
        return (consumed, underrun_at.filter(|_| last_window));
    }

    // 最速経路 (Pre-Spatial chain なし)。
    let mut local_offset = 0.0_f32;
    let mut underrun_at: Option<usize> = None;
    let (left_gain, right_gain) = (out.left_gain, out.right_gain);
    for (n, frame) in out.bus.chunks_mut(out.device_channels).enumerate() {
        let frame_idx = local_offset as usize;
        if frame_idx >= limit {
            underrun_at = Some(n);
            break;
        }
        let frac = local_offset - frame_idx as f32;
        let idx0 = frame_idx;
        let idx1 = (idx0 + 1).min(win_frames - 1);
        for (ch, out) in frame.iter_mut().enumerate() {
            let src_ch = ch % src_channels.max(1);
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
        local_offset += advance;
    }
    if underrun_at.is_some() && !last_window {
        stream.mark_underrun();
    }
    let consumed = (local_offset.floor() as usize).min(win_frames);
    stream.ring.advance_read(consumed);
    (consumed, underrun_at.filter(|_| last_window))
}

#[cfg(test)]
mod tests {
    use super::skip_frames;

    #[test]
    fn skip_frames_matches_the_mixing_loop() {
        for limit in [0_usize, 1, 63, 64, 470, 471, 2000] {
            for advance in [0.0_f32, 0.25, 0.5, 0.918_75, 1.0, 1.5, 4.0] {
                for frames in [1_usize, 64, 512] {
                    // `mix_streaming` のループと同じ手順。
                    let (mut offset, mut end) = (0.0_f32, None);
                    for n in 0..frames {
                        if offset as usize >= limit {
                            end = Some(n);
                            break;
                        }
                        offset = (n + 1) as f32 * advance;
                    }
                    assert_eq!(
                        skip_frames(limit, advance, frames),
                        (offset as usize, end),
                        "limit={limit} advance={advance} frames={frames}"
                    );
                }
            }
        }
    }
}
