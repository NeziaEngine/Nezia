# 3D サウンドシステム設計

## 概要

3D サウンドシステムは、ゲーム世界空間内のサウンドソース位置とリスナー位置・向きに基づいて、距離減衰・パンニング・ドップラー効果をリアルタイムに適用する機能である。

既存の ECS アーキテクチャに **Spatial コンポーネント群**を追加することで実現する。空間演算は `SourceSystem::update()` 内で各ボイスのミックス前に行い、音量とピッチに反映させる。

---

## 機能要件

### 必須機能（MVP）

| ID  | 機能 | 説明 |
|-----|------|------|
| SP-01 | 距離減衰 | ソース・リスナー間距離に応じた音量変化 |
| SP-02 | 3D パンニング | リスナー基準のアジマス角に応じたステレオパン |
| SP-03 | リスナー管理 | 位置・向き・上方ベクトルの設定 |
| SP-04 | 減衰モデル選択 | ソースごとに減衰モデルを選択可能 |
| SP-05 | 有効/無効切替 | ソースごとに空間演算を ON/OFF できる |
| SP-06 | リスナーフォーカス | 距離減衰／パンニングを別座標で計算する補助点と補間係数 |

### 拡張機能（将来）

| ID  | 機能 | 説明 |
|-----|------|------|
| SP-10 | ドップラー効果 | ソース・リスナーの速度差によるピッチシフト |
| SP-11 | サウンドコーン | 指向性（コーン内外で音量差） |
| SP-12 | オクルージョン | 遮蔽による音量・フィルタ変化 |
| SP-13 | HRTF パンニング | ヘッドフォン向け頭部伝達関数ベースのバイノーラル定位 |
| SP-14 | リバーブゾーン | 空間ベースの残響エフェクト適用 |

---

## 座標系

左手系 Y-up を採用する（Unity 互換）。UE5 も左手系（Z-up）であり、左手系のメジャーエンジンとそのまま整合する。

```
        Y (up)
        │
        │
        └──── X (right)
       /
      Z (forward → 奥方向が正)
```

- 単位はゲーム側から自由に定義可能（メートル推奨）
- 内部演算はすべて `f32` 精度で行う
- リスナーの `right` は `normalize(cross(up, forward))` で導出される（左手系の cross 順序）

---

## コンポーネント設計

### `SpatialSourceComponent`

ソース 1 体分の空間情報。`SourceWorld` に SoA として追加する。

```rust
// SoA フィールド（SourceWorld に追加）
positions:          Vec<[f32; 3]>,   // ワールド空間の位置
attenuation_models: Vec<AttenuationModel>,
min_distances:      Vec<f32>,        // この距離以内は最大音量（デフォルト: 1.0）
max_distances:      Vec<f32>,        // この距離以上は無音（デフォルト: 500.0）
rolloff_factors:    Vec<f32>,        // 減衰の急峻さ（デフォルト: 1.0）
spatial_enabled:    Vec<bool>,       // false なら空間演算をスキップ（2D ソース）
```

設計方針:
- `spatial_enabled` が `false` のソースは空間演算を完全にスキップし、従来の vol/pitch をそのまま使う。これにより BGM や UI サウンドを 2D のまま扱える。
- 位置はワールド空間のみ管理する。スクリーン空間への変換はゲーム側の責務。

### `ListenerState`

リスナーはゲームセッションにつき 1 体（シングルトン）。`SourceWorld` に直接フィールドとして持つ。

```rust
pub struct ListenerState {
    pub position: [f32; 3],   // ワールド空間の位置
    pub forward:  [f32; 3],   // 正規化済み前方ベクトル（デフォルト: [0,0,1]）
    pub up:       [f32; 3],   // 正規化済み上方ベクトル（デフォルト: [0,1,0]）
    pub right:    [f32; 3],   // 派生値: normalize(cross(up, forward))（左手系）。SetListener 受信時に更新。
}
```

マルチリスナー（分割画面など）は将来対応とし、MVP ではサポートしない。

---

## リスナーフォーカス（SP-06）

### 動機

「カメラはプレイヤーの背後にあるが、サウンドはプレイヤーの位置基準で鳴らしたい」「カメラから離れた位置にあるオブジェクトの音を、カメラ寄りに引き寄せて聞かせたい」といった用途で、**距離減衰やパンニングをリスナー位置とは別の座標で計算したい**という要求がある。

CRI ADX の `criAtomEx3dListener_SetDistanceFactor` / 同 `SetFocusPoint` 系 API と同様に、リスナーに**フォーカスポイント**と**補間係数**を持たせ、空間演算に用いる「仮想リスナー位置」を `lerp(listener, focus_point, level)` で導出する。

距離減衰用とパンニング（定位）用で**独立した補間係数**を持たせることで、たとえば「距離はカメラ基準、定位はキャラクター基準」といった分離も可能にする。

### 仮想リスナー位置の導出

```
virtual_pos_for_distance = lerp(listener.position, listener.focus_point, listener.distance_focus_level)
virtual_pos_for_panning  = lerp(listener.position, listener.focus_point, listener.direction_focus_level)
```

- `*_focus_level` は `[0.0, 1.0]` 範囲の `f32`。`0.0` で従来動作（リスナー位置をそのまま使用）、`1.0` でフォーカスポイント完全採用。
- 補間係数はクランプして適用する（範囲外指定時は端で打ち止め）。
- `forward` / `up` / `right` 基底は仮想位置に**移動しない**（リスナーの向きはそのまま）。仮想リスナーは「位置だけずらした聴取点」として扱う。

### 振る舞い

| `distance_focus_level` | `direction_focus_level` | 効果 |
|------------------------|-------------------------|------|
| 0.0 | 0.0 | 従来動作（リスナー位置のみ使用） |
| 1.0 | 1.0 | 完全にフォーカスポイント基準で聴く |
| 1.0 | 0.0 | 距離はフォーカス点基準、定位はリスナー基準 |
| 0.0 | 1.0 | 距離はリスナー基準、定位はフォーカス点基準 |
| 0.5 | 0.5 | リスナーとフォーカス点の中間（ユーザー例） |

