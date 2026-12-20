# サウンドオブジェクト (Sound Object)

> **0.3.x 目標設計** (2026-12-20 決定)。0.2.x の core には Clip の概念がなく、
> Clip の「鳴り方」は Unity (`NeziaSoundAsset`) と daemon (`clip_spawn_params` 等) が
> それぞれ再生のたびに組み立てている。0.3.x でこれを core に移す。
>
> **実装状況** (作業キュー 9c を 4 分割):
> - **9c-1 済**: `SoundObjectWorld` (Clip / Random、世代付きスロット、子は先に登録)、
>   `ClipDef` (64 B) の 256 件チャンク共有表 + 退避リスト、再生コマンド `PlaySound` 1 件、
>   `register_clip(s)` / `register_random` / `unregister_sound` / `play_sound`、FFI (`nezia_sound_*`)
> - 9c-2: エフェクト / Send の雛形とサウンドスレッドのプール
> - 9c-3: Source Override をエミッター設定に
> - 9c-4: Unity / daemon の移行と旧 API (`ContainerWorld`・ボイス単位の再生) の削除
>
> 9c-1 時点の注記: ボイスの音量・ピッチ・3D 有無は、ライブパラメータ (atomic) を発音時に
> priming する必要があるため、メインスレッドの登録簿にも持っている。

