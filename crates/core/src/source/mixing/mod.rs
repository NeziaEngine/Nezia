//! Source ミキシングシステム。
//!
//! `SourceWorld` のコンポーネントを読み出し、バスの mix_buffer に加算ミキシングする。
//! 再生が完了した Source の despawn は `SourceLifecycleSystem` 側に委譲する。
//!
//! このモジュールは frame 内のパイプラインステージで分割されている:
//! - [`scheduled`] — Phase 0.5: 予約再生 (PlayScheduled) の発音判定
//! - [`send_route`] — Source 起点 Send (User-Defined Aux Send) の宛先解決と書き出し
//! - [`voice_batch`] — 内蔵 LPF を使うボイスの、フィルタとバスへの加算をまとめて行う
//! - [`mix_adpcm`] — 層つき ADPCM のバッファの展開とミキシング
//! - [`mix_static`] — 静的バッファのミキシング (looping wrap あり)
//! - [`mix_streaming`] — ストリーミングバッファのミキシング (worker が wrap 吸収済み)
//!
//! # Pre-Spatial エフェクトチェーン (Phase 2-3 PR 2)
//!
//! `SourceWorld::pre_chain` に登録されたエフェクトを **resampler 後・Spatial 適用前** の
//! モノラル信号に対して適用する。チェーン空のソースは関数呼出を完全にスキップする
//! (最速経路)。スクラッチバッファは呼出側 (`AudioThread`) が事前確保したものを借用する。
//!
//! # ストリーミングバッファ (Phase 2-4)
//!
//! `AudioBuffer::Streaming` を参照するソースは、ワーカが供給する `MirrorRing` から
//! **contiguous slice** を peek してミキシングする。looping wrap や frame_count 判定は
//! ワーカ責務 (`docs/design/core/streaming.md`) なので mixing 側 inner loop には現れない。
//! 静的・streaming で per-source 1 度の cold dispatch + dense 配列 inner loop 構造は同形。

mod cursor;
mod lod;
mod mix_adpcm;
mod mix_static;
mod mix_streaming;
mod output;
mod scheduled;
mod send_route;
mod voice_batch;

use std::sync::Arc;

use crate::audio::AudioBuffer;
use crate::bus::{MAX_MIX_BUFFER_SIZE, SendDestKind};
use crate::effect::{EffectWorld, EffectWorlds};
use crate::emitter::EmitterResults;
use crate::ramp::StereoRamp;
use crate::spatial::{AttenuationCurve, SpatialSystem, SpatialWorld};

use super::MAX_SENDS_PER_SOURCE;
use super::virtualizer::VoiceVirtualizer;
use super::world::{SourceState, SourceWorld};

use cursor::forward;
pub(crate) use lod::{AudioLod, VoiceLod};
pub(crate) use mix_adpcm::AdpcmWork;
use mix_adpcm::{mix_adpcm, prepare};
use mix_static::mix_static;
use mix_streaming::{Advanced, mix_streaming, skip_streaming};
use output::VoiceOutput;
use scheduled::activate_scheduled;
use send_route::SendOutput;
pub(crate) use voice_batch::VoiceBatch;

#[cfg(test)]
mod stop_tests {
    use super::stop_window;

    #[test]
    fn no_stop_scheduled_is_untouched() {
        let w = stop_window(0, 0, 1000, 256);
        assert!(!w.done_before && !w.done_after);
        assert_eq!(w.gain, 1.0);
        assert_eq!(w.frame_limit, usize::MAX);
    }

    #[test]
    fn hard_stop_cuts_at_the_exact_frame() {
        // 停止がこのコールバックの 100 フレーム目。
        let w = stop_window(1100, 0, 1000, 256);
        assert_eq!(w.frame_limit, 100);
        assert!(w.done_after && !w.done_before);
        // 停止がコールバックの先頭以前なら何も鳴らさない。
        assert!(stop_window(1000, 0, 1000, 256).done_before);
        // まだ先なら何もしない。
        assert!(!stop_window(1256, 0, 1000, 256).done_after);
    }

