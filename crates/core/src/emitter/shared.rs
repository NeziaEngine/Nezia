//! メインスレッドとサウンドスレッドで共有するエミッターの状態。
//!
//! 位置・速度・向き・gain・pitch は **1 面の atomic SoA** で持つ (triple buffer の 3 面より
//! メモリが 1/3)。メインスレッドは relaxed store でそのまま書き、サウンドスレッドは
//! コールバックごとに鳴っているエミッターぶんを relaxed load で密配列へ写してから SIMD で
//! 計算する。relaxed の atomic load / store は x86 / ARM64 で通常の命令と同じになる。
//!
//! x / y / z は別々の atomic なので、1 回のコールバックの中で一部だけ新しい値を読むことが
//! ある (tearing)。誤差は 1 フレームの移動量の一部が数 ms 混ざる程度で、音響的に検知できない
//! (`docs/design/core/threading.md`「直接経路」)。

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// フィールドの並び (1 スロット 11 値の位置)。Y / Z は X からのオフセットで使うため
/// 直接は構築しない。
#[derive(Clone, Copy)]
#[repr(usize)]
#[allow(dead_code)]
pub(crate) enum Field {
    PosX = 0,
    PosY,
    PosZ,
    VelX,
    VelY,
    VelZ,
    FwdX,
    FwdY,
    FwdZ,
    Gain,
    Pitch,
}

pub(crate) const FIELDS: usize = 11;

/// 共有の姿勢。**スロットごとに 11 値を連続して置く** (AoS、44 B ≒ キャッシュライン 1 本)。
/// サウンドスレッドは「書き換わったエミッター」だけを取り込むので、1 エミッターの読み込みが
/// 1 ライン内で完結する並びにしている。
///
/// 書き換えたスロットは `dirty` ビットで知らせる。サウンドスレッドは `swap(0)` で取り出し、
/// 鳴っているものだけ密配列へ写す (動いていないエミッターは読まない)。
pub(crate) struct EmitterShared {
    data: Box<[[AtomicU32; FIELDS]]>,
    dirty: Box<[AtomicU64]>,
}

impl EmitterShared {
    pub(crate) fn new(max_emitters: usize) -> Self {
        let s = Self {
            data: (0..max_emitters)
                .map(|_| std::array::from_fn(|_| AtomicU32::new(0)))
                .collect(),
            dirty: (0..max_emitters.div_ceil(64).max(1))
                .map(|_| AtomicU64::new(0))
                .collect(),
        };
        for slot in 0..max_emitters {
            s.reset(slot as u32);
        }
        s
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        self.data.len() * FIELDS * std::mem::size_of::<AtomicU32>()
            + self.dirty.len() * std::mem::size_of::<AtomicU64>()
    }

    /// スロットを既定値 (原点・静止・+Z 向き・gain 1・pitch 1) に戻す。新規確保時に呼ぶ。
    pub(crate) fn reset(&self, slot: u32) {
        self.set_transform(slot, [0.0; 3], [0.0; 3], [0.0, 0.0, 1.0]);
        self.set(slot, Field::Gain, 1.0);
        self.set(slot, Field::Pitch, 1.0);
    }

    #[inline]
    fn store(&self, slot: u32, first: usize, v: &[f32]) -> bool {
        let Some(row) = self.data.get(slot as usize) else {
            return false;
        };
        for (a, &x) in row[first..first + v.len()].iter().zip(v) {
            a.store(x.to_bits(), Ordering::Relaxed);
        }
        true
    }

    #[inline]
    fn mark_dirty(&self, slot: u32) {
        let i = slot as usize;
        if let Some(w) = self.dirty.get(i / 64) {
            // 値を書いた後に立てる (Release)。サウンドは取り出し (Acquire) 後に値を読む。
            w.fetch_or(1u64 << (i % 64), Ordering::Release);
        }
    }

    #[inline]
    pub(crate) fn set(&self, slot: u32, field: Field, v: f32) {
        if self.store(slot, field as usize, &[v]) {
            self.mark_dirty(slot);
        }
    }

    /// `first` から始まる 3 値 (x, y, z) に書く。
    #[inline]
    pub(crate) fn set_vec(&self, slot: u32, first: Field, v: [f32; 3]) {
        if self.store(slot, first as usize, &v) {
            self.mark_dirty(slot);
        }
    }

    /// 位置・速度・向きをまとめて書く (dirty は 1 回だけ立てる)。
    #[inline]
    pub(crate) fn set_transform(&self, slot: u32, p: [f32; 3], v: [f32; 3], f: [f32; 3]) {
        let vals = [p[0], p[1], p[2], v[0], v[1], v[2], f[0], f[1], f[2]];
        if self.store(slot, Field::PosX as usize, &vals) {
            self.mark_dirty(slot);
        }
    }

