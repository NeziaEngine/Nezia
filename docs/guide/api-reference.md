# API リファレンス

`nezia` クレートが公開している型とメソッドの一覧。
シグネチャは `crates/core/src/lib.rs` を起点に再エクスポートされている。

## 公開型

| 型 | 役割 |
|---|---|
| `SoundEngine` | サウンドエンジン本体。アプリで 1 個保持する |
| `BufferId` | ロード済みオーディオへのハンドル |
| `EntityId` | バスの実行時ハンドル |
| `PlayingId` | 再生（`play_sound` / `post_event` 1 回分 = Playing）のハンドル |
| `SoundId` | 登録済みサウンドオブジェクト（Clip / Random Container）のハンドル |
| `ClipParams` | Clip（鳴り方の定義）の登録用パラメータ。`ClipParams::new(buf)` で既定値（2D・音量 1・ピッチ 1・ループなし・優先度 128・マスター出力）|
| `ClipSpatial` | Clip の 3D 設定（`model` / `min_distance` / `max_distance` / `rolloff` / `doppler_level` / `curve` / `cone`）|
| `ClipCone` | サウンドコーン（`inner_angle` / `outer_angle` は全体の角度（度）、`outer_gain` は外側の音量、`outer_lpf` は外側のこもり 0〜1）。同時に使えるのは `EngineConfig::max_filtered_voices`（既定 512）ボイスまで。超えた分はコーンなしで鳴り、`FilteredVoiceOverflow` が届く |
| `GameParamId` / `GameParamDef` | ゲームパラメータ（ゲームの値で、鳴っている音を連続的に変える）のハンドルと定義。`GameParamDef::new(min, max, default)` は 0.1 秒で追いかける値。`source` を `Distance` / `Direction` にすると、距離・向きがそのまま値になる |
| `ClipParam` / `GameParamCurveId` / `GameParamTarget` | Clip のつなぎ（どの値を、どのカーブで）。カーブが動かすのは `Volume`（dB）/ `Pitch`（半音）/ `LowPass`（こもり 0〜1、素材はモノラルになる）。バスのエフェクト用は `EffectParam`（パラメータの値そのもの）|
| `GameParamBindingId` | バスの音量・エフェクトのパラメータへのつなぎのハンドル |
| `EmitterId` | エミッター（音を出す主体）のハンドル |
| `EmitterOverride` | エミッター単位で Clip の値を上書きする設定 |
| `Notification` / `EndReason` / `PlayFailReason` | `poll_notifications` で届く通知と、ボイスの終了理由・発音に失敗した理由 |
| `NotificationKind` | 通知の種類 (購読の切り替えに使う。値は FFI の `NEZIA_NOTIFICATION_*` と同じ) |
| `EventId` / `EventAction` | 登録済み Event（アクションのリスト）のハンドルと、そのアクション |
| `AttenuationModel` | 距離減衰モデルの列挙体（`None` / `Linear` / `InverseDistance` / `Exponential`）|

## SoundEngine の主要メソッド

### ライフサイクル

| メソッド | 戻り値 | 説明 |
|---|---|---|
| `new()` | `Result<Self, _>` | エンジンを起動する |
| `with_config(EngineConfig)` | `Result<Self, _>` | 容量と `update_mode` (`Sync` / `Async`: 制御側の処理を回すスレッド) を指定して起動する |
| `EngineConfig::memory_budget(sample_rate, channels)` | `Result<MemoryBudget, _>` | 設定から使うメモリ量を、起動せずに求める（起動時に確保する分・録音を有効にしたとき・プロファイラを有効にしたとき・ゲームパラメータを使ったとき） |
| `update_mode()` | `UpdateMode` | 起動したモード |
| `update(&mut self)` | `()` | このフレームに積んだ要求 (再生・`post_event`・Playing やバスへの操作) を送る (同期: その場で解決、非同期: 制御スレッドを起こす) |
| `poll_notifications(&mut self, f: impl FnMut(Notification))` | `()` | 通知 (再生終了など) を取り出して `f` に渡す (同期: 先に制御側の処理を行う、非同期: 処理済みの通知を受け取り制御スレッドを起こす) |
| `set_notification_enabled(kind, enabled)` | `bool` | 通知の種類ごとの購読を切り替える (既定は頻度の高い `ContainerPicked` / `VoiceStarted` / `VoiceVirtualized` / `VoiceRestored` / `LoopWrapped` 以外を購読)。`VoiceEnded` / `EventEnded` / `BufferLoaded` / `LoadFailed` は常に届き、外そうとすると `false` |
| `is_notification_enabled(kind)` | `bool` | その種類を購読しているか |
| `pending_requests()` | `usize` | まだ `update()` で解決していない要求の数 |