    #[test]
    fn fade_lowers_gain_linearly_and_finishes() {
        // 停止 1000、フェード 1000 フレーム。コールバックの終わり (1756) で約 0.24。
        let w = stop_window(1000, 1000, 1500, 256);
        assert!((w.gain - (1.0 - 756.0 / 1000.0)).abs() < 1e-6);
        assert!(!w.done_after);
        // フェードの終わり (2000) を含むコールバックで下げ切ってから止まる。
        let last = stop_window(1000, 1000, 1900, 256);
        assert!(last.done_after);
        assert_eq!(last.gain, 0.0);
        assert!(stop_window(1000, 1000, 2000, 256).done_before);
        // フェードの開始前は満額。
        assert_eq!(stop_window(5000, 1000, 1000, 256).gain, 1.0);
    }
}

pub struct SourceMixingSystem;

/// このコールバックでの停止の扱い (`stop_window` の結果)。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct StopWindow {
    /// コールバックの冒頭で止まっている (何も鳴らさない)。
    pub done_before: bool,
    /// このコールバックを鳴らしたあとで止める。
    pub done_after: bool,
    /// フェードアウトのゲイン (コールバックの終わりの値。途中は [`mix_voice`] が直線でつなぐ)。
    pub gain: f32,
    /// コールバックの先頭から数えて、鳴らしてよいフレーム数 (フェードなしの停止)。
    pub frame_limit: usize,
}

/// 停止フレーム `stop_frame` (`0` で停止予定なし) と フェード長から、
/// `[clock, clock + frames)` のコールバックでの扱いを決める。
///
/// フェードなしならサンプル単位で切る。フェードありは停止フレームから線形に下げる。
fn stop_window(stop_frame: u64, fade_frames: u32, clock: u64, frames: u64) -> StopWindow {
    let mut w = StopWindow {
        done_before: false,
        done_after: false,
        gain: 1.0,
        frame_limit: usize::MAX,
    };
    if stop_frame == 0 {
        return w;
    }
    let end = clock + frames;
    let fade = u64::from(fade_frames);
    if fade == 0 {
        if stop_frame <= clock {
            w.done_before = true;
        } else if stop_frame < end {
            w.frame_limit = (stop_frame - clock) as usize;
            w.done_after = true;
        }
        return w;
    }
    let fade_end = stop_frame + fade;
    if fade_end <= clock {
        w.done_before = true;
        return w;
    }
    if stop_frame < end {
        let elapsed = (end - stop_frame) as f32;
        w.gain = (1.0 - elapsed / fade as f32).clamp(0.0, 1.0);
        w.done_after = fade_end <= end;
    }
    w
}

/// `mix_report` (dense 添字) の「このコールバックでミックスした (仮想ボイスを含む)」印。
/// 下位 16 ビットはループで先頭に戻った回数。
pub(crate) const MIX_PLAYED: u32 = 1 << 31;

/// `mix_report[i]` に印を付ける (戻った回数は飽和加算)。
#[inline]
pub(crate) fn report(mix_report: &mut [u32], i: usize, wraps: u32) {
    if let Some(r) = mix_report.get_mut(i) {
        let count = ((*r & 0xFFFF) + wraps).min(0xFFFF);
        *r = MIX_PLAYED | count;
    }
}

/// ループするボイスが `offset` まで進んだとき、先頭に戻る回数。
#[inline]
fn wraps(looping: bool, offset: f64, frame_count: f64) -> u32 {
    if looping && frame_count > 0.0 && offset >= frame_count {
        (offset / frame_count) as u32
    } else {
        0
    }
}

