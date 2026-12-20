# `.nez` 独自フォーマット (検討メモ)

M4 で導入予定の独自アセットフォーマット。動機・先例・設計方向の検討メモ。

## 動機

汎用音声フォーマット (MP3 / OGG / WAV …) を **そのまま** ランタイムでロードする現方針は
便利だが、以下の根本的な不整合を抱える:

- **MP3 priming/padding**: LAME タグ / iTunSMPB タグ / 何も無し、3 通りの方言。
  タグなしファイルは原理的にギャップレス再生不能
- **ループ点情報が無い**: どのフォーマットも標準では loop_start/loop_end を持たない。
  ループ用素材は「ファイル全体 = ループ範囲」の慣習に頼るしかなく、頭/尻に無音が
  混入すれば即破綻
- **デコーダ分岐コスト**: ロード時にコーデック種別ディスパッチが必要。`.nez` 1 種に
  すればホットパスが単一化
- **オーサリング時の意図がランタイムに伝わらない**: アタック点・リリース点・推奨音量・
  カテゴリ等のメタを別ファイルで管理する必要がある

## 業界先例

| エンジン | 独自形式 | 中身 |
|---|---|---|
| Wwise | `.wem` | Vorbis ベース + Wwise ヘッダ (loop point, marker, attenuation curve など) |
| FMOD | `.fsb` | コンテナ形式、複数 sound 同梱、stream/decompress フラグ、loop point |
| Unity | `.asset` (Vorbis 内部) | インポート時に再エンコード |

共通点:
1. **ランタイムでは独自形式 1 つだけ**を扱う (デコーダディスパッチ不要)
2. **loop_start / loop_end が明示メタ** として埋め込まれる
3. **オーサリングツールでビルド時に整形**する (汎用形式 → 独自形式)

## 最小設計の方向性 (確定ではなく検討メモ)

```
.nez (Nezia Engine zone Z)  仮称
─────────────────────────────────────
[Header] 固定 64 byte
  magic: "NEZIA\0"        (6 byte)
  version: u16
  sample_rate: u32
  channels: u16
  frame_count: u32
  loop_start: u32          ← キモ
  loop_end:   u32
  flags: u32 (looping_default, streaming_eligible, …)
  reserved: u32 × N

[Optional metadata block]
  attenuation_curve_id, default_volume, category, attack/release marker, …

[PCM data]
  interleaved f32 (or i16)、もしくは Vorbis 等で内部圧縮
```

## 戦略の選択肢

| 案 | 中身 | サイズ | 実装コスト | 備考 |
|---|---|---|---|---|
| **A. PCM コンテナ** | f32 / i16 生 PCM | 大 (≈ WAV) | 小 | MVP 向き、デコードコスト 0 |
| **B. Vorbis ラップ** | Vorbis + nezia ヘッダ | 小 | 中 | Wwise/FMOD 同等方針 |
| **C. ハイブリッド** | flag で A/B 切替 | 可変 | 中〜大 | SFX = A, BGM = B のような使い分け |

## オーサリングツール

別バイナリ `nezia-pack` で `.wav / .mp3 / .ogg → .nez` 変換。CLI で loop_start/end・
default volume・category を指定し、ビルド時に走らせる。Wwise SoundBanks の生成と同等の責務。

## なぜ M4 なのか

- ランタイム (M1〜M3) は **汎用フォーマット直読み**で完結させ、ユーザーがすぐ使える状態を優先
- フォーマット策定はオーサリングツール ([CONCEPT.md B 経路](../design/integration/CONCEPT.md)) と
  一体で進める方が破綻しない
- `SourceComponent.loop_start / loop_end` の追加
  ([streaming.md §部分ループ](../design/core/streaming.md#部分ループ再生への-forward-compatibility)) は
  独自フォーマット導入と並行で実装するのが筋

## 当面の運用

独自フォーマット導入までの期間は:
- **MP3**: LAME タグ + iTunSMPB タグ ([audio.rs](../../crates/core/src/audio.rs) 実装済) +
  n_frames truncation で「タグ付き MP3 はギャップレス、タグなし MP3 は best effort」
- **Vorbis / FLAC / WAV**: 仕様レベルでギャップレス。ループ用素材はこちらを推奨
- **ループ点指定**: 全体ループ (`looping = true`) のみ。部分ループは独自フォーマット導入時に解禁