    /// 位置・速度・向きをまとめて書く一括版。dirty ビットは 64 スロットの語ごとにまとめて
    /// 立てる (連続したスロットが並んでいれば `fetch_or` は語ごとに 1 回)。
    pub(crate) fn set_transforms<'a>(
        &self,
        items: impl Iterator<Item = (u32, [f32; 3], [f32; 3], [f32; 3])> + 'a,
    ) {
        let mut word = 0usize;
        let mut mask = 0u64;
        for (slot, p, v, f) in items {
            let vals = [p[0], p[1], p[2], v[0], v[1], v[2], f[0], f[1], f[2]];
            if !self.store(slot, Field::PosX as usize, &vals) {
                continue;
            }
            let i = slot as usize;
            if i / 64 != word || mask == 0 {
                if mask != 0 {
                    self.dirty[word].fetch_or(mask, Ordering::Release);
                }
                word = i / 64;
                mask = 0;
            }
            mask |= 1u64 << (i % 64);
        }
        if mask != 0 {
            self.dirty[word].fetch_or(mask, Ordering::Release);
        }
    }

    /// スロットの 11 値をまとめて読む (サウンドスレッドの取り込み用)。範囲外は `None`。
    #[inline]
    pub(crate) fn load_row(&self, slot: u32) -> Option<[f32; FIELDS]> {
        let row = self.data.get(slot as usize)?;
        Some(std::array::from_fn(|k| {
            f32::from_bits(row[k].load(Ordering::Relaxed))
        }))
    }

    /// 書き換わったスロットを取り出して `f(slot)` を呼ぶ (サウンドスレッド)。
    #[inline]
    pub(crate) fn drain_dirty(&self, mut f: impl FnMut(u32)) {
        for (w, word) in self.dirty.iter().enumerate() {
            let mut m = word.swap(0, Ordering::Acquire);
            while m != 0 {
                let b = m.trailing_zeros();
                m &= m - 1;
                f((w * 64) as u32 + b);
            }
        }
    }

    /// エミッターの位置 (プロファイラ表示用)。
    pub(crate) fn position(&self, slot: u32) -> [f32; 3] {
        self.get_vec(slot, Field::PosX)
    }

    #[inline]
    pub(crate) fn get_vec(&self, slot: u32, first: Field) -> [f32; 3] {
        let f = first as usize;
        self.data.get(slot as usize).map_or([0.0; 3], |r| {
            std::array::from_fn(|k| f32::from_bits(r[f + k].load(Ordering::Relaxed)))
        })
    }
}

/// エミッター解放の通知 (サウンドスレッドが立て、メインスレッドが取り出す)。
///
/// destroy されたエミッターのボイスがすべて終わった時点でビットが立つ。メインスレッドは
/// それを見てスロットを再利用キューに戻す。
pub(crate) struct EmitterReleaseState {
    bits: Box<[AtomicU64]>,
}

impl EmitterReleaseState {
    pub(crate) fn new(max_emitters: usize) -> Self {
        Self {
            bits: (0..max_emitters.div_ceil(64).max(1))
                .map(|_| AtomicU64::new(0))
                .collect(),
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        self.bits.len() * std::mem::size_of::<AtomicU64>()
    }

    #[inline]
    pub(crate) fn mark(&self, slot: u32) {
        let i = slot as usize;
        if let Some(w) = self.bits.get(i / 64) {
            w.fetch_or(1u64 << (i % 64), Ordering::Release);
        }
    }

    pub(crate) fn drain(&self, mut f: impl FnMut(u32)) {
        for (w, word) in self.bits.iter().enumerate() {
            let mut m = word.swap(0, Ordering::Acquire);
            while m != 0 {
                let b = m.trailing_zeros();
                m &= m - 1;
                f((w * 64) as u32 + b);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_roundtrip() {
        let s = EmitterShared::new(4);
        assert_eq!(s.get_vec(2, Field::FwdX), [0.0, 0.0, 1.0]);
        assert_eq!(s.load_row(2).unwrap()[Field::Gain as usize], 1.0);
        s.set_vec(2, Field::PosX, [1.0, -2.0, 3.5]);
        assert_eq!(s.get_vec(2, Field::PosX), [1.0, -2.0, 3.5]);
        s.reset(2);
        assert_eq!(s.get_vec(2, Field::PosX), [0.0; 3]);
        // 範囲外は無視・0 を返す。
        s.set(99, Field::Gain, 5.0);
        assert!(s.load_row(99).is_none());
    }

    #[test]
    fn writes_mark_dirty_once_per_drain() {
        let s = EmitterShared::new(130);
        s.drain_dirty(|_| {}); // new() の reset ぶんを捨てる
        s.set_transform(129, [1.0; 3], [0.0; 3], [0.0, 0.0, 1.0]);
        s.set(3, Field::Gain, 0.5);
        s.set(3, Field::Pitch, 2.0);
        let mut got = Vec::new();
        s.drain_dirty(|slot| got.push(slot));
        assert_eq!(got, vec![3, 129]);
        got.clear();
        s.drain_dirty(|slot| got.push(slot));
        assert!(got.is_empty());
        assert_eq!(s.load_row(3).unwrap()[Field::Pitch as usize], 2.0);
    }

    #[test]
    fn release_bits_drain_once() {
        let r = EmitterReleaseState::new(130);
        r.mark(129);
        r.mark(1);
        let mut got = Vec::new();
        r.drain(|s| got.push(s));
        assert_eq!(got, vec![1, 129]);
        got.clear();
        r.drain(|s| got.push(s));
        assert!(got.is_empty());
    }
}