impl SourceMixingSystem {
    /// 毎オーディオコールバックで呼び出す update 処理。
    ///
    /// `bus_mix_buffer` は呼び出し前にゼロクリアされている前提。
    /// `mono_scratch` は最低 `sample_count / device_channels` フレーム分の容量を持つ
    /// 事前確保済みバッファ (Pre-Spatial chain 適用に使う)。
    #[allow(clippy::too_many_arguments)]
    pub fn update(
        world: &mut SourceWorld,
        spatial: &mut SpatialWorld,
        effect_world: &mut EffectWorld,
        effect_worlds: &mut EffectWorlds,
        mono_scratch: &mut [f32],
        adpcm: &mut AdpcmWork,
        batch: &mut VoiceBatch,
        start_offset_scratch: &mut [u32],
        bus_mix_buffer: &mut [f32],
        bus_stride: usize,
        sample_count: usize,
        device_channels: usize,
        device_sample_rate: f32,
        clock_at_callback_start: u64,
        frames_in_callback: u64,
        buffers: &[Option<Arc<AudioBuffer>>],
        curves: &[Option<Arc<AttenuationCurve>>],
        emitter_results: &EmitterResults,
        max_physical_voices: usize,
        virtualizer: &mut VoiceVirtualizer,
        mix_report: &mut [u32],
    ) {
        let source_count = world.vol.len();
        if source_count == 0 {
            return;
        }

        // Phase 0.5 (Phase 3-4): 予約再生の発音判定。Scheduled で start_dsp_frame が
        // この callback の区間内 [clock_at_callback_start, clock_at_callback_start + frames_in_callback)
        // にあるソースを Playing 化し、サブ callback offset を `start_offset_scratch` に記録する。
        // 過去指定 (start_dsp_frame <= clock_at_callback_start) は offset 0 で即時発音。
        activate_scheduled(
            world,
            start_offset_scratch,
            clock_at_callback_start,
            frames_in_callback,
        );

        // Phase 1: 空間ゲインを計算（pass 2、SpatialWorld に書き込む）。pass 1 (エミッター単位の
        // 幾何計算) は呼び出し側 (audio thread) が先に済ませている。
        SpatialSystem::compute_gains(spatial, &world.vol, source_count, curves, emitter_results);

        // Phase 1.5: Voice Virtualization。空間ゲインを使って実効可聴度をスコアリングし、
        // 上位 MAX_PHYSICAL_VOICES のみ物理化、残りを仮想化する。
        // Scheduled は state != Playing で virtualizer から自然に除外される。
        virtualizer.rebalance(world, spatial, max_physical_voices);

        // Phase 2: ミキシング。
        let mut ctx = MixCtx {
            spatial,
            effect_world,
            effect_worlds,
            mono_scratch,
            adpcm,
            batch: Some(batch),
            bus_mix_buffer,
            bus_stride,
            device_channels,
            device_sample_rate,
            buffers,
        };
        let frames = sample_count.min(bus_stride) / device_channels.max(1);
        if let Some(batch) = &mut ctx.batch {
            batch.begin(frames);
        }
        for source_i in 0..source_count {
            // Sequence のボイスは、コールバックの途中で次の子へつなぐので別に鳴らす
            // (`audio_thread/sequence.rs`)。
            if world.state[source_i] != SourceState::Playing || !world.sequence[source_i].is_none()
            {
                continue;
            }
            // Event の停止 (サンプル単位)。停止フレームから先は鳴らさないか、フェードアウトする。
            let stop = Self::stop_at(world, source_i, clock_at_callback_start, frames_in_callback);
            if stop.done_before {
                world.state[source_i] = SourceState::Stopped;
                continue;
            }
            // Phase 3-4: 予約再生はコールバックの途中から鳴らし始めることがある。
            let from = start_offset_scratch.get(source_i).copied().unwrap_or(0) as usize;
            // ADPCM は、この先のボイスのぶんもまとめて展開しておく。
            if ctx.adpcm.needs_prepare(source_i) {
                // 層の状態だけを書き換えるので、いったん取り出す (確保は起きない)。
                let mut lod = std::mem::take(&mut world.lod);
                prepare(world, &mut lod, &mut ctx, source_i, |i| {
                    if world.state[i] != SourceState::Playing || !world.sequence[i].is_none() {
                        return None;
                    }
                    let stop = Self::stop_at(world, i, clock_at_callback_start, frames_in_callback);
                    let from = start_offset_scratch.get(i).copied().unwrap_or(0) as usize;
                    (!stop.done_before).then(|| from..frames.min(stop.frame_limit))
                });
                world.lod = lod;
            }
            let out = mix_voice(
                world,
                &mut ctx,
                source_i,
                from,
                frames.min(stop.frame_limit),
                stop.gain,
            );
            if out.mixed {
                report(mix_report, source_i, out.wraps);
            }
            if stop.done_after {
                world.state[source_i] = SourceState::Stopped;
            }
        }
        if let Some(batch) = &mut ctx.batch {
            batch.flush(ctx.spatial, ctx.bus_mix_buffer, bus_stride);
        }
        ctx.adpcm.reset();
    }

    /// dense のボイスの、このコールバックでの停止の扱い。
    #[inline]
    pub(crate) fn stop_at(world: &SourceWorld, i: usize, clock: u64, frames: u64) -> StopWindow {
        stop_window(world.stop_frame[i], world.fade_frames[i], clock, frames)
    }
}

