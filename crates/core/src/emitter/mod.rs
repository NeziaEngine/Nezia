//! エミッター (音を出す主体)。設計は `docs/design/core/emitter.md`。
//!
//! エミッターは 3 つの面に分かれる:
//!
//! | 面 | 型 | 持ち主 |
//! |---|---|---|
//! | ID の発行・回収 | [`EmitterAllocator`] | メインスレッド |
//! | 位置・速度・向き・gain・pitch | [`EmitterShared`] (atomic SoA、1 面) | メインが書き、サウンドが読む |
//! | 鳴っているエミッターと空間計算 pass 1 | [`EmitterWorld`] / [`EmitterSpatialSystem`] | サウンドスレッド |
//!
//! すべてのボイスはいずれかのエミッターに属する。位置を持たない音 (UI・BGM) は
//! [`GLOBAL_EMITTER_SLOT`] (スロット 0、エンジンが最初から持つ) に属する。

mod allocator;
mod overrides;
mod shared;
mod world;

pub(crate) use allocator::EmitterAllocator;
pub use overrides::{EmitterOverride, SpatialOverride};
pub(crate) use overrides::{
    OV_CURVE, OV_DOPPLER, OV_LOOP, OV_PRIORITY, OV_SPATIAL, OverrideRow, OverrideTable,
};
pub(crate) use shared::{EmitterReleaseState, EmitterShared, Field};
pub(crate) use world::{EmitterResults, EmitterSpatialSystem, EmitterWorld};

/// エミッター数上限の既定値 (グローバルエミッターを含む)。
pub const DEFAULT_MAX_EMITTERS: usize = 1024;

/// グローバルエミッターのスロット。位置を持たない音はここに属する。解放されない。
pub(crate) const GLOBAL_EMITTER_SLOT: u32 = 0;

/// エミッターのハンドル。`index` はスロット、`generation` は再利用の検出に使う。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EmitterId {
    pub index: u32,
    pub generation: u32,
}

/// エミッターの姿勢と速度の一括更新要素 (`batch_set_emitter_transforms` の入力)。
///
/// `#[repr(C)]` で FFI 層の `NeziaEmitterTransform` とバイト並びを一致させる。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EmitterTransform {
    pub emitter: EmitterId,
    pub position: [f32; 3],
    /// 速度 (m/s)。ドップラーに使う。
    pub velocity: [f32; 3],
    /// 向き (正規化されていなくてよい)。サウンドコーンに使う。
    pub forward: [f32; 3],
}
