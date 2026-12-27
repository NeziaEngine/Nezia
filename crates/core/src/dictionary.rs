//! Sound Dictionary: 論理 ID (名前のハッシュ) → Event / サウンドオブジェクト。
//! 設計は `docs/design/core/dictionary.md`。
//!
//! ハッシュ値でソートした配列を二分探索する (1 件 12 B)。登録はアセットの読み込み単位でまとめて
//! 行い、1 回だけソートする。
//!
//! 対象の登録を解除しても行はその場では消さない。検索が対象の世代を確かめるので古い行は
//! 見つからない扱いになり、次の登録のときにまとめて取り除く (大量に解除しても走査は 1 回)。

use crate::event::EventId;
use crate::sound_object::SoundId;

/// 論理 ID。名前の FNV-1a 32bit ハッシュで、ASCII の大文字小文字は区別しない。
///
/// 同じ名前からは Rust / C# / Go のどの実装でも同じ値になる
/// (`testdata/logical_id_vectors.tsv` で確かめる)。
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LogicalId(pub u32);

impl LogicalId {
    /// 名前から作る。`const` なので定数にできる。
    #[must_use]
    pub const fn from_name(name: &str) -> Self {
        let bytes = name.as_bytes();
        let mut hash = 0x811c_9dc5_u32;
        let mut i = 0;
        while i < bytes.len() {
            hash ^= bytes[i].to_ascii_lowercase() as u32;
            hash = hash.wrapping_mul(0x0100_0193);
            i += 1;
        }
        Self(hash)
    }
}

/// 名前が指す対象。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamedObject {
    Event(EventId),
    Sound(SoundId),
}

/// 名前を登録できなかった理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterNamesError {
    /// 同じ論理 ID が既に使われている (名前の重複、またはハッシュの衝突)。
    Conflict(LogicalId),
    /// 対象の Event / サウンドオブジェクトが登録されていない。
    InvalidTarget(LogicalId),
}

impl std::fmt::Display for RegisterNamesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conflict(id) => write!(f, "logical id {:#010x} is already in use", id.0),
            Self::InvalidTarget(id) => {
                write!(f, "logical id {:#010x} refers to an invalid object", id.0)
            }
        }
    }
}

impl std::error::Error for RegisterNamesError {}

/// `Entry::target` の最上位ビット: 立っていればサウンドオブジェクト、なければ Event。
const SOUND_BIT: u32 = 1 << 31;

#[derive(Debug, Clone, Copy)]
struct Entry {
    id: LogicalId,
    /// 種類 (最上位ビット) + スロット。
    target: u32,
    generation: u32,
}

const _: () = assert!(std::mem::size_of::<Entry>() == 12);

impl Entry {
    fn new(id: LogicalId, object: NamedObject) -> Self {
        let (target, generation) = match object {
            NamedObject::Event(e) => (e.index, e.generation),
            NamedObject::Sound(s) => (s.index | SOUND_BIT, s.generation),
        };
        Self {
            id,
            target,
            generation,
        }
    }

    fn object(self) -> NamedObject {
        let index = self.target & !SOUND_BIT;
        let generation = self.generation;
        if self.target & SOUND_BIT != 0 {
            NamedObject::Sound(SoundId { index, generation })
        } else {
            NamedObject::Event(EventId { index, generation })
        }
    }
}

/// 論理 ID の登録簿 (制御側)。
pub(crate) struct SoundDictionary {
    /// `id` の昇順。同じ `id` は 1 件だけ。
    entries: Vec<Entry>,
}

