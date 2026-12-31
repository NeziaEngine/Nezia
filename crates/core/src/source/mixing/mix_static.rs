//! 静的バッファのミキシング (looping wrap あり、random access)。
//!
//! ファイル全体が事前展開済みの `&[i16]` に乗っているケース。`sample_offset` を
//! frame 単位で進めながら線形補間し、L/R にゲインを掛けて bus_buf へ加算する。
//! Pre-Spatial chain または send が貼られている場合は mono_scratch 経由で書き出す。
//!
//! i16 → f32 の係数 (`I16_TO_F32`) はゲイン (直書き経路) / チャンネル平均の除数
//! (mono 経路) に畳み込む。サンプルごとに増えるのは整数 → 浮動小数の変換だけ。
//!
//! 走査は [`super::mix_adpcm`] と同じ [`Cursor`] を使う。補間の相手が隣にある区間はまとめて
//! 回し、最後のフレーム (相手がループの先頭か自分自身になる) だけを [`mix_last`] で扱う。
//! こうすると、サンプルごとの剰余 (整数の割り算) が要らない。

use crate::audio::I16_TO_F32;

use crate::ramp::StereoGain;

use super::cursor::Cursor;
use super::output::VoiceOutput;

/// 戻り値は (次の再生位置, 鳴らしたフレーム数)。
pub(super) fn mix_static(
    samples: &[i16],
    src_channels: usize,
    src_frame_count: usize,
    initial_offset: f64,
    advance: f32,
    looping: bool,
    out: &mut VoiceOutput<'_>,
) -> (f64, usize) {
    let mono = out.needs_mono();
    // 最後のフレームの手前まで。
    let end = src_frame_count.saturating_sub(1);
    let mut cursor = Cursor::new(initial_offset, advance, looping, src_frame_count);
    while cursor.produced < out.frames {
        cursor.wrap();
        let at = cursor.frame();
        if at >= src_frame_count {
            break;
        }
        if at < end {
            mix_run(samples, src_channels, end, &mut cursor, mono, out);
        } else {
            let next = if looping {
                (at + 1) % src_frame_count
            } else {
                (at + 1).min(src_frame_count - 1)
            };
            mix_last(samples, src_channels, next, &mut cursor, mono, out);
        }
    }
    if mono {
        out.mono[cursor.produced..out.frames].fill(0.0);
        out.finish_mono();
    }
    (cursor.offset(), cursor.produced)
}

/// `end` の手前まで鳴らす。ループは入出力のチャンネル数と、音量が動くかで分け、中に分岐を置かない。
fn mix_run(
    samples: &[i16],
    src_channels: usize,
    end: usize,
    cursor: &mut Cursor,
    mono: bool,
    out: &mut VoiceOutput<'_>,
) {
    let done = cursor.produced;
    if mono {
        // チャンネル平均と i16 → f32 変換を 1 回の乗算にまとめる。エフェクトチェーンには
        // 正しいスケールの値 (±1.0) が入る。
        let scale = I16_TO_F32 / src_channels as f32;
        let slots = out.mono[done..out.frames].iter_mut();
        match src_channels {
            1 => cursor.walk(slots, 0, end, |slot, at, frac| {
                let [s0, s1] = pair::<2>(samples, at);
                *slot = lerp(s0, s1, frac) * scale;
            }),
            2 => cursor.walk(slots, 0, end, |slot, at, frac| {
                let [l0, r0, l1, r1] = pair::<4>(samples, at * 2);
                *slot = (lerp(l0, l1, frac) + lerp(r0, r1, frac)) * scale;
            }),
            _ => cursor.walk(slots, 0, end, |slot, at, frac| {
                let (f0, f1) =
                    samples[at * src_channels..][..src_channels * 2].split_at(src_channels);
                *slot = sum(f0, f1, frac) * scale;
            }),
        }
        return;
    }

    // 直書き経路: i16 → f32 の係数をゲインに畳み込む。
    let mut gains = out.gains.walk(done, I16_TO_F32);
    if out.gains.is_flat() {
        // 動かない値は、ループの外で取り出しておく。
        let fixed = gains.next();
        mix_direct(samples, src_channels, end, cursor, out, || fixed);
    } else {
        mix_direct(samples, src_channels, end, cursor, out, || gains.next());
    }
}

