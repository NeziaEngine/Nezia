//! Audio LOD: 展開する ADPCM の層を、ボイスごとに決める (`docs/design/core/adpcm.md`)。
//!
//! 層を外すと増えるのは量子化ノイズだけで、その大きさはデータに入っている目盛りとボイスの音量から
//! 分かる。聞こえない大きさなら外し、聞こえる大きさになる前に少しずつ戻す。

use crate::adpcm::{AdpcmLayer, LayerRamp, LayerRamps};
use crate::audio::I16_TO_F32;
use crate::bus::{BusWorld, MAX_BUSES};

/// 層を足すのにかける時間 (秒)。
const RISE: f32 = 0.01;
/// 層を外すのにかける時間 (秒)。
const FALL: f32 = 0.5;
/// 目盛り 1 あたりの、Base だけで鳴らしたときのノイズ (実効値)。誤差は ±1 目盛りに一様なので 1/√3。
const BASE_NOISE: f32 = 0.577_35 * I16_TO_F32;

/// ボイスの層の状態。`SourceWorld` の列。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct VoiceLod {
    /// 足している割合 (0〜1)。負なら、まだ決めていない (次は目標から始める)。
    mid: f32,
    high: f32,
    /// 最近の目盛りの最大値。上がるときはすぐ、下がるときはゆっくり追う。
    step: f32,
    /// どんなに小さい音でも使う層。
    min_layer: AdpcmLayer,
}

impl VoiceLod {
    pub(crate) fn new(min_layer: AdpcmLayer) -> Self {
        Self {
            mid: -1.0,
            high: -1.0,
            step: 0.0,
            min_layer,
        }
    }

    /// 次に鳴らすときは、フェードせず目標の割合から始める。
    pub(crate) fn restart(&mut self) {
        *self = Self::new(self.min_layer);
    }

    /// 足している割合 `[Mid, High]`。ADPCM として鳴らしていなければ `None`。
    pub(crate) fn gains(&self) -> Option<[f32; 2]> {
        (self.mid >= 0.0).then_some([self.mid, self.high])
    }
}

/// コールバック 1 回での、層の割合の始まりと終わり。
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct VoiceLayers {
    mid: [f32; 2],
    high: [f32; 2],
}

impl VoiceLayers {
    pub(super) const FULL: Self = Self {
        mid: [1.0; 2],
        high: [1.0; 2],
    };

    /// `offset` フレーム目から、1 出力フレームに `advance` ずつ読むときの、フレームごとの割合。
    /// `played` は、`frames` フレームのうちすでに鳴らした数。
    pub(super) fn ramps(
        &self,
        offset: f32,
        advance: f32,
        played: usize,
        frames: usize,
    ) -> LayerRamps {
        let ramp = |[from, to]: [f32; 2]| {
            if from == to {
                return LayerRamp::constant(from);
            }
            let per_frame = (to - from) / frames as f32;
            let slope = if advance > 0.0 {
                per_frame / advance
            } else {
                0.0
            };
            LayerRamp {
                start: from + per_frame * played as f32 - slope * offset,
                slope,
                min: from.min(to),
                max: from.max(to),
            }
        };
        LayerRamps {
            mid: ramp(self.mid),
            high: ramp(self.high),
        }
    }
}

/// 層を決める設定と、コールバックごとに変わる共通の値。
pub(crate) struct AudioLod {
    enabled: bool,
    /// 1 / 許容ノイズ (実効値)。
    inv_threshold: f32,
    /// 1 フレームで動かせる割合。
    rise: f32,
    fall: f32,
    /// バスごとの、マスターを出るまでの音量。
    bus_gain: Box<[f32]>,
}

