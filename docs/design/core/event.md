# Event 層 (Event / Playing / 時刻付きアクション)

> **0.3.x 目標設計** (2026-12-20 決定)。0.2.x には存在しない。
>
> **実装状況** (作業キュー 9d を 3 分割):
> - **9d-1 済 (core)**: `register_event` / `unregister_event` / `post_event` / `stop_playing` /
>   `is_playing_alive`、アクション 8 種、入れ子 4 段の検査、時刻付きアクション (サウンドスレッド)、
>   Stop のサンプル単位の開始とフェード、通知 `EventEnded` / `UserNotify` / `EventFailed`
>   (FFI の通知の種類 3〜5 も追加)。制御スレッド (9a) はまだ無いので、制御スレッドの処理は
>   メインスレッドが `post_event` / `poll_notifications` の中で行う (同期モード)。
>   設計から変えた点は末尾の「9d-1 の実装メモ」
> - **9d-2 済 (core + FFI)**: `play_sound` / `play_sound_at_frame` は暗黙の Play として Playing ID を返す。
>   ボイス単位の公開 API (`set_source_*` / `seek_source` / `pause_source` / `stop_source` /
>   `is_source_alive` / `source_position` / `add_source_send` など) を Playing 単位 (`set_playing_*` /
>   `seek_playing` / `pause_playing` / `stop_playing` / `stop_playing_many` / `playing_position` /
>   `add_playing_send` など) に置き換えた。`VoiceEnded` はボイスではなく Playing ID を運ぶ。
>   `CallbackRegistry` と `play_sound_native` を削除した。FFI は `nezia_source_*` → `nezia_playing_*`、
>   `nezia_sound_play` が Playing を返す (コールバック引数なし)、Event API (`nezia_event_register` /
>   `nezia_event_unregister` / `nezia_event_post`)、`NeziaEngineConfig` に `max_emitters` / `max_playing`。
>   daemon は proto を変えず、`SourceHandle` に Playing ID を載せる。末尾の「9d-2 の実装メモ」
> - **9d-3 済 (Unity)**: `NeziaAudioSource` は Playing を保持して `nezia_playing_*` で制御し、終了は
>   ラッパーが通知 (`EVENT_ENDED`) を Playing → Source の表で振り分けて受け取る (終了コールバックを廃止)。
>   あわせて core 側の漏れを直した: エフェクトの取り付け先 `EffectTarget::Playing`、プロファイラの行に
>   Playing の index。daemon は 9d-2 で新 API に追従済みで、proto の改名 (`SourceHandle` →
>   `PlayingHandle`、`SubscribeEvents` → `SubscribeNotifications`) と Event 系の通知の配信は項目 10-3 で済

