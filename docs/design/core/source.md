# Source ワールド

## ライフサイクルモデル — 1 Source = 1 発音インスタンス

NEZIA コアの Source は **「生成 = 再生開始」「自然終了 or Stop = 自動 despawn」** の
ワンショット寿命モデルを採る。`spawn()` という独立操作は持たず、再生 API がそのまま
Entity 生成も兼ねる。

| API | 戻り値 | 用途 |
|---|---|---|
| `play_sound(sound, emitter, …)` | `Option<PlayingId>` | 登録済みのサウンドオブジェクト (Clip / Container) をエミッター上で鳴らす。音量・ピッチ・Stop を後から Playing 単位で制御 |
| `play_sound_at_frame(…)` | `Option<PlayingId>` | 同上、絶対 DSP frame 指定の予約再生 |

0.3.x で発音はこの 2 つ (と Event の `Play`) に一本化した (鳴り方は Clip が持つ、[sound-object.md](sound-object.md))。
ゲームはボイスを直接扱わず、`play_sound` / `post_event` が返す **Playing** を通して制御する
([event.md](event.md))。`play_sound` の Playing はボイスが 1 つ。

Playing ID の寿命:
- バッファ末尾到達 (`looping=false`) → 次の audio callback でボイスが despawn、次の `poll_notifications` で
  `VoiceEnded { Finished }` → `EventEnded` が届き、Playing ID は無効になる
- `stop_playing()` → 同上 (`VoiceEnded { Stopped }`)
- `looping=true` → `stop_playing()` まで生存

**再生し直しは新しい Playing ID を取り直す**。Unity の `AudioSource.Play()` のように
同じインスタンスで Stop→Play を繰り返すモデルではない（その層は統合層 [integration/CONCEPT.md](../integration/CONCEPT.md)
の責務）。

### 設計判断: Spawn と Play を分離しない理由

- データ指向の SoA レイアウトでは「dense 配列に並んでいるものはすべてミキシング対象」が
  最も単純。`Idle` 状態を入れると mixing system が毎フレーム skip 判定する分岐が増え、
  キャッシュ効率を損なう。
- 「3D パラメータを事前設定してから再生」したい場合は、Clip / エミッターの上書きに持たせるか、`play_sound()` 直後に
  `set_playing_spatial_params()` / `set_emitter_position()` (0.3.x、位置はエミッターが持つ) / `seek_playing()` を
  続けて呼べば triple buffer / コマンドキュー経由で同一フレーム内に反映される
  （`threading.md` 「ミキシング順序」参照）。
- FMOD の Channel、Wwise の playingID と同じ「短命ボイス」モデルで、サウンド
  ミドルウェアとしては標準的。

## SourceState

| 状態 | 説明 |
|---|---|
| `Playing` | 再生中。`update()` でミキシング対象になる |
| `Free` | 未使用。次の `update()` で despawn される |
| `Pausing` | 一時停止中。ミキシングされないが、再生位置は保持される |
| `Stopped` | 停止済み。次の `update()` で despawn される |

spawn 時は `Playing` で初期化される。

## SourceComponent

| フィールド | 型 | 説明 |
|---|---|---|
| `vol` | `f32` | 音量（0.0〜1.0） |
| `pitch` | `f32` | ピッチ倍率（1.0 = 原音） |
| `sample_offset` | `f64` | サンプル単位の再生位置。`f32` では長い音の後ろのほうで端数を表せず、速さが変わり、2^24 フレーム (48 kHz で約 5 分 50 秒) で止まる |
| `audio_buffer_index` | `u32` | 再生する AudioBuffer のインデックス |
| `priority` | `u8` | Voice Virtualization 用優先度。**高いほど高優先**、既定値 128 |

## Priority — Wwise / ADX2 互換セマンティクス

Voice Virtualization で同時発音数 (`MAX_PHYSICAL_VOICES`) を超えたとき、どのソースを
仮想化するかを決める優先度。範囲は `u8` 0..255、**高い値ほど高優先**、既定値 128。