impl AudioLod {
    pub(crate) fn new(enabled: bool, noise_db: f32, sample_rate: f32) -> Self {
        Self {
            enabled,
            inv_threshold: 10.0_f32.powf(-noise_db / 20.0),
            rise: 1.0 / (RISE * sample_rate),
            fall: 1.0 / (FALL * sample_rate),
            bus_gain: vec![1.0; MAX_BUSES].into_boxed_slice(),
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        size_of_val(&*self.bus_gain)
    }

    pub(super) fn enabled(&self) -> bool {
        self.enabled
    }

    /// コールバックの先頭で、バスの音量を読み直す。
    pub(crate) fn update_buses(&mut self, buses: &BusWorld) {
        if self.enabled {
            buses.write_path_gains(&mut self.bus_gain);
        }
    }

    pub(super) fn bus_gain(&self, bus: u32) -> f32 {
        self.bus_gain.get(bus as usize).copied().unwrap_or(1.0)
    }

    /// `step` はこれから鳴らすブロックの目盛りの最大値、`gain` はマスターを出るまでの音量。
    pub(super) fn update(
        &self,
        voice: &mut VoiceLod,
        step: i32,
        gain: f32,
        frames: usize,
    ) -> VoiceLayers {
        if !self.enabled {
            return VoiceLayers::FULL;
        }
        let frames = frames as f32;
        voice.step = (voice.step * (1.0 - self.fall * frames).max(0.0)).max(step as f32);
        // 許容値を 1 としたノイズ。Mid を足すと半分になる。
        let noise = voice.step * BASE_NOISE * gain * self.inv_threshold;
        let min = voice.min_layer;
        VoiceLayers {
            mid: self.advance(&mut voice.mid, noise, min >= AdpcmLayer::Mid, frames),
            high: self.advance(
                &mut voice.high,
                noise * 0.5,
                min >= AdpcmLayer::High,
                frames,
            ),
        }
    }

    /// 割合を目標へ近づける。
    fn advance(&self, current: &mut f32, noise: f32, keep: bool, frames: f32) -> [f32; 2] {
        // 許容値 (1) で全部足し、そこから 12 dB (1/4) 下がるまでに 0 にする。
        // 有限でない音量は、確かめようがないので全部足す。
        let target = if keep || !noise.is_finite() {
            1.0
        } else {
            ((noise - 0.25) / 0.75).clamp(0.0, 1.0)
        };
        let from = if *current < 0.0 { target } else { *current };
        *current = target.clamp(from - self.fall * frames, from + self.rise * frames);
        [from, *current]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f32 = 48_000.0;

    fn lod() -> AudioLod {
        AudioLod::new(true, -72.0, RATE)
    }

    /// Base だけのノイズが許容値の `ratio` 倍になる音量。
    fn gain_for(ratio: f32, step: i32) -> f32 {
        ratio * 10.0_f32.powf(-72.0 / 20.0) / (step as f32 * BASE_NOISE)
    }

    #[test]
    fn layers_follow_the_estimated_noise() {
        for (ratio, mid, high) in [
            (0.0, 0.0, 0.0),
            (0.2, 0.0, 0.0),
            (0.625, 0.5, 0.0833),
            (1.01, 1.0, 0.34),
            (2.01, 1.0, 1.0),
            (f32::INFINITY, 1.0, 1.0),
        ] {
            let mut v = VoiceLod::new(AdpcmLayer::Base);
            let l = lod().update(&mut v, 100, gain_for(ratio, 100), 128);
            // 発音の最初は、フェードせず目標から始める。
            assert_eq!((l.mid[0], l.high[0]), (l.mid[1], l.high[1]));
            assert!((l.mid[0] - mid).abs() < 0.01, "{ratio}: {l:?}");
            assert!((l.high[0] - high).abs() < 0.01, "{ratio}: {l:?}");
        }
    }

    #[test]
    fn layers_rise_quickly_and_fall_slowly() {
        let lod = lod();
        let mut v = VoiceLod::new(AdpcmLayer::Base);
        let (loud, quiet) = (gain_for(10.0, 100), gain_for(0.1, 100));
        let count = |v: &mut VoiceLod, gain, goal| {
            (1..1000)
                .find(|_| lod.update(v, 100, gain, 48).mid[1] == goal)
                .unwrap()
        };
        lod.update(&mut v, 100, quiet, 48);
        // 48 フレーム = 1 ms。
        assert!((9..=11).contains(&count(&mut v, loud, 1.0)));
        assert!((499..=501).contains(&count(&mut v, quiet, 0.0)));
    }

    #[test]
    fn quieter_material_is_followed_slowly() {
        let lod = lod();
        let mut v = VoiceLod::new(AdpcmLayer::Base);
        let gain = gain_for(2.5, 100);
        lod.update(&mut v, 100, gain, 480);
        // 一瞬静かになっても、すぐには外さない。
        assert_eq!(lod.update(&mut v, 0, gain, 480).high[1], 1.0);
        for _ in 0..500 {
            lod.update(&mut v, 0, gain, 480);
        }
        assert_eq!(v.gains(), Some([0.0, 0.0]));
    }

    #[test]
    fn clip_can_keep_layers() {
        let mut v = VoiceLod::new(AdpcmLayer::Mid);
        lod().update(&mut v, 100, 0.0, 128);
        assert_eq!(v.gains(), Some([1.0, 0.0]));
        v.restart();
        assert_eq!((v.gains(), v.min_layer), (None, AdpcmLayer::Mid));
    }

    #[test]
    fn disabled_uses_every_layer() {
        let lod = AudioLod::new(false, -72.0, RATE);
        let mut v = VoiceLod::new(AdpcmLayer::Base);
        let l = lod.update(&mut v, 1, 0.0, 128).ramps(3.0, 1.0, 0, 128);
        assert!(l.mid.is_full() && l.high.is_full());
    }

    #[test]
    fn ramp_maps_output_frames_to_source_frames() {
        let layers = VoiceLayers {
            mid: [0.2, 0.6],
            high: [0.0, 0.0],
        };
        for advance in [0.25, 1.0, 3.0] {
            let r = layers.ramps(10.5, advance, 0, 100);
            assert!((r.mid.at(10.5) - 0.2).abs() < 1e-5);
            assert!((r.mid.at(10.5 + 50.0 * advance) - 0.4).abs() < 1e-5);
            assert_eq!(r.mid.at(0.0), 0.2);
            assert_eq!(r.mid.at(1000.0), 0.6);
            assert!(r.high.is_off());
            // ループで折り返した後も、続きの割合から始まる。
            let r = layers.ramps(0.0, advance, 50, 100);
            assert!((r.mid.at(0.0) - 0.4).abs() < 1e-5);
        }
    }
}