### 非同期ロード

デコードと圧縮をロード用スレッドで行う。使わなければスレッドは作らない。設計は [async-load.md](../design/core/async-load.md)。

| メソッド | 戻り値 | 説明 |
|---|---|---|
| `load_async(LoadSource, LoadOptions)` | `io::Result<LoadId>` | ファイル・バイト列・PCM を非同期にロードする。結果は `BufferLoaded { load, buffer }` か `LoadFailed { load, reason }` の通知で、必ず 1 回届く |
| `wait_load(LoadId)` | `Option<Result<BufferId, LoadFailReason>>` | 終わるまで待つ（順番待ちなら、その場でロードする）。ロード中の音をすぐ鳴らすときに使う。通知は後から届く |
| `cancel_load(LoadId)` | `bool` | やめる。入れ違いで `BufferLoaded` が届くことがある |

### ゲームパラメータ

`ClipParams::add_param(ClipParam)` で Clip につなぐ（4 件まで）。使わなければメモリは 0、最初の登録で約 26 KB
（既定の上限のとき）。同時にカーブを使えるのは `EngineConfig::max_param_voices`（既定 256）ボイスまでで、超えた分は
カーブなしで鳴り、`ParamVoiceOverflow` が届く。

バスの音量とエフェクトのパラメータにもつなげる（合計 `MAX_BUS_PARAMS` = 64 件まで）。バスは全体の値だけを使う。

| メソッド | 戻り値 | 説明 |
|---|---|---|
| `register_game_param(&GameParamDef)` | `Option<GameParamId>` | 値の種類を登録（`EngineConfig::max_game_params`、既定 128 まで） |
| `unregister_game_param(id)` | `bool` | 登録を解除。鳴っている音とバスのつなぎは、そのときの値のまま |
| `find_game_param(LogicalId)` | `Option<GameParamId>` | `GameParamDef::name` に付けた名前から引く。Event やサウンドの名前とは別に扱う |
| `set_game_param(id, 値)` | `bool` | 全体の値を書く。範囲外は丸める |
| `set_emitter_game_param(emitter, id, 値)` | `bool` | エミッターの値を書く（全体の値より優先）。全エミッターの合計で `EngineConfig::max_param_overrides`（既定 512）件まで |
| `set_game_param_by_name(name, 値)` / `set_emitter_game_param_by_name(emitter, name, 値)` | `bool` | 名前で指定して書く。毎フレーム多数書くなら、先に引いた ID を使う |
| `batch_set_emitter_game_param(id, (EmitterId, f32) の列)` | `usize` | 多数のエミッターの値をまとめて書く。書けた数を返す |
| `clear_emitter_game_param(emitter, id)` | `bool` | エミッターの値を外し、全体の値に戻す |
| `create_game_param_curve(target, &[f32])` | `Option<GameParamCurveId>` | 値の範囲に等間隔で並べた縦軸の値から、カーブを作る |
| `destroy_game_param_curve(id)` | `bool` | カーブを破棄。使っている Clip・バスのつなぎと、鳴っている音には影響しない |
| `bind_bus_gain(bus, id, curve)` | `Option<GameParamBindingId>` | バスの音量につなぐ（`Volume` のカーブ）。`set_bus_gain` や Snapshot の音量に掛ける |
| `bind_effect_param(effect, LpfParam::Cutoff など, id, curve)` | `Option<GameParamBindingId>` | バスのエフェクトのパラメータにつなぐ（`EffectParam` のカーブ）。つないでいる間は `set_effect_param` と Snapshot より優先 |
| `bind_effect_param_index(effect, 番号, id, curve)` | `Option<GameParamBindingId>` | 同上。パラメータを番号で指定する版（統合層用） |
| `unbind_game_param(binding)` | `bool` | つなぎを外す。音量は元に戻り、エフェクトのパラメータは最後の値のまま残る |

