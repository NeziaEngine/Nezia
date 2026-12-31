//! 非同期ロードの FFI。音声デバイスが無い環境では early return で skip する。

use std::time::{Duration, Instant};

use nezia::*;

fn poll(engine: *mut NeziaEngine) -> Vec<NeziaNotification> {
    let mut out = [NeziaNotification::default(); 8];
    let n = unsafe { nezia_engine_poll_notifications(engine, out.as_mut_ptr(), 8) };
    out[..n as usize].to_vec()
}

#[test]
fn results_survive_a_poll_without_a_buffer() {
    let engine = nezia_engine_new();
    if engine.is_null() {
        return;
    }
    let samples = vec![0.1_f32; 4_800];
    let start = |len| unsafe {
        let options = std::ptr::null();
        nezia_buffer_load_from_pcm_async(engine, samples.as_ptr(), len, 1, 48_000, options)
    };
    let load = start(samples.len());
    assert_ne!(load, 0);
    assert_eq!(start(0), 0);

    let mut waited = NeziaNotification::default();
    unsafe {
        assert_eq!(nezia_load_wait(engine, load, &mut waited), NeziaResult::Ok);
        // 受け取らない poll でも、ロードの結果は捨てない。
        nezia_engine_poll_notifications(engine, std::ptr::null_mut(), 0);
        let mut again = NeziaNotification::default();
        assert_eq!(nezia_load_wait(engine, load, &mut again), NeziaResult::Ok);
        assert_eq!(again, waited);
    }
    assert_eq!(waited.kind, NEZIA_NOTIFICATION_BUFFER_LOADED);
    assert_eq!(waited.c, load);
    assert_eq!(poll(engine), [waited]);

    unsafe {
        let r = nezia_load_wait(engine, load, &mut waited);
        assert_eq!(r, NeziaResult::InvalidHandle);
        assert_eq!(nezia_load_cancel(engine, load), NeziaResult::InvalidHandle);
        let buffer = NeziaBufferId {
            index: waited.a,
            generation: waited.b,
        };
        assert_eq!(nezia_buffer_unload(engine, buffer), NeziaResult::Ok);
    }

    // 読めないファイル。
    let path = "/no/such/file.wav";
    let load =
        unsafe { nezia_buffer_load_async(engine, path.as_ptr(), path.len(), std::ptr::null()) };
    let begin = Instant::now();
    let failed = loop {
        if let Some(n) = poll(engine).pop() {
            break n;
        }
        assert!(begin.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(2));
    };
    assert_eq!(failed.kind, NEZIA_NOTIFICATION_LOAD_FAILED);
    assert_eq!((failed.c, failed.reason), (load, 0));
    unsafe { nezia_engine_free(engine) };
}
