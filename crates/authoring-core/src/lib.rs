//! 音を設計するときに使う処理。編集ツール (Unity Editor / AI エージェント / オーサリングツール) が
//! 共有し、ゲームには入らない。
//!
//! - core に依存する。core はこのクレートを知らない。
//! - 画面は持たない。GUI は別のクレートに置く。
//! - 外からは `nezia-cli` → daemon を通して使う (`docs/design/authoring/CONCEPT.md`)。

pub mod macros;
