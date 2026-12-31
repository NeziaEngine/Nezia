//! ボイス 1 体の出力先。静的・ADPCM・ストリーミングのミックスで共通。

use crate::effect::{EffectId, EffectSystem, EffectWorld, EffectWorlds};
use crate::ramp::{StereoGain, StereoRamp};
use crate::spatial::VoiceLpf;

use super::send_route::{SendOutput, apply_send_outputs};

/// ボイス 1 体を書き込む先と、その途中で通す処理。
pub(super) struct VoiceOutput<'a> {
    /// 出力先バスの、鳴らす区間だけ (`frames * device_channels`)。
    pub bus: &'a mut [f32],
    pub device_channels: usize,
    pub frames: usize,
    pub gains: StereoRamp,
    pub chain: &'a [EffectId],
    pub lpf: Option<VoiceLpf<'a>>,
    /// `mono` に書くところまでにする。LPF とバスへの加算は、あとでまとめて行う (`VoiceBatch`)。
    pub deferred: bool,
    pub sends: &'a [SendOutput],
    pub mono: &'a mut [f32],
    pub effect_world: &'a mut EffectWorld,
    pub effect_worlds: &'a mut EffectWorlds,
}

impl VoiceOutput<'_> {
    /// エフェクト・Send・内蔵 LPF のどれかがあれば、モノラルにしてから通す。
    /// どれも無い最速経路では、バスへ直接書く。
    pub(super) fn needs_mono(&self) -> bool {
        (self.deferred || !self.chain.is_empty() || !self.sends.is_empty() || self.lpf.is_some())
            && self.frames <= self.mono.len()
    }

    /// `mono[..frames]` にエフェクトと LPF を適用し、バスと Send に足す。
    pub(super) fn finish_mono(&mut self) {
        if self.deferred {
            return;
        }
        let mono = &mut self.mono[..self.frames];
        if !self.chain.is_empty() {
            EffectSystem::apply_chain(self.effect_world, self.effect_worlds, self.chain, mono, 1);
        }
        if let Some(lpf) = &mut self.lpf {
            lpf.process(mono);
        }
        let mut gains = self.gains.walk(0, 1.0);
        if self.gains.is_flat() {
            // ほとんどのボイスは音量が動いていない。
            let fixed = gains.next();
            add_mono(self.bus, mono, self.device_channels, || fixed);
        } else {
            add_mono(self.bus, mono, self.device_channels, || gains.next());
        }
        apply_send_outputs(
            &self.mono[..self.frames],
            &self.gains,
            self.device_channels,
            self.sends,
        );
    }
}

/// モノラルの信号を、フレームごとの [左, 右] の音量で `dest` に足す。3 チャンネル目から先には
/// 左右の平均を使う。
#[inline(always)]
pub(super) fn add_mono(
    dest: &mut [f32],
    mono: &[f32],
    device_channels: usize,
    mut gain: impl FnMut() -> StereoGain,
) {
    for (frame, &s) in dest.chunks_mut(device_channels).zip(mono) {
        let [left, right] = gain().get();
        for (ch, out) in frame.iter_mut().enumerate() {
            let gain = match ch {
                0 => left,
                1 => right,
                _ => (left + right) * 0.5,
            };
            *out += s * gain;
        }
    }
}
