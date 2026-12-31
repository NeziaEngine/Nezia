//! サウンドスレッド側のエミッター: 鳴っているエミッターのスパースセットと、
//! 空間計算 pass 1 (`EmitterSpatialSystem`)。

use wide::{CmpLt, f32x4};

use super::GLOBAL_EMITTER_SLOT;
use super::shared::{EmitterReleaseState, EmitterShared, FIELDS};
use crate::spatial::ListenerState;

const NONE: u32 = u32::MAX;

/// 鳴っている (ボイスを 1 本以上持つ) エミッターだけのスパースセット。
///
/// 最初のボイスが生まれた時点で加わり、最後のボイスが消えた時点で抜ける。シーンに置いて
/// あるだけのエミッターは、pass 1 の計算もメモリの読み書きも発生しない。
/// 全バッファは初期化時に `max_emitters` ぶん確保し、以降は確保しない。
pub(crate) struct EmitterWorld {
    /// スロット → 密配列の位置 (`NONE` = 鳴っていない)。
    slot_to_dense: Box<[u32]>,
    /// 密配列 → スロット。
    dense_slots: Vec<u32>,
    /// 密配列ごとの生きているボイス数。
    voice_count: Vec<u32>,
    /// destroy 済みで、ボイスが尽きたら解放を通知するスロット。
    release_pending: Box<[bool]>,
    /// 共有状態の写し (密配列順の SoA、列はフィールド順)。書き換わったエミッターだけを
    /// コールバックごとに取り込み、値は次のコールバックまで保持する。長さは 4 の倍数に
    /// 切り上げて確保し、SIMD の 4 レーン読み込みが範囲外にならないようにする。
    scratch: [Vec<f32>; FIELDS],
}

