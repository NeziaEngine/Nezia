//! FFI 境界の lifecycle スモークテスト。
//!
//! `extern "C"` 関数を Rust 側から直接呼び、生成・破棄・基本制御が動くことを確認する。
//! オーディオデバイスがない CI 等では `nezia_engine_new` が NULL を返す可能性があるため、
//! その場合は早期 return する。

use nezia::NeziaEngineConfig;
use nezia::NeziaMemoryBudget;
use nezia::nezia_audio_encode_adpcm;
use nezia::nezia_audio_peek_metadata;
use nezia::nezia_buffer_load_from_memory;
use nezia::nezia_buffer_load_from_memory_ex;
use nezia::nezia_buffer_load_from_pcm;
use nezia::nezia_buffer_load_from_pcm_ex;
use nezia::nezia_buffer_reader_channels;
use nezia::nezia_buffer_reader_close;
use nezia::nezia_buffer_reader_open;
use nezia::nezia_buffer_reader_read;
use nezia::nezia_buffer_reader_sample_rate;
use nezia::nezia_buffer_reader_total_frames;
use nezia::nezia_buffer_unload;
use nezia::nezia_bus_create;
use nezia::nezia_bus_destroy;
use nezia::nezia_bus_set_gain;
use nezia::nezia_bytes_free;
use nezia::nezia_engine_config_default;
use nezia::nezia_engine_config_memory_budget;
use nezia::nezia_engine_free;
use nezia::nezia_engine_master_bus;
use nezia::nezia_engine_new;
use nezia::nezia_engine_poll_notifications;
use nezia::nezia_engine_set_volume;
use nezia::nezia_engine_stop_all;
use nezia::nezia_listener_set;
use nezia::nezia_load_options_default;
use nezia::{
    NEZIA_ADPCM_LAYER_BASE, NEZIA_ADPCM_LAYER_HIGH, NEZIA_BUFFER_STORAGE_PCM16, NeziaAudioMetadata,
    NeziaBytes, NeziaLoadOptions, NeziaResult, NeziaVec3,
};

/// モノラル 48 kHz、16bit の WAV。
fn wav(frames: usize) -> Vec<u8> {
    let bytes = frames as u32 * 2;
    let mut out = b"RIFF".to_vec();
    out.extend((36 + bytes).to_le_bytes());
    out.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    out.extend(48_000_u32.to_le_bytes());
    out.extend(96_000_u32.to_le_bytes());
    out.extend(b"\x02\0\x10\0data");
    out.extend(bytes.to_le_bytes());
    out.extend((0..frames).flat_map(|i| ((i % 90 * 200) as i16).to_le_bytes()));
    out
}

