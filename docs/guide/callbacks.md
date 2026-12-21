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
- 呼ばないと、終わったボイスのスロットが回収されず、通知も届かない。
- 通知の処理は `poll_notifications()` を呼んだスレッドで実行される。軽い処理に留めること。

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

## 再生終了を受け取る

Rust API ではクロージャによる終了コールバックは登録しない。`play_sound` が返したハンドルと
`VoiceEnded` の `voice` を突き合わせて終了を知る。

```rust
let voice = engine.play_sound(clip, engine.global_emitter(), 1.0, 1.0);

engine.poll_notifications(|n| {
    if let Notification::VoiceEnded { voice: v, reason } = n {
        if Some(v) == voice {
            match reason {
                EndReason::Finished => { /* 自然終了 */ }
                EndReason::Stopped | EndReason::StopAll => { /* 打ち切られた */ }
                EndReason::Failed => { /* 発音できなかった */ }
            }
        }
    }
});
```

## 届くケース・届かないケース

| ケース | `VoiceEnded` | `reason` |
|---|---|---|
| 音が最後まで再生され、自然終了 | ✅ | `Finished` |
| `stop_source()` で打ち切り | ✅ | `Stopped` |
| `stop_all()` で打ち切り | ✅ | `StopAll` |
| サウンドスレッド側で発音できなかった（ボイス上限など） | ✅ | `Failed` |
| エミッター・Clip・バッファ無効などで `play_sound` が `None` | ❌（そもそもボイスが作られない） | — |

FFI（C ABI）からは `play_sound_native` で C 関数ポインタのコールバックを渡せる。
こちらは自然終了したときだけ、`poll_notifications()` の中で呼ばれる。
内部の仕組みは [Notification 設計](../design/core/notification.md) を参照。
