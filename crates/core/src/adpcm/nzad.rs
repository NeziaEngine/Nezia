//! 保存形式 `NZAD`。
//!
//! 32 B のヘッダに続けて、Base 全体 → Mid 全体 → High 全体の順に置く。上の層を省いたファイルは、
//! 末尾を切ってヘッダの層数を直すだけで作れる。

use super::*;

pub(crate) const MAGIC: &[u8; 4] = b"NZAD";
const VERSION: u16 = 1;
const HEADER: usize = 32;

/// ヘッダの内容。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NzadHeader {
    pub channels: u16,
    pub sample_rate: u32,
    pub layers: u16,
    pub frame_count: u64,
}

impl NzadHeader {
    /// ヘッダだけを読む。`NZAD` でなければ `None`。
    pub(crate) fn peek(bytes: &[u8]) -> Option<Result<Self, &'static str>> {
        bytes.starts_with(MAGIC).then(|| Self::parse(bytes))
    }

    fn parse(bytes: &[u8]) -> Result<Self, &'static str> {
        let header: &[u8; HEADER] = bytes.first_chunk().ok_or("NZAD: truncated header")?;
        let u16_at = |i: usize| u16::from_le_bytes([header[i], header[i + 1]]);
        if u16_at(4) != VERSION {
            return Err("NZAD: unsupported version");
        }
        let [_, _, _, _, _, _, _, _, r0, r1, r2, r3, ..] = *header;
        let mut frames = [0; 8];
        frames.copy_from_slice(&header[16..24]);
        let h = Self {
            channels: u16_at(6),
            sample_rate: u32::from_le_bytes([r0, r1, r2, r3]),
            layers: u16_at(12),
            frame_count: u64::from_le_bytes(frames),
        };
        if h.channels == 0 || h.channels > MAX_CHANNELS {
            return Err("NZAD: channels must be 1..=8");
        }
        if h.sample_rate == 0 {
            return Err("NZAD: sample rate must not be 0");
        }
        if !(1..=3).contains(&h.layers) {
            return Err("NZAD: layer count must be 1..=3");
        }
        Ok(h)
    }
}

impl AdpcmData {
    /// `NZAD` に書き出す。
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER + self.byte_size());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&self.channels.to_le_bytes());
        out.extend_from_slice(&self.sample_rate.to_le_bytes());
        out.extend_from_slice(&self.max_layer().count().to_le_bytes());
        out.extend_from_slice(&[0; 2]);
        out.extend_from_slice(&(self.frame_count as u64).to_le_bytes());
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(&self.base);
        for layer in [&self.mid, &self.high].into_iter().flatten() {
            out.extend_from_slice(layer);
        }
        out
    }

    /// `NZAD` を読む。`max_layer` より上の層は読み込まない。壊れた入力は `Err` にする。
    pub fn from_bytes(bytes: &[u8], max_layer: AdpcmLayer) -> Result<Self, &'static str> {
        let h = NzadHeader::peek(bytes).ok_or("NZAD: bad magic")??;
        let frame_count = usize::try_from(h.frame_count).map_err(|_| "NZAD: too many frames")?;
        let blocks = frame_count
            .div_ceil(BLOCK_FRAMES)
            .checked_mul(h.channels as usize)
            .ok_or("NZAD: too many frames")?;

        // 使わない層があっても、長さと中身は必ず検査する。
        let mut rest = &bytes[HEADER..];
        let mut take = |bytes_per_block: usize, present: bool| {
            if !present {
                return Ok(None);
            }
            let len = blocks
                .checked_mul(bytes_per_block)
                .ok_or("NZAD: too many frames")?;
            let (layer, tail) = rest.split_at_checked(len).ok_or("NZAD: truncated data")?;
            rest = tail;
            Ok::<_, &'static str>(Some(layer))
        };
        let base = take(BASE_BYTES, true)?.unwrap_or_default();
        let mid = take(MID_BYTES, h.layers >= 2)?;
        let high = take(HIGH_BYTES, h.layers >= 3)?;
        if !rest.is_empty() {
            return Err("NZAD: trailing data");
        }

        // Base の制御バイトは、どの値も正しい。
        let high_ok = high
            .unwrap_or_default()
            .as_chunks::<HIGH_BYTES>()
            .0
            .iter()
            .all(|b| b[..HIGH_CODES].iter().all(|&s| s <= SILENT));
        if !high_ok {
            return Err("NZAD: bad step index");
        }

        Ok(Self {
            channels: h.channels,
            sample_rate: h.sample_rate,
            frame_count,
            base: base.into(),
            mid: mid.filter(|_| max_layer >= AdpcmLayer::Mid).map(Into::into),
            high: high
                .filter(|_| max_layer >= AdpcmLayer::High)
                .map(Into::into),
        })
    }
}