/// バスへ直接書く。`gain` はフレームごとの [左, 右] の音量。
#[inline(always)]
fn mix_direct(
    samples: &[i16],
    src_channels: usize,
    end: usize,
    cursor: &mut Cursor,
    out: &mut VoiceOutput<'_>,
    mut gain: impl FnMut() -> StereoGain,
) {
    let device_channels = out.device_channels;
    let bus = &mut out.bus[cursor.produced * device_channels..];
    match (src_channels, device_channels) {
        (1, 2) => {
            let frames = bus.as_chunks_mut::<2>().0.iter_mut();
            cursor.walk(frames, 0, end, |frame, at, frac| {
                let [s0, s1] = pair::<2>(samples, at);
                gain().add_mono_to(frame, lerp(s0, s1, frac));
            });
        }
        (2, 2) => {
            let frames = bus.as_chunks_mut::<2>().0.iter_mut();
            cursor.walk(frames, 0, end, |frame, at, frac| {
                let [l0, r0, l1, r1] = pair::<4>(samples, at * 2);
                gain().add_to(frame, [lerp(l0, l1, frac), lerp(r0, r1, frac)]);
            });
        }
        _ => {
            let frames = bus.chunks_exact_mut(device_channels);
            cursor.walk(frames, 0, end, |frame, at, frac| {
                let (f0, f1) =
                    samples[at * src_channels..][..src_channels * 2].split_at(src_channels);
                let [left, right] = gain().get();
                add_frame(frame, f0, f1, frac, left, right);
            });
        }
    }
}

/// 最後のフレームから 1 出力フレームだけ鳴らす。`next` は補間の相手のフレーム。
fn mix_last(
    samples: &[i16],
    src_channels: usize,
    next: usize,
    cursor: &mut Cursor,
    mono: bool,
    out: &mut VoiceOutput<'_>,
) {
    let (at, frac) = (cursor.frame(), cursor.frac());
    let f0 = &samples[at * src_channels..][..src_channels];
    let f1 = &samples[next * src_channels..][..src_channels];
    if mono {
        out.mono[cursor.produced] = sum(f0, f1, frac) * (I16_TO_F32 / src_channels as f32);
    } else {
        let [left, right] = out.gains.walk(cursor.produced, I16_TO_F32).next().get();
        let frame = &mut out.bus[cursor.produced * out.device_channels..][..out.device_channels];
        add_frame(frame, f0, f1, frac, left, right);
    }
    cursor.step();
}

/// `samples[at..at + N]` を配列で読む (範囲の検査を 1 回にまとめる)。
#[inline(always)]
fn pair<const N: usize>(samples: &[i16], at: usize) -> [i16; N] {
    let mut v = [0; N];
    v.copy_from_slice(&samples[at..at + N]);
    v
}

#[inline(always)]
fn lerp(s0: i16, s1: i16, frac: f32) -> f32 {
    let (s0, s1) = (s0 as f32, s1 as f32);
    s0 + (s1 - s0) * frac
}

/// 補間した全チャンネルの和。
#[inline(always)]
fn sum(f0: &[i16], f1: &[i16], frac: f32) -> f32 {
    f0.iter()
        .zip(f1)
        .fold(0.0, |acc, (&s0, &s1)| acc + lerp(s0, s1, frac))
}

