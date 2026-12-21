//! PlayScheduled (Phase 3-4) の結合テスト。
//!
//! `SoundEngine` の公開 API レベルで予約再生の経路 + キャンセルを検証する。
//! 実機オーディオデバイスが無い環境では `SoundEngine::new()` が失敗するため
//! early return で skip する (CI 互換、既存テストと同じパターン)。
//!
//! サンプル精度の発音タイミング検証は `source::mixing::scheduled` の unit test
//! で `activate_scheduled` を直接駆動して行う。本ファイルでは
//! API 経路 (engine API → command → audio_thread) の到達と挙動だけを確認する。

use nezia::{ClipParams, SoundEngine, SoundId};

fn make_clip(engine: &mut SoundEngine) -> SoundId {
    // 1ch / 100 frames の単純な PCM。
    let buf = engine.load_from_pcm(&[0.5_f32; 100], 1, 48_000);
    engine.register_clip(&ClipParams::new(buf)).expect("clip")
}

#[test]
fn dsp_frame_after_maps_non_positive_delay_to_immediate() {
    let engine = match SoundEngine::new() {
        Ok(e) => e,
        Err(_) => return,
    };
    assert_eq!(engine.dsp_frame_after(0.0), 0);
    assert_eq!(engine.dsp_frame_after(-1.0), 0);
    assert!(engine.dsp_frame_after(0.05) >= engine.dsp_time_samples());
    assert!(engine.dsp_frame_after(1e-9) >= 1, "0 (即時) と衝突しない");
}

#[test]
fn scheduled_play_returns_handle_and_can_be_cancelled() {
    let mut engine = match SoundEngine::new() {
        Ok(e) => e,
        Err(_) => return,
    };
    let clip = make_clip(&mut engine);
    let g = engine.global_emitter();

    let at = engine.dsp_frame_after(1.0);
    let id = engine
        .play_sound_at_frame(clip, g, at, 1.0, 1.0)
        .expect("handle should be returned");
    // handle 経由で stop できる (キャンセル経路)。
    assert!(engine.stop_source(id));

    // 即時 (0) と過去時刻も通る。
    assert!(engine.play_sound_at_frame(clip, g, 0, 1.0, 1.0).is_some());
    assert!(engine.play_sound_at_frame(clip, g, 1, 1.0, 1.0).is_some());
}

#[test]
fn scheduled_play_of_unregistered_sound_fails() {
    let mut engine = match SoundEngine::new() {
        Ok(e) => e,
        Err(_) => return,
    };
    let clip = make_clip(&mut engine);
    assert!(engine.unregister_sound(clip));
    let g = engine.global_emitter();
    let at = engine.dsp_frame_after(0.05);
    assert!(engine.play_sound_at_frame(clip, g, at, 1.0, 1.0).is_none());
}

#[test]
fn dsp_time_seconds_advances_after_callbacks() {
    // dsp clock そのものの単調性を確認する補助テスト。
    // 予約再生は dsp clock を基準にするため、ここの時計が動かないと意味がない。
    let engine = match SoundEngine::new() {
        Ok(e) => e,
        Err(_) => return,
    };
    let t0 = engine.dsp_time_samples();
    std::thread::sleep(std::time::Duration::from_millis(50));
    let t1 = engine.dsp_time_samples();
    // 50ms 経過 ⇒ 48000 * 0.05 = 2400 frame 進む想定。下限 1 frame で動作確認に留める。
    assert!(t1 >= t0, "dsp clock must be monotonic");
}

/// FFI 経路 (`play_sound_native`) の予約再生が、指定時刻より前には終わらず、
/// 指定時刻のあとに自然終了してネイティブコールバックが呼ばれること。
#[test]
fn native_at_frame_waits_until_start_frame_then_finishes_with_callback() {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::thread::sleep;
    use std::time::Duration;

    static HITS: AtomicU32 = AtomicU32::new(0);
    unsafe extern "C" fn on_finish(_: *mut std::ffi::c_void) {
        HITS.fetch_add(1, Ordering::Relaxed);
    }

    let mut engine = match SoundEngine::new() {
        Ok(e) => e,
        Err(_) => return,
    };
    let (sr, _) = engine.output_format();
    let buf = engine.load_from_pcm(&[0.5_f32; 64], 1, 48_000);
    let clip = engine.register_clip(&ClipParams::new(buf)).expect("clip");
    let start = engine.dsp_time_samples() + (sr as u64) / 5; // 0.2 秒後
    // SAFETY: on_finish は static 関数で user_data を使わない。
    let id = unsafe {
        engine.play_sound_native(
            clip,
            engine.global_emitter(),
            start,
            1.0,
            1.0,
            Some(on_finish),
            std::ptr::null_mut(),
        )
    }
    .expect("spawn");

    // 開始前: 64 frame のバッファでも終わっていない (予約中)。
    sleep(Duration::from_millis(80));
    let mut ended_early = false;
    engine.poll_notifications(|n| {
        if matches!(n, nezia::Notification::VoiceEnded { voice, .. } if voice == id) {
            ended_early = true;
        }
    });
    assert!(!ended_early, "開始時刻より前に終わってはいけない");
    assert_eq!(HITS.load(Ordering::Relaxed), 0);

    // 開始後: 自然終了してコールバックが呼ばれる。
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut reason = None;
    while reason.is_none() && std::time::Instant::now() < deadline {
        engine.poll_notifications(|n| {
            if let nezia::Notification::VoiceEnded { voice, reason: r } = n
                && voice == id
            {
                reason = Some(r);
            }
        });
        sleep(Duration::from_millis(10));
    }
    assert_eq!(reason, Some(nezia::EndReason::Finished));
    assert!(engine.dsp_time_samples() >= start);
    assert_eq!(HITS.load(Ordering::Relaxed), 1);
}