impl EmitterWorld {
    pub(crate) fn new(max_emitters: usize) -> Self {
        Self {
            slot_to_dense: vec![NONE; max_emitters].into_boxed_slice(),
            dense_slots: Vec::with_capacity(max_emitters),
            voice_count: Vec::with_capacity(max_emitters),
            release_pending: vec![false; max_emitters].into_boxed_slice(),
            scratch: std::array::from_fn(|_| vec![0.0; max_emitters.next_multiple_of(4)]),
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        use crate::memory::{boxed_slice_bytes, vec_cap_bytes};
        boxed_slice_bytes(&self.slot_to_dense)
            + vec_cap_bytes(&self.dense_slots)
            + vec_cap_bytes(&self.voice_count)
            + boxed_slice_bytes(&self.release_pending)
            + self.scratch.iter().map(vec_cap_bytes).sum::<usize>()
    }

    /// ボイスが 1 本増えた。0 → 1 ならスパースセットに加え、共有状態をすべて写す
    /// (鳴っていない間の書き換えは取り込んでいないため)。
    pub(crate) fn add_voice(&mut self, slot: u32, shared: &EmitterShared) {
        let Some(d) = self.slot_to_dense.get(slot as usize).copied() else {
            return;
        };
        if d == NONE {
            let d = self.dense_slots.len();
            self.slot_to_dense[slot as usize] = d as u32;
            self.dense_slots.push(slot);
            self.voice_count.push(1);
            if let Some(row) = shared.load_row(slot) {
                for (col, v) in self.scratch.iter_mut().zip(row) {
                    col[d] = v;
                }
            }
        } else {
            self.voice_count[d as usize] += 1;
        }
    }

    /// ボイスが 1 本減った。0 になったらスパースセットから外し、destroy 済みなら解放を通知する。
    pub(crate) fn remove_voice(&mut self, slot: u32, release: &EmitterReleaseState) {
        let Some(d) = self.slot_to_dense.get(slot as usize).copied() else {
            return;
        };
        if d == NONE {
            return;
        }
        let d = d as usize;
        self.voice_count[d] -= 1;
        if self.voice_count[d] > 0 {
            return;
        }
        let last = self.dense_slots.len() - 1;
        let moved = self.dense_slots[last];
        self.dense_slots.swap_remove(d);
        self.voice_count.swap_remove(d);
        if d != last {
            self.slot_to_dense[moved as usize] = d as u32;
            for col in self.scratch.iter_mut() {
                col[d] = col[last];
            }
        }
        self.slot_to_dense[slot as usize] = NONE;
        if self.release_pending[slot as usize] {
            self.release_pending[slot as usize] = false;
            release.mark(slot);
        }
    }

    /// ボイスを持っているか。
    #[inline]
    pub(crate) fn is_sounding(&self, slot: u32) -> bool {
        self.slot_to_dense
            .get(slot as usize)
            .is_some_and(|&d| d != NONE)
    }

    /// destroy の受理。ボイスが無ければ即解放を通知し、あればボイスが尽きた時点で通知する。
    pub(crate) fn release(&mut self, slot: u32, release: &EmitterReleaseState) {
        if slot == GLOBAL_EMITTER_SLOT || slot as usize >= self.slot_to_dense.len() {
            return;
        }
        if self.slot_to_dense[slot as usize] == NONE {
            release.mark(slot);
        } else {
            self.release_pending[slot as usize] = true;
        }
    }

    /// 書き換わったエミッターのうち、鳴っているものだけを写しに取り込む。
    /// 動いていないエミッターは読まないので、コストは書き換えの数に比例する。
    pub(crate) fn ingest(&mut self, shared: &EmitterShared) {
        let Self {
            slot_to_dense,
            scratch,
            ..
        } = self;
        shared.drain_dirty(|slot| {
            let d = slot_to_dense[slot as usize];
            if d == NONE {
                return;
            }
            if let Some(row) = shared.load_row(slot) {
                for (col, v) in scratch.iter_mut().zip(row) {
                    col[d as usize] = v;
                }
            }
        });
    }

    /// `stop_all` で全ボイスが消えるときに呼ぶ。全エミッターを空にし、解放待ちを通知する。
    pub(crate) fn clear_all_voices(&mut self, release: &EmitterReleaseState) {
        for &slot in &self.dense_slots {
            self.slot_to_dense[slot as usize] = NONE;
            if self.release_pending[slot as usize] {
                self.release_pending[slot as usize] = false;
                release.mark(slot);
            }
        }
        self.dense_slots.clear();
        self.voice_count.clear();
    }
}

/// pass 1 の結果。**スロット番号で引く** (エミッターの密配列が並び替わっても、
/// ボイス側の `emitter_slot` を張り直さずに済む)。
pub(crate) struct EmitterResults {
    /// 距離減衰用の距離 (フォーカス補正込みの仮想リスナー位置から)。
    pub(crate) dist: Box<[f32]>,
    /// パン用のリスナー空間での方向成分 (右 / 前)。
    pub(crate) local_x: Box<[f32]>,
    pub(crate) local_z: Box<[f32]>,
    /// ドップラー用: リスナーが音源へ向かう速度 / 音源がリスナーへ向かう速度 (正で接近)。
    pub(crate) v_listener: Box<[f32]>,
    pub(crate) v_source: Box<[f32]>,
    /// サウンドコーン用: 向きとリスナー方向のなす角の cos (距離 ≈ 0 は 1 = 内側)。
    pub(crate) cos_facing: Box<[f32]>,
    /// エミッター単位の gain / pitch (pass 2 でボイスに掛ける)。
    pub(crate) gain: Box<[f32]>,
    pub(crate) pitch: Box<[f32]>,
}

impl EmitterResults {
    pub(crate) fn new(max_emitters: usize) -> Self {
        let col = |v: f32| vec![v; max_emitters].into_boxed_slice();
        Self {
            dist: col(0.0),
            local_x: col(0.0),
            local_z: col(0.0),
            v_listener: col(0.0),
            v_source: col(0.0),
            cos_facing: col(1.0),
            gain: col(1.0),
            pitch: col(1.0),
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        8 * self.dist.len() * std::mem::size_of::<f32>()
    }
}

/// 空間計算 pass 1: 鳴っているエミッターの幾何計算をエミッター単位で 1 回だけ行う。
pub(crate) struct EmitterSpatialSystem;

impl EmitterSpatialSystem {
    /// 共有 SoA を密配列へ写し、4 本ずつ SIMD で計算して `results` (スロット添字) に書く。
    pub(crate) fn update(
        world: &mut EmitterWorld,
        shared: &EmitterShared,
        listener: &ListenerState,
        results: &mut EmitterResults,
    ) {
        let n = world.dense_slots.len();
        if n == 0 {
            return;
        }

        // 1. 書き換わったエミッターだけを共有状態から写しへ取り込む。
        world.ingest(shared);

        // 2. リスナー側の値はフレーム頭で 1 回だけ取り出す (ホットループ内で lerp しない)。
        let vd = listener.virtual_position_for_distance();
        let vp = listener.virtual_position_for_direction();
        let lp = listener.position;
        let lv = listener.velocity;
        let r = listener.right;
        let fw = listener.forward;
        let s = |v: f32| f32x4::splat(v);
        let eps = s(1e-4);
        let zero = s(0.0);
        let one = s(1.0);

        let [px, py, pz, vx, vy, vz, fx, fy, fz, gain, pitch] = &world.scratch;
        let lanes = n.next_multiple_of(4);
        let mut i = 0;
        while i < lanes {
            // 端数レーンは前回の値などが入っているが、結果は書き出さない (d < n のみ)。
            let take = |a: &[f32]| f32x4::from([a[i], a[i + 1], a[i + 2], a[i + 3]]);
            let (x, y, z) = (take(px), take(py), take(pz));

            // 距離 (距離減衰用、フォーカス補正込み)。
            let (dx, dy, dz) = (x - s(vd[0]), y - s(vd[1]), z - s(vd[2]));
            let dist = (dx * dx + dy * dy + dz * dz).sqrt();

            // パン用のリスナー空間成分。
            let (qx, qy, qz) = (x - s(vp[0]), y - s(vp[1]), z - s(vp[2]));
            let local_x = qx * s(r[0]) + qy * s(r[1]) + qz * s(r[2]);
            let local_z = qx * s(fw[0]) + qy * s(fw[1]) + qz * s(fw[2]);

            // 実リスナー → 音源の単位ベクトル (ドップラーとコーン)。
            let (ex, ey, ez) = (x - s(lp[0]), y - s(lp[1]), z - s(lp[2]));
            let real = (ex * ex + ey * ey + ez * ez).sqrt();
            let near = real.cmp_lt(eps);
            let inv = one / real.max(eps);
            let (nx, ny, nz) = (ex * inv, ey * inv, ez * inv);
            let v_l = near.blend(zero, s(lv[0]) * nx + s(lv[1]) * ny + s(lv[2]) * nz);
            let (svx, svy, svz) = (take(vx), take(vy), take(vz));
            let v_s = near.blend(zero, -(svx * nx + svy * ny + svz * nz));

            // コーン: 向き (正規化) と「音源 → リスナー」(= -n) の cos。
            let (gx, gy, gz) = (take(fx), take(fy), take(fz));
            let flen = (gx * gx + gy * gy + gz * gz).sqrt().max(eps);
            let cos = -(gx * nx + gy * ny + gz * nz) / flen;
            let cos = near.blend(one, cos);

            let dist: [f32; 4] = dist.into();
            let local_x: [f32; 4] = local_x.into();
            let local_z: [f32; 4] = local_z.into();
            let v_l: [f32; 4] = v_l.into();
            let v_s: [f32; 4] = v_s.into();
            let cos: [f32; 4] = cos.into();
            for k in 0..4 {
                let d = i + k;
                if d >= n {
                    break;
                }
                let slot = world.dense_slots[d] as usize;
                results.dist[slot] = dist[k];
                results.local_x[slot] = local_x[k];
                results.local_z[slot] = local_z[k];
                results.v_listener[slot] = v_l[k];
                results.v_source[slot] = v_s[k];
                results.cos_facing[slot] = cos[k];
                results.gain[slot] = gain[d];
                results.pitch[slot] = pitch[d];
            }
            i += 4;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::shared::Field;
    use super::*;

    fn setup(
        n: usize,
    ) -> (
        EmitterWorld,
        EmitterShared,
        EmitterReleaseState,
        EmitterResults,
    ) {
        (
            EmitterWorld::new(n),
            EmitterShared::new(n),
            EmitterReleaseState::new(n),
            EmitterResults::new(n),
        )
    }

    #[test]
    fn voices_add_and_remove_track_sounding_set() {
        let (mut w, sh, rel, _) = setup(8);
        w.add_voice(3, &sh);
        w.add_voice(3, &sh);
        w.add_voice(5, &sh);
        assert_eq!(w.dense_slots.len(), 2);
        w.remove_voice(3, &rel);
        assert_eq!(w.dense_slots.len(), 2);
        w.remove_voice(3, &rel);
        assert_eq!(w.dense_slots.len(), 1);
        let mut released = Vec::new();
        rel.drain(|s| released.push(s));
        assert!(released.is_empty(), "destroy されていないので解放しない");
    }

    #[test]
    fn release_waits_for_last_voice() {
        let (mut w, sh, rel, _) = setup(8);
        w.add_voice(4, &sh);
        w.release(4, &rel);
        let mut got = Vec::new();
        rel.drain(|s| got.push(s));
        assert!(got.is_empty());
        w.remove_voice(4, &rel);
        rel.drain(|s| got.push(s));
        assert_eq!(got, vec![4]);
        // ボイスが無いエミッターは即解放。グローバルは解放しない。
        w.release(6, &rel);
        w.release(GLOBAL_EMITTER_SLOT, &rel);
        got.clear();
        rel.drain(|s| got.push(s));
        assert_eq!(got, vec![6]);
    }

    #[test]
    fn pass1_writes_results_by_slot() {
        let (mut w, shared, _, mut res) = setup(8);
        // 5 本 (SIMD 1 回 + 端数) 鳴らす。スロット 7 は右 10m、+X 向き (リスナーに背を向ける)。
        for slot in [1, 2, 3, 4, 7] {
            w.add_voice(slot, &shared);
        }
        shared.set_vec(7, Field::PosX, [10.0, 0.0, 0.0]);
        shared.set_vec(7, Field::FwdX, [1.0, 0.0, 0.0]);
        shared.set_vec(7, Field::VelX, [-5.0, 0.0, 0.0]); // リスナーへ接近
        shared.set(7, Field::Gain, 0.5);
        let listener = ListenerState::default();
        EmitterSpatialSystem::update(&mut w, &shared, &listener, &mut res);
        assert!((res.dist[7] - 10.0).abs() < 1e-5);
        assert!(res.local_x[7] > 9.9, "右側");
        assert!((res.v_source[7] - 5.0).abs() < 1e-5, "接近速度 5");
        assert!((res.cos_facing[7] + 1.0).abs() < 1e-5, "真後ろ向き");
        assert_eq!(res.gain[7], 0.5);
        // 原点 (リスナーと同位置) のエミッターはコーン内側・速度 0 扱い。
        assert_eq!(res.cos_facing[1], 1.0);
        assert_eq!(res.v_source[1], 0.0);
    }
}

/// 位置の受け渡し方式のベンチ (emitter.md「確定条件」)。
///
/// 共有 atomic SoA (採用) と triple buffer (0.2.x 相当) で、メインスレッドの書き込みと
/// サウンドスレッドの取り込みのコストを比べる。pass 1 の SIMD 計算は両方式で同じなので
/// 含めない (atomic 方式の取り込み = 密配列への写し、triple buffer 方式 = 入れ替え + 散布)。
///
/// `cargo test --release -p nezia --lib bench_emitter_transfer -- --ignored --nocapture`
#[cfg(test)]
mod bench {
    use super::*;
    use std::hint::black_box;
    use std::time::Instant;

    const ITERS: u32 = 20_000;

    #[derive(Clone, Copy, Default)]
    struct Update {
        slot: u32,
        v: [f32; 9],
    }

    fn atomic(n: usize, moving: usize) -> (f64, f64, usize) {
        let mut w = EmitterWorld::new(n + 1);
        let shared = EmitterShared::new(n + 1);
        for slot in 1..=n as u32 {
            w.add_voice(slot, &shared);
        }
        let (mut main_ns, mut sound_ns) = (0u128, 0u128);
        for it in 0..ITERS {
            let t = Instant::now();
            shared.set_transforms((1..=moving as u32).map(|slot| {
                let x = (it + slot) as f32;
                (slot, [x, 0.0, 1.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0])
            }));
            main_ns += t.elapsed().as_nanos();
            let t = Instant::now();
            w.ingest(&shared);
            black_box(&w.scratch);
            sound_ns += t.elapsed().as_nanos();
        }
        (
            main_ns as f64 / ITERS as f64,
            sound_ns as f64 / ITERS as f64,
            shared.memory_bytes(),
        )
    }

    fn triple(n: usize, moving: usize) -> (f64, f64, usize) {
        // 0.2.x と同じく、最大長の初期値で 3 面を作る (capacity を確保)。
        let initial = vec![Update::default(); n + 1];
        let (mut input, mut output) = triple_buffer::triple_buffer(&initial);
        let mut soa: [Vec<f32>; 9] = std::array::from_fn(|_| vec![0.0; n + 1]);
        let slot_to_dense: Vec<usize> = (0..=n).collect();
        let (mut main_ns, mut sound_ns) = (0u128, 0u128);
        for it in 0..ITERS {
            let t = Instant::now();
            let buf = input.input_buffer_mut();
            buf.clear();
            for slot in 1..=moving as u32 {
                let x = (it + slot) as f32;
                buf.push(Update {
                    slot,
                    v: [x, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0],
                });
            }
            input.publish();
            main_ns += t.elapsed().as_nanos();
            let t = Instant::now();
            if output.update() {
                for u in output.output_buffer_mut().iter() {
                    let d = slot_to_dense[u.slot as usize];
                    for (col, &v) in soa.iter_mut().zip(u.v.iter()) {
                        col[d] = v;
                    }
                }
            }
            black_box(&soa);
            sound_ns += t.elapsed().as_nanos();
        }
        let bytes = 3 * (n + 1) * std::mem::size_of::<Update>();
        (
            main_ns as f64 / ITERS as f64,
            sound_ns as f64 / ITERS as f64,
            bytes,
        )
    }

    #[test]
    #[ignore]
    fn bench_emitter_transfer() {
        println!(
            "| 鳴っている数 | 動いている割合 | 方式 | メイン ns/frame | サウンド ns/callback | メモリ |"
        );
        println!("|---|---|---|---|---|---|");
        for n in [256usize, 1024, 4096] {
            for pct in [10usize, 100] {
                let moving = n * pct / 100;
                for (name, f) in [
                    (
                        "atomic SoA",
                        atomic as fn(usize, usize) -> (f64, f64, usize),
                    ),
                    ("triple buffer", triple),
                ] {
                    let (m, s, b) = f(n, moving);
                    println!(
                        "| {n} | {pct}% | {name} | {m:.0} | {s:.0} | {} KB |",
                        b / 1024
                    );
                }
            }
        }
    }
}
