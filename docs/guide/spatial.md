# 3D サウンド

ゲーム空間に配置された音源をリスナーから聴く形で再生する。
距離による音量減衰と、左右への定位（パンニング）を行う。

## 全体の流れ

```rust
use nezia::{AttenuationModel, ClipParams, ClipSpatial, SoundEngine};

// 1. 3D 設定 (距離減衰の特性) を持つ Clip を 1 度だけ登録する
let mut params = ClipParams::new(buf);
params.output_bus = Some(sfx_bus);
params.spatial = Some(ClipSpatial {
    model: AttenuationModel::InverseDistance,
    min_distance: 1.0,
    max_distance: 50.0,
    rolloff: 1.0,
    doppler_level: 0.0, // ドップラーを使わない
    curve: None,
    cone: None,
});
let growl = engine.register_clip(&params).unwrap();

// 2. 音を出す主体 (エミッター) を作り、その上で再生する。位置はエミッターが持つ。
let enemy = engine.create_emitter().unwrap();
let src = engine.play_sound(growl, enemy, 1.0, 1.0).unwrap();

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
| `play_sound(sound, emitter, volume_scale, pitch_scale)` | エミッター上で再生する |
| `set_emitter_position / velocity / forward` | 位置・速度 (ドップラー用)・向き |
| `set_emitter_gain / pitch` | そのエミッターの全ボイスに掛かる音量・ピッチ倍率 |
| `set_emitter_override(id, &EmitterOverride)` | このエミッターで鳴らす音について、Clip の出力バス・ループ・優先度・3D 設定・ドップラー・カーブを上書きする |
| `batch_set_emitter_transforms(&[EmitterTransform])` | 位置・速度・向きをまとめて更新 (毎フレーム用) |
| `global_emitter()` | 位置を持たない音 (UI・BGM) のためのエミッター |

撃ちっぱなしの再生は「`create_emitter` → 位置を設定 → `play_sound` →
`destroy_emitter(id, false)`」で表す。破棄したエミッターのスロットは、音が鳴り終わってから
再利用される。

## ハンドル付き再生 — `play_sound`

```rust
let playing: PlayingId = engine
    .play_sound(growl, enemy, vol, pitch)
    .ok_or("play_sound 失敗")?;
```

`play_sound` はハンドル（`PlayingId`）を返すので、後から音量・空間演算の有効/無効などを変更できる
(位置はエミッター側で変える)。位置を持たない音は `global_emitter()` 上で再生する。
Playing は 1 回の再生を表し、鳴り終わると（または `stop_playing()` で）内部で自動的に解放される。
再生し直したい場合は再度 `play_sound` を呼んで新しいハンドルを取り直す。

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

通常は Clip の `spatial` (`ClipSpatial`) で設定する。鳴っている音の特性を変えたい場合は
`set_playing_spatial_params(playing, model, min, max, rolloff)` で再生ごとに変更できる。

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

## サウンドコーン — 向きのある音

拡声器やキャラクターの声のように、正面でははっきり、後ろでは小さくこもって聞こえる音は、
Clip にコーンを付ける。

```rust
params.spatial = Some(ClipSpatial {
    cone: Some(ClipCone {
        inner_angle: 60.0,   // この範囲では満額 (度、軸をまたいだ全体の角度)
        outer_angle: 180.0,  // ここから外は下の 2 つがそのまま効く
        outer_gain: 0.3,     // 外側の音量
        outer_lpf: 0.5,      // 外側のこもり (0 = なし、1 = 約 200 Hz まで落とす)
    }),
    ..spatial
});
let _ = engine.set_emitter_forward(emitter, npc.forward);
```

- `outer_lpf` を使うと、ステレオの素材はモノラルにして鳴らす。
- 同時に使えるのは `EngineConfig::max_filtered_voices` (既定 512) ボイスまで。超えた分は
  コーンなしで鳴り、`Notification::FilteredVoiceOverflow` が届く。

## 空間演算の有効/無効

3D ソースに対して一時的に空間演算を切ることができる（カットシーンで音だけ前面に
出したいときなど）。

```rust
let _ = engine.set_playing_spatial_enabled(playing, false); // 距離減衰・パンを無効化
let _ = engine.set_playing_spatial_enabled(playing, true);  // 戻す
```

無効時は `vol` * バスゲインのみが適用される（センター定位）。

## サンプル

`crates/core/examples/demo_spatial.rs` に実動するサンプルがある。

```bash
cargo run -p nezia --example demo_spatial
```

内部の数値計算や設計判断は [3D サウンド設計](../design/core/spatial.md) を参照。
