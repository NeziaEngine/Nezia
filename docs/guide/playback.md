# 音の再生

最も基本的なユースケース。SE やボイスを 1 回鳴らす。

## ロードとアンロード

```rust
let buf = engine.load("assets/explosion.wav")?;
// ...
engine.unload(buf); // bool（既にアンロード済みなら false）
```

ロードは I/O とデコードを伴うため、可能なら起動時にまとめて行う。

## Clip を登録して再生する

再生は 2 段階で行う。

1. 「どう鳴らすか」(音量・ピッチ・ループ・優先度・出力バス・3D 設定) を **Clip** として 1 度だけ登録する。
2. 登録した Clip を **エミッター** 上で再生する。位置を持たない音 (UI・BGM) は
   `global_emitter()` で鳴らす。

```rust
use nezia::ClipParams;

// 起動時: Clip を登録 (既定値は 2D・音量 1・ピッチ 1・ループなし・優先度 128・マスター出力)
let explosion = engine.register_clip(&ClipParams::new(buf)).unwrap();

// 再生時
let global = engine.global_emitter();
let playing = engine.play_sound(explosion, global, /* volume_scale */ 1.0, /* pitch_scale */ 1.0);
```

- `volume_scale`: Clip の音量に掛ける倍率（線形、0.0〜）。1.0 でそのまま、0.5 で約 -6 dB。
- `pitch_scale`: Clip のピッチに掛ける倍率。1.0 でそのまま、0.5 で 1 オクターブ下、2.0 で 1 オクターブ上。
- 戻り値は `Option<PlayingId>`（この再生 = Playing のハンドル）。エミッター・Clip・バッファが無効、
  または同時発音数・Playing 数の上限で `None`。
- `register_clip` はバッファや出力バスが無効なら `None`。
- 不要になった Clip は `unregister_sound(id)` で登録解除する。鳴っている音には影響しない。

アセットの読み込み単位でまとめて登録する場合は `register_clips(&[ClipParams])` を使う
（入力と同じ順に `Vec<Option<SoundId>>` が返る）。

マスターバス以外に送るには、Clip の `output_bus` に出力先バスを指定する。

```rust
let sfx_bus = engine.create_bus(1.0).unwrap();
let mut params = ClipParams::new(buf);
params.output_bus = Some(sfx_bus);
let explosion_sfx = engine.register_clip(&params).unwrap();
let _ = engine.play_sound(explosion_sfx, engine.global_emitter(), 1.0, 1.0);
```

エミッター単位で出力バスなどを差し替えたい場合は `set_emitter_override` を使う
（[3D サウンド](spatial.md) を参照）。

## 同時発音

`play_sound` を続けて呼ぶだけでよい。同時発音数には上限があり、超えた呼び出しは `None` を
返す。古い音を間引くような優先度制御は行わないので、上限管理は呼び出し側の責務。

```rust
let global = engine.global_emitter();
let _ = engine.play_sound(explosion, global, 0.6, 1.0);
let _ = engine.play_sound(explosion, global, 0.4, 1.5);
let _ = engine.play_sound(explosion, global, 0.3, 0.75);
```

## ランダム再生 — `register_random`

登録済みの Clip を子に持つ Random Container を登録できる。再生のたびに子が 1 つ選ばれる。

```rust
let step1 = engine.register_clip(&ClipParams::new(buf1)).unwrap();
let step2 = engine.register_clip(&ClipParams::new(buf2)).unwrap();
let footstep = engine.register_random(&[step1, step2]).unwrap(); // 子は 1 個以上・登録済みであること
let _ = engine.play_sound(footstep, engine.global_emitter(), 1.0, 1.0);
```

## 予約再生 — `play_sound_at_frame`

DSP クロック上の時刻を指定して、サンプル精度で再生を始められる。
「N 秒後」は `dsp_frame_after` で作る。

```rust
let at = engine.dsp_frame_after(0.5); // 今から 0.5 秒後
let playing = engine.play_sound_at_frame(explosion, engine.global_emitter(), at, 1.0, 1.0);
```

- `start_dsp_frame` が `0` または過去の時刻なら即時再生。
- 予約中の再生は `stop_playing` で取り消せる。

## 鳴っている音の制御 — `PlayingId`

`play_sound` が返す `PlayingId` で、鳴っている音を後から操作する。ゲームはボイスを直接扱わない
（`play_sound` の Playing はボイスが 1 つ）。終わった Playing への操作は `false` を返すだけで安全。

```rust
if let Some(p) = playing {
    let _ = engine.set_playing_volume(p, 0.5);
    let _ = engine.pause_playing(p);
    let _ = engine.resume_playing(p);
    engine.stop_playing(p, 0.2); // 0.2 秒でフェードアウトして停止 (0.0 で即時)
}
```

- `set_playing_volume / pitch / loop / priority`、`seek_playing`、`pause_playing` / `resume_playing`。
- `stop_playing(p, fade_seconds)` で停止。まとめて止めるなら `stop_playing_many(&ps, fade_seconds)`。
- エミッター単位なら `stop_emitter(e, fade_seconds)` / `pause_emitter(e)` / `resume_emitter(e)`。
- 再生と Playing への操作 (音量・ピッチ・位置・Send・エフェクトなど) は要求として積まれ、
  `update()` (`poll_notifications()` の先頭でも行う) で呼んだ順に当たる。同じフレームの
  `play_sound` の直後に `set_playing_volume` を呼んでも、ボイスが出来てから効く。
- 停止・一時停止は要求を積まず (直接経路) 次のコールバックで効く。停止は「それより前に呼んだ再生」だけに効くので、
  同じフレームで `stop_playing(old, 0.0)` → `play_sound(...)` と呼べば鳴らし直しになる。
- `is_playing_alive(p)` は再生直後から `true`、`EventEnded` が `poll_notifications` で届いた後は `false`。
- `play_sound` が `None` を返すのは、エミッター・サウンドが無効か Playing の上限のときだけ。
  ボイスの上限・解放済みのバッファなど `update()` で分かる失敗は、Playing がボイスを持たないまま
  `EventEnded` で終わる (`VoiceEnded` は届かない。`dropouts().dropped_play_calls` で数えられる)。

## 再生終了を知る — 通知

終了を検知したい場合は、`play_sound` が返したハンドルと `poll_notifications` で届く
`Notification::EventEnded` を突き合わせる。

```rust
use nezia::Notification;

let playing = engine.play_sound(explosion, engine.global_emitter(), 1.0, 1.0);

// ゲームループで…
engine.poll_notifications(|n| {
    if let Notification::EventEnded { playing: p } = n {
        if Some(p) == playing {
            // 終わった
        }
    }
});
```

注意点:

- 通知は `poll_notifications()` を呼んだスレッドで処理される。
- 終わり方（自然終了 / 停止 / `stop_all` / 発音失敗）は、先に届く
  `VoiceEnded { playing, reason }` の `reason` で区別できる。
- 詳細は [通知とコールバック](callbacks.md) を参照。

## マスター音量

```rust
engine.set_volume(0.5); // マスターバスの gain を変更
```

`set_volume(v)` は内部的に `set_bus_gain(master_bus, v)` と等価。
バス側の API（[バスとルーティング](bus.md)）でも同じことができる。

## 全停止

```rust
engine.stop_all();
```

すべてのソースを即座に停止する。停止したボイスには `reason = StopAll` の `VoiceEnded` が、続いて Playing の `EventEnded` が届く。
シーン遷移やポーズ画面の切り替えに使う。
