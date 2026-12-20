# 通知とコールバック

サウンドスレッドで起こったこと（再生終了など）をメインスレッドで受け取る仕組み。

## 毎フレーム `poll_notifications()` を呼ぶ

```rust
use nezia::{EndReason, Notification};

loop {
    // ... ゲームの更新 ...
    engine.poll_notifications(|n| match n {
        Notification::VoiceEnded { voice, reason } => {
            println!("{voice:?} が終わった: {reason:?}");
        }
        _ => {}
    });
}
```

- 溜まった通知を取り出して、クロージャに 1 件ずつ渡す。通知が要らなければ `|_| {}` でよい。
- 呼ばないと、終わったボイスのスロットが回収されず、コールバックも呼ばれない。
- 通知とコールバックは `poll_notifications()` を呼んだスレッドで実行される。軽い処理に留めること。

公式 Integration（Unity / Unreal / Bevy 等のバインディング）ではこの呼び出しを
ホストの更新ループにフックして吸収しているため、利用者が自分で呼ぶ必要はない。
core を直接使う場合のみ自前のループに組み込むこと。

## 通知の種類

| 通知 | いつ |
|---|---|
| `VoiceEnded { voice, reason }` | ボイスが終わった。`reason` は `Finished`（自然終了）/ `Stopped`（停止）/ `StopAll` / `Failed`（同時発音数の上限などで発音できなかった） |
| `StreamingUnderrun { buffer }` | ストリーミングの読み込みが再生に追いつかなかった |
| `CaptureOverflow { dropped_samples }` | マスター出力キャプチャのリングが溢れた |

ボイスの終了は取りこぼさない（溢れる心配がない）。

## コールバックの登録

`play_with_callback` / `play_to_bus_with_callback` でクロージャを渡す。

```rust
let on_finish = move || {
    println!("再生終わった");
};
engine.play_with_callback(buf, 1.0, 1.0, false, on_finish);
```

- クロージャは `FnOnce + Send + 'static`。
- 引数なし・戻り値なし。状態を伝えたいなら `Arc<AtomicBool>` などで共有する。

## 呼ばれるケース・呼ばれないケース

| ケース | 呼ばれる？ |
|---|---|
| 音が最後まで再生され、自然終了 | ✅ |
| `stop_source()` / `stop_all()` で打ち切り | ❌（解放はされる） |
| 同時発音数の上限で再生開始失敗 | ❌（`play_*` が `false` / `None` を返す） |
| バスやバッファ無効で `play_*` が `false` | ❌（そもそも登録されない） |

つまり「終わったら必ず呼ぶ」ではなく「自然終了したら呼ぶ」コールバック。
終わり方をすべて知りたい場合は `VoiceEnded` の `reason` を見る。
内部の仕組みは [Notification 設計](../design/core/notification.md) を参照。