#[test]
fn lifecycle_smoke() {
    let engine = nezia_engine_new();
    if engine.is_null() {
        eprintln!("no audio device available; skipping smoke test");
        return;
    }

    unsafe {
        // master bus が有効ハンドルを返すこと
        let master = nezia_engine_master_bus(engine);
        assert_ne!(master.index, u32::MAX, "master bus must be valid");

        // 音量設定
        assert_eq!(nezia_engine_set_volume(engine, 0.5), NeziaResult::Ok);

        // バス作成・gain 設定・破棄
        let bus = nezia_bus_create(engine, 1.0);
        assert_ne!(bus.index, u32::MAX);
        assert_eq!(nezia_bus_set_gain(engine, bus, 0.8), NeziaResult::Ok);
        assert_eq!(nezia_bus_destroy(engine, bus), NeziaResult::Ok);

        // listener 設定
        assert_eq!(
            nezia_listener_set(
                engine,
                NeziaVec3 {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0
                },
                NeziaVec3 {
                    x: 0.0,
                    y: 0.0,
                    z: -1.0
                },
                NeziaVec3 {
                    x: 0.0,
                    y: 1.0,
                    z: 0.0
                },
            ),
            NeziaResult::Ok
        );

        // PCM 直アップロード（パターン入り 0.1 秒、stereo, 48kHz）
        let mut pcm: Vec<f32> = vec![0.0; 48_000 / 10 * 2];
        for (i, s) in pcm.iter_mut().enumerate() {
            *s = (i as f32) * 0.001;
        }
        let raw = NeziaLoadOptions {
            storage: NEZIA_BUFFER_STORAGE_PCM16,
            max_layer: NEZIA_ADPCM_LAYER_HIGH,
        };
        let pcm_id =
            nezia_buffer_load_from_pcm_ex(engine, pcm.as_ptr(), pcm.len(), 2, 48_000, &raw);
        assert_ne!(pcm_id.index, u32::MAX, "load_from_pcm must succeed");

        // BufferReader: 任意スレッドから PCM を取り出せること
        let reader = nezia_buffer_reader_open(engine, pcm_id);
        assert!(!reader.is_null());
        assert_eq!(nezia_buffer_reader_channels(reader), 2);
        assert_eq!(nezia_buffer_reader_sample_rate(reader), 48_000);
        assert_eq!(
            nezia_buffer_reader_total_frames(reader),
            (pcm.len() / 2) as u64
        );
        let mut dst = vec![0.0f32; 8];
        let read = nezia_buffer_reader_read(reader, 0, dst.as_mut_ptr(), dst.len());
        assert_eq!(read, 4); // 4 frames (8 samples / 2 channels)
        // i16 で保持する (0.001 刻みは 16bit 格子に乗らないので TPDF ディザ付き
        // 量子化)。誤差は 2 LSB 以内。
        let lsb2 = 2.0 / 32768.0;
        assert!(dst[0].abs() <= lsb2);
        assert!((dst[1] - 0.001).abs() <= lsb2);
        nezia_buffer_reader_close(reader);
        nezia_buffer_reader_close(std::ptr::null_mut()); // NULL 安全

        assert_eq!(nezia_buffer_unload(engine, pcm_id), NeziaResult::Ok);

        // 不正引数: channels=0
        let bad = nezia_buffer_load_from_pcm(engine, pcm.as_ptr(), pcm.len(), 0, 48_000);
        assert_eq!(bad.index, u32::MAX);

        // 未知の設定は失敗する。既定の設定は受け付ける。
        let mut options = NeziaLoadOptions {
            storage: 99,
            max_layer: 0,
        };
        let load = |o: &NeziaLoadOptions| {
            nezia_buffer_load_from_pcm_ex(engine, pcm.as_ptr(), pcm.len(), 2, 48_000, o)
        };
        assert_eq!(load(&options).index, u32::MAX);
        assert_eq!(nezia_load_options_default(&mut options), NeziaResult::Ok);
        assert_ne!(load(&options).index, u32::MAX);

        // 圧縮してからロードする。層を減らすと小さくなる。
        let wav = wav(6400);
        let encode = |bytes: &[u8], layer: u32| {
            let mut out = NeziaBytes {
                ptr: std::ptr::null_mut(),
                len: 0,
            };
            let r = nezia_audio_encode_adpcm(bytes.as_ptr(), bytes.len(), layer, &mut out);
            (r, out)
        };
        let (r, full) = encode(&wav, NEZIA_ADPCM_LAYER_HIGH);
        assert_eq!((r, full.len), (NeziaResult::Ok, 32 + 100 * 60));
        let id = nezia_buffer_load_from_memory_ex(engine, full.ptr, full.len, std::ptr::null());
        assert_ne!(id.index, u32::MAX);
        let (r, base) = encode(
            std::slice::from_raw_parts(full.ptr, full.len),
            NEZIA_ADPCM_LAYER_BASE,
        );
        assert_eq!((r, base.len), (NeziaResult::Ok, 32 + 100 * 32));
        nezia_bytes_free(full);
        nezia_bytes_free(base);
        assert_eq!(encode(&wav, 3).0, NeziaResult::InvalidArgument);
        assert_eq!(encode(&[0; 32], 0).0, NeziaResult::DecodeError);

        // load_from_memory: 不正バイト列はデコード失敗 → INVALID
        let garbage = [0u8; 32];
        let bad_mem = nezia_buffer_load_from_memory(engine, garbage.as_ptr(), garbage.len());
        assert_eq!(bad_mem.index, u32::MAX);

        // peek_metadata: 不正バイト列は DecodeError
        let mut meta = NeziaAudioMetadata {
            sample_rate: 0,
            channels: 0,
            _pad: 0,
            total_frames: 0,
        };
        let res = nezia_audio_peek_metadata(garbage.as_ptr(), garbage.len(), &mut meta);
        assert_eq!(res, NeziaResult::DecodeError);
        // NULL out_metadata
        let res2 = nezia_audio_peek_metadata(garbage.as_ptr(), garbage.len(), std::ptr::null_mut());
        assert_eq!(res2, NeziaResult::NullPointer);

        // poll は空でも OK
        assert!(nezia_engine_poll_notifications(engine, std::ptr::null_mut(), 0) >= 0);

        // stop_all
        assert_eq!(nezia_engine_stop_all(engine), NeziaResult::Ok);

        // NULL ハンドルは NullPointer
        assert_eq!(
            nezia_engine_set_volume(std::ptr::null_mut(), 0.5),
            NeziaResult::NullPointer
        );

        nezia_engine_free(engine);
        // double-free 防止: NULL 渡しは無視されるべき
        nezia_engine_free(std::ptr::null_mut());
    }
}

/// デバイス無しで、設定からメモリ予算を求められる。
#[test]
fn memory_budget_from_config() {
    // SAFETY: どのポインタもこの関数のローカル変数を指す。
    unsafe {
        let mut cfg = std::mem::MaybeUninit::<NeziaEngineConfig>::uninit();
        assert_eq!(
            nezia_engine_config_default(cfg.as_mut_ptr()),
            NeziaResult::Ok
        );
        let mut cfg = cfg.assume_init();
        let mut out = NeziaMemoryBudget {
            fixed_bytes: 0,
            capture_bytes: 0,
            profiler_bytes: 0,
            game_param_bytes: 0,
        };
        let r = nezia_engine_config_memory_budget(&cfg, 48_000, 2, &mut out);
        assert_eq!(r, NeziaResult::Ok);
        let default_bytes = out.fixed_bytes;
        // ゲームパラメータは別枠。使わない設定なら 0 になる。
        assert_eq!((cfg.max_game_params, cfg.max_param_overrides), (128, 512));
        assert!(out.game_param_bytes > 0);
        cfg.max_game_params = 0;
        let r = nezia_engine_config_memory_budget(&cfg, 48_000, 2, &mut out);
        assert_eq!((r, out.game_param_bytes), (NeziaResult::Ok, 0));
        assert_eq!(out.fixed_bytes, default_bytes);
        cfg.max_buses = 8;
        let r = nezia_engine_config_memory_budget(&cfg, 48_000, 2, &mut out);
        assert_eq!(r, NeziaResult::Ok);
        assert!(out.fixed_bytes < default_bytes);
        cfg.max_buses = 65;
        let r = nezia_engine_config_memory_budget(&cfg, 48_000, 2, &mut out);
        assert_eq!(r, NeziaResult::InvalidArgument);
    }
}
