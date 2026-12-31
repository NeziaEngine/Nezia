# ECS アーキテクチャ

NEZIA ENGINE はゲームエンジンの ECS（Entity-Component-System）パターンを参考にしたデータ指向設計を採用する。
ただし汎用 ECS フレームワークではなく、サウンドミドルウェアに特化した構成をとる。
各 System はドメイン固有の Entity 空間・Component ストア・処理ロジックを自己完結して管理する。

## 三つの役割

### Entity

スパースセットが発行する `EntityId`（`index` + `generation`）。
個々のサウンドオブジェクト（Source、バス等）を一意に識別するハンドル。
データは持たず、識別子としてのみ機能する。

各 System が独自に EntityId を発行・管理する。Source の EntityId と Bus の EntityId は
異なる System が管理する独立した空間に属する。

### Component

Entity に紐づくデータ。System 内の密配列（dense array）に SoA レイアウトで格納される。

命名規則: **`〈名前〉Component`**（例: `SourceComponent`）

Component は純粋なデータの集合であり、ロジックを持たない。
各フィールドは System 内で独立した `Vec<T>` として格納され、
必要なフィールドだけを走査するキャッシュ効率の高い処理が可能。

```
SourceComponent（Source 1体あたりのデータ）
├── vol: f32              音量
├── pitch: f32            ピッチ倍率
├── sample_offset: f64    再生位置
├── audio_buffer: BufferKey  再生する AudioBuffer の位置と世代 (u32 に詰める)
└── output_bus: u32       出力先バスの密配列インデックス

BusComponent（バス1本あたりの初期パラメータ）
├── gain: f32             音量倍率
└── output_bus: EntityId  出力先バスの EntityId
```

#### SoA タグコンポーネント

`bool` 型の SoA 密配列は「タグコンポーネント」に相当する役割を果たす。
例として `BusSystem` の `muted: Vec<bool>` は `BusComponent` の外に独立したフィールドとして管理され、
バス生成時は常に `false` で初期化される。

これにより:
- `BusComponent`（初期化パラメータ）に mute 状態を混在させずに済む
- 生成後に `set_muted()` でトグルでき、`gain` の値を保持したままミュートできる
- ホットループでは `muted[i]` を参照するだけで分岐が確定する

### System

Component を保持・操作する処理単位。スパースセットの管理と、
毎フレームの `update()` による一括処理を担当する。

命名規則: World（データ）は **`〈名前〉World`**、System（処理）は **`〈名前〉System`**（例: `SourceWorld` / `SourceSystem`, `BusSystem`）

System の責務:

| 責務 | 説明 |
|---|---|
| Entity 管理 | 自身のスパースセットによる EntityId の発行・回収 |
| Component ストレージ | SoA 密配列の管理（spawn / despawn） |
| `update()` | 毎フレーム（毎オーディオコールバック）の一括処理 |
| Component アクセス | 個別・一括の読み書き API |

## 全体構造

```
SoundEngine（ファサード）
  │
  │  コマンド経由で操作を指示
  │
  ├─▶ SourceWorld（データ）
  │     ├── sparse / dense 管理（EntityId 発行）
  │     └── SourceComponent データ（SoA 密配列）
  │           ├── vol[]
  │           ├── pitch[]
  │           ├── sample_offset[]
  │           ├── audio_buffer[]
  │           └── output_bus[]       ← BusSystem の密配列インデックス
  ├─▶ SourceSystem（処理）
  │     └── update(&mut SourceWorld, ...)
  │           └── ミキシング: AudioBuffer からサンプルを読み出し BusSystem の
  │                           mix_buffer[output_bus] に加算
  │
  └─▶ BusSystem（System）
        ├── sparse / dense 管理（EntityId 発行）
        ├── BusComponent データ（SoA 密配列）
        │     ├── gain[]
        │     ├── muted[]            ← SoA タグコンポーネント（BusComponent 外）
        │     └── output_bus_dense[] ← 親バスの密配列インデックス
        ├── mix_buffer[]  ← フラット中間バッファ（max_buses × MAX_MIX_BUFFER_SIZE）
        ├── process_order[]  ← リーフ→ルート順の処理順序
        └── update()
              ├── process_order 順に gain 適用・mute 処理・親バスへ加算
              └── マスターバス mix_buffer → output_buffer コピー
```

- **SoundEngine** はファサードであり、System ではない。複数の System やリソースを束ねて外部にシンプルな API を公開する窓口。
- **AudioBuffer** は Component でも System でもなく、アセット（共有リソース）。複数の Source が同一の AudioBuffer を参照できる。

## System の update() パターン

各 System は `update()` メソッドを持ち、毎フレーム呼び出される。
サウンドスレッドのオーディオコールバック内で実行されるため、
リアルタイム制約（ロック禁止・ヒープ確保禁止）に従う必要がある。

オーディオコールバック内の呼び出し順序:

```rust
// 1. mix_buffer をゼロクリア
bus_system.clear_mix_buffers(sample_count);

// 2. 各 Source のサンプルをバスの mix_buffer に加算
{
    let mix_buf = bus_system.mix_buffer_mut();
    let stride = bus_system.bus_stride();
    SourceSystem::update(&mut source_world, mix_buf, stride, device_channels, device_sample_rate, &buffers);
}

// 3. バス処理 → output_buffer
bus_system.update(data, device_channels, sample_count);
```