### バッファ

| メソッド | 戻り値 | 説明 |
|---|---|---|
| `load<P: AsRef<Path>>(path)` | `Result<BufferId, _>` | ファイルをロード |
| `unload(BufferId)` | `bool` | バッファを解放 |

### 再生

| メソッド | 戻り値 | 説明 |
|---|---|---|
| `register_clip(&ClipParams)` | `Option<SoundId>` | Clip を登録（バッファ・出力バスが無効なら `None`）|
| `register_clips(&[ClipParams])` | `Vec<Option<SoundId>>` | Clip をまとめて登録（入力と同じ順、無効な要素は `None`）|
| `register_random(&[SoundId])` | `Option<SoundId>` | 登録済みの子（1 個以上）から再生のたびに 1 つ選ぶ Random Container を登録 |
| `register_switch(group, &[(値, SoundId)], default)` | `Option<SoundId>` | Switch Group の値に対応する子を鳴らす Switch Container を登録。`default` は当てはまらないときの子（`None` なら無音） |
| `register_sequence_step(&[SoundId])` | `Option<SoundId>` | 再生するたびに次の子を 1 つ鳴らす Sequence Container を登録 |
| `register_sequence_continuous(&[SoundId], &SequenceParams)` | `Option<SoundId>` | 子を続けて鳴らす Sequence Container を登録。`join` は `Gap(秒)`（0 ですき間なし）か `Crossfade(秒)`、`looping` で全体をループ。ボイスを 2 つ使い、同時に鳴らせるのは `EngineConfig::max_sequences`（既定 64）まで |
| `register_switch_group(初期値)` / `unregister_switch_group(group)` | `Option<SwitchGroupId>` / `bool` | Switch Group（値は `u16`）を登録 / 解除 |
| `set_switch(group, 値)` | `bool` | Switch Group の全体の値を変える。この後に呼んだ再生から効く |
| `set_emitter_switch(emitter, group, 値)` / `clear_emitter_switch(emitter, group)` | `bool` | エミッターごとの上書き（1 エミッター 4 件まで）/ 解除 |
| `unregister_sound(SoundId)` | `bool` | 登録を解除（鳴っている音には影響しない）|
| `play_sound(sound, emitter, volume_scale, pitch_scale)` | `Option<PlayingId>` | エミッター上で即時再生（暗黙の Play = `Play` 1 つだけの Event）。音量・ピッチは Clip の値への倍率。終わりは `EventEnded` で届く |
| `play_sound_at_frame(sound, emitter, start_dsp_frame, volume_scale, pitch_scale)` | `Option<PlayingId>` | DSP frame 指定のサンプル精度予約再生（`0` または過去なら即時）|
| `dsp_frame_after(delay_seconds)` | `u64` | 「今から N 秒後」の DSP frame（`play_sound_at_frame` 用。`<= 0` は `0`）|
| `set_volume(v)` | `bool` | マスターバスのゲインを変更 |
| `stop_all()` | `bool` | 全ソースを停止（`reason = StopAll` の `VoiceEnded` が届く）|
| `register_event(&[EventAction])` / `unregister_event(id)` | `Option<EventId>` / `bool` | Event（アクションのリスト）の登録・解除。詳細は [Event 層](../design/core/event.md) |
| `post_event(event, emitter)` | `Option<PlayingId>` | Event を発火する |

### Playing の制御

いずれも Playing のボイスすべてに効く（`play_sound` の Playing はボイスが 1 つ）。
Playing が終わっていれば何もせず `false`。

