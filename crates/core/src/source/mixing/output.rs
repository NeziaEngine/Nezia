//! ボイス 1 体の出力先。静的・ADPCM・ストリーミングのミックスで共通。

use crate::effect::{EffectId, EffectSystem, EffectWorld, EffectWorlds};
use crate::spatial::VoiceLpf;

use super::send_route::{SendOutput, apply_send_outputs};

/// ボイス 1 体を書き込む先と、その途中で通す処理。
pub(super) struct VoiceOutput<'a> {
    /// 出力先バスの、鳴らす区間だけ (`frames * device_channels`)。
    pub bus: &'a mut [f32],
    pub device_channels: usize,
    pub frames: usize,
    pub left_gain: f32,
    pub right_gain: f32,
    pub chain: &'a [EffectId],
    pub lpf: Option<VoiceLpf<'a>>,
    pub sends: &'a [SendOutput],
    pub mono: &'a mut [f32],
    pub effect_world: &'a EffectWorld,
    pub effect_worlds: &'a mut EffectWorlds,
}

impl VoiceOutput<'_> {
    /// エフェクト・Send・内蔵 LPF のどれかがあれば、モノラルにしてから通す。
    /// どれも無い最速経路では、バスへ直接書く。
    pub(super) fn needs_mono(&self) -> bool {
        (!self.chain.is_empty() || !self.sends.is_empty() || self.lpf.is_some())
            && self.frames <= self.mono.len()
    }

    /// `mono[..frames]` にエフェクトと LPF を適用し、バスと Send に足す。
    pub(super) fn finish_mono(&mut self) {
        let mono = &mut self.mono[..self.frames];
        if !self.chain.is_empty() {
            EffectSystem::apply_chain(self.effect_world, self.effect_worlds, self.chain, mono, 1);
        }
        if let Some(lpf) = &mut self.lpf {
            lpf.process(mono);
        }
        let (left, right) = (self.left_gain, self.right_gain);
        for (frame, &s) in self.bus.chunks_mut(self.device_channels).zip(&*mono) {
            for (ch, out) in frame.iter_mut().enumerate() {
                let gain = match ch {
                    0 => left,
                    1 => right,
                    _ => (left + right) * 0.5,
                };
                *out += s * gain;
            }
        }
        apply_send_outputs(
            mono,
            self.frames,
            left,
            right,
            self.device_channels,
            self.sends,
        );
    }
}