/// [`mix_voice`] が使う、ボイスに共通の状態。
pub(crate) struct MixCtx<'a> {
    pub spatial: &'a mut SpatialWorld,
    pub effect_world: &'a mut EffectWorld,
    pub effect_worlds: &'a mut EffectWorlds,
    pub mono_scratch: &'a mut [f32],
    pub adpcm: &'a mut AdpcmWork,
    /// 内蔵 LPF を使うボイスをまとめる場所。`None` なら 1 体ずつ処理する。
    pub batch: Option<&'a mut VoiceBatch>,
    pub bus_mix_buffer: &'a mut [f32],
    pub bus_stride: usize,
    pub device_channels: usize,
    pub device_sample_rate: f32,
    pub buffers: &'a [Option<Arc<AudioBuffer>>],
}

/// [`mix_voice`] の結果。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct MixOutcome {
    /// ミックスした (仮想ボイスとして進めた場合を含む)。
    pub mixed: bool,
    /// ループで先頭に戻った回数。
    pub wraps: u32,
    /// バッファの終わりに着いた。
    pub end: Option<VoiceEnd>,
}

/// バッファの終わりに着いた位置。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct VoiceEnd {
    /// コールバックの先頭から数えた、最初の鳴っていないフレーム。
    pub frame: usize,
    /// `frame` の時点で、バッファの終わりを何出力フレーム分過ぎているか (`0.0..1.0`)。
    /// 次の子をこの分だけ進めて始めると、サンプルより細かい単位でも継ぎ目が合う。
    pub overshoot: f32,
}

/// ボイスが 1 出力フレームで進むバッファのフレーム数。
#[inline]
pub(crate) fn advance_of(
    world: &SourceWorld,
    spatial: &SpatialWorld,
    i: usize,
    buffer: &AudioBuffer,
    device_sample_rate: f32,
) -> f32 {
    // SP-10: Doppler ピッチ倍率を再生レートに反映する。
    world.pitch[i] * spatial.doppler_pitches[i] * (buffer.sample_rate as f32 / device_sample_rate)
}

/// ボイスがマスターを出るまでの音量。Send があれば、大きいほうの経路で数える。
/// ノイズを大きめに見積もるため、左右は大きいほうを使い、停止のフェードは数えない。
pub(crate) fn loudness(
    world: &SourceWorld,
    spatial: &SpatialWorld,
    lod: &AudioLod,
    i: usize,
) -> f32 {
    let mut path = lod.bus_gain(world.output_bus[i]);
    for slot in 0..world.send_count_at(i) {
        let (dest, gain, _, kind) = world.send_at(i, slot);
        if SendDestKind::from_u8(kind) == Some(SendDestKind::Bus) {
            path = path.max(gain.abs() * lod.bus_gain(dest));
        }
    }
    spatial.left_gains[i]
        .abs()
        .max(spatial.right_gains[i].abs())
        * path
}