```rust
impl SourceSystem {
    /// BusSystem の mix_buffer に全アクティブ Source のサンプルを加算ミキシングし、
    /// 再生完了した Source を自動的に despawn する。
    pub fn update(
        world: &mut SourceWorld,
        bus_mix_buffer: &mut [f32],   // BusSystem のフラットバッファ
        bus_stride: usize,            // バスあたりのスライド幅
        device_channels: usize,
        device_sample_rate: f32,
        buffers: &[Option<Arc<AudioBuffer>>],
    );
}

impl BusSystem {
    /// process_order 順に gain 適用・mute 処理・親バスへの加算を行い、
    /// マスターバスの mix_buffer を output_buffer にコピーする。
    pub fn update(
        &mut self,
        output_buffer: &mut [f32],
        device_channels: usize,
        sample_count: usize,
    );
}
```

## データ構造の使い分け (0.3.x)

> 2026-12-20 決定。ここまでの節はサウンドスレッドの ECS を説明している。0.3.x では
> 制御スレッド ([threading.md](threading.md)) にも毎フレーム一括処理するものが増えるため、
> どこで何の形を取るかを次の基準で決める。

### 基準

| 性質 | 形 | 理由 |
|---|---|---|
| **毎フレーム (毎コールバック / 毎 `update()`) 一括で処理する Entity** | **ECS**: World (スパースセット + SoA) + System | 連続メモリを端から舐める。SIMD とプリフェッチが効く |
| **参照されるときだけ 1 件ずつランダムに引くアセット** | **登録簿**: 世代付きスロット配列。1 件は **AoS** (キャッシュライン 1 本に収める) | 1 件を読むとき全フィールドを使うので、まとめて置くほうが速い |
| **一部の Entity だけが持つデータ** | **任意コンポーネント**: 持つ Entity だけの密配列 (Entity への参照付き)、上限は `EngineConfig` | 使わない Entity のぶんのメモリを取らない |
| **件数が可変な子要素** (アクション列・エフェクト雛形・Container の子) | **平らな配列 + 範囲**: 全件を 1 本の配列に並べ、親は (開始位置, 長さ) だけ持つ | 親ごとの `Vec` を持たない。細かい確保もポインタ追跡もない |
| **キー検索** (論理 ID → 実体) | ソート済み配列 + 二分探索 | `HashMap` の空きバケット・管理領域を持たない。検索は登録時と `PostEvent` 時だけ |

### スレッドごとの配置

| スレッド | ECS (World + System) | 登録簿 (アセット) |
|---|---|---|
| サウンド | `SourceWorld` / `BusWorld` / `SpatialWorld` / `EffectWorld` (既存)、`EmitterWorld` / `TimedActionWorld` / `SequenceWorld` (0.3.x)、任意コンポーネント `FilteredVoiceWorld` (コーン + ボイス内蔵 LPF)、`ParamWorld` (ゲームパラメータ、0.4.x) | `ClipDef` 表・カーブ表・バッファ表 (制御スレッドから `ArcSwap` で共有、読み取り専用) |
| 制御 | `PlayingWorld` + `PlayingSystem`、通知の差分取得 `NotificationSystem` | `SoundObjectWorld` / `EventWorld` / `SoundDictionary` / Switch Group |
| ゲーム | — (ID の発行と共有 SoA への書き込み口のみ) | — |

`update()` (制御スレッド) は System を決まった順番で呼ぶ処理になり、
サウンドスレッドのコールバックと同じ構図になる:

1. `NotificationSystem` — サウンドスレッドのビットセット・状態から差分を取る
2. ボイス終了の後始末 (スロット回収) を一括で行う
3. `PlayingSystem` — Playing ごとのボイス数を更新し、終了した Playing を判定する
4. コマンドバッファの処理 (Event の展開 → サウンドスレッドへのコマンド)
5. ゲームスレッドへの通知の公開

### CPU を使ってメモリを減らすときの条件

メモリ優位 ([ロードマップ「横断テーマ — メモリ優位」](../../roadmap/roadmap.md#横断テーマ--メモリ優位)) のために
CPU 処理を増やすことは積極的に採用する。ただし **増やす CPU 処理は一括処理 (連続した
メモリを読むループ) に限る**。例: ビットセットを 64 語読む、i16 → f32 変換をミックスに畳み込む、
量子化した値を毎コールバック展開する。ボイスごとの `HashMap` 検索やポインタ追跡のように
キャッシュを乱す処理は、メモリが減っても採らない。

### メモリのガードレール

- サウンドスレッドの容量はすべて `EngineConfig` の上限から算出して初期化時に確保する。
  各設計書に **算出式とバイト数の表** を書く。
- アセットは登録量に比例させ、最大数ぶんを先取りしない。
- 任意機能は遅延確保 (例: プロファイラ、録音用リング)。
- 設定から決まる量は `EngineConfig::memory_budget()` で起動前に求められる
  ([guardrails.md](../../roadmap/guardrails.md#メモリ))。
- 事前確保が実際に効いていること (triple buffer の clone で capacity が失われる等) と、
  既定設定での `memory_stats()` 合計が予算内であることをテストで担保する。

## 命名規則まとめ

| 役割 | 接尾辞 | 例 |
|---|---|---|
| Entity | — | `EntityId` |
| Component | `Component` | `SourceComponent`, `BusComponent` |
| World（データ） | `World` | `SourceWorld` |
| System（処理） | `System` | `SourceSystem`, `BusSystem` |
| ファサード | — | `SoundEngine` |
| アセット | — | `AudioBuffer`, `ClipDef` |
| アセット登録簿 | `World` (一括処理しないもの) | `SoundObjectWorld`, `EventWorld` |
| 任意コンポーネント | `World` | `FilteredVoiceWorld` / `ParamWorld` |
