# はじめに

NEZIA ENGINE をプロジェクトに組み込み、最初の音を鳴らすまでの手順。

## 動作要件

- Rust edition 2024 が利用可能なツールチェイン
- macOS / Windows / Linux

## 依存に追加する

```toml
[dependencies]
nezia = { path = "crates/core" }
```

外部プロジェクトから使う場合は git 依存などに置き換える。

## 最小構成: 音を鳴らす

```rust
use std::time::Duration;

use nezia::{ClipParams, Notification, SoundEngine};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut engine = SoundEngine::new()?;
    let buf = engine.load("assets/explosion.wav")?;

    // 「どう鳴らすか」を Clip として登録し、グローバルエミッター上で再生する
    let clip = engine.register_clip(&ClipParams::new(buf)).ok_or("register_clip 失敗")?;
    let playing = engine
        .play_sound(clip, engine.global_emitter(), 1.0, 1.0)
        .ok_or("play_sound 失敗")?;

    let mut finished = false;
    while !finished {
        engine.poll_notifications(|n| {
            if let Notification::EventEnded { playing: p } = n {
                finished |= p == playing;
            }
        });
        std::thread::sleep(Duration::from_millis(16));
    }
    Ok(())
}
```

対応フォーマットは WAV / MP3 / FLAC / Ogg Vorbis。

## ゲームループでの使い方

毎フレームの末尾で `poll_notifications()` を呼ぶ。
`play_sound` などの呼び出しは要求を積むだけで、`poll_notifications()` (の先頭で行う `update()`) が
まとめてサウンドスレッドへ送る。これを忘れると音が鳴らず、通知 (再生終了など) も届かない
（公式 Integration を使う場合は内部で吸収されるため不要）。フレームの途中で送りたいときは
`update()` を呼ぶ。

`EngineConfig { update_mode: UpdateMode::Async, .. }` で起動すると、要求の解決と通知の処理を NEZIA の
制御スレッドが行う (ゲームスレッドの負担が「要求を積むだけ」になる。ゲームエンジン統合向け)。
その場合も毎フレーム `poll_notifications()` を呼んで通知を受け取る (呼ぶと制御スレッドが起き、
そのフレームの要求をすぐ送る)。

```rust
loop {
    // ... ゲームの更新処理 ...

    engine.set_listener(player_pos, player_forward, player_up);
    engine.batch_set_emitter_transforms(&emitter_transforms);

    engine.poll_notifications(|_| {}); // ← 毎フレーム必須
}
```

`SoundEngine` はアプリ起動時に 1 つ生成し、終了まで保持する。drop すると音が止まる。

## 戻り値の扱い

多くのメソッドは `bool` または `Option` を返す。`false` / `None` のときは無効なハンドルや
一時的な失敗を意味し、panic はしない。安全に無視できる。

```rust
if engine.play_sound(clip, engine.global_emitter(), 1.0, 1.0).is_none() {
    // 失敗した（clip が無効など）
}
```

`#[must_use]` が付いているので、捨てたいときは `let _ = ...` を明示する。

## 次に読むもの

- [基本概念](concepts.md) — バッファ・Clip・ソース・バスの関係と ID の意味
- [音の再生](playback.md) — 再生 API の詳細