**Event** はゲームが呼ぶ **アクションのリスト**。ゲームはエミッター上で Event を呼び、
Event が決められた種類のアクションを実行する (Wwise 型、
[core CONCEPT.md「再生モデル」](CONCEPT.md#再生モデル--event--エミッター--サウンドオブジェクト--notification))。
エンジンからの通知は **Notification** ([notification.md](notification.md)) で、名前で区別する。

| 構造 | スレッド | ECS 上の分類 |
|---|---|---|
| `EventWorld` | 制御 | アセットの登録簿 (Event の定義) |
| `PlayingWorld` + `PlayingSystem` | 制御 | ECS (実行中の Event インスタンス、`update()` ごとに一括処理) |
| `TimedActionWorld` + `TimedActionSystem` | サウンド | ECS (時刻付きアクション、コールバックごとに一括処理) |

## Event の定義 (`EventWorld`)

- **見出し**: アクション配列の中の範囲 (開始位置 u32 + 長さ u16) + フラグ + 入れ子の深さ。1 件 8 B。
- **アクション**: 全 Event のアクションを 1 本の平らな配列に並べる。`Copy` な enum、**16 B 以内**
  (`size_of` をコンパイル時に検査)。

### アクション (0.3.x は 8 種類)

| アクション | ペイロード | 対象 |
|---|---|---|
| `Play` | サウンドオブジェクト、遅延 | Event を呼んだエミッター |
| `Stop` | 対象 (このサウンド / エミッター全体 / 全体)、フェード、遅延 | 既定は呼んだエミッター、「全体」も選べる |
| `Pause` / `Resume` | 同上 | 同上 |
| `Seek` | 対象のサウンド、位置、遅延 | 呼んだエミッター |
| `ApplySnapshot` | Snapshot、フェード、遅延 | **常に全体** (ミックスは全体のもの) |
| `Notify` | ユーザーが決めるタグ (u32)、遅延 | ゲームに `UserNotify` を通知 |
| `PostEvent` | Event、遅延 | 同じエミッター |

- 「エミッター」は Unity では GameObject のこと ([emitter.md](emitter.md))。
- **アクションの種類は、結果ごとに正規の経路を 1 本だけ持つ** (C')。ミックスの変更は Snapshot
  経由のみ、連続的な変化 ([ゲームパラメータ](game-parameter.md)) は 0.3.x では入れない。種類は「既存の経路で
  表現できない実例が出たとき」だけ追加する。

### 登録時の検査

- **参照先 (サウンドオブジェクト・`PostEvent` で呼ぶ Event・Snapshot) は先に登録されていなければならない**。
  参照関係は構造上 DAG になり、循環は起きない。
- 入れ子の深さを登録時に計算して見出しに持ち、**4 段を超える Event は登録を拒否** する。

## `PostEvent(event, emitter)` の流れ

```
ゲームスレッド
  Playing ID を即座に発行 (世代付きスロット)
  DSP 時刻 (AtomicU64) を 1 回読み、通し番号と一緒にコマンドに刻む
  コマンドバッファに積む → Playing ID を返す
      │ (フレーム単位で受け渡し)
制御スレッド (update)
  PlayingWorld に登録
  アクションを展開 (入れ子の PostEvent もここで再帰的に展開する):
    実行時刻 = 刻んだ DSP 時刻 + 遅延の合計 (絶対フレームへ確定)
    Play    → サウンドオブジェクトを解決 (Container をたどって Clip を選ぶ)
              → ボイスのスロットを割り当て、voice_playing[slot] = Playing を記録
              → 再生コマンド 1 件 (遅延があれば予約状態のボイスとして PlayScheduled 経路)
    その他  → 遅延なし: サウンドスレッドへのコマンド / 遅延あり: TimedActionWorld へ
    Notify  → 遅延なし: 制御 → ゲームの小リング / 遅延あり: TimedActionWorld へ
```

- **ボイスのスロットは制御スレッドが持つ**。ゲームスレッドが持つ ID はエミッターと Playing だけ。
- **相対遅延の基準は、ゲームスレッドが `PostEvent` を呼んだ時点の DSP 時刻**。
  制御スレッドが処理するまでの待ち (最大 1 フレーム + 数十 µs) に関係なく、
  「呼んだ時刻から正確に N 秒後」になる。処理が遅れて指定時刻を過ぎていた場合は、
  PlayScheduled の既存の決まりどおり即時実行する ([scheduling.md](scheduling.md))。
- **入れ子と Container は投稿時に解決する**。遅延付きの `PostEvent` の先で鳴る音や、
  Random / Switch の選択も、親を呼んだ時点で決まる (Switch は投稿時の値)。Wwise は発火時点の
  値を使うので、遅延中に Switch が変わったときだけ結果が違う。必要になったら、そのアクションだけ
  制御スレッドで発火時に解決する拡張で対応する。

### 暗黙の Play / Stop

- `play_sound(sound, emitter)` は `EventWorld` に登録せず、「`Play` 1 つだけの Event」として
  同じ経路を通る。Playing ID も Notification も Event と同じように扱える。
- `stop_sound(sound, emitter)` は直接経路の停止 ([threading.md](threading.md))。
- 統合層の `NeziaAudioSource.Play()` は自分のサウンドの暗黙の Play を呼ぶ。

## 時刻付きアクション (`TimedActionWorld`、サウンドスレッド)

遅延付きのアクションは **すべてサウンドスレッドで、DSP フレームを指定して実行** する。
制御スレッドのタイマーでは精度が制御スレッドの周期 (約 5 ms) に落ちるため。

| アクション | 精度 | 仕組み |
|---|---|---|
| `Play` | **サンプル単位** | 既存の PlayScheduled。予約状態のボイスを先に生成し、指定フレームから鳴らす |
| `Stop` | **サンプル単位** | ボイスの SoA に「停止するフレーム」(u64) を足し、ミックス時にそのフレームで止めてフェードを始める |
| `Pause` / `Resume` / `Seek` / `ApplySnapshot` | コールバック単位 | 遅延なしで呼んだときと同じ精度 (遅延のために落ちることはない) |
| `Notify` | コールバック単位 | その時刻にサウンドスレッドが小リングで通知 |

- 事前確保した SoA (実行フレーム u64、アクション本体、Playing、順序番号)。
  **1024 件 × 24 B ≈ 24 KB**。
- `TimedActionSystem` はコールバックごとに、そのコールバックの範囲に入った時刻のアクションを
  実行する (1024 件の時刻比較を SIMD で、1 µs 程度)。
- **実行の直前に停止番号を確認** し、止めた Playing のアクションは捨てる。止めたはずの Event が、
  遅延していた Play で鳴り直すことはない。
- 溢れた場合は、その Event に `EventFailed { reason: TimedActionOverflow }` を通知する。

## 実行中の Event (`PlayingWorld`、制御スレッド)

| SoA (Playing スロットごと) | 型 |
|---|---|
| Event | u32 |
| エミッターのスロット | u32 |
| 生きているボイス数 | u16 |
| 未実行の時刻付きアクション数 | u16 |
| 状態フラグ | u8 |
| 順序番号 | u32 |

**`PlayingSystem::update()`** (制御スレッドの `update()` ごと):

1. サウンドスレッドの終了ビットセットを取り出し、`voice_playing[slot]` を引いてボイス数を減らす (一括ループ)。
2. 時刻付きアクションの実行済み通知を反映し、未実行数を減らす。
3. 「ボイス数 = 0 かつ 未実行 = 0」になった Playing について、**ゲームスレッドへの終了ビット** を
   立てる。ゲームスレッドはそれを読んで ID を回収し、`EventEnded` を通知する。

- ゲームが直接経路で Playing を止めた場合、制御スレッドも同じ停止ビットを読み、その Playing の
  未展開の処理を捨てる。

## コールバック

core は Playing 単位で「終了ビット」と「通知の小リング」を出すだけ。ゲーム側の関数を呼ぶ
振り分けは統合層が Playing ID → delegate の表で行う (薄いラッパー原則の明示的な例外、
[notification.md](notification.md#コールバックはラッパーが振り分ける-薄いラッパー原則の例外))。
0.2.x のボイス単位のコールバックトークン (`CallbackRegistry`) は廃止する。

## メモリ

| 構造 | スレッド | 確保 | バイト数 |
|---|---|---|---|
| Event の見出し + アクション | 制御 | 登録量に比例 | 例: 2,000 件 × 平均 2 アクション ≈ 80 KB |
| `PlayingWorld` | 制御 | 固定 (max_playing = 4096) | 約 20 B × 4096 ≈ 80 KB |
| `voice_playing[slot]` | 制御 | 固定 (max_sources) | 4 B × 4096 = 16 KB |
| Playing 終了ビットセット (制御 → ゲーム) | 共有 | 固定 | 512 B |
| `TimedActionWorld` | サウンド | 固定 (1024) | 約 24 KB |
| ボイスの停止フレーム | サウンド | 固定 (max_sources) | 8 B × 4096 = 32 KB |
| ゲームスレッドの Playing ID 割り当て | ゲーム | 固定 (max_playing) | 8 B × 4096 = 32 KB |

0.2.x の `CallbackRegistry` (max_sources スロット) は廃止され、`PlayingWorld` に置き換わる。

## 9d-1 の実装メモ

- **アクションの格納**: 本体 (`ActionDef`) を 16 B 以内に収め (コンパイル時に検査)、遅延 (秒、f32) は
  同じ並びの別の配列に持つ。1 件あたり 20 B。`Stop` などの「どのサウンドでもよい」は `SoundId` の
  番兵値で表す。解除時は平らな配列を詰め直す (登録・解除はロード単位の低頻度操作)。
- **入れ子の展開**: `post_event` の中で再帰的に展開する。遅延は親の `PostEvent` までの合計に足す。
- **Playing の終了判定**: Playing ごとに「生きているボイス数」と「サウンドスレッドへ送った
  アクション数」を持ち、サウンドスレッドが実行 (または破棄) するたびに共有カウンタ (`AtomicU16`) を
  増やす。poll は **カウンタを先に読んでから** 小リングを取り出すので、`UserNotify` より先に
  `EventEnded` が届くことはない。即時のアクション (遅延 0) もサウンドスレッドへ送って同じく数える。
  遅延なしの `Notify` だけはメインで直接、次の poll に積む。
- **時刻付きアクションの表**: 1 件 32 B (フレーム 8 + アクション 16 + Playing 4 + エミッター 4) +
  登録順 4 B。取り出しは事前確保した作業領域でソートし、確保しない。
- **Stop のフェード**: 停止の開始はサンプル単位 (フェードなしならそのフレームで切る)。フェード中の
  ゲインはコールバックの終わりの時刻で決め、途中は直線でつなぐ ([source.md](source.md#音量を滑らかにつなぐ))。
  終わりを含むコールバックで 0 まで下げ切ってから止める。
  ボイスに足した SoA は停止フレーム (u64) + フェード長 (u32) + Playing (u32) + サウンド (u32)。
- **取り消し**: `stop_playing` はその Playing のボイスを止め、未実行のアクションを捨てる。
  `StopAll` はすべて捨てる。**エミッターの破棄でも、そのエミッターで呼ばれた未実行のアクションを
  捨てる** (スロットが再利用されたとき別のエミッターに効かないように)。
- **Seek** はバッファの時間軸の秒で指定する。ストリーミングのボイスは位置をワーカが持つので、
  9d-1 では動かさない。

## 9d-2 の実装メモ

- **Playing のボイスの一覧**: `PlayingWorld` に「Playing の最初のボイス」(Playing ごと u32) と
  「同じ Playing の次のボイス」(ボイスのスロットごと u32) を足し、片方向リストでつなぐ
  (4 B × 4096 × 2 = 32 KB)。ボイスが終わるとリストから外す (1 つの Playing のボイスは少ないので
  先頭からたどる)。Playing 単位の制御は、このリストをたどってボイスごとに既存の内部処理を呼ぶ。
- **暗黙の Play**: `play_sound` は Playing を 1 件確保してボイスを 1 つ結び付ける。発音に失敗したら
  Playing をその場で返し、通知は出さない (`None` を返した ID の `EventEnded` は届かない)。
- **`VoiceEnded { playing, reason }`**: ゲームはボイスの ID を持たないので、ボイスを生んだ Playing を
  載せる。暗黙の Play ではボイスが 1 つなので、終わり方の理由 (自然終了 / 停止 / StopAll / 発音失敗) は
  これで分かる。同じ Playing の `EventEnded` より先に届く。
- **終わった Playing への操作** は何もせず `false` (FFI は `InvalidHandle`)。`playing_position` は
  `poll_notifications` で取り込んだ状態から返すので、再生直後 (まだ取り込まれていない) は `None`。
- **`set_playing_volume` / `set_playing_pitch`** はボイスの最終値を書く (Clip の値を含む)。0.2.x の
  `set_source_volume` と同じ意味で、Unity のドロップイン互換 (`useClipDefaults=false`) はこれに乗る。
- **Playing 起点の Send** は Playing の最初のボイスに付く (暗黙の Play ではボイスが 1 つ)。
- **一括停止** (`stop_playing_many`) は 1 コマンドに最大 64 件の Playing を詰める (`[u32; 64]`)。
  旧 `StopSourceMany` / `StopSource` コマンドは削除した (停止は Playing 単位の `StopPlaying` だけ)。