### コンポーネント設計

`ListenerState` を以下のとおり拡張する。

```rust
pub struct ListenerState {
    pub position: [f32; 3],
    pub forward:  [f32; 3],
    pub up:       [f32; 3],
    pub right:    [f32; 3],

    // SP-06: フォーカスポイント
    pub focus_point:           [f32; 3],   // ワールド空間の補助点
    pub distance_focus_level:  f32,        // [0.0, 1.0]、距離減衰用補間係数
    pub direction_focus_level: f32,        // [0.0, 1.0]、パンニング用補間係数
}
```

デフォルト値:

| フィールド | デフォルト | 意味 |
|-----------|-----------|------|
| `focus_point` | `[0.0, 0.0, 0.0]` | 任意（`*_focus_level = 0.0` なら未使用） |
| `distance_focus_level` | `0.0` | フォーカス無効（後方互換） |
| `direction_focus_level` | `0.0` | フォーカス無効（後方互換） |

### 処理フローへの組み込み

`SourceSystem::update()` のループ前にフレーム頭で**一度だけ**仮想位置を計算してキャッシュする。ソース毎に `lerp` を実行する必要はない。

```rust
// 各サウンドコールバック冒頭、コマンドドレイン直後に 1 回だけ
let vpos_dist = lerp3(listener.position, listener.focus_point, listener.distance_focus_level);
let vpos_pan  = lerp3(listener.position, listener.focus_point, listener.direction_focus_level);

for each active source:
  // 距離減衰には vpos_dist、パンニングには vpos_pan を使う
  dist = distance(source.position, vpos_dist);
  ...
  let dir = source.position - vpos_pan;
  let local_x = dot(dir, listener.right);
  let local_z = dot(dir, listener.forward);
  ...
```

両 level が `0.0` の場合は `vpos_dist == vpos_pan == listener.position` となり、従来動作と完全一致する（追加コストはフレームあたり `lerp3` × 2 のみ）。

### コマンド拡張

リスナー本体は毎フレーム更新されるため `SetListener` に統合せず、**フォーカスは独立コマンド**として分離する。フォーカスは UI/カメラ演出など低頻度で変化するパラメータが想定され、毎フレーム送る必要がないため。

```rust
pub enum Command {
    // ... 既存 ...

    /// リスナーフォーカスを設定する（変更時のみ送信）。
    /// level は内部で [0.0, 1.0] にクランプされる。
    SetListenerFocus {
        focus_point:           [f32; 3],
        distance_focus_level:  f32,
        direction_focus_level: f32,
    },
}
```

### SoundEngine API

```rust
impl SoundEngine {
    /// リスナーフォーカスを設定する。
    /// `*_focus_level = 0.0` でフォーカス無効（リスナー位置のみ使用）。
    /// 値は内部で [0.0, 1.0] にクランプされる。
    pub fn set_listener_focus(
        &self,
        focus_point: [f32; 3],
        distance_focus_level: f32,
        direction_focus_level: f32,
    );
}
```

使用例:

```rust
// カメラはプレイヤー背後、聴取点はプレイヤー寄りに 70% 引き寄せる
engine.set_listener(camera.pos, camera.forward, camera.up);
engine.set_listener_focus(player.pos, 0.7, 0.7);

// 距離はカメラ基準のまま、定位だけプレイヤー基準にしたい（TPS 演出）
engine.set_listener_focus(player.pos, 0.0, 1.0);

// フォーカス解除
engine.set_listener_focus([0.0; 3], 0.0, 0.0);
```

### 後方互換性

- 既存の `SetListener` コマンドおよび `set_listener()` API は変更しない。
- `ListenerState` 初期化時に `*_focus_level = 0.0` とすることで、`set_listener_focus` を一度も呼ばないユースケースは従来動作を維持する。

### 設計上の判断

- **マルチフォーカスポイントは持たない**: ADX の挙動と整合させ、リスナー 1 体につきフォーカス点 1 個に限定する。複雑化を避け、MVP の範囲を抑える。
- **`forward` / `up` を補間しない**: 仮想リスナーは「位置のみ移動した同一聴取者」とする。回転までブレンドすると意味論が曖昧になり、`right` 再計算もホットループ内に戻ってしまう。
- **マルチリスナー未対応との関係**: SP-06 はシングルリスナーの拡張として閉じる。マルチリスナー対応時は各リスナーが独立にフォーカスを持つ設計に拡張する。

---

## 距離減衰モデル

### `AttenuationModel` 列挙型

```rust
pub enum AttenuationModel {
    /// 減衰なし（音量変化しない）
    None,

    /// 線形減衰
    /// gain = 1 - rolloff * (dist - min) / (max - min)
    /// clamp(gain, 0.0, 1.0)
    Linear,

    /// 逆距離減衰（OpenAL AL_INVERSE_DISTANCE_CLAMPED 相当）
    /// gain = min / (min + rolloff * (dist - min))
    /// dist をまず [min, max] にクランプしてから適用
    InverseDistance,

    /// 指数減衰
    /// gain = (dist / min) ^ (-rolloff)
    /// dist をまず [min, max] にクランプしてから適用
    Exponential,

    /// Custom Attenuation Curve (Phase 3-1 で追加)。
    /// `SpatialWorld.curve_indices[i]` で curve registry slot を参照し、
    /// `t = (dist - min) / (max - min)` の正規化距離から固定長 LUT を線形補間
    /// サンプリングしてゲインを得る。`rolloff` は使用しない。
    /// 詳細は[後述](#custom-attenuation-curve-phase-3-1)。
    Custom,
}
```

### 各モデルの比較

```
gain
 1.0 │\  Exponential(rolloff=2)
     │ \
     │  \ InverseDistance
     │   ──\
     │      ──\ Linear
     │          ──────
 0.0 └────────────────── dist
     min               max
```

