/// 物理ID（Entity ID）。
///
/// スパースセットが内部で発行する `(index, generation)` の組。
/// `index` は密配列への O(1) アクセスに使用し、
/// `generation` はスロット再利用時の無効化検出に使う。
///
/// `#[repr(C)]` は FFI 層 (`NeziaEntityId`) との **ゼロコピー受け渡し**を成立させるための
/// レイアウト保証。フィールド並びを変えるとバインディングと ABI 不整合になる。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EntityId {
    pub index: u32,
    pub generation: u32,
}
