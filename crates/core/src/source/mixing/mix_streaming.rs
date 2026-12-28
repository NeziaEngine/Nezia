//! ストリーミングバッファのミキシング (worker が loop / EOF を吸収済み、wrap 不要)。
//!
//! `MirrorRing` から peek した contiguous slice を線形補間で読みつつ bus_buf へ加算する。
//! 戻り値は (ring から消費したフレーム数 = `sample_offset` の進行量, ファイルの終わりに
//! 着いた出力フレーム)。

use std::sync::Arc;

use crate::streaming::StreamingState;

use super::output::VoiceOutput;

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