impl SoundDictionary {
    pub(crate) fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        crate::memory::vec_cap_bytes(&self.entries)
    }

    /// 名前をまとめて登録する。1 件でも失敗すれば何も登録しない。
    pub(crate) fn register(
        &mut self,
        names: &[(LogicalId, NamedObject)],
        is_live: impl Fn(NamedObject) -> bool,
    ) -> Result<(), RegisterNamesError> {
        if let Some(&(id, _)) = names.iter().find(|(_, o)| !is_live(*o)) {
            return Err(RegisterNamesError::InvalidTarget(id));
        }
        // 解除済みの対象を指す行を取り除く (その名前は使い直せる)。
        self.entries.retain(|e| is_live(e.object()));

        let mut added: Vec<Entry> = names.iter().map(|&(id, o)| Entry::new(id, o)).collect();
        added.sort_unstable_by_key(|e| e.id);
        let repeated = added.windows(2).find(|w| w[0].id == w[1].id).map(|w| w[0]);
        let taken = || added.iter().copied().find(|e| self.find(e.id).is_some());
        if let Some(e) = repeated.or_else(taken) {
            return Err(RegisterNamesError::Conflict(e.id));
        }
        self.entries.append(&mut added);
        self.entries.sort_unstable_by_key(|e| e.id);
        Ok(())
    }

    /// 論理 ID が指す対象。対象がまだ登録されているかは呼び出し側が確かめる。
    pub(crate) fn find(&self, id: LogicalId) -> Option<NamedObject> {
        self.entries
            .binary_search_by_key(&id, |e| e.id)
            .ok()
            .map(|i| self.entries[i].object())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(index: u32) -> NamedObject {
        NamedObject::Event(EventId {
            index,
            generation: 0,
        })
    }

    fn sound(index: u32) -> NamedObject {
        NamedObject::Sound(SoundId {
            index,
            generation: 3,
        })
    }

    #[test]
    fn hash_matches_shared_vectors() {
        let text = include_str!("../../../testdata/logical_id_vectors.tsv");
        let mut n = 0;
        for line in text.lines().filter(|l| !l.starts_with('#')) {
            let (hex, name) = line.split_once('\t').unwrap();
            let want = u32::from_str_radix(hex, 16).unwrap();
            assert_eq!(LogicalId::from_name(name).0, want, "{name:?}");
            n += 1;
        }
        assert!(n >= 10);
    }

    #[test]
    fn registers_unsorted_batches_and_finds_all() {
        let mut d = SoundDictionary::new();
        let id = |i: u32| LogicalId(i.wrapping_mul(0x9E37_79B9));
        for batch in [0..500, 500..1000] {
            let names: Vec<_> = batch
                .map(|i| (id(i), if i % 2 == 0 { event(i) } else { sound(i) }))
                .collect();
            d.register(&names, |_| true).unwrap();
        }
        for i in 0..1000 {
            let want = if i % 2 == 0 { event(i) } else { sound(i) };
            assert_eq!(d.find(id(i)), Some(want));
        }
        assert_eq!(d.find(id(1000)), None);
    }

    #[test]
    fn a_failed_batch_registers_nothing() {
        let mut d = SoundDictionary::new();
        let (a, b, c) = (LogicalId(1), LogicalId(2), LogicalId(3));
        d.register(&[(a, event(0))], |_| true).unwrap();
        // 既存との重複 (種類が違っても同じ名前空間)。
        assert_eq!(
            d.register(&[(b, event(1)), (a, sound(0))], |_| true),
            Err(RegisterNamesError::Conflict(a))
        );
        // 同じ呼び出しの中の重複。
        assert_eq!(
            d.register(&[(b, event(1)), (c, event(2)), (b, event(3))], |_| true),
            Err(RegisterNamesError::Conflict(b))
        );
        // 無効な対象。
        assert_eq!(
            d.register(&[(b, event(1)), (c, event(9))], |o| o != event(9)),
            Err(RegisterNamesError::InvalidTarget(c))
        );
        assert_eq!(d.find(a), Some(event(0)));
        assert_eq!(d.find(b), None);
        assert_eq!(d.find(c), None);
    }

    #[test]
    fn names_of_dead_objects_can_be_reused() {
        let mut d = SoundDictionary::new();
        let (a, b) = (LogicalId(1), LogicalId(2));
        d.register(&[(a, event(0)), (b, event(1))], |_| true)
            .unwrap();
        d.register(&[(a, sound(5))], |o| o != event(0)).unwrap();
        assert_eq!(d.find(a), Some(sound(5)));
        assert_eq!(d.find(b), Some(event(1)));
        assert_eq!(d.entries.len(), 2);
    }
}