| ミドルウェア | 範囲 | 高優先側 | 既定値 |
|---|---|---|---|
| **NEZIA** | 0..255 | **高い値** | 128 |
| Wwise (`AK::SoundEngine` Priority) | 0..100 | 高い値 | 50 |
| CRI ADX2 (Voice Priority) | 0..255 | 高い値 | 0 (カテゴリ既定) |
| Unity `AudioSource.priority` | 0..255 | 低い値 | 128 |
| FMOD Studio Priority | 0..256 | 高い値 | — |

Unity と意味が反転している点に注意。Unity からの移行層 (`integration/`) では値を
`255 - unity_priority` で写像してから NEZIA に渡すこと。

仮想化スコア (`virtualizer.rs`):

```text
audibility = vol * spatial_gain_avg * (priority / 255)
```

毎フレーム降順ソートして上位 `MAX_PHYSICAL_VOICES` を物理ボイスに割り当てる。
priority=0 のソースは `audibility=0` となり、他に Playing がいれば必ず仮想化される
(完全な「鳴らさない」指定として使える)。priority=255 は最大重みで保護される。

## SourceWorld / SourceSystem

`SourceWorld` が `SourceComponent` を SoA レイアウトで管理し、
`SourceSystem::update()` がミキシング処理を担当する。
ECS における役割の詳細は [ECS アーキテクチャ](ecs.md) を参照。

## 音量を滑らかにつなぐ

音量をコールバックの中で一定にすると、動かしたときに境目で波形が跳び、ノイズになる。前のコールバックの
終わりで使った音量から始め、最後のフレームでちょうど今の音量に着くよう、サンプルごとに直線で動かす (`ramp.rs`)。

| 対象 | 前の音量の置き場 | 既定のメモリ |
|---|---|---:|
| ボイス (音量・エミッターの音量・距離減衰・パン・コーン・ゲームパラメータ・停止のフェード) | 実際に混ぜたボイスだけの表 `VoiceGains` | (32 + 64) × 16 B = 1.5 KB |
| バスの音量 (ゲームパラメータの分を含む) とミュート | `BusWorld::applied_gain` | 32 × 4 B |
| Reverb・Compressor・Limiter の音量を決めるパラメータ ([dsp.md](dsp.md#音量を決めるパラメータを滑らかにつなぐ)) | 各エフェクトの状態 | 1 個 4〜16 B |
| バスの Send | `BusWorld::applied_send` | 32 × 48 B = 1.5 KB |

- **鳴り始めは最初から目標の音量**。一時停止からの再開と、仮想化からの復帰も同じ。
- ボイスの分は全ボイスの列 (32 KB) にせず、混ぜたものだけを持つ。混ぜる順は毎回ほぼ同じなので、探す手間は
  ほとんどかからない。
- **音量が動いていないボイスは、一定の音量を掛けるだけのループを通る**。結果はつなぐ前と 1 bit も変わらない。
- 左右の計算は SIMD で明示的に書く。自動ベクトル化に任せると、最新の stable で動いていない音まで約 1 割遅くなった。
- 処理時間 (最新の stable、480 フレーム、ADPCM 32 音): 動いていないとき 30.9 → 31.2 µs、
  全部の音が毎回動くとき 30.9 → 33.6 µs。
- Sequence のクロスフェードは、32 フレームごとに決めた音量の間をつなぐ。
- **つながないもの**: ボイスの Send の量 (`set_send_gain` を Playing の Send に使ったとき)、仮想化で枠を譲る・取り戻す瞬間、
  フェードなしの停止。

## ピッチの内部表現

ピッチは **倍率** で保持する。再生処理で直接乗算でき、変換コストが不要なため。

ただし倍率は非対称な性質を持つ（1オクターブ上 = ×2.0、1オクターブ下 = ×0.5）。
オーサリングツール側ではセミトーンやセント等の対称なスケールで表示し、以下の変換を行うこと。

```
倍率 → セミトーン:  semitones = 12.0 * log2(ratio)
セミトーン → 倍率:  ratio     = 2.0.powf(semitones / 12.0)
```

この変換はオーサリングツール（UI 層）の責務であり、ミドルウェア内部では行わない。
