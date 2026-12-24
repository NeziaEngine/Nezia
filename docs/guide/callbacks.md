# 通知とコールバック

サウンドスレッドで起こったこと（再生終了など）をメインスレッドで受け取る仕組み。

## 毎フレーム `poll_notifications()` を呼ぶ

```rust
use nezia::{EndReason, Notification};

loop {
    // ... ゲームの更新 ...
    engine.poll_notifications(|n| match n {
        Notification::EventEnded { playing } => {
            println!("{playing:?} が終わった");
        }
        _ => {}
    });
}
```

- 溜まった通知を取り出して、クロージャに 1 件ずつ渡す。通知が要らなければ `|_| {}` でよい。
- 呼ばないと、終わったボイス・Playing のスロットが回収されず、通知も届かない。
- 通知の処理は `poll_notifications()` を呼んだスレッドで実行される。軽い処理に留めること。

公式 Integration（Unity / Unreal / Bevy 等のバインディング）ではこの呼び出しを
ホストの更新ループにフックして吸収しているため、利用者が自分で呼ぶ必要はない。
core を直接使う場合のみ自前のループに組み込むこと。

## 通知の種類

| 通知 | いつ |
|---|---|
| `EventEnded { playing }` | Playing が終わった（ボイスも遅延付きのアクションもすべて片付いた）|
| `VoiceEnded { playing, reason }` | Playing のボイスが 1 つ終わった。`reason` は `Finished`（自然終了）/ `Stopped`（停止）/ `StopAll` / `Failed`（同時発音数の上限などで発音できなかった） |
| `UserNotify { playing, tag }` | Event の `Notify` アクションが実行された |
| `EventFailed { playing, reason }` | Event のアクションを実行できなかった（遅延付きアクションの表が満杯、`post_event_by_name` の名前が未登録）|
| `StreamingUnderrun { buffer }` | ストリーミングの読み込みが再生に追いつかなかった |
| `CaptureOverflow { dropped_samples }` | マスター出力キャプチャのリングが溢れた |

- ボイス・Playing の終了は取りこぼさない（溢れる心配がない）。
- `VoiceEnded` は、その Playing の `EventEnded` と同じ poll か、それより前の poll で届く。
- `play_sound` の Playing はボイスが 1 つなので、終わり方は `VoiceEnded` の `reason` で分かる。

## 再生終了を受け取る

core にはコールバックの登録 API はない。`play_sound` / `post_event` が返した `PlayingId` と
通知の `playing` を突き合わせて終了を知る。`PlayingId` からハンドラを引くような
コールバックの振り分けは、呼び出し側（Integration 層）の仕事。

```rust
let playing = engine.play_sound(clip, engine.global_emitter(), 1.0, 1.0);

engine.poll_notifications(|n| match n {
    Notification::VoiceEnded { playing: p, reason } if Some(p) == playing => match reason {
        EndReason::Finished => { /* 自然終了 */ }
        EndReason::Stopped | EndReason::StopAll => { /* 打ち切られた */ }
        EndReason::Failed => { /* 発音できなかった */ }
    },
    Notification::EventEnded { playing: p } if Some(p) == playing => {
        // Playing が片付いた (以後 is_playing_alive は false)
    }
    _ => {}
});
```

## 届くケース・届かないケース

| ケース | `VoiceEnded` の `reason` | `EventEnded` |
|---|---|---|
| 音が最後まで再生され、自然終了 | `Finished` | ✅ |
| `stop_playing()` / `stop_playing_many()` で打ち切り | `Stopped` | ✅ |
| `stop_all()` で打ち切り | `StopAll` | ✅ |
| サウンドスレッド側で発音できなかった（ボイス上限など） | `Failed` | ✅ |
| エミッター・Clip・バッファ無効などで `play_sound` が `None` | ❌（そもそも Playing が作られない） | ❌ |

内部の仕組みは [Notification 設計](../design/core/notification.md)、
Event と Playing は [Event 層](../design/core/event.md) を参照。