/// ボイス 1 体を、コールバックの `[from, to)` フレームにミックスして再生位置を進める。
///
/// 停止・予約・状態の遷移は呼び出し側が扱う。`gain` は空間ゲインに掛ける (フェード)。
pub(crate) fn mix_voice(
    world: &mut SourceWorld,
    ctx: &mut MixCtx<'_>,
    source_i: usize,
    from: usize,
    to: usize,
    gain: f32,
) -> MixOutcome {
    let Some(audio_buf) = world.audio_buffer[source_i].get(ctx.buffers) else {
        // バッファが解放された。ボイスはここで終わり。
        return MixOutcome {
            end: Some(VoiceEnd {
                frame: from,
                overshoot: 0.0,
            }),
            ..MixOutcome::default()
        };
    };
    let total_frames = to.saturating_sub(from);
    if total_frames == 0 {
        return MixOutcome::default();
    }
    let advance = advance_of(
        world,
        ctx.spatial,
        source_i,
        audio_buf,
        ctx.device_sample_rate,
    );
    let looping = world.looping[source_i];
    let frame_count_f = audio_buf.frame_count() as f64;
    let start_offset = world.sample_offset[source_i];
    // ループで先頭に戻る回数 (静的バッファのみ。ストリーミングはワーカーが管理する)。
    let step = forward(advance);
    let end_offset = start_offset + step * total_frames as f64;
    let mut out = MixOutcome {
        mixed: true,
        wraps: wraps(looping, end_offset, frame_count_f),
        end: None,
    };

    // Voice Virtualization: 仮想ボイスは再生位置だけ前進してミキシングをスキップ。
    if world.is_virtual[source_i] {
        ctx.spatial.reset_voice_lpf(source_i);
        world.lod[source_i].restart();
        if let Some(stream) = audio_buf.streaming_state() {
            // リングも読み進める。止めておくと、実ボイスに戻ったときに古い位置から鳴り、
            // 仮想のままでは終わりに着かない。
            let phase = &mut world.stream_phase[source_i];
            let r = skip_streaming(stream, phase, advance, total_frames);
            world.sample_offset[source_i] += r.consumed as f64;
            out.end = stream_end(&r, looping, from);
            return out;
        }
        world.sample_offset[source_i] = if looping && frame_count_f > 0.0 {
            end_offset.rem_euclid(frame_count_f)
        } else {
            end_offset
        };
        if !looping && end_offset >= frame_count_f {
            let n = virtual_end(start_offset, step, frame_count_f).min(total_frames);
            out.end = Some(VoiceEnd {
                frame: from + n,
                overshoot: overshoot(start_offset + step * n as f64, frame_count_f, step),
            });
        }
        return out;
    }

    let loudness = loudness(world, ctx.spatial, &ctx.adpcm.lod, source_i);
    let device_channels = ctx.device_channels.max(1);
    let src_channels = audio_buf.channels as usize;
    // 前のコールバックの終わりの音量からつなぐ (境目で波形が跳ばないように)。
    let target = (
        ctx.spatial.left_gains[source_i] * gain,
        ctx.spatial.right_gains[source_i] * gain,
    );
    let gains = match world.entity_at_dense(source_i) {
        Some(id) => world.gains.next(id, target, total_frames),
        None => StereoRamp::flat(target.0, target.1),
    };
    // 内蔵 LPF だけを使うボイスは、フィルタとバスへの加算をまとめて行う。エフェクトチェーンか
    // Send があるボイスは、ほかの処理と順番が絡むので 1 体ずつ処理する。
    // ストリーミングは、供給が足りないと信号を書かないことがあるので載せない (前のボイスの信号が残る)。
    let mut batch = ctx.batch.as_deref_mut().filter(|b| {
        device_channels == 2
            && !audio_buf.is_streaming()
            && world.pre_count[source_i] == 0
            && world.send_count_at(source_i) == 0
            && b.accepts(from, to)
    });
    if let Some(batch) = &mut batch
        && batch.is_full()
    {
        batch.flush(ctx.spatial, ctx.bus_mix_buffer, ctx.bus_stride);
    }
    let mut lpf = ctx.spatial.voice_lpf(source_i, src_channels);
    let mut mono = &mut *ctx.mono_scratch;
    let mut deferred = false;
    if let Some(batch) = batch
        && let Some(lpf) = lpf.take()
    {
        let bus = world.output_bus[source_i];
        mono = batch.push(source_i, bus, gains, lpf);
        deferred = true;
    }

    // Source 起点 Send 用の Compressor sidechain_buffer の raw ptr。
    // mix_static / mix_streaming へ &mut EffectWorlds を渡すために raw ptr を別経路で
    // 持ち回る (借用衝突を回避)。bus_mix_buffer も同様。
    // SAFETY: この関数の間 sidechain_buffer / bus_mix_buffer のサイズは変わらない
    //   (audio thread 上 spawn/despawn はミックスの外で行う)。
    //   send 宛先と本線 bus_buf が同一バスを指す場合は加算ミックス (`+=`) のみで
    //   正常動作する (順序は決定的だが意味は変わらない)。
    let (sidechain_ptr, sidechain_len) = {
        let buf = ctx.effect_worlds.compressor.sidechain_buffer_mut();
        (buf.as_mut_ptr(), buf.len())
    };
    let bus_mix_ptr = ctx.bus_mix_buffer.as_mut_ptr();
    let bus_mix_len = ctx.bus_mix_buffer.len();

    // `[from, to)` だけに書く。書き込まなかった区間は、前段の clear_mix_buffers で
    // ゼロクリア済みなので無音のまま残る。
    let bus_offset = world.output_bus[source_i] as usize * ctx.bus_stride;
    let bus_buf = &mut ctx.bus_mix_buffer
        [bus_offset + from * device_channels..bus_offset + to * device_channels];

    let pre_count = world.pre_count[source_i] as usize;
    let chain_copy: [crate::effect::EffectId; crate::effect::MAX_EFFECTS_PER_SOURCE] =
        world.pre_chain[source_i];

    // Source 起点 Send (User-Defined Aux Send) を解決して raw ptr 化する。
    // 宛先は Bus mix_buffer の `dest_dense` 区間か Compressor sidechain_buffer の
    // 同区間で、本線と同じ `[from, to)` に書く。
    let mut send_outputs: [SendOutput; MAX_SENDS_PER_SOURCE] =
        [SendOutput::NULL; MAX_SENDS_PER_SOURCE];
    let mut active_sends = 0usize;
    for slot in 0..world.send_count_at(source_i) {
        let (dest_dense, gain, _pos_u8, kind_u8) = world.send_at(source_i, slot);
        let Some(kind) = SendDestKind::from_u8(kind_u8) else {
            continue;
        };
        let (base_ptr, base_len) = match kind {
            SendDestKind::Bus => (bus_mix_ptr, bus_mix_len),
            SendDestKind::CompressorSidechain => (sidechain_ptr, sidechain_len),
        };
        let area_start = dest_dense as usize * MAX_MIX_BUFFER_SIZE;
        if area_start + MAX_MIX_BUFFER_SIZE > base_len {
            continue;
        }
        let write_start = area_start + from * device_channels;
        let write_end = area_start + to * device_channels;
        if write_end > base_len {
            continue;
        }
        // SAFETY: write_start..write_end は base buffer 内の有効範囲で、本線
        //   bus_buf と同一区間を指す可能性はあるが、`apply_send_outputs` は
        //   `+=` のみで書き込むためアトミック性以外の挙動上の問題はない
        //   (audio thread は単一スレッドなのでアトミック性も不要)。
        let dest_ptr = unsafe { base_ptr.add(write_start) };
        send_outputs[active_sends] = SendOutput {
            dest_ptr,
            dest_len: write_end - write_start,
            gain,
        };
        active_sends += 1;
    }

    let mut output = VoiceOutput {
        bus: bus_buf,
        device_channels,
        frames: total_frames,
        gains,
        chain: &chain_copy[..pre_count],
        lpf,
        deferred,
        sends: &send_outputs[..active_sends],
        mono,
        effect_world: ctx.effect_world,
        effect_worlds: ctx.effect_worlds,
    };

    // ── per-source 1 度の cold dispatch: 保持形式ごとに分ける ──
    if let Some(stream) = audio_buf.streaming_state() {
        let phase = &mut world.stream_phase[source_i];
        let r = mix_streaming(stream, src_channels, phase, advance, &mut output);
        // streaming の sample_offset は累積消費フレーム数 (file-frame ではない)。
        world.sample_offset[source_i] += r.consumed as f64;
        out.end = stream_end(&r, looping, from);
        return out;
    }
    let (new_offset, produced) = if let Some(data) = audio_buf.adpcm() {
        mix_adpcm(
            data,
            source_i,
            &mut world.lod[source_i],
            loudness,
            start_offset,
            advance,
            looping,
            ctx.adpcm,
            &mut output,
        )
    } else {
        mix_static(
            audio_buf.static_samples().unwrap_or_default(),
            src_channels,
            audio_buf.frame_count(),
            start_offset,
            advance,
            looping,
            &mut output,
        )
    };
    world.sample_offset[source_i] = new_offset;
    if !looping && new_offset >= frame_count_f {
        out.end = Some(VoiceEnd {
            frame: from + produced,
            overshoot: overshoot(new_offset, frame_count_f, step),
        });
    }
    out
}

/// ストリーミングのボイスが鳴り終わった位置。ループするボイスは終わらない。
fn stream_end(r: &Advanced, looping: bool, from: usize) -> Option<VoiceEnd> {
    let (n, overshoot) = r.end.filter(|_| !looping)?;
    Some(VoiceEnd {
        frame: from + n,
        overshoot,
    })
}

/// 仮想ボイスが終わりに着くまでの出力フレーム数。
#[inline]
fn virtual_end(offset: f64, advance: f64, frame_count: f64) -> usize {
    if advance <= 0.0 {
        return 0;
    }
    ((frame_count - offset) / advance).ceil().max(0.0) as usize
}

/// バッファの終わりを過ぎた量を出力フレームに直す。
#[inline]
fn overshoot(offset: f64, frame_count: f64, advance: f64) -> f32 {
    if advance > 0.0 {
        ((offset - frame_count) / advance).clamp(0.0, 1.0) as f32
    } else {
        0.0
    }
}
