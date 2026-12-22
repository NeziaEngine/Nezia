# 基本概念

NEZIA ENGINE を使う上で押さえておきたい 5 つの概念。

## BufferId — ロード済みオーディオの参照

`engine.load()` で得られるハンドル。デコード済み PCM データへの参照。

```rust
let buf = engine.load("assets/footstep.wav")?;
```

- 同じファイルを何度ロードしても別の `BufferId` が返る（重複排除はしない）。
- 不要になったら `engine.unload(buf)` で解放する。アンロード後に、そのバッファを使う Clip を
  `play_sound` すると `None` が返る（panic しない）。

## SoundId — 登録済みの Clip（鳴り方の定義）

`BufferId` をそのまま再生することはできない。音量・ピッチ・ループ・優先度・出力バス・3D 設定
といった「どう鳴らすか」を **Clip** として 1 度登録し、得られた `SoundId` を再生する。

```rust
use nezia::{ClipParams, SoundId};

let mut params = ClipParams::new(buf); // 2D・音量 1・ピッチ 1・ループなし・優先度 128・マスター出力
params.volume = 0.8;
let footstep: SoundId = engine.register_clip(&params).unwrap();
```

- 複数の Clip から再生のたびに 1 つ選ぶ Random Container は `register_random(&[SoundId])` で登録する。
- 不要になったら `engine.unregister_sound(id)` で登録解除する。鳴っている音には影響しない。

## EntityId / PlayingId — 実行時ハンドル

ランタイムで生成されるバスは `EntityId`、再生（`play_sound` 1 回分 = **Playing**）は `PlayingId` で識別する。

```rust
let bus: EntityId = engine.create_bus(1.0).unwrap();
let playing: PlayingId = engine.play_sound(footstep, engine.global_emitter(), 1.0, 1.0).unwrap();
```

- 解放されたあとのハンドルを使って操作しても `false` が返るだけで安全。

`BufferId` は「どの音データか」、`SoundId` は「どう鳴らすか」、`EntityId` は「実行中のどのバスか」、
`PlayingId` は「実行中のどの再生か」を表す。

## バス（Bus）

バスは音をまとめて扱うグループ。ゲイン・ミュートを掛けたり、別のバスに送ったりできる。

```
        Master
        /     \
      SFX    Music
     /   \
  Voice  World
```

- `engine.master_bus()` で常に存在するルートバスを取得できる。
- `engine.create_bus(gain)` でマスター直下にバスを作る。
- `engine.create_bus_routed(gain, parent)` で任意の親に繋いで作る。
- `engine.set_bus_output(bus, new_parent)` で繋ぎ替えられる。ループになる繋ぎ方は
  検出して拒否される（`false` を返す）。

詳細は [バスとルーティング](bus.md) を参照。

## ソース（Source）— 鳴っている音 1 つ

実際に音を出している実体を「ソース」と呼ぶ。
ソースは `play_sound(sound, emitter, volume_scale, pitch_scale)` で作る。ゲームはソース（ボイス）を
直接扱わず、`play_sound` が返す Playing を通して操作する（`play_sound` の Playing はボイスが 1 つ）。音は必ず
**エミッター**（音を出す主体、位置を持つ）の上で鳴る。

### 位置を持たない音

UI・BGM のように位置を持たない音は `global_emitter()` 上で鳴らす。
戻り値のハンドルを捨てれば fire-and-forget として使える。鳴り終わったら自動で消える。

```rust
let _ = engine.play_sound(footstep, engine.global_emitter(), 1.0, 1.0);
```

### ハンドルを使った制御

`play_sound` は `PlayingId` を返し、音量・ピッチなどを後から更新できる。
位置はエミッター側で更新する。プレイヤーや敵の足音など、空間内を動く音に使う。

```rust
let enemy = engine.create_emitter().unwrap();          // 音を出す主体 (位置を持つ)
let playing = engine.play_sound(footstep, enemy, 1.0, 1.0).unwrap();
let _ = engine.set_playing_spatial_params(playing, AttenuationModel::InverseDistance, 1.0, 50.0, 1.0);
engine.set_emitter_position(enemy, [10.0, 0.0, 5.0]);
```

Playing は 1 回の再生を表す。バッファ末尾到達 (`looping = false`) または
`stop_playing()` で終わり、`EventEnded` が届いた時点で `PlayingId` は無効化される。
再生し直したい場合は再度 `play_sound` を呼んで新しいハンドルを取り直す
（Unity の `AudioSource.Play()` のように同じインスタンスを再利用するモデルではない）。

詳細は [3D サウンド](spatial.md) を参照。

## 呼び出し規約

`SoundEngine` のメソッドはすべてメインスレッド（同じスレッド）から呼ぶ。
複数スレッドから同時に触らない。
