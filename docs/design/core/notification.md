# Notification (エンジンからの通知)

> **0.3.x 目標設計** (2026-12-20 決定)。旧設計は末尾の [0.2.x からの変更点](#02x-からの変更点)。
>
> **実装状況** (作業キュー項目 7):
> - 済: `Notification` への改名、`VoiceEnded { reason }` への統合、ボイス終了ビットセット、
>   低頻度通知の小リング、FFI の一括コピー (`nezia_engine_poll_notifications`)、
>   Send 解放を Send 持ちボイスだけに絞る処理、すべての再生のスロットをメインスレッドで発行
> - 済 (9d): Event 層の通知 (`EventEnded` / `UserNotify` / `EventFailed`)、`VoiceEnded` が Playing ID を
>   運ぶ形への変更、コールバックのラッパー移管 (`CallbackRegistry` を削除)
> - 未 (項目 10): 購読マスク、状態ビットセット系 (仮想化・発音開始・ループ境界)、
>   制御スレッド発の通知、daemon proto の改名

**Notification** は「エンジン内で起きた出来事」をゲーム側へ知らせる仕組み。
ゲームが呼ぶ **Event** (アクションのリスト、[event.md](event.md)) とは逆向きであり、
名前で区別する ([core CONCEPT.md「再生モデル」](CONCEPT.md#再生モデル--event--エミッター--サウンドオブジェクト--notification))。

方針は 2 つ:

1. **起きたことはすべてフックできる** — 入力 (Event のアクション) は経路を絞り、出力
   (Notification) は充実させる。Wwise でフックできずに困る箇所を作らない。
2. **出来事を流すより、状態を共有して差分を取る** — サウンドスレッドは共有の状態に印を
   付けるだけにし、読む側が差分を通知にする。リングは低頻度でペイロードを運ぶものに限る。

## 全体の流れ

```
サウンドスレッド                    制御スレッド                         ゲームスレッド
  │ 終了ビットセット (fetch_or)       │ NotificationSystem               │
  │ + ボイスごとの終了理由 (AtomicU8) ─▶│  ビットセット swap(0) で取り出し   │
  │ 状態ビットセット (仮想化 等) ──────▶│  前回の状態と比べて差分            │
  │ 小リング (低頻度・ペイロード付き) ─▶│  ボイス後始末 / Playing 更新       │
  │                                  │                                   │
  │                                  │ Playing 終了ビットセット ─────────▶│ poll_notifications()
  │                                  │ 小リング (ペイロード付き) ────────▶│  → 配列に一括コピー
  │                                  │                                   │  → ラッパーが delegate へ振り分け
```

- 同期モードでは制御スレッドの処理もゲームスレッドの `update()` の中で行うので、
  経路は同じで受け渡しのスレッドが 1 つになるだけ。
- 1 回の `poll` の中での順番は **原因 → 結果** (ボイスの終了 → それによる Event の終了)。
  同じ種類の中ではスロット番号順で、発生時刻順ではない。

## 仕組み

### ボイスの終了 (終了ビットセット)

| 構造 | 形 | 書く側 / 読む側 |
|---|---|---|
| 終了ビットセット | `AtomicU64` × ⌈max_sources / 64⌉ | サウンド: `fetch_or` / 制御: `swap(0)` |
| 終了理由 | `AtomicU8` × max_sources | サウンド: ビットを立てる前に store / 制御: ビットが立っていたら load |

- ボイスのスロットは、制御スレッドが回収するまで再利用されない。したがって同じビットが
  二重に立つことはなく、**ボイスの終了は原理的に取りこぼさない**。0.2.x のイベントリングが
  「溢れたらスロットリーク」だったのに対し、容量設計が不要になる。
- 0.2.x の `SourceFinished` (コールバック用) と `SourceDespawned` (スロット回収用) は
  **`VoiceEnded { reason }` 1 つに統合**する。

```rust
enum EndReason { Finished, Stopped, Stolen, StopAll, EmitterReleased, Failed }
```

### 状態の変化 (状態ビットセット + 差分)

仮想化 / 復帰のように「状態が行き来する」ものは、出来事ではなく状態として共有する。

- サウンドスレッドは「今仮想化されているか」のビットセットを書く。
- 制御スレッドは前回のビットセットと XOR して、変化したボイスだけを通知にする。
- `poll` の間に何度行き来しても、自然に 1 回にまとまる (結果が元に戻っていれば通知しない)。

### 回数の差分 (カウンタ)

ループ境界のように高頻度になりうるものは、ボイスごとのカウンタ (`AtomicU16`) を持ち、
制御スレッドが「前回の poll から何回増えたか」を通知にする。**購読されたときだけ確保**する。

### 低頻度・ペイロード付き (小リング)

`PlayFailed` / `StreamingUnderrun` / `CaptureOverflow` / `SnapshotFadeCompleted` /
時刻付き `Notify` アクションなど。SPSC リング (容量 512 程度)。溢れたら
`EngineMetrics::notification_queue_full` で計数する (`let _ = try_push` の黙殺は禁止)。

### 購読マスク

- 種類ごとに 1 ビットの `AtomicU64` をサウンドスレッドと共有する。サウンドスレッドは
  コールバックの最初に 1 回だけ読む (追加コストは atomic load 1 回)。
- **内部用** (`VoiceEnded`、`EmitterReleased` などスロット回収に必要なもの) は
  購読に関係なく常に出す。
- 既定: 低頻度のものは ON、高頻度のもの (ループ境界など) は OFF。

## 種類 (0.3.x)

| 発生元 | 種類 | 頻度 | 仕組み | 既定 |
|---|---|---|---|---|
| サウンド | `VoiceEnded { reason }` | ライフサイクル | 終了ビットセット | 常に ON (内部用) |
| サウンド | `PlayFailed { reason }` (ボイス上限など) | ライフサイクル | 小リング | ON |
| サウンド | `VoiceStarted` (最初のサンプルを出した) | ライフサイクル | 状態ビットセット | OFF |
| サウンド | `VoiceVirtualized` / `VoiceRestored` | 中 | 状態ビットセット | OFF |
| サウンド | `LoopWrapped { count }` | **高** | カウンタ (購読時のみ確保) | OFF |
| サウンド | `SnapshotFadeCompleted` | 低 | 小リング | ON |
| サウンド | `StreamingUnderrun` / `CaptureOverflow` | 低 | 小リング | ON |
| サウンド | `FilteredVoiceOverflow` (コーン / LPF の上限超過) | 低 | 小リング | ON |
| サウンド | `EmitterReleased` | ライフサイクル | エミッター用ビットセット | 常に ON (内部用) |
| 制御 | `EventStarted` / `EventEnded` / `EventFailed { reason }` | ライフサイクル | Playing 終了ビットセット + 小リング | ON |
| 制御 | `UserNotify { tag }` (Event の `Notify` アクション) | 任意 | 小リング | ON |
| 制御 | `ContainerPicked { child }` | ライフサイクル | 小リング | OFF |
| システム | `DeviceLost` (cpal のエラー → atomic フラグ) | 低 | 状態フラグ | ON |

`EventFailed` の理由: `UnknownId` (Dictionary に無い) / `TimedActionOverflow` / `VoiceLimit` など。

## Notification 型

- `Copy`、**16 B** (コンパイル時に `size_of` を検査)。FFI ではこの配列を一括コピーで返す。
- 例: `VoiceEnded { playing: PlayingId (8 B), reason: u8 }`。

## ゲームへの渡し方

### FFI: 一括コピー

```c
// ゲームが用意した配列に詰めて返す。cap を超えた分は次回の呼び出しで返す。
int32_t nezia_poll_notifications(NeziaEngine*, NeziaNotification* out, int32_t cap);
```

- FFI 境界の越境は 1 回、確保なし。core から C# の関数ポインタを呼び返さない。

### コールバックはラッパーが振り分ける (薄いラッパー原則の例外)

- core は「何が起きたか」を返すことに専念し、**関数呼び出し (コールバック) の振り分けは
  ラッパー側** で行う。delegate / closure の扱いは言語ごとに違うためで、ラッパーを薄く保つ
  原則 ([CONCEPT.md](CONCEPT.md#ラッパーは薄く保つ)) の **明示的な例外** とする。
- Unity: Playing ID → delegate の表をラッパーが持ち、`EventEnded` などで呼ぶ。
- Rust: `poll_notifications(|n| ...)` で同じように振り分ける。
- これにより 0.2.x の `CallbackRegistry` (関数ポインタ / Box クロージャの保持) は core から無くなる。

### daemon

同じ Notification を `SubscribeNotifications` (0.2.x の `SubscribeEvents`) で配信する。
エディタ・Profiler・AI エージェントから同じものが見える。

## メモリ (max_sources = 4096、max_emitters = 1024、max_playing = 4096)

| 構造 | 算出式 | バイト数 |
|---|---|---|
| ボイス終了ビットセット | ⌈max_sources / 64⌉ × 8 | 512 B |
| ボイス終了理由 | max_sources × 1 | 4 KB |
| 仮想化状態ビットセット (+ 制御側の前回値) | 2 × ⌈max_sources / 64⌉ × 8 | 1 KB |
| ループ回数カウンタ (購読時のみ、+ 前回値) | 2 × max_sources × 2 | 16 KB (未購読時 0) |
| エミッター解放ビットセット | ⌈max_emitters / 64⌉ × 8 | 128 B |
| サウンド → 制御 小リング | 512 × 16 | 8 KB |
| Playing 終了ビットセット (制御 → ゲーム) | ⌈max_playing / 64⌉ × 8 | 512 B |
| 制御 → ゲーム 小リング | 512 × 16 | 8 KB |
| **合計** | | **約 22 KB** (ループ回数購読時 約 38 KB) |

0.2.x のイベントリング (`(2 × max_sources + 32) × 16 B` ≈ 131 KB) から約 1/6。

## 新しい種類を追加するときの基準

| 性質 | 仕組み |
|---|---|
| 1 ボイス / 1 Playing につき高々 1 回 (ライフサイクル) | ビットセット |
| 状態が行き来する | 状態ビットセット + 差分 |
| 回数が問題で、高頻度になりうる | カウンタ + 差分 (購読時のみ確保) |
| 低頻度で、内容を運ぶ必要がある | 小リング |
| 毎フレームの連続値 (メーター等) | Notification に乗せない。プロファイラ (triple buffer、遅延確保) を使う |

## 0.2.x からの変更点

| 0.2.x | 0.3.x |
|---|---|
| `event` モジュール / `Event` / `poll_events()` / `set_event_sink()` | `notification` / `Notification` / `poll_notifications()` / `set_notification_sink()` |
| イベントリング 1 本 (容量 `2 × max_sources + 32`、溢れるとスロットリーク) | 終了ビットセット + 状態ビットセット + 小リング (ボイス終了は取りこぼさない) |
| `SourceFinished` + `SourceDespawned` の 2 件 | `VoiceEnded { reason }` 1 件 |
| `CallbackRegistry` (core が関数ポインタ / クロージャを保持し呼ぶ) | core は通知を返すだけ。振り分けはラッパー |
| daemon `SubscribeEvents` / `EngineEvent` | `SubscribeNotifications` / `Notification` |
| `stop_all()` はコールバックを呼ばない | `VoiceEnded { reason: StopAll }` が全ボイスに出るので、ラッパー側で一様に扱える |
