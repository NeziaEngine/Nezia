//! NEZIA ENGINE C ABI ラッパ。
//!
//! `core::SoundEngine` を C ABI 経由で外部言語から利用可能にする薄いラッパー。
//! 詳細は `docs/design/ffi/CONCEPT.md` 参照。
//!
//! 各 `extern "C"` 関数は共通の安全性契約を持つ:
//! - `engine` は `nezia_engine_new` の戻り値かつ未解放であること。
//! - ポインタ + 長さ引数は呼出側がその範囲の有効性を保証すること。
//! - 関数ポインタはコールバック発火時まで呼び出し可能な状態を保つこと。
//!
//! このため個別関数では `# Safety` セクションを省略している。
#![allow(clippy::missing_safety_doc)]

mod attenuation_curve;
mod audio_meta;
mod buffer;
mod buffer_async;
mod buffer_reader;
mod bus;
mod capture;
mod dictionary;
mod effect;
mod emitter;
mod engine;
mod event;
mod game_param;
mod memory;
mod panic;
mod playing;
mod profiler;
mod send;
mod snapshot;
mod sound_object;
mod spatial;
mod streaming;
mod switch;
mod types;

// extern "C" 関数と ABI 型をクレートルートで再公開する。
// `#[unsafe(no_mangle)]` により cdylib / staticlib にはモジュール可視性に
// 関わらず symbol が出るが、Rust 側からの結合テストには名前経由のインポートが必要。
pub use attenuation_curve::*;
pub use audio_meta::*;
pub use buffer::*;
pub use buffer_async::*;
pub use buffer_reader::*;
pub use bus::*;
pub use capture::*;
pub use dictionary::*;
pub use effect::*;
pub use emitter::*;
pub use engine::*;
pub use event::*;
pub use game_param::*;
pub use memory::*;
pub use playing::*;
pub use send::*;
pub use snapshot::*;
pub use sound_object::*;
pub use spatial::*;
pub use streaming::*;
pub use switch::*;
pub use types::*;
