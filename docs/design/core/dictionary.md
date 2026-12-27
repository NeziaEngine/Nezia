# Sound Dictionary (論理 ID)

> **0.3.x 目標設計** (2026-12-20 決定)。CLAUDE.md の [二層 ID 設計](../../../CLAUDE.md) の
> 「論理 ID → 実体」の部分を実体化する。0.2.x には存在しない。
>
> **実装状況** (作業キュー 11 を 2 分割):
> - **11-1 済 (core + FFI)**: `LogicalId::from_name` / `register_names` / `find_name` /
>   `post_event_by_name`、`EventFailed { reason: UnknownId }`。FFI は `nezia_names_register` /
>   `nezia_event_post_by_name` (名前はハッシュ値で渡す)。Go のハッシュ (`nezia-cli/internal/logicalid`)。
>   末尾の「11-1 の実装メモ」
> - **11-2 済 (Unity)**: `logicalName`、`NeziaEventAsset`、`NeziaEngine.PostEvent`、C# のハッシュ。
>   末尾の「11-2 の実装メモ」
> - 未実装: `EngineConfig::keep_names` (名前を表示する側がまだ無いため、使う側と一緒に入れる)

ゲームが `"sfx/explosion"` のような **名前 (論理 ID)** で Event やサウンドを呼べるようにする。

## 論理 ID

- **FNV-1a 32bit**。ハッシュの前に **ASCII の英字を小文字にそろえる** (大文字小文字を区別しない、Wwise と同じ)。
  `"SFX/Explosion"` と `"sfx/explosion"` は同じ ID。
- 同じ計算を **Rust (core) / C# (Unity) / Go (nezia-cli)** で実装し、同じ値になることを
  3 言語のテストで確かめる (共通のテストベクタを持つ)。

## 何を指すか

- **Event とサウンドオブジェクトを 1 つの名前空間** で扱う。`PostEvent("sfx/explosion")` は、
  その名前が Event なら Event を、サウンドオブジェクトなら暗黙の Play を実行する
  ([event.md](event.md#暗黙の-play--stop))。ゲームのコードからはどちらの種類かを意識しない。
- 同じ名前の Event とサウンドを両方登録することはできない (登録エラー)。

## データ構造 (制御スレッド、アセットの登録簿)

`HashMap` ではなく **ハッシュ値でソートした配列 + 二分探索**
([ecs.md](ecs.md#データ構造の使い分け-03x))。

| フィールド | 型 |
|---|---|
| ハッシュ | u32 |
| 種類 (Event / サウンド) + スロット | u32 |
| 世代 | u32 |
| **1 件** | **12 B** |

- 7,000 件で 84 KB。`HashMap` は空きバケットと管理領域で 2〜3 倍になる。
- 検索は `PostEvent` のときだけ。7,000 件でも比較 13 回。
- **登録はまとめて行う**: 読み込み単位 (Unity ならアセットの読み込みごと) で配列の末尾に追加し、
  最後に 1 回だけソート + 衝突検査をする。1 件ずつソートし直さない。
- 対象のアセットを解除したら、その名前は使えなくなる (行は次の登録でまとめて取り除く)。

## どのスレッドで引くか

- 解決は **制御スレッド**。ゲームスレッドはハッシュ値をコマンドに入れるだけで、辞書を持たない。
- 見つからなかった場合は、その Playing に **`EventFailed { reason: UnknownId }`** を通知する。
  `PostEvent` 自体は Playing ID をすぐ返すので、呼び出しは待たされない。

## 衝突

- 32bit なので、名前が 7,000 件あると約 0.6% の確率でハッシュが衝突する (Wwise も同じ方式・同じリスク)。
- **登録時に検出してエラー** にする。衝突したらどちらかの名前を変える。
- 名前の管理・衝突の事前回避・ID 定数クラスの生成 (Wwise の `Wwise_IDs.h` 相当) は
  **M4 の Authoring Tool の責務** とし、0.3.x では入れない。

## 名前の文字列 (デバッグ用)

- 実行時に必要なのはハッシュ値だけ。文字列は Profiler・Notification の表示にだけ使う。
- 保持するのは **開発ビルドのみ** (`EngineConfig::keep_names`)。リリースビルドではメモリ 0。

## Unity 側 (薄く保つ)

- `NeziaSoundAsset` と `NeziaEventAsset` (0.3.x で新設) に **`logicalName`** フィールドを持たせる。
  既定値はアセット名 (音声ファイルは importer の設定)。重複は Editor で警告する。
- 呼び方:
  - アセットを渡す: `NeziaEngine.PostEvent(eventAsset, gameObject)`
  - 名前を渡す: `NeziaEngine.PostEvent("sfx/explosion", gameObject)` (ハッシュ計算は数十 ns、確保なし)

## 11-1 の実装メモ

- **登録は全部か無し**: `register_names` は 1 件でも失敗すれば何も登録しない。エラーは原因の
  論理 ID を持つ (`Conflict` / `InvalidTarget`)。core が受け取るのはハッシュ値だけなので、
  「同じ名前の重複」と「違う名前の衝突」は区別しない (名前を知っている側が表示で区別する)。
- **解除した対象の行**: 解除のたびに全行を走査すると、アセットの一括解除が件数の 2 乗になる。
  そこで行は残し、検索時に対象の世代を確かめて「無い」と扱う。次の `register_names` の先頭で
  まとめて取り除くので、同じ名前はすぐ別の対象に付け直せる。
- **検索の時点**: 名前は `update()` で引く。呼んだ後、同じフレームで対象を解除すると `UnknownId` になる。
  引けた後は、Event / 暗黙の Play と同じ経路 (音量・ピッチは 1.0 倍)。
- **通知の順**: 見つからない場合は `EventStarted` → `EventFailed { UnknownId }` → `EventEnded`
  (受け付けた Playing には必ず開始と終了が届く、という決まりを保つ)。
- **共通のテストベクタ**: `testdata/logical_id_vectors.tsv`。ASCII 以外は UTF-8 のバイト列を
  そのままハッシュする (`É` と `é` は別の名前)。

## 11-2 の実装メモ (Unity)

- **呼び口は `NeziaEngine.PostEvent`**: `Nezia` は名前空間と同じ名前なので、クラスにできない。
- **登録は最初に使ったとき**: サウンドの登録には PCM のデコードが要るので、アセットを読み込んだだけでは
  登録しない。「読み込み済みで未登録」の名前だけをラッパーの表に持ち、名前で呼ばれたら (または参照で
  再生されたら) 登録して core に渡し、表から外す。そのため名前は 1 件ずつ登録される。
- **呼べるのは読み込み済みのアセットだけ**: Editor では、シーンから参照していなくても Editor が
  読み込んでいれば呼べる。ビルドで見つからない場合は、参照か Addressables などでの読み込みが要る。
- **重複の扱い**: 明示した名前をアセット名より優先し、同じなら先に読み込んだ方。重なった名前で
  呼ばれたときに 1 回だけ警告する (アセット名の重なりは普通に起きるので、使うまで警告しない)。
