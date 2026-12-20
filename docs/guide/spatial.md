# 3D サウンド

ゲーム空間に配置された音源をリスナーから聴く形で再生する。
距離による音量減衰と、左右への定位（パンニング）を行う。

## 全体の流れ

```rust
use nezia::{SoundEngine, AttenuationModel, SpawnSpatialInit};

// 1. 音を出す主体 (エミッター) を作り、その上で再生する。位置はエミッターが持つ。
let enemy = engine.create_emitter().unwrap();
let src = engine
    .play_on_emitter(buf, enemy, 1.0, 1.0, sfx_bus, false, 128, SpawnSpatialInit::NONE)
    .unwrap();

// 2. 距離減衰の特性を 1 度だけ設定
engine.set_source_spatial_params(
    src,
    AttenuationModel::InverseDistance,
    /* min_distance */ 1.0,
    /* max_distance */ 50.0,
    /* rolloff      */ 1.0,
);

// 3. 毎フレーム、リスナーとエミッターの位置を更新
loop {
    engine.set_listener(player_pos, player_forward, player_up);
    engine.set_emitter_position(enemy, enemy_pos);
    engine.poll_notifications(|_| {});
}
```

## エミッター — 音を出す主体

位置・速度・向きは、ボイス (1 回の発音) ではなく **エミッター** が持つ。1 つのエミッターで
複数の音を同時に鳴らしても、位置の更新は 1 回で済む (Wwise の Game Object に当たる)。

| API | 説明 |
|---|---|
| `create_emitter()` | エミッターを作る。上限は `EngineConfig::max_emitters` (既定 1024) |
| `destroy_emitter(id, stop)` | 破棄する。`stop = false` なら鳴っている音を最後まで鳴らす |
| `play_on_emitter(buf, emitter, …)` | エミッター上で再生する |
| `set_emitter_position / velocity / forward` | 位置・速度 (ドップラー用)・向き |
| `set_emitter_gain / pitch` | そのエミッターの全ボイスに掛かる音量・ピッチ倍率 |
| `batch_set_emitter_transforms(&[EmitterTransform])` | 位置・速度・向きをまとめて更新 (毎フレーム用) |
| `global_emitter()` | 位置を持たない音 (UI・BGM) のためのエミッター。`play_with_handle` などはここで鳴る |

撃ちっぱなしの再生は「`create_emitter` → 位置を設定 → `play_on_emitter` →
`destroy_emitter(id, false)`」で表す。破棄したエミッターのスロットは、音が鳴り終わってから
再利用される。

## ハンドル付き再生 — `play_on_emitter` / `play_with_handle`

```rust
let src: EntityId = engine
    .play_on_emitter(buf, enemy, vol, pitch, output_bus, false, 128, SpawnSpatialInit::NONE)
    .ok_or("play_on_emitter 失敗")?;
```

`play` と違ってハンドル（`EntityId`）を返すので、後から音量・空間演算の有効/無効などを変更できる
(位置はエミッター側で変える)。`play_with_handle` はグローバルエミッター上で再生する。
Source は 1 回の発音インスタンスを表し、鳴り終わると（または `stop_source()` で）内部で自動的に解放される。
再生し直したい場合は再度 `play_with_handle` を呼んで新しいハンドルを取り直す。

## リスナー — `set_listener`

毎フレーム、聴き手の位置と向きを通知する。

```rust
engine.set_listener(
    /* position */ [px, py, pz],
    /* forward  */ [fx, fy, fz], // 正規化済みであること
    /* up       */ [ux, uy, uz], // 正規化済みであること
);
```

- `forward` と `up` は正規化してから渡す。
- 毎フレーム呼んで良い（負荷を気にする必要はない）。
- 右方向ベクトルは `cross(forward, up)` から自動計算される。

## 距離減衰モデル

`AttenuationModel` で 4 種類から選ぶ。

| モデル | 式（概略） | 用途 |
|---|---|---|
| `None` | 距離に依らず一定 | UI 効果音 / BGM |
| `Linear` | `1 - rolloff * (d - min)/(max - min)` | 直感的に減衰させたい |
| `InverseDistance` | `min / (min + rolloff * (d - min))` | OpenAL 互換、自然な減衰 |
| `Exponential` | `(d / min) ^ -rolloff` | より急峻な減衰 |

- `min_distance`: これより内側ではフルゲイン。
- `max_distance`: これより外側はクランプ（モデルによる）。
- `rolloff`: 減衰の強さ。1.0 を基準に調整。

設定はソースごとに 1 回だけで良い（パラメータが変わらない限り）。

## 位置の更新 — `batch_set_emitter_transforms`

エミッターが多数ある場合、位置更新は **まとめて** 1 度に渡す。

```rust
let transforms: Vec<EmitterTransform> = enemies.iter()
    .map(|e| EmitterTransform {
        emitter: e.emitter,
        position: e.world_position,
        velocity: e.velocity,   // ドップラーを使わないなら [0.0; 3]
        forward: e.forward,     // サウンドコーンを使わないなら [0.0, 0.0, 1.0]
    })
    .collect();
engine.batch_set_emitter_transforms(&transforms);
```

- 値は共有メモリに直接書かれ、次のオーディオコールバックで反映される (リングに積まないので詰まらない)。
- 渡した分だけ更新される (前回の値は保持される)。動いたエミッターだけ渡せばよい。
- 破棄済み・無効なエミッターの要素は無視される。

## 空間演算の有効/無効

3D ソースに対して一時的に空間演算を切ることができる（カットシーンで音だけ前面に
出したいときなど）。

```rust
engine.set_source_spatial_enabled(src, false); // 距離減衰・パンを無効化
engine.set_source_spatial_enabled(src, true);  // 戻す
```

無効時は `vol` * バスゲインのみが適用される（センター定位）。

## サンプル

`crates/core/examples/demo_spatial.rs` に実動するサンプルがある。

```bash
cargo run -p nezia --example demo_spatial
```

内部の数値計算や設計判断は [3D サウンド設計](../design/core/spatial.md) を参照。