**サウンドオブジェクト** は再生できる音の単位で、**Clip** と **Container** (Random /
Switch / Sequence) がある。鳴り方 (音量・ピッチ・バス・3D・エフェクト・Send) は
サウンドオブジェクト側のデータが持つ (Clip-centric、
[core CONCEPT.md「再生モデル」](CONCEPT.md#再生モデル--event--エミッター--サウンドオブジェクト--notification))。
Event の `Play` アクションや暗黙の Play が参照するのはサウンドオブジェクト。

ECS 上の分類は **アセット** (`AudioBuffer` と同じ)。1 件ずつランダムに参照されるので、
制御スレッドの **登録簿** (`SoundObjectWorld`、世代付きスロット配列) に置く
([ecs.md「データ構造の使い分け」](ecs.md#データ構造の使い分け-03x))。
0.2.x の `ContainerWorld` はここに統合する。

## Clip の定義 (`ClipDef`)

### 中身

| 分類 | 項目 |
|---|---|
| 再生 | `BufferId`、volume、pitch、loop、priority、出力バス |
| 3D | 3D の有効 / 無効、減衰モデル、min / max 距離、rolloff、ドップラーの強さ、カスタムカーブ、コーン (spatial.md) |
| チェーン | ソースのエフェクトチェーンの雛形、Aux Send の雛形 |

### レイアウト: 1 件 64 B 以内の AoS

再生するときに読むのは 1 件だけで、そのフィールドをほぼ全部使う。SoA ではなく **1 件を
キャッシュライン 1 本 (64 B) にまとめて置く** ほうが速い。

| フィールド | 型 | B |
|---|---|---|
| buffer | `BufferId` (index u32 + generation u32) | 8 |
| volume / pitch | f32 × 2 | 8 |
| output_bus | `EntityId` | 8 |
| min_distance / max_distance / rolloff / doppler_level | f32 × 4 | 16 |
| priority / flags (loop・spatial・cone・custom curve) / attenuation_model | u8 × 3 | 3 |
| curve | index u16 + generation u16 | 4 |
| cone | cos_inner / cos_outer (i16 量子化) + outer_gain / outer_lpf (u8) | 6 |
| effects 範囲 | start u32 + len u8 | 5 |
| sends 範囲 | start u32 + len u8 | 5 |
| (パディング) | | 1 |
| **合計** | | **64** |

`size_of::<ClipDef>() <= 64` をコンパイル時に検査する。

### 雛形は平らな配列 + 範囲

| 配列 | 1 件 | 中身 |
|---|---|---|
| エフェクト雛形 | 約 32 B | 種類、挿入位置 (Pre)、パラメータ (最大 6 個) |
| Send 雛形 | 16 B | 送り先バス (`EntityId`)、量、タップ位置 |
| Container の子 | 4 B | サウンドオブジェクトのスロット |

Clip ごとに `Vec` を持たず、全件を 1 本の配列に並べて範囲で参照する。
Source 対象で無効な組み合わせ (Reverb / Compressor、Post 位置) は **登録時に拒否** する
(0.2.x では再生時に黙って捨てていた)。

## Container

- 種類: Random (0.2.x から)、Switch / Sequence (0.3.x、[container.md](container.md))。
- 子はサウンドオブジェクト。入れ子にできる (Random の中に Clip や別の Random)。
- **子は親より先に登録されていなければならない**。親子関係は構造上 DAG になり、循環の検出は不要。
- 選択の状態 (Random の前回の選択・乱数の状態、Sequence Step の進み具合) は SoA で持つ。
- 解決 (子の選択) は **制御スレッド** で行い、結果の Clip をサウンドスレッドへ送る。
  例外は Sequence Continuous のつなぎ目で、これはサウンドスレッドが行う (container.md)。

## Clip の定義をサウンドスレッドと共有する

### 0.2.x の問題

Clip を 1 回再生するたびに、制御側が複数のコマンドを順に出していた:
再生 → エフェクトを 1 つ追加 (数だけ) → Send を追加 (数だけ) → カーブを設定。
コマンド数が多く、エフェクト / Send の ID 割り当てと、ボイスが消えるたびの
`source_sends` 全スロット走査がメインスレッドに乗っていた。

### 0.3.x: 再生コマンドは 1 件

- **`ClipDef` 表と雛形配列を、サウンドスレッドから読み取り専用で参照できるようにする**
  (0.2.x のバッファ表・カーブ表と同じ `ArcSwap` 方式)。
- 再生コマンドは **(ボイスのスロット, エミッター, 世代, 順序番号, Clip のスロット)** の 1 件。
- サウンドスレッドは再生時に `ClipDef` を読んでボイスの SoA を初期化し、エフェクトと Send を
  **サウンドスレッドが持つ事前確保済みのプール** から自分で割り当てる。ボイスが消えたら
  サウンドスレッドが返却する。
- プールが尽きた場合は、そのボイスはエフェクト / Send なしで鳴らし、件数を計数して
  Notification で知らせる (音は止めない)。

効果:

- コマンドリングの消費が再生 1 回あたり 1 件になる。
- 制御スレッドでのエフェクト / Send の ID 割り当てと、`source_sends` の全スキャンが不要になる。
- **代償**: Clip の雛形から作られたエフェクトを、ゲーム側から 1 つずつ操作する API は無くす。
  演出として変化させたい場合はバスのエフェクトか Snapshot で行う (C'「経路は 1 本」と一致)。

### 表の更新: 256 件ずつのチャンク

表を丸ごと差し替えると、Clip を 1 件ずつ 5,000 件登録したときに毎回表全体をコピーする
(合計約 1.6 GB)。そこで **256 件 (16 KB) ずつのチャンク** に分け、
`ArcSwap<Vec<Arc<Chunk>>>` で持つ。登録・解除では変更のあったチャンクと、チャンクの目次だけを
差し替える。

- 差し替えで不要になった古いチャンクは、**制御スレッドの退避リストで保持してから解放** する。
  サウンドスレッドで最後の参照が落ちて解放 (dealloc) が起きないようにするため
  (サウンドスレッドは確保・解放をしない)。
- 登録はアセットの読み込み単位でまとめて行えるよう、`register_clips(&[ClipDef])` を基本にする。

### 解除と再生中のボイス

- 解除するとスロットの世代が進む。再生中のボイスは、生成時に必要な値をボイスの SoA へ
  写してあるので影響を受けない。
- 解除後に届いた古い再生コマンドは世代の不一致で捨てられる。

## Source Override はエミッターの設定

Unity の「Source 側で Clip の値を上書きする」設定 (どの項目を上書きするかのマスク + 値) は、
**エミッターに保存** する ([emitter.md](emitter.md))。

- Inspector で値を変えたときだけ、制御スレッド経由で更新する。
- 再生コマンドに上書きの値を毎回載せない。Event から Play したときにも同じ上書きが効く。
- 上書きされていない項目は Clip の値がそのまま使われる。
- 上書きの表はエミッターのスロット番号で引く (約 40 B × 1024 ≈ 40 KB)。
  サウンドスレッドは再生時に「マスクが立っている項目だけ」上書き表から読む。

## メモリ

| 構造 | 確保 | 1 件 | 例: Clip 5,000 件 |
|---|---|---|---|
| `ClipDef` | 登録量に比例 | 64 B | 320 KB |
| エフェクト雛形 | 登録量に比例 | 約 32 B | 平均 1 個 / Clip で 160 KB |
| Send 雛形 | 登録量に比例 | 16 B | 平均 0.3 個 / Clip で 24 KB |
| Container の子・状態 | 登録量に比例 | 4 B / 16 B | 小さい |
| 表の差し替え時の一時コピー | 1 チャンク | 16 KB | — |
| Source Override (エミッター設定) | 固定 (max_emitters) | 約 40 B | 40 KB |

## 統合層・daemon で消えるもの

| 層 | 0.2.x | 0.3.x |
|---|---|---|
| Unity | `NeziaSoundAsset` が再生のたびにエフェクト / Send を付与し、カーブを設定 | 読み込み時に `register_clips` を呼び、ID を持つだけ |
| daemon | `clip_spawn_params` / `reap_clip_resources` / カーブ管理の `HashMap` | `ClipParams` を `register_clip` にそのまま渡すだけ (上記は削除) |
