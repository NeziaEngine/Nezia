# API リファレンス

`nezia` クレートが公開している型とメソッドの一覧。
シグネチャは `crates/core/src/lib.rs` を起点に再エクスポートされている。

## 公開型

| 型 | 役割 |
|---|---|
| `SoundEngine` | サウンドエンジン本体。アプリで 1 個保持する |
| `BufferId` | ロード済みオーディオへのハンドル |
| `EntityId` | バス・3D ソースの実行時ハンドル |
| `AttenuationModel` | 距離減衰モデルの列挙体（`None` / `Linear` / `InverseDistance` / `Exponential`）|

## SoundEngine の主要メソッド

### ライフサイクル

| メソッド | 戻り値 | 説明 |
|---|---|---|
| `new()` | `Result<Self, _>` | エンジンを起動する |
| `poll_notifications(&mut self, f: impl FnMut(Notification))` | `()` | 通知 (ボイス終了など) を取り出して `f` に渡し、コールバックを発火 |

### バッファ

| メソッド | 戻り値 | 説明 |
|---|---|---|
| `load<P: AsRef<Path>>(path)` | `Result<BufferId, _>` | ファイルをロード |
| `unload(BufferId)` | `bool` | バッファを解放 |

### 再生

| メソッド | 戻り値 | 説明 |
|---|---|---|
| `play(buf, vol, pitch)` | `bool` | マスターバスへ fire-and-forget |
| `play_with_callback(buf, vol, pitch, cb)` | `bool` | 自然終了でコールバック発火 |
| `play_to_bus(buf, vol, pitch, bus)` | `bool` | 任意のバスへ再生 |
| `play_to_bus_with_callback(buf, vol, pitch, bus, cb)` | `bool` | 同上 + コールバック |
| `play_with_handle(buf, vol, pitch, bus, looping)` | `Option<EntityId>` | ハンドル付き再生（音量・ピッチ・位置を後から制御可能。1 回の発音インスタンス） |
| `play_with_handle_and_callback(buf, vol, pitch, bus, looping, cb)` | `Option<EntityId>` | 同上 + 自然終了コールバック |
| `set_volume(v)` | `bool` | マスターバスのゲインを変更 |
| `stop_all()` | `bool` | 全ソースを停止（コールバックは呼ばずに解放）|

### バス

| メソッド | 戻り値 | 説明 |
|---|---|---|
| `master_bus()` | `EntityId` | マスターバスを取得 |
| `create_bus(gain)` | `Option<EntityId>` | マスター直下にバスを作成 |
| `create_bus_routed(gain, parent)` | `Option<EntityId>` | 任意の親の下に作成 |
| `destroy_bus(id)` | `bool` | バスを削除（master は不可）|
| `set_bus_gain(id, gain)` | `bool` | バスゲインを設定 |
| `set_bus_muted(id, muted)` | `bool` | バスをミュート |
| `set_bus_output(id, parent)` | `bool` | バスの親を変更（ループは拒否）|

### 3D サウンド

| メソッド | 戻り値 | 説明 |
|---|---|---|
| `set_listener(pos, fwd, up)` | `()` | リスナーの位置・向きを更新（毎フレーム）|
| `set_source_spatial_params(id, model, min, max, rolloff)` | `bool` | 距離減衰の特性を設定 |
| `set_source_spatial_enabled(id, enabled)` | `bool` | 空間演算を有効/無効化 |
| `create_emitter()` / `destroy_emitter(id, stop)` | `Option<EmitterId>` / `bool` | 音を出す主体 (位置を持つ) の生成・破棄 |
| `play_on_emitter(buf, emitter, vol, pitch, bus, looping, priority, spatial)` | `Option<EntityId>` | エミッター上で再生 |
| `batch_set_emitter_transforms(&[EmitterTransform])` | `()` | エミッターの位置・速度・向きを一括更新（毎フレーム）|
| `set_emitter_position / velocity / forward / gain / pitch` | `bool` | エミッター単位の更新 |

## 戻り値の意味

- `bool`: `false` は無効ハンドルや一時的な失敗。panic はしない。
- `Option<EntityId>` / `Result<_, _>`: 容量上限や I/O 失敗を表す。

`#[must_use]` が付いている API は捨てる場合 `let _ = ...` を明示する。

## 呼び出し規約

すべて `&mut self`。同じスレッドから直列に呼ぶ。複数スレッドから同時に呼ばない。

## 関連ドキュメント

- 機能別の使い方: [README](README.md) からたどれる
- 内部設計: [`docs/design/core/`](../design/core/)
