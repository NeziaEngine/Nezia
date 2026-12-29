//! 層つき ADPCM の品質とエンコード速度を測る。
//!
//! ```bash
//! cargo run --release -p nezia --example adpcm_eval -- a.wav b.mp3
//! ```
//!
//! `--out <dir>` を付けると、元の i16 と各層の復元結果を WAV に書き出す (聴き比べ用)。
//!
//! SNR のほかに、20 ms ごとの SNR の下位 5% (`p5`) を出す。静かな部分や立ち上がりの劣化は、
//! 全体の SNR では大きな音に隠れる。

use std::path::{Path, PathBuf};
use std::time::Instant;

use nezia::{AdpcmData, AdpcmLayer, BufferStorage, LoadOptions, load_with};

const LAYERS: [AdpcmLayer; 3] = [AdpcmLayer::Base, AdpcmLayer::Mid, AdpcmLayer::High];

fn snr(x: &[i16], y: &[i16]) -> f64 {
    let energy = |f: &dyn Fn(usize) -> f64| (0..x.len()).map(|i| f(i).powi(2)).sum::<f64>();
    let signal = energy(&|i| x[i] as f64);
    let noise = energy(&|i| x[i] as f64 - y[i] as f64);
    10.0 * (signal / noise.max(1e-9)).log10()
}

fn write_wav(path: &Path, samples: &[i16], channels: u16, rate: u32) -> std::io::Result<()> {
    let bytes = samples.len() as u32 * 2;
    let mut out = Vec::with_capacity(44 + bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + bytes).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * channels as u32 * 2).to_le_bytes());
    out.extend_from_slice(&(channels * 2).to_le_bytes());
    out.extend_from_slice(&16_u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&bytes.to_le_bytes());
    out.extend(samples.iter().flat_map(|v| v.to_le_bytes()));
    std::fs::write(path, out)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("| 素材 | 秒 | エンコード (20 秒ステレオ換算) | Base | +Mid | +High |");
    println!("|---|---|---|---|---|---|");
    let mut args = std::env::args().skip(1).peekable();
    let out_dir = args
        .next_if(|a| a == "--out")
        .and_then(|_| args.next())
        .map(PathBuf::from);
    for path in args {
        let buffer = load_with(
            &path,
            LoadOptions {
                storage: BufferStorage::Pcm16,
                ..LoadOptions::default()
            },
        )?;
        let x = buffer.samples().ok_or("streaming buffer")?;
        let (channels, rate) = (buffer.channels, buffer.sample_rate);

        let encode = || AdpcmData::encode(x, channels, rate, AdpcmLayer::High);
        let mut data = encode()?;
        let mut best = f64::MAX;
        for _ in 0..3 {
            let start = Instant::now();
            data = encode()?;
            best = best.min(start.elapsed().as_secs_f64());
        }
        let per_20s = best / x.len() as f64 * (44_100 * 2 * 20) as f64;

        let window = rate as usize / 50 * channels as usize;
        let cells = LAYERS.map(|layer| {
            let y = data.decode(layer);
            let mut parts: Vec<f64> = x
                .chunks_exact(window)
                .zip(y.chunks_exact(window))
                // 無音に近い区間 (約 -70 dBFS 未満) は SNR に意味がないので除く。
                .filter(|(x, _)| x.iter().any(|v| v.unsigned_abs() > 10))
                .map(|(x, y)| snr(x, y))
                .collect();
            parts.sort_by(f64::total_cmp);
            let p5 = parts.get(parts.len() / 20).copied().unwrap_or(f64::NAN);
            format!("{:.1} ({p5:.1})", snr(x, &y))
        });
        let name = path.rsplit('/').next().unwrap_or(&path);
        if let Some(dir) = &out_dir {
            let stem = Path::new(name).file_stem().unwrap_or_default();
            let stem = stem.to_string_lossy();
            write_wav(&dir.join(format!("{stem}.pcm16.wav")), x, channels, rate)?;
            for (layer, tag) in LAYERS.into_iter().zip(["base", "mid", "high"]) {
                let y = data.decode(layer);
                write_wav(&dir.join(format!("{stem}.{tag}.wav")), &y, channels, rate)?;
            }
        }
        let secs = buffer.frame_count() as f64 / rate as f64;
        println!(
            "| {name} | {secs:.1} | {:.0} ms | {} | {} | {} |",
            per_20s * 1000.0,
            cells[0],
            cells[1],
            cells[2]
        );
    }
    Ok(())
}
