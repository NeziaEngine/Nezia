# サウンドオブジェクト (Sound Object)

> **0.3.x 目標設計** (2026-12-20 決定)。0.2.x の core には Clip の概念がなく、
> Clip の「鳴り方」は Unity (`NeziaSoundAsset`) と daemon (`clip_spawn_params` 等) が
> それぞれ再生のたびに組み立てている。0.3.x でこれを core に移す。
>
> **実装状況** (作業キュー 9c を 4 分割):
> - **9c-1 済**: `SoundObjectWorld` (Clip / Random、世代付きスロット、子は先に登録)、
>   `ClipDef` (64 B) の 256 件チャンク共有表 + 退避リスト、再生コマンド `PlaySound` 1 件、
>   `register_clip(s)` / `register_random` / `unregister_sound` / `play_sound`、FFI (`nezia_sound_*`)
> - **9c-2 済**: エフェクト / Send の雛形 (`ClipParams::add_effect` / `add_send`、FFI は
>   `NeziaClipParams` に固定長で同梱)。発音時にサウンドスレッドがプールから作り、ボイスの
>   終了 (`StopAll` を含む) で回収する。下記「雛形の表」の通り、当初案の「平らな配列 + 範囲」
>   から **固定長 1 件** に変更した
> - **9c-3 済**: Source Override をエミッター設定に (`set_emitter_override` /
>   `nezia_emitter_set_override`)。下記「Source Override はエミッターの設定」に実装の形を追記
> - **9c-4a 済**: Unity / daemon を `register_clip` / `play_sound` / `set_emitter_override` へ移行。
>   Send の雛形の送り先に Compressor の sidechain を追加 (`ClipSendTarget`)。daemon は gRPC の API を
>   変えず、Play ごとに Clip を登録してボイスの終了で解除、Container の再生ごとのループ / バスは
>   使い捨てのエミッターの上書きで渡す
> - **9c-4b 済**: 旧 API の削除。core のボイス単位の再生 (`play` / `play_to_bus` / `play_with_handle` /
>   予約再生の各種 / `play_on_emitter`)、`ContainerWorld` と `*_container`、`Command::SpawnSource`、
>   Rust クロージャの終了コールバック、FFI の `nezia_source_play*` / `nezia_container_*` /
>   `NeziaSpawnSpatialInit` を削除した。発音は `play_sound` / `play_sound_at_frame`
>   (予約再生、「N 秒後」は `dsp_frame_after`) / FFI 用の `play_sound_native` だけ。Rust の終了通知は
>   `Notification::VoiceEnded` で受ける
> - **9d-2 済**: `play_sound*` は Playing ID を返し、`play_sound_native` (C コールバック) は削除した。
>   終わりは `EventEnded` で受ける ([event.md](event.md))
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
0.2.x の `ContainerWorld` はここに統合した (9c-4b で削除)。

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
| chain (雛形の位置、9c-2) | u32 | 4 |
| (予約・パディング) | | 7 |
| **合計** | | **64** |

`size_of::<ClipDef>() <= 64` をコンパイル時に検査する。

### 雛形の表 (9c-2 で確定)

エフェクト / Send / ゲームパラメータのつなぎは、**どれかを持つ Clip だけが 1 件 (`ChainDef`、168 B) を使う**
別の共有表に置く。`ClipDef.chain` がその位置 (無ければ `u32::MAX`)。

| 中身 | 1 件 | 上限 |
|---|---|---|
| 持ち主の Clip (`SoundId`) | 8 B | — |
| エフェクト雛形 (`ClipEffect`: LPF / HPF / PeakingEq とパラメータ) | 16 B | 4 (= ボイスのチェーン長) |
| Send 雛形 (`ClipSend`: 送り先バス・量・タップ位置) | 16 B | 4 (= ボイスの Send 本数) |

当初案は「全 Clip の雛形を 1 本の配列に並べ、`ClipDef` は範囲だけを持つ」だった。固定長に
変えた理由:

- 上限はボイス側で 4 / 4 に決まっているので、可変長にしても 1 Clip あたりの最大は同じ。
- 解除で空いた件をそのまま再利用でき、配列の断片化と詰め直し (詰め直すと範囲が全部ずれ、
  表の大半を差し替えることになる) が要らない。
- 代償: 雛形を 1 つしか使わない Clip も 136 B を使う。Clip 5,000 件のうち 1,000 件が雛形を
  持つ場合で約 136 KB (全件が持つ極端な場合で約 680 KB、範囲方式なら約 180 KB)。
  雛形を持たない Clip は 0 B。

表は Clip の定義表と同じチャンク方式 (256 件ずつ、`ArcSwap`、退避リスト) で、登録時は
**雛形を先に公開してから** Clip の定義を公開する。`ChainDef.owner` を再生時に照合するので、
解除直後に件が再利用されても、古い再生が他の Clip の雛形を使うことはない。

- ボイスに挿せない種類 (Reverb / Compressor / Limiter) と Post 位置は、`ClipEffect` の型に
  そもそも無い (0.2.x では再生時に黙って捨てていた)。
- Send の送り先バスが無効なら **登録を拒否** する。登録後にバスが消えた場合は、発音時に
  その Send だけ省く。

### サウンドスレッドのプール

- エフェクトの ID は、サウンドスレッドが持つプール (`MAX_VOICE_EFFECTS` = 256、起動時に
  全件確保) から取る。メインが発行する ID (`[0, MAX_EFFECTS)`) とは番号の範囲を分けている。