ゲームジャンル別推奨:
- **FPS / アクション** → `InverseDistance`（現実に近い）
- **パズル / UI** → `Linear`（直感的）
- **環境音** → `Exponential`（遠方で急激に消える）
- **任意形状が必要** → `Custom`（[後述](#custom-attenuation-curve-phase-3-1)）

---

## Custom Attenuation Curve (Phase 3-1)

Unity `AudioSource` の `Custom Rolloff` 互換機能。距離→ゲインの対応を任意のコントロールポイント列で定義し、4 種の数式モデルでは表現できない減衰特性 (例: 「特定距離帯だけ強調」「途中で平坦になる」) を実現する。

### 設計判断

| 判断点 | 採用 | 不採用 | 理由 |
|---|---|---|---|
| カーブ表現 | **固定長 64 sample LUT** (`[f32; 64]`) | パラメトリック (Bezier / spline) / 可変長 | 1 カーブ 256 byte = 4 cache line。hot loop は線形補間 1 回で済み分岐ゼロ |
| オーナーシップ | **共有レジストリ** (1 カーブ : N ソース) | 各ソース所有 | 同じ「銃声の距離特性」を 100 体の弾丸ソースで共有する用途。所有重複でメモリと API 操作が膨らむのを避ける |
| ID 空間 | **`AttenuationCurveId` を新設** (`BufferId` と分離) | 既存 ID で兼用 | 責務分離。AudioBuffer と Curve はライフサイクルが独立 |
| `min/max` の意味 | **正規化距離 `t = (dist - min) / (max - min)` の写像のみ** | カーブ末端を `max` で打ち切る等の追加意味付け | カーブ自体が形状を完全に決める。`min/max` は単に LUT のドメイン正規化 |
| `rolloff` の扱い | **無視** (Custom 専用 curve が形状を決める) | curve 出力に rolloff を乗算 | API のシンプル化。曲線形状を変えたければ別 curve を作るのが筋 |
| 不正参照のフォールバック | **silent fallback (gain = 0)** | デフォルトモデルへ自動切替 | misconfig が即座に audible に → デバッグが容易。「気づかぬ間に Linear で鳴ってる」を回避 |
| サウンドスレッド供給経路 | **`Arc<ArcSwap<Vec<Option<Arc<AttenuationCurve>>>>>`** | per-source LUT コピー | `AudioBufferPool` と同一パターン。lock-free snapshot |

### データ構造

```rust
pub const CURVE_SAMPLES: usize = 64;
pub const MAX_CURVES: usize = 256;

pub struct AttenuationCurve {
    pub samples: [f32; CURVE_SAMPLES],
}

pub struct AttenuationCurveId {
    pub index: u32,
    pub generation: u32,
}

// SpatialWorld 側
pub(super) curve_indices: Vec<u32>,  // u32::MAX (= CURVE_INDEX_NONE) で未指定
```

### サンプリング (hot loop)

`apply_gains()` 内で、`AttenuationModel::Custom` のソースは以下の経路を通る:

```rust
let t = ((dist - min) / (max - min)).clamp(0.0, 1.0);
let pos = t * (CURVE_SAMPLES - 1) as f32;
let i0 = pos as usize;
let i1 = (i0 + 1).min(CURVE_SAMPLES - 1);
let frac = pos - i0 as f32;
let gain = lerp(curve.samples[i0], curve.samples[i1], frac);
```

LUT 線形補間 1 回 (~5 ns)。N=64 は 1 m 単位の距離変化を解像度として十分 (`min=1, max=64` のとき 1 m 刻み)。

### API

```rust
// メインスレッド
let curve = engine.create_attenuation_curve(&[1.0, 0.5, 0.0])?;
engine.set_source_spatial_params(src, AttenuationModel::Custom, 1.0, 100.0, 1.0);
engine.set_source_attenuation_curve(src, Some(curve));

// 不要になったら
engine.destroy_attenuation_curve(curve);
```

`from_points` は任意サンプル数の制御点を受け取り、内部で `CURVE_SAMPLES=64` の LUT に再サンプリングする。

### DoD 観点での注記

- `curve_indices: Vec<u32>` は `SpatialWorld` の他 SoA 列と同じ dense レイアウト (`MAX_SOURCES × 4 byte = 1 KB` 増)。
- カーブ参照は `AttenuationModel::Custom` のソースだけが行うため、Linear / InverseDistance 主体のシーンでは追加コストゼロ。
- 大量カーブ参照ソースの SIMD 化は **Phase 5+ の `AttenuationModel` グループ化バッチ処理**にまとめて実装する余地を残す (現状はスカラーパスのみ)。

---

## ステレオパンニング

### アルゴリズム

リスナーローカル空間に投影した方向ベクトルから水平成分の `sin(azimuth)` を取り出し、それをパン値としてイコールパワーパンニングを適用する。

```
1. 差分ベクトル計算
   dir = source.position - listener.position

2. リスナーローカル空間へ変換
   right   = normalize(cross(listener.up, listener.forward))   // 左手系
   forward = listener.forward
   local_x = dot(dir, right)    // 右方向成分
   local_z = dot(dir, forward)  // 前方向成分

3. 水平面投影でのパン値（= sin(azimuth)）
   horiz = sqrt(local_x^2 + local_z^2)
   pan   = (horiz > 0) ? clamp(local_x / horiz, -1, 1) : 0   // -1.0(左) 〜 1.0(右)

4. イコールパワーパン
   left_gain  = cos((pan + 1) * π/4)
   right_gain = sin((pan + 1) * π/4)
```

#### 設計判断: なぜ atan2 + clamp ではないか

直感的な実装として `azimuth = atan2(local_x, local_z)` をとり `clamp(azimuth, -π/2, π/2)` でパン角に落とす方法があるが、これは MVP では採用しない。問題点:

1. **後方半球で飽和**: `azimuth` の絶対値が `π/2` を超える領域（後方）では clamp により pan が常に ±1 に貼りつき、左後ろから右後ろまでの空間グラデーションが完全に消える。
2. **真後ろで不連続**: `atan2` は `local_z < 0` かつ `local_x` が符号反転する点（真後ろ）で `+π ↔ -π` に跳ぶ。clamp 後はその瞬間に pan が `+1 → -1` へ切り替わり、周回音源が真後ろを通過するときに「パチッ」と左右が反転して聞こえる。

`sin(azimuth)` 方式 (= `local_x / horiz`) は真後ろでも自動的に pan→0（センター）に向かうため両問題が解消する。代償として前後の定位は区別できなくなる（左前と左後で同じ pan になる）が、これはステレオ二点パンニングの原理的な限界であり、解消には HRTF（SP-13）が必要。

### 俯角の扱い

MVP では俯角（エレベーション）は無視する。水平面のアジマスのみでパンニングを決定する。HRTF 対応時に 3D 定位へ昇格させる。

### モノソースの扱い

モノ（1ch）ソースの場合:
- ミックス前に `left_gain` / `right_gain` を乗算してステレオに展開する

ステレオ（2ch）ソースの場合:
- ch0（L）に `left_gain`、ch1（R）に `right_gain` を乗算する
- ソース本来のステレオ感は保持される

---

## 2 段階の空間計算 (0.3.x)

> **0.3.x 目標設計** (2026-12-20 決定)。位置・速度・向きはボイスではなく
> **エミッター** ([emitter.md](emitter.md)) が持つ。以下の「処理フロー」以降の節は
> 0.2.x (ボイスが位置を持つ) の設計で、0.3.x では本節の 2 段階に置き換わる。

幾何計算を **ボイス数ではなく、鳴っているエミッター数だけ** 行う。

```
pass 1  EmitterSpatialSystem (鳴っているエミッター、密配列、4 本ずつ SIMD)
  共有 atomic SoA → f32 密配列へ写す (コールバックごとに 1 回)
  d      = 距離 (仮想リスナー位置 = フォーカス補正込み)
  (x, z) = リスナー空間での方向成分 (パン用、vpos_pan 基準)
  v_src  = 音源の接近速度 (ドップラー用)
  cosθ   = dot(forward, (listener - pos) / d)   (コーン用。d ≈ 0 は内側扱い)
  → result[emitter_slot] に書く (スロット番号で引ける)

pass 2  SpatialSystem (ボイス)
  r = result[voice.emitter_slot]
  if !spatial: 2D として幾何計算を使わない
  dist_gain  = attenuation(r.d, model, min, max, rolloff, curve)    (ボイスの設定)
  (l, r)     = equal_power_pan(r.x, r.z)
  cone_gain  = コーン (下記、FilteredVoiceWorld に入っているボイスだけ)
  doppler    = (c + dl·v_listener) / (c − dl·r.v_src)              (dl はボイスの強さ)
  left/right = voice.vol × emitter.gain × dist_gain × cone_gain × (l, r)
  pitch      = voice.pitch × emitter.pitch × doppler
```

- pass 1 は 0.2.x の `compute_gains` の SIMD 距離・方向計算をそのまま移したもの。
- pass 2 は減衰モデル・カーブ・パン・ドップラーの適用で、ボイスごとに違う設定を扱える。
- メモリ: pass 1 の結果 20 B × max_emitters (1024) = 20 KB。ボイスの SoA からは位置・速度
  (24 B × max_sources) が消える。

## 処理フロー (0.2.x)

### サウンドコールバック内での処理順序

```
SourceSystem::update() 呼び出し時:

for each active source:
  1. if !spatial_enabled → vol をそのまま使用、距離減衰・パン演算スキップ
  2. dist = distance(source.position, listener.position)
  3. dist_gain = compute_attenuation(dist, model, min, max, rolloff)
  4. (azimuth, _elevation) = compute_angles(source.position, listener)
  5. (left_gain, right_gain) = equal_power_pan(azimuth)
  6. effective_left  = source.vol * dist_gain * left_gain
  7. effective_right = source.vol * dist_gain * right_gain
  8. mix into bus_mix_buffer[bus * stride]
     - ch0 += sample * effective_left
     - ch1 += sample * effective_right
```

### 既存 SourceSystem との統合点

現在の `SourceSystem::update()` はすべてのチャンネルに同一の `vol * sample` を書き込んでいる。3D 対応後は:

- `spatial_enabled = false` → 従来通り（変更なし）
- `spatial_enabled = true` → ch ごとに `effective_left` / `effective_right` を使う

---

## コマンド拡張

### 設計原則：更新頻度でコマンドを分離する

ゲーム側 ECS では Transform を持つエンティティを一括イテレートして位置を書き込む。
メインスレッドから `SourceWorld` へ直接書き込めないとしても、**コマンドの粒度がその一括性に合っていないと ECS の強みを失う**。

悪い例：位置と減衰パラメータを 1 コマンドに混ぜる

```rust
// 毎フレーム、動くソースの数だけコマンドを積む
// → model/min/max/rolloff は変化していないのに毎回送ってしまう
for source in moving_sources {
    engine.set_source_spatial(entity, new_pos, model, min, max, rolloff);
}
```

このパターンでは：
- 変化しないパラメータが帯域を無駄に消費する
- コマンドが 1 体 1 件なので N 体動けばリングバッファに N 件積まれる

### コマンド分割の方針

更新頻度でコマンドを分割する：

| コマンド | 頻度 | 内容 |
|---------|------|------|
| `SetSourceSpatialParams` | 低（初期化・変更時のみ） | 減衰モデル・距離範囲・ロールオフ |
| `BatchSetSourcePositions` | 高（毎フレーム） | 複数ソースの位置をまとめて更新 |
| `SetListener` | 高（毎フレーム） | リスナーの位置・向きを更新 |
| `SetSourceSpatialEnabled` | 低（状態変化時のみ） | 空間演算の ON/OFF |

### コマンド定義

```rust
pub enum Command {
    // 既存コマンド（省略）...

    /// 減衰パラメータを設定する（初期化・変更時のみ）。
    /// 毎フレーム送る必要はない。
    SetSourceSpatialParams {
        dense_index:  u32,
        model:        AttenuationModel,
        min_distance: f32,
        max_distance: f32,
        rolloff:      f32,
    },

    /// 複数ソースの位置を一括更新する（毎フレーム用）。
    /// ゲーム側 ECS が Transform を一括イテレートした結果をそのまま詰めて送る。
    /// 1 コマンドで最大 BATCH_SIZE 体分の位置を送ることで、
    /// N 体の移動を ceil(N / BATCH_SIZE) 件のコマンドに圧縮する。
    BatchSetSourcePositions {
        count:   u8,
        updates: [(u32, [f32; 3]); SPATIAL_BATCH_SIZE],  // (dense_index, position)
    },

    /// ソースの空間演算 ON/OFF（状態変化時のみ）。
    SetSourceSpatialEnabled {
        dense_index: u32,
        enabled:     bool,
    },

    /// リスナーの状態を更新する（毎フレーム）。
    /// forward, up は正規化済みであること。
    SetListener {
        position: [f32; 3],
        forward:  [f32; 3],
        up:       [f32; 3],
    },
}
```

`SPATIAL_BATCH_SIZE` はコマンドの固定サイズ制約（`Copy` 要件）と圧縮効率のバランスから決める。
`32` を基準とし、プロファイル結果に応じて調整する。

```rust
pub const SPATIAL_BATCH_SIZE: usize = 32;
```

### 典型的な毎フレーム処理

```rust
// ゲーム側 ECS システム
fn sync_audio_positions(world: &GameWorld, engine: &SoundEngine) {
    // Transform + AudioSource を持つエンティティを密配列で一括イテレート（ECS の強み）
    let mut batch = SpatialPositionBatch::new();
    for (transform, audio_source) in world.query::<(&Transform, &AudioSource)>() {
        batch.push(audio_source.dense_index, transform.position);
        if batch.is_full() {
            engine.flush_positions(&mut batch);
        }
    }
    engine.flush_positions(&mut batch);  // 端数を送信

    // リスナー（カメラ）は 1 件だけ
    engine.set_listener(camera.position, camera.forward, camera.up);
}
```

`SpatialPositionBatch` はゲーム側が `BatchSetSourcePositions` を組み立てるためのヘルパー。
NEZIA 側で提供する。

---

## SourceWorld の変更点

```rust
pub struct SourceWorld {
    // 既存フィールド
    pub sparse:          Vec<u32>,
    pub dense_to_sparse: Vec<u32>,
    pub generations:     Vec<u32>,
    pub vol:             Vec<f32>,
    pub pitch:           Vec<f32>,
    pub sample_offset:   Vec<usize>,
    pub audio_buffer_index: Vec<usize>,
    pub state:           Vec<SourceState>,
    pub output_bus:      Vec<u32>,

    // 追加フィールド（3D 空間）— 完全 SoA で SIMD 対応
    pub positions_x:        Vec<f32>,
    pub positions_y:        Vec<f32>,
    pub positions_z:        Vec<f32>,
    pub attenuation_models: Vec<AttenuationModel>,
    pub min_distances:      Vec<f32>,
    pub max_distances:      Vec<f32>,
    pub rolloff_factors:    Vec<f32>,
    pub spatial_enabled:    Vec<bool>,

    // リスナー（シングルトン）
    pub listener:           ListenerState,
}
```

スポーン時のデフォルト値:

| フィールド | デフォルト |
|-----------|-----------|
| `position` | `[0.0, 0.0, 0.0]` |
| `attenuation_model` | `AttenuationModel::InverseDistance` |
| `min_distance` | `1.0` |
| `max_distance` | `500.0` |
| `rolloff_factor` | `1.0` |
| `spatial_enabled` | `false`（2D デフォルト） |

`spatial_enabled` をデフォルト `false` にすることで、既存の 2D ソースへの後方互換性を維持する。

---

## SoundEngine API 拡張

```rust
impl SoundEngine {
    /// ソースに空間情報を設定する。
    /// play() / play_to_bus() 後に呼び出すことで 3D ソースとして動作させる。
    pub fn set_source_spatial(
        &self,
        entity: EntityId,
        position: [f32; 3],
        model: AttenuationModel,
        min_distance: f32,
        max_distance: f32,
        rolloff: f32,
    ) -> Result<(), SoundEngineError>;

    /// ソースの空間演算を有効化・無効化する。
    pub fn set_source_spatial_enabled(
        &self,
        entity: EntityId,
        enabled: bool,
    ) -> Result<(), SoundEngineError>;

    /// リスナーの状態を更新する。毎フレーム呼び出すことを想定。
    /// forward, up は内部で正規化される。
    pub fn set_listener(
        &self,
        position: [f32; 3],
        forward: [f32; 3],
        up: [f32; 3],
    );
}
```

典型的な使用パターン:

```rust
// 初期化時
engine.set_listener([0.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]);

// 爆発音（3D）を再生
let id = engine.play_to_bus(buffer_id, sfx_bus)?;
engine.set_source_spatial(id, [10.0, 0.0, -5.0],
    AttenuationModel::InverseDistance, 1.0, 100.0, 1.0)?;
engine.set_source_spatial_enabled(id, true)?;

// BGM（2D）はそのまま
let bgm = engine.play_to_bus(bgm_buffer, bgm_bus)?;
// spatial_enabled = false がデフォルトなので追加呼び出し不要

// ゲームループ内（毎フレーム）
engine.set_source_spatial(id, player.position, ...)?;
engine.set_listener(camera.position, camera.forward, camera.up);
```

---

## パフォーマンス特性

### 演算コスト

| 演算 | ソースあたりのコスト | 備考 |
|------|-------------------|------|
| 距離計算 | `sqrt` × 1 | SIMD 化可能 |
| ローカル変換 | `dot` × 2 | |
| atan2 | 高コスト | 近似式で代替可能 |
| 減衰モデル | 除算 or 乗算 × 数回 | |
| パン計算 | `cos/sin` × 2 | ルックアップテーブル化可能 |

### 最適化方針

1. `spatial_enabled = false` のソースはすべての空間演算をスキップ（ブランチプレディクタフレンドリーな早期 return）
2. `atan2` は近似式（最大誤差 0.005 ラジアン）で代替可能
3. `cos/sin` はプリコンピュートテーブル（512 エントリ）で代替可能
4. 将来的には SIMD（`std::simd` / `wide` クレート）で複数ソースを並列演算

### 既知のパフォーマンス上の懸念

#### (A) `right` ベクトルの再計算

パンニング計算では毎ソースに `right = normalize(cross(up, forward))` を使うが、これはリスナーが変わらない限り定数値である。現在の設計のままではホットループ内で N ソース分 N 回計算してしまう。

**対策**: `ListenerState` に `right: [f32; 3]` を派生フィールドとして持たせ、`SetListener` コマンド受信時に一度だけ計算・キャッシュする。

```rust
pub struct ListenerState {
    pub position: [f32; 3],
    pub forward:  [f32; 3],
    pub up:       [f32; 3],
    pub right:    [f32; 3],  // forward と up から派生。SetListener 受信時に更新。
}
```

#### (B) `Vec<[f32; 3]>` は SIMD 非友好 → MVP から完全 SoA で設計する

`positions: Vec<[f32; 3]>` は要素が 12 バイトの AoS 的レイアウトになっている。SIMD レジスタ（128/256 bit）に x/y/z をそろえて読み込もうとすると stride 付きギャザーが必要になり、逆に遅くなる。

**MVP から完全 SoA で設計する。** 後から分割するとインターフェース全体に影響が及ぶため、最初から正しいレイアウトを採用する:

```rust
// NG: AoS 的で SIMD 非友好
pub positions: Vec<[f32; 3]>,

// OK: 完全 SoA
pub positions_x: Vec<f32>,
pub positions_y: Vec<f32>,
pub positions_z: Vec<f32>,
```

同様にドップラー対応時の速度フィールドも最初から SoA にする:

```rust
pub velocities_x: Vec<f32>,
pub velocities_y: Vec<f32>,
pub velocities_z: Vec<f32>,
```

SIMD 処理の例（`wide` クレートを使用した場合）:

```rust
// 8 ソース分の距離を一括計算
let dx = f32x8::from_slice(&positions_x[i..]) - f32x8::splat(listener.position[0]);
let dy = f32x8::from_slice(&positions_y[i..]) - f32x8::splat(listener.position[1]);
let dz = f32x8::from_slice(&positions_z[i..]) - f32x8::splat(listener.position[2]);
let dist_sq = dx * dx + dy * dy + dz * dz;
let dist    = dist_sq.sqrt();
```

#### (C) `AttenuationModel` enum によるブランチ予測の乱れ

ホットループ内で `match model { Linear => ..., InverseDistance => ..., ... }` を実行すると、ソースごとにモデルが混在している場合にブランチ予測ミスが頻発する。

**対策案**: モデル別にソースをグループ化して処理する。`spatial_enabled` と同様のタグ分離を `AttenuationModel` に適用し、同一モデルのソースを連続したスライスで処理すれば、各スライスのループ内でブランチが消える。

```
dense 配列内の並び（理想）:
[ spatial_enabled=false ... ][ Linear ... ][ InverseDistance ... ][ Exponential ... ]
 ← ループ1: 無演算スキップ →← ループ2 →←     ループ3          →← ループ4        →
```

ただしこのグループ維持にはスポーン・デスパウン時のソートコストが発生するため、ソース数が多い場合にのみ効果が出る。プロファイル結果を見て判断する。

#### (D) リングバッファ容量の圧迫

`BatchSetSourcePositions`（`SPATIAL_BATCH_SIZE=32`）は約 400 バイトのコマンドになる。現行の容量 128 のリングバッファを使うと、数十体が動くだけでフレーム内に複数コマンドが積まれ、容量が逼迫する。

**対策**: 空間位置更新専用の第 2 リングバッファを設けるか、容量を見直す。専用バッファにする場合、サウンドコールバック冒頭で既存コマンドバッファとは別にドレインする。

### メモリ使用量

`MAX_SOURCES = 512` の場合、追加メモリ:

```
positions_x/y/z:     512 × 4B × 3 = 6 KB（レイアウト変更なし、SoA 分割のみ）
attenuation_models:  512 ×  1B     = 0.5 KB
min/max_distances:   512 ×  8B     = 4 KB
rolloff_factors:     512 ×  4B     = 2 KB
spatial_enabled:     512 ×  1B     = 0.5 KB
ListenerState:                      48B（right フィールド追加後）
合計: 約 13 KB
```

---

## スレッド安全性

既存のスレッドモデルを踏襲する。

- **リスナーの位置・向き・速度**: メインスレッドが最新の値を持ち、変えるたびに全体を triple buffer で渡す ([threading.md](threading.md))
- **エミッターの位置・速度・向き**: 共有 atomic SoA に直接書く ([emitter.md](emitter.md))
- **そのほかの設定** (フォーカス・音速など): コマンドをリングバッファに積む
- **サウンドスレッド**: コールバック冒頭でコマンドと最新のリスナーを取り込み、空間計算で参照する

サウンドスレッドが計算に使う `SpatialWorld` (`ListenerState` を含む) はサウンドスレッド専有であり、ロック不要。

---

## ドップラー効果（SP-10）

> **ステータス: 実装済み**

### 基本式（OpenAL / 一般物理学準拠）

```
f_obs / f_src = (c + v_l_toward) / (c - v_s_toward)
```

- `c` = 媒質中の音速 (m/s)。既定値 343.0（Unity `AudioSettings.speedOfSound` と一致）。`SoundEngine::set_sound_speed()` で変更可能。
- `v_l_toward` = リスナー速度のうち「source → listener 方向ではなく listener → source 方向」成分。**正で接近、負で離反**。
- `v_s_toward` = ソース速度の listener 方向成分。**正で接近、負で離反**。

`v_*_toward` は `dot(v, normalize(source - listener))` の符号付き射影として求める。

### 追加された SoA フィールド

```rust
// SpatialWorld（既存の SoA 規則に従い完全分離）
velocities_x: Vec<f32>,
velocities_y: Vec<f32>,
velocities_z: Vec<f32>,
doppler_levels: Vec<f32>,    // [0.0, 1.0], Unity AudioSource.dopplerLevel 互換
doppler_pitches: Vec<f32>,   // 出力: SourceMixingSystem が読み取る

// ListenerState
velocity: [f32; 3],
```

### dopplerLevel による効果スケーリング（Unity 互換）

各ソースに `doppler_level: f32 ∈ [0.0, 1.0]` を持つ。`v_l_toward` と `v_s_toward` の両方を `doppler_level` で線形スケールしてから式に代入する:

- `0.0`: Doppler 完全無効（`f_obs / f_src = 1.0`）
- `1.0`: 物理計算をそのまま適用（既定値）
- 中間: 効果の強弱を調整

### 出力経路と SourceMixingSystem への接続

`SpatialSystem::compute_gains()` がフレームごとに各ソースの Doppler 倍率を計算して `doppler_pitches[i]` に書き込む。`SourceMixingSystem::update()` 側では:

```rust
let advance = pitch * doppler_pitches[i] * rate_ratio;
```

として再生レート（`sample_offset` の進み幅）に乗算する。`spatial_enabled = false` または `doppler_level = 0.0` の場合は常に `1.0` で素通し（最速経路）。

### ピッチ倍率のクランプ

数値発散を防ぐため `[0.5, 4.0]` で `clamp` する。具体的には:

- 分母 `(c - v_s_toward * level) <= 0`（ソース超音速接近）→ 4.0 へ張り付き
- 分子 `(c + v_l_toward * level) <= 0`（リスナー超音速離反）→ 0.5 へ張り付き

これは Unity の `AudioSource.dopplerLevel` の効果幅とおおよそ一致する。

### スレッド経路

| データ | 経路 | API |
|---|---|---|
| リスナー速度（毎フレーム） | listener triple buffer に同居（公開のたびに位置・向きと合わせて全体を書く） | `set_listener_velocity(vel)` |
| エミッターの速度（毎フレーム） | 共有 atomic SoA（位置と同じ。[emitter.md](emitter.md)） | `batch_set_emitter_transforms(updates)` / `set_emitter_velocity(id, vel)` |
| Doppler レベル（低頻度） | コマンド | `set_playing_doppler_level(playing, level)` |
| 音速（極めて低頻度） | コマンド | `set_sound_speed(speed)` |

### SIMD 化の現状

距離・パンニングの SIMD パスは既存どおり `f32x4` で 4 並列。Doppler 計算は現状スカラーで、SIMD パス内でも `apply_doppler` を 4 回呼ぶ実装。`compute_gains` のホットループでは依然として `dx/dy/dz/dist` の SIMD 計算結果を活用しており、Doppler 単独のオーバーヘッドは小さい。Phase 5 で Source 大量並列時にプロファイルした上で Doppler の完全 SIMD 化を判断する。

---

## サウンドコーン（SP-11）

> **実装済み** (13-1、core / FFI)。実装で決めたことは末尾の「13-1 の実装メモ」。

音源の向きによって聞こえ方を変える。正面では普通に聞こえ、背面に回るほど小さく、
こもって聞こえる (拡声器・キャラクターの声の向きなど)。Wwise / FMOD のコーンと同じ考え方
(Unity の AudioSource には無い)。

```
                  inner_angle
                ╱─────╲
  outer_angle ╱─────────╲
             ╱  Source →  ╲
             ╲             ╱
              ╲───────────╱
               ╲─────────╱
```

### パラメータ (Clip の定義に持つ)

| 項目 | 保持形式 |
|---|---|
| 内側の角度 (この中では減衰しない) | **半角の cos** を i16 に量子化 |
| 外側の角度 (この外で最大まで減衰) | 同上 |
| 外側での音量 | u8 |
| 外側での LPF の強さ (こもり) | u8 |

- 角度は **登録時に半角の cos に変換** して保存する。実行中に acos は使わず比較だけで済む。
- 合計 6 B で `ClipDef` の 64 B に収める ([sound-object.md](sound-object.md))。
  量子化した値はコールバックごとに展開する (CPU を使ってメモリを減らす例)。

### 計算

- pass 1: `cosθ = dot(forward, リスナー方向)`。向き (forward) はエミッターの共有 SoA から。
- pass 2: 全ボイスのゲインを計算した後、`FilteredVoiceWorld` の行だけを回して掛ける。

```
t          = clamp((cosθ − cos_outer) / (cos_inner − cos_outer), 0, 1)
cone_gain  = lerp(outer_gain, 1, t)
cone_lpf   = lerp(outer_lpf, 0, t)      → ボイス内蔵 LPF の量に加算
```

## ボイス内蔵 LPF (0.3.x)

> **実装済み** (13-1)。

「こもり」を表現する経路を **ボイスに内蔵した 1 次 LPF 1 本** に一本化する。

- 状態は f32 1 個 + 係数 1 個。計算はサンプルごとに乗算と加算 1 回ずつ。
- こもりの量は複数の要因を **足し合わせて** この LPF にかける。0.3.x ではコーンのみ。
  将来の距離による LPF・遮蔽 (SP-12 Occlusion) も同じ経路に乗せる (Wwise のボイス内蔵フィルタと同じ構造)。
- 量が 0 のボイスは、ボイスごとに 1 回の判定で処理を飛ばす。
- ソースのエフェクトチェーン (LPF エフェクト) を使わないのは、コーンを使うボイスごとに
  エフェクトを割り当てることになり重すぎるため。

### 任意コンポーネント `FilteredVoiceWorld`

コーン / LPF を使うボイスは一部だけなので、全ボイスの SoA には足さず、
**使うボイスだけの密配列** にする ([ecs.md](ecs.md#データ構造の使い分け-03x))。

| 項目 | 1 件 |
|---|---|
| ボイスへの参照 (dense index) | 4 B |
| コーンのパラメータ (量子化) | 6 B |
| LPF の状態 + 係数 + 前の係数 | 12 B |
| **合計** | **22 B** |

- 上限は `EngineConfig::max_filtered_voices` (既定 512) → **約 11 KB**。ほかに、
  ボイス → 行の逆引きが全ボイスに 2 B ずつ (4096 ボイスで 8 KB)。
  全ボイスの SoA に足す案 (+18 B × 4096 = 72 KB) の約 1/4。
- 上限を超えた場合、そのボイスにはコーン / LPF をかけない (音は鳴る)。件数を計数し、
  Notification `FilteredVoiceOverflow` で知らせる。
- ボイスの swap_remove に合わせて、参照 (dense index) を更新する。

### ボイスをまたいだ一括処理 `VoiceBatch`

LPF は前のサンプルの結果を使うので、1 体の中では並列にできない。ボイスどうしは無関係なので、
**16 体のモノラル信号を溜め、同じ番号のサンプルを同時に進める** (`source/mixing/voice_batch.rs`)。

```
展開・補間 (ボイスごと) → 16 体たまったら [LPF → 音量 → バスへ加算] をまとめて実行
```

- **対象**: 内蔵 LPF を使い、エフェクトチェーンも Send も無いボイス。出力はステレオ、コールバックは
  1024 フレームまで。途中から鳴る・途中で止まるボイス、Sequence、ストリーミングの
  ボイスは 1 体ずつ処理する (ストリーミングは供給が足りないと信号を書かないことがあり、前のボイスの信号が残る)。
- 1 体ずつ処理したときと同じ計算で、違いは足す順番による丸め誤差だけ (テストで 1e-5 未満を確認)。
- メモリは `16 × (1024 + 16) × 4 B` = **約 67 KB** (固定)。
- SIMD は `wide` の型で書く。配列のループに任せると一部しかベクトル化されず、試作では数倍遅かった。

サウンドスレッド全体の負荷 (M4 Max、rustc 1.89、i16 の mono、512 フレーム、向きと位置を毎回動かす)。
`cargo test --release -p nezia --lib voice_batch_tests::speed -- --ignored --nocapture` で測る。

| ボイス | 出力先のバス | LPF なし | 1 体ずつ | まとめて |
|---|---|---|---|---|
| 1 | 1 | 0.008% | 0.022% | 0.031% |
| 8 | 1 | 0.036% | 0.148% | **0.052%** |
| 32 | 1 | 0.132% | 0.573% | **0.146%** |
| 256 | 1 | 1.01% | 4.64% | **1.17%** |
| 256 | 8 | 1.06% | 4.63% | **1.98%** |

- 1 体だけだと、空いた列も計算するぶん 0.01% ほど増える。2 体から速くなる。
- 出力先のバスが混ざると、フィルタのあとの加算がボイスごとになり、効果が小さくなる。

### 13-1 の実装メモ

- **API**: `ClipSpatial::cone: Option<ClipCone>`。角度は軸をまたいだ全体の角度 (0〜360 度)。
  範囲外の値は丸め、外角が内角より小さければ内角にそろえる。向きは `set_emitter_forward` /
  `batch_set_emitter_transforms` で渡す。
- **LPF**: `y += a × (x − y)`。こもりの量 `m` からカットオフを `20000 × (200 / 20000)^m` Hz と
  決め、`a = 1 − exp(−2π × fc / fs)`。`m = 0` は `a = 1` (素通し)。鳴り始めは最初のサンプルの値から
  始める (0 から始めるとフェードインになる)。
- **ステレオの素材**: LPF はモノラルにしてからかける。向きによってステレオとモノラルが
  切り替わらないよう、`outer_lpf > 0` のコーンでは正面でもモノラルにする。音量だけのコーンは
  ステレオのまま。
- **コーンの音量は仮想化より前に掛ける**。後ろを向いて聞こえないボイスは、物理ボイスを譲る。
- **3D の有無を切り替えられる**ので、行は Clip にコーンがあれば確保し、2D の間は効かせない。
- **Sequence** は子ごとにコーンを付け外しする。出番を待つ行は持たない。上限の計数も子ごと。
- **`FilteredVoiceOverflow { count }`** はコールバックごとに 1 件にまとめる。
- **daemon の試聴**ではエミッターに位置も向きも無いので、コーンは効かない (proto にも項目を置かない)。
- **`StopAll`** はワールドを作り直していたが、サウンドスレッドで確保が起き、容量・リスナーの
  フォーカス・音速が既定値に戻っていた。ボイスを 1 つずつ消す形に直した。

---

## 実装順序

```
Phase 1 (MVP)
  └─ SP-01 距離減衰
  └─ SP-02 3D パンニング（ステレオ・イコールパワー）
  └─ SP-03 リスナー管理
  └─ SP-04 減衰モデル選択
  └─ SP-05 有効/無効切替
  └─ SP-06 リスナーフォーカス

Phase 2
  └─ SP-10 ドップラー効果

0.3.x
  └─ エミッター化 + 2 段階の空間計算
  └─ SP-11 サウンドコーン + ボイス内蔵 LPF

Phase 3
  └─ SP-12 オクルージョン
  └─ SP-13 HRTF（binaural）
  └─ SP-14 リバーブゾーン
```