/// 補間した 1 フレームを、任意のチャンネル数の出力に足す。
#[inline(always)]
fn add_frame(frame: &mut [f32], f0: &[i16], f1: &[i16], frac: f32, left: f32, right: f32) {
    for (ch, out) in frame.iter_mut().enumerate() {
        let src = ch % f0.len();
        let gain = match ch {
            0 => left,
            1 => right,
            _ => (left + right) * 0.5,
        };
        *out += lerp(f0[src], f1[src], frac) * gain;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::effect::{EffectWorld, EffectWorlds};
    use crate::ramp::{Ramp, StereoRamp};
    use crate::source::mixing::send_route::SendOutput;

    /// pre-chain / send なしの直書き経路で、L=0.5 / R=0.25 のゲインでミックスする。
    fn render_direct(samples: &[i16], src_channels: usize) -> Vec<f32> {
        let frames = samples.len() / src_channels;
        let mut bus = vec![0.0f32; frames * 2];
        let mut mono = vec![0.0f32; frames];
        let mut world = EffectWorld::new();
        let mut worlds = EffectWorlds::new();
        let mut out = VoiceOutput {
            bus: &mut bus,
            device_channels: 2,
            frames,
            gains: StereoRamp::flat(0.5, 0.25),
            chain: &[],
            lpf: None,
            deferred: false,
            sends: &[],
            mono: &mut mono,
            effect_world: &mut world,
            effect_worlds: &mut worlds,
        };
        mix_static(samples, src_channels, frames, 0.0, 1.0, false, &mut out);
        bus
    }

    #[test]
    fn direct_path_folds_i16_scale_into_gain() {
        // 16384 = 0.5、-32768 = -1.0。L ゲイン 0.5、R ゲイン 0.25。
        let out = render_direct(&[16384, 16384, -32768, -32768], 2);
        assert_eq!(out, vec![0.25, 0.125, -0.5, -0.25]);
    }

    /// 1 フレームずつ剰余で位置を決める、素直な実装。出力の基準として残す。
    /// 位置は `f64` で、ここで試す長さと速さなら誤差が出ない。
    fn reference(
        samples: &[i16],
        src_channels: usize,
        src_frame_count: usize,
        initial_offset: f64,
        advance: f32,
        looping: bool,
        out: &mut VoiceOutput<'_>,
    ) -> (f64, usize) {
        let advance = super::super::cursor::forward(advance);
        let total_frames = out.frames;
        let frame_count_f = src_frame_count as f64;
        let mut offset = initial_offset;
        // 実際に鳴らしたフレーム数。バッファの終わりに着いたら `total_frames` より少ない。
        let mut produced = 0;

        if out.needs_mono() {
            let mono_scratch = &mut *out.mono;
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
                let frac = (local_offset - local_offset.floor()) as f32;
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
            out.finish_mono();
            offset = local_offset;
        } else {
            // 直書き経路: i16 → f32 の係数をゲインに畳み込む (ソースごとに 1 回)。
            let mut gains = out.gains.walk(0, I16_TO_F32);
            for frame in out.bus.chunks_mut(out.device_channels) {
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
                let frac = (offset - offset.floor()) as f32;
                let idx0 = frame_idx;
                let idx1 = if looping {
                    (idx0 + 1) % src_frame_count
                } else {
                    (idx0 + 1).min(src_frame_count - 1)
                };
                let [left_gain, right_gain] = gains.next().get();
                let mid_gain = (left_gain + right_gain) * 0.5;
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

    type Mix = fn(&[i16], usize, usize, f64, f32, bool, &mut VoiceOutput<'_>) -> (f64, usize);

    #[allow(clippy::too_many_arguments)]
    /// 3 コールバック続けて鳴らし、出力と Send と位置をビット列で返す。
    fn render(
        mix: Mix,
        samples: &[i16],
        channels: usize,
        device: usize,
        advance: f32,
        looping: bool,
        send: bool,
        moving: bool,
    ) -> Vec<u32> {
        const FRAMES: usize = 100;
        let mut world = EffectWorld::new();
        let mut worlds = EffectWorlds::new();
        let mut mono = vec![9.0f32; FRAMES];
        let (mut offset, mut got) = (0.25, Vec::new());
        for _ in 0..3 {
            let mut bus = vec![0.125f32; FRAMES * device];
            let mut dest = vec![0.0f32; FRAMES * device];
            let sends = [SendOutput {
                dest_ptr: dest.as_mut_ptr(),
                dest_len: dest.len(),
                gain: 0.5,
            }];
            let mut out = VoiceOutput {
                bus: &mut bus,
                device_channels: device,
                frames: FRAMES,
                gains: if moving {
                    StereoRamp::new(Ramp::new(0.2, 0.7, FRAMES), Ramp::new(0.9, 0.3, FRAMES))
                } else {
                    StereoRamp::flat(0.7, 0.3)
                },
                chain: &[],
                lpf: None,
                deferred: false,
                sends: if send { &sends } else { &[] },
                mono: &mut mono,
                effect_world: &mut world,
                effect_worlds: &mut worlds,
            };
            let frames = samples.len() / channels;
            let (next, produced) = mix(
                samples, channels, frames, offset, advance, looping, &mut out,
            );
            offset = next;
            let bits = next.to_bits();
            got.extend([bits as u32, (bits >> 32) as u32, produced as u32]);
            got.extend(bus.iter().chain(&dest).map(|v| v.to_bits()));
        }
        got
    }

    #[test]
    fn far_positions_sound_the_same_as_near_ones() {
        // 48 kHz で約 6 分先。`f32` の位置では 1 フレームも進めない。
        const FAR: usize = 1 << 24;
        let near: Vec<i16> = (0..2000)
            .map(|i| ((i as f32 * 0.05).sin() * 12_000.0) as i16)
            .collect();
        let mut far = vec![0i16; FAR];
        far.extend(&near);
        let mut world = EffectWorld::new();
        let mut worlds = EffectWorlds::new();
        let mut run = |samples: &[i16], mut offset: f64| {
            let start = offset;
            let mut got = Vec::new();
            for _ in 0..5 {
                let mut bus = vec![0.0f32; 512 * 2];
                let mut out = VoiceOutput {
                    bus: &mut bus,
                    device_channels: 2,
                    frames: 512,
                    gains: StereoRamp::flat(0.7, 0.3),
                    chain: &[],
                    lpf: None,
                    deferred: false,
                    sends: &[],
                    mono: &mut [],
                    effect_world: &mut world,
                    effect_worlds: &mut worlds,
                };
                let len = samples.len();
                (offset, _) = mix_static(samples, 1, len, offset, 0.918_75, false, &mut out);
                got.extend(bus);
            }
            (got, offset - start)
        };
        assert_eq!(run(&near, 0.0), run(&far, FAR as f64));
    }

    #[test]
    fn matches_reference_bit_for_bit() {
        for frames in [0usize, 1, 2, 7, 100, 101, 1000] {
            for channels in [1usize, 2, 3, 8] {
                let samples: Vec<i16> = (0..frames * channels)
                    .map(|i| (i as u32).wrapping_mul(2_654_435_761).to_le_bytes())
                    .map(|b| i16::from_le_bytes([b[2], b[3]]))
                    .collect();
                for device in [1, 2, 6] {
                    for advance in [0.0, 0.3, 0.918_75, 1.0, 1.7, 2.0, 63.7, 1e6, -0.4] {
                        for bits in 0..8 {
                            let [looping, send, moving] = [1, 2, 4].map(|b| bits & b != 0);
                            let run = |mix| {
                                render(
                                    mix, &samples, channels, device, advance, looping, send, moving,
                                )
                            };
                            assert!(
                                run(mix_static) == run(reference),
                                "{frames} フレーム, {channels}ch → {device}ch, \
                                 advance {advance}, ループ {looping}, Send {send}, 音量が動く {moving}"
                            );
                        }
                    }
                }
            }
        }
    }
}