- 状態は既存の種別 World (LPF / HPF / PeakingEq) に置くので、そちらの上限 (各 256) も共有する。
- Send は ID を持たない (逆引きに載せない) 行として、ボイスの Send 表に直接書く。ボイスの行は
  元から `max_sources` ぶん確保済みなので、追加のプールは要らない。
- 回収: ボイスが消える直前 (lifecycle / `StopAll`) に、プール由来のエフェクトだけを消して
  ID を返す。Send は行ごと消える。
- プールか種別 World が尽きたら、そのボイスは残りのエフェクトなしで鳴る (音は止めない)。
  件数は `DropoutStats::dropped_clip_effects` で数える。Notification での通知は 10
  (Notification の拡充) でまとめて足す。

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

- 差し替えで不要になった古いチャンクは、**制御スレッドの退避リストで保持し、サウンドスレッドが読み終わってから解放** する。
  サウンドスレッドで最後の参照が落ちて解放 (dealloc) が起きないようにするため
  (サウンドスレッドは確保・解放をしない)。
- 登録はアセットの読み込み単位でまとめて行えるよう、`register_clips(&[ClipDef])` を基本にする。

### 解除と再生中のボイス

- 解除するとスロットの世代が進む。再生中のボイスは、生成時に必要な値をボイスの SoA へ
  写してあるので影響を受けない。
- 解除後に届いた古い再生コマンドは世代の不一致で捨てられる。

### 音源の解放と再生中のボイス

音源 (`AudioBuffer`) を解放すると、それを使うボイスは、ループ・一時停止・予約中でも次のコールバックで終わる
(理由は `Finished`)。Sequence は次の子へ進み、鳴らせる子が無ければ終わる。

解放した場所は、次の音源がすぐに使い回す。ボイスと `ClipDef` は音源を `BufferKey` (位置 20 bit + 世代の
下位 12 bit を詰めた u32) で指し、読むときに `AudioBuffer` 側の値と照合する。位置だけで指すと、残っていたボイスが
別の音源を鳴らす。u32 のままなので、ボイスのメモリは増えない。

## Source Override はエミッターの設定

Unity の「Source 側で Clip の値を上書きする」設定 (どの項目を上書きするかのマスク + 値) は、
**エミッターに保存** する ([emitter.md](emitter.md))。

- Inspector で値を変えたときだけ、制御スレッド経由で更新する。
- 再生コマンドに上書きの値を毎回載せない。Event から Play したときにも同じ上書きが効く。
- 上書きされていない項目は Clip の値がそのまま使われる。
- 上書きの表はエミッターのスロット番号で引く (約 40 B × 1024 ≈ 40 KB)。
  サウンドスレッドは再生時に「マスクが立っている項目だけ」上書き表から読む。

### 実装 (9c-3)

| 項目 | 上書きの単位 (Unity の override フラグに対応) |
|---|---|
| 出力バス | `output_bus` |
| ループ | `looping` |
| 優先度 | `priority` |
| 3D | `spatial` (有効 / 無効・減衰モデル・min / max 距離・rolloff をまとめて) |
| ドップラー | `doppler_level` |
| カスタムカーブ | `curve` |

- 表 (`OverrideTable`、1 行 40 B × `max_emitters`) は **サウンドスレッドが持つ**。更新は
  `Command::SetEmitterOverride` で送る。再生と同じキューを通るので「上書き → 再生」の順序が
  そのまま守られ、制御スレッド (9a) が入るまでの置き場として共有メモリを増やさずに済む。
- `PlaySound` の処理で、Clip の定義の写しにマスクの立った項目だけを上書きしてから発音する。
- 3D の有無だけはメインスレッドにも持つ (エミッター 1 件 1 B)。ボイスのライブパラメータ
  (atomic) を発音時に priming するのがメインスレッドのため。
- カーブと出力バスは設定時に検証する (無効なら拒否)。カーブは設定時に index へ解決する。
  出力バスが後で消えた場合は、発音時にマスターへ流す。
- エミッターの破棄 (`ReleaseEmitter`) で行を消す。スロットが再利用されても上書きは引き継がれない。
- 音量・ピッチは上書きではなく倍率 (`play_sound` の引数とエミッターの gain / pitch) で扱う。

## メモリ

| 構造 | 確保 | 1 件 | 例: Clip 5,000 件 |
|---|---|---|---|
| `ClipDef` | 登録量に比例 | 64 B | 320 KB |
| エフェクト / Send / ゲームパラメータの雛形 (`ChainDef`) | 雛形を持つ Clip に比例 | 168 B | 1,000 件が持つなら 168 KB |
| ボイスのエフェクトのプール | 固定 | 8 B (+ メタ層 1 件) | 256 件で数 KB |
| Container の子・状態 | 登録量に比例 | 4 B / 16 B | 小さい |
| 表の差し替え時の一時コピー | 1 チャンク | 16 KB | — |
| Source Override (エミッター設定) | 固定 (max_emitters) | 約 40 B | 40 KB |

## 統合層・daemon で消えるもの

| 層 | 0.2.x | 0.3.x |
|---|---|---|
| Unity | `NeziaSoundAsset` が再生のたびにエフェクト / Send を付与し、カーブを設定 | 読み込み時に `register_clips` を呼び、ID を持つだけ |
| daemon | `clip_spawn_params` / `reap_clip_resources` / カーブ管理の `HashMap` | `ClipParams` を `register_clip` にそのまま渡すだけ (上記は削除) |
