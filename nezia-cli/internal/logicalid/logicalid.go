// Package logicalid は名前から論理 ID を計算する (docs/design/core/dictionary.md)。
package logicalid

// FromName は名前の FNV-1a 32bit ハッシュを返す。ASCII の大文字小文字は区別しない。
// core (Rust) の LogicalId::from_name と同じ値になる。
func FromName(name string) uint32 {
	hash := uint32(0x811c9dc5)
	for i := 0; i < len(name); i++ {
		b := name[i]
		if 'A' <= b && b <= 'Z' {
			b += 'a' - 'A'
		}
		hash = (hash ^ uint32(b)) * 0x01000193
	}
	return hash
}
