//! 静的バッファのミキシング (looping wrap あり、random access)。
//!
//! ファイル全体が事前展開済みの `&[i16]` に乗っているケース。`sample_offset` を
//! frame 単位で進めながら線形補間し、L/R にゲインを掛けて bus_buf へ加算する。
//! Pre-Spatial chain または send が貼られている場合は mono_scratch 経由で書き出す。
//!
//! i16 → f32 の係数 (`I16_TO_F32`) はゲイン (直書き経路) / チャンネル平均の除数
//! (mono 経路) に畳み込む。サンプルごとに増えるのは整数 → 浮動小数の変換だけ。

use crate::audio::I16_TO_F32;
use crate::effect::{EffectId, EffectSystem, EffectWorld, EffectWorlds, MAX_EFFECTS_PER_SOURCE};
use crate::spatial::VoiceLpf;

use super::send_route::{SendOutput, apply_send_outputs};

/// 戻り値は (次の再生位置, 鳴らしたフレーム数)。
#[allow(clippy::too_many_arguments)]
pub(super) fn mix_static(
    samples: &[i16],
    src_channels: usize,
    src_frame_count: usize,
    initial_offset: f32,
    advance: f32,
    looping: bool,
    left_gain: f32,
    right_gain: f32,
    bus_buf: &mut [f32],
    device_channels: usize,
    total_frames: usize,
    pre_count: usize,
    chain_copy: &[EffectId; MAX_EFFECTS_PER_SOURCE],
    lpf: Option<&mut VoiceLpf<'_>>,
    mono_scratch: &mut [f32],
    effect_world: &EffectWorld,
    effect_worlds: &mut EffectWorlds,
    send_outputs: &[SendOutput],
) -> (f32, usize) {
    let frame_count_f = src_frame_count as f32;
    let mut offset = initial_offset;
    // 実際に鳴らしたフレーム数。バッファの終わりに着いたら `total_frames` より少ない。
    let mut produced = 0;

    // Send か内蔵 LPF があれば pre-chain 有無に関わらず mono_scratch 経由で書き出す。
    // どれも無い最速経路は従来通り interleaved 直書き。
    let needs_mono_path = pre_count > 0 || !send_outputs.is_empty() || lpf.is_some();

    if needs_mono_path && total_frames <= mono_scratch.len() {
        // チャンネル平均と i16 → f32 変換を 1 回の乗算にまとめる。エフェクトチェーンには
        // 正しいスケールの値 (±1.0) が入る。
        let mono_scale = I16_TO_F32 / src_channels.max(1) as f32;
        let mut local_offset = offset;
        for n in 0..total_frames {
            if looping && local_offset >= frame_count_f {
                local_offset = if frame_count_f > 0.0 {
                    local_offset.rem_euclid(frame_count_f)
                } else {
                    0.0
                };
            }
            let frame_idx = local_offset as usize;
            if frame_idx >= src_frame_count {
                for s in mono_scratch[n..total_frames].iter_mut() {
                    *s = 0.0;
                }
                break;
            }
            let frac = local_offset - local_offset.floor();
            let idx1 = if looping {
                (frame_idx + 1) % src_frame_count
            } else {
                (frame_idx + 1).min(src_frame_count - 1)
            };
            let mut acc = 0.0_f32;
            for c in 0..src_channels {
                let s0 = samples[frame_idx * src_channels + c] as f32;
                let s1 = samples[idx1 * src_channels + c] as f32;
                acc += s0 + (s1 - s0) * frac;
            }
            mono_scratch[n] = acc * mono_scale;
            local_offset += advance;
            produced += 1;
        }
        if pre_count > 0 {
            EffectSystem::apply_chain(
                effect_world,
                effect_worlds,
                &chain_copy[..pre_count],
                &mut mono_scratch[..total_frames],
                1,
            );
        }
        if let Some(lpf) = lpf {
            lpf.process(&mut mono_scratch[..total_frames]);
        }
        for (n, frame) in bus_buf
            .chunks_mut(device_channels)
            .take(total_frames)
            .enumerate()
        {
            let s = mono_scratch[n];
            for (ch, out) in frame.iter_mut().enumerate() {
                let gain = match ch {
                    0 => left_gain,
                    1 => right_gain,
                    _ => (left_gain + right_gain) * 0.5,
                };
                *out += s * gain;
            }
        }
        apply_send_outputs(
            mono_scratch,
            total_frames,
            left_gain,
            right_gain,
            device_channels,
            send_outputs,
        );
        offset = local_offset;
    } else {
        // 直書き経路: i16 → f32 の係数をゲインに畳み込む (ソースごとに 1 回)。
        let left_gain = left_gain * I16_TO_F32;
        let right_gain = right_gain * I16_TO_F32;
        let mid_gain = (left_gain + right_gain) * 0.5;
        for frame in bus_buf.chunks_mut(device_channels) {
            if looping && offset >= frame_count_f {
                offset = if frame_count_f > 0.0 {
                    offset.rem_euclid(frame_count_f)
                } else {
                    0.0
                };
            }
            let frame_idx = offset as usize;
            if frame_idx >= src_frame_count {
                break;
            }
            let frac = offset - offset.floor();
            let idx0 = frame_idx;
            let idx1 = if looping {
                (idx0 + 1) % src_frame_count
            } else {
                (idx0 + 1).min(src_frame_count - 1)
            };
            for (ch, out) in frame.iter_mut().enumerate() {
                let src_ch = ch % src_channels;
                let s0 = samples[idx0 * src_channels + src_ch] as f32;
                let s1 = samples[idx1 * src_channels + src_ch] as f32;
                let sample = s0 + (s1 - s0) * frac;
                let gain = match ch {
                    0 => left_gain,
                    1 => right_gain,
                    _ => mid_gain,
                };
                *out += sample * gain;
            }
            offset += advance;
            produced += 1;
        }
    }

    (offset, produced)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::EntityId;

    /// pre-chain / send なしの直書き経路で、L=0.5 / R=0.25 のゲインでミックスする。
    fn mix_direct(samples: &[i16], src_channels: usize) -> Vec<f32> {
        let frames = samples.len() / src_channels;
        let mut bus = vec![0.0f32; frames * 2];
        let mut mono = vec![0.0f32; frames];
        let chain = [EntityId {
            index: 0,
            generation: 0,
        }; MAX_EFFECTS_PER_SOURCE];
        let world = EffectWorld::new();
        let mut worlds = EffectWorlds::new();
        mix_static(
            samples,
            src_channels,
            frames,
            0.0,
            1.0,
            false,
            0.5,
            0.25,
            &mut bus,
            2,
            frames,
            0,
            &chain,
            None,
            &mut mono,
            &world,
            &mut worlds,
            &[],
        );
        bus
    }

    #[test]
    fn direct_path_folds_i16_scale_into_gain() {
        // 16384 = 0.5、-32768 = -1.0。L ゲイン 0.5、R ゲイン 0.25。
        let out = mix_direct(&[16384, 16384, -32768, -32768], 2);
        assert_eq!(out, vec![0.25, 0.125, -0.5, -0.25]);
    }
}
