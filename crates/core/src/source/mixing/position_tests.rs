//! 長いバッファの後ろのほうでも、再生位置が正しい速さで進むことの検証。

use super::*;
use crate::source::SourceComponent;

/// `f32` では、ここから先で 1 フレームずつの加算もできなくなる。
const FAR: usize = 1 << 24;
const LEN: usize = FAR + 4_096;
const FRAMES: usize = 512;
const BLOCKS: usize = 4;
/// 44.1 kHz のバッファを 48 kHz で鳴らしたときの進み。
const ADVANCE: f64 = 44_100.0 / 48_000.0;

fn far_buffer() -> Arc<AudioBuffer> {
    Arc::new(AudioBuffer::from_pcm(vec![0.0; LEN], 1, 44_100))
}

/// 遠い位置から `BLOCKS` 回ミックスして、進んだフレーム数を返す。
fn advance_far(max_physical_voices: usize, looping: bool) -> f64 {
    let mut world = SourceWorld::with_capacity(1);
    let mut spatial = SpatialWorld::with_capacity(1);
    world.spawn(SourceComponent {
        sample_offset: FAR as f32,
        looping,
        ..SourceComponent::default()
    });
    spatial.push_defaults();
    let mut virtualizer = VoiceVirtualizer::with_capacity(1);
    let effect_world = EffectWorld::new();
    let mut effect_worlds = EffectWorlds::new();
    let mut bus = vec![0.0; MAX_MIX_BUFFER_SIZE];
    let buffers = [Some(far_buffer())];
    for block in 0..BLOCKS {
        SourceMixingSystem::update(
            &mut world,
            &mut spatial,
            &effect_world,
            &mut effect_worlds,
            &mut [0.0; FRAMES],
            &mut [0],
            &mut bus,
            MAX_MIX_BUFFER_SIZE,
            FRAMES * 2,
            2,
            48_000.0,
            (block * FRAMES) as u64,
            FRAMES as u64,
            &buffers,
            &[],
            max_physical_voices,
            &mut virtualizer,
        );
    }
    assert_eq!(world.is_virtual[0], max_physical_voices == 0);
    world.sample_offset[0] - FAR as f64
}

#[test]
fn far_positions_advance_at_the_right_rate() {
    let expected = ADVANCE * (FRAMES * BLOCKS) as f64;
    for max_physical_voices in [1, 0] {
        for looping in [false, true] {
            let advanced = advance_far(max_physical_voices, looping);
            assert!(
                (advanced - expected).abs() < 1e-3,
                "物理ボイス {max_physical_voices} / ループ {looping}: {advanced} (期待 {expected})"
            );
        }
    }
}

/// Send があるとき (モノラルの作業バッファを通る経路) も同じ。
#[test]
fn far_positions_advance_through_the_mono_path() {
    let buffer = far_buffer();
    let mut dest = vec![0.0; FRAMES * 2];
    let send = SendOutput {
        dest_ptr: dest.as_mut_ptr(),
        dest_len: dest.len(),
        gain: 1.0,
    };
    let end = mix_static(
        buffer.static_samples().unwrap(),
        1,
        LEN,
        FAR as f64,
        ADVANCE,
        false,
        1.0,
        1.0,
        &mut [0.0; FRAMES * 2],
        2,
        FRAMES,
        0,
        &[crate::effect::EffectId {
            index: 0,
            generation: 0,
        }; crate::effect::MAX_EFFECTS_PER_SOURCE],
        &mut [0.0; FRAMES],
        &EffectWorld::new(),
        &mut EffectWorlds::new(),
        &[send],
    );
    let expected = FAR as f64 + ADVANCE * FRAMES as f64;
    assert!((end - expected).abs() < 1e-3, "{end} (期待 {expected})");
}