| メソッド | 戻り値 | 説明 |
|---|---|---|
| `set_playing_volume / pitch(p, v)` | `bool` | 音量・ピッチ（Clip の値を含めた最終値）|
| `set_playing_loop(p, looping)` / `set_playing_priority(p, priority)` | `bool` | ループ・優先度 |
| `seek_playing(p, frame_offset)` | `bool` | 再生位置を移す（バッファのフレーム単位）|
| `pause_playing(p)` / `resume_playing(p)` | `bool` | 一時停止・再開 |
| `stop_playing(p, fade_seconds)` | `bool` | フェードアウトして停止（`0.0` で即時）。未実行の遅延付きアクションも捨てる |
| `stop_playing_many(&[PlayingId], fade_seconds)` | `usize` | まとめて停止。止めた (まだ終わっていなかった) 件数を返す |
| `stop_emitter(e, fade_seconds)` | `bool` | エミッターで鳴っている音をすべて停止 (この呼び出しより後に鳴らした音は止めない) |
| `pause_emitter(e)` / `resume_emitter(e)` | `bool` | エミッター単位の一時停止・再開 (一時停止中に鳴らした音も止まった状態で始まる) |
| `is_playing_alive(p)` | `bool` | 再生直後から `true`、`EventEnded` が届いた後は `false` |
| `playing_position(p)` | `Option<f32>` | 再生位置（最初のボイス、直近の `poll_notifications` 時点）|
| `batch_is_playing_alive(&ps, &mut out)` / `batch_playing_positions(&ps, &mut pos, &mut alive)` | `()` | 生存・位置の一括取得 |
| `add_playing_send(p, dst, position, gain)` / `add_playing_send_to_compressor(p, comp, position, gain)` | `Option<SendId>` | Playing の最初のボイスから Send を作る |

### バス

| メソッド | 戻り値 | 説明 |
|---|---|---|
| `master_bus()` | `EntityId` | マスターバスを取得 |
| `create_bus(gain)` | `Option<EntityId>` | マスター直下にバスを作成。上限は `EngineConfig::max_buses`（マスターを含む、既定 32、最大 64） |
| `create_bus_routed(gain, parent)` | `Option<EntityId>` | 任意の親の下に作成 |
| `destroy_bus(id)` | `bool` | バスと、付いているエフェクトを削除（master は不可）|
| `set_bus_gain(id, gain)` | `bool` | バスゲインを設定 |
| `set_bus_muted(id, muted)` | `bool` | バスをミュート |
| `set_bus_output(id, parent)` | `bool` | バスの親を変更（ループは拒否）|

### 3D サウンド

| メソッド | 戻り値 | 説明 |
|---|---|---|
| `set_listener(pos, fwd, up)` | `()` | リスナーの位置・向きを更新（毎フレーム）|
| `set_playing_spatial_params(p, model, min, max, rolloff)` | `bool` | 距離減衰の特性を設定 |
| `set_playing_spatial_enabled(p, enabled)` | `bool` | 空間演算を有効/無効化 |
| `set_playing_doppler_level(p, level)` / `set_playing_attenuation_curve(p, curve)` | `bool` | ドップラー・Custom Attenuation Curve |
| `create_emitter()` / `destroy_emitter(id, stop)` | `Option<EmitterId>` / `bool` | 音を出す主体 (位置を持つ) の生成・破棄 |
| `global_emitter()` | `EmitterId` | 位置を持たない音 (UI・BGM) のためのエミッター |
| `set_emitter_override(id, &EmitterOverride)` | `bool` | Clip の出力バス・ループ・優先度・3D 設定・ドップラー・カーブをエミッター単位で上書き |
| `batch_set_emitter_transforms(&[EmitterTransform])` | `()` | エミッターの位置・速度・向きを一括更新（毎フレーム）|
| `set_emitter_position / velocity / forward / gain / pitch` | `bool` | エミッター単位の更新 |

## 戻り値の意味

- `bool`: `false` は無効ハンドルや一時的な失敗。panic はしない。
- `Option<PlayingId>` / `Option<EntityId>` / `Result<_, _>`: 容量上限や I/O 失敗を表す。

`#[must_use]` が付いている API は捨てる場合 `let _ = ...` を明示する。

## 呼び出し規約

すべて `&mut self`。同じスレッドから直列に呼ぶ。複数スレッドから同時に呼ばない。

## 関連ドキュメント

- 機能別の使い方: [README](README.md) からたどれる
- 内部設計: [`docs/design/core/`](../design/core/)
