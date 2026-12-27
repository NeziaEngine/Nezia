# Container (Random / Switch / Sequence)

NEZIA ENGINE の Container 機能設計。Wwise / CRI ADX の Cue 系機能の縮小版。
本ドキュメントは [ロードマップ](../../roadmap/roadmap.md)
**Phase 4-2** の段階的実装のうち、**第一弾「Random Container 単体」** の設計を扱う。

Switch / Sequence Container は 0.3.x で追加する (末尾の [Switch Container (0.3.x)](#switch-container-03x) /
[Sequence Container (0.3.x)](#sequence-container-03x))。0.3.x では Container は
サウンドオブジェクトの一種として `SoundObjectWorld` に統合され、子もサウンドオブジェクトになる
([sound-object.md](sound-object.md))。Random は `register_random` で登録して `play_sound` で鳴らす。
`ContainerWorld` と `*_container` API は 9c-4b で削除した。以下の Random の節は 0.2.x 時点の設計。

---

## スコープ

### この PR で扱う
- **Random Container** — 子の中から 1 つランダムに選んで再生する論理オブジェクト。
- 子: `BufferId` のみ (1 子 = 1 ワンショットサウンド)。
- 戦略: 一様確率 + **avoid-last** (子が 2 つ以上のとき、直前に引いたものは続けて引かない)。
- API: `create_random_container` / `destroy_container` / `play_container` / `play_container_with_handle`。

### この PR では扱わない (将来拡張)
- **Container ネスト** — 子に Container を含める。データ型 (`enum ContainerChild`) では予約だけしておき、API では受け付けない。
- **Switch Container** — 外部スイッチ値で分岐。
- **Sequence Container** — 順序再生 + クロスフェード (3-4 PlayScheduled が前提)。
- **重み付き選択** — 各子に確率を持たせる。
- **子ごとの volume / pitch ランダマイズ** — `±n dB` / `±n cent` の範囲指定。
- **3D 再生** — `play_to_bus` 系のみ対応。3D 位置を持つ Source として再生する API は将来追加。

---

## 設計判断サマリ

| 判断点 | 採用 | 不採用 | 理由 |
|---|---|---|---|
| 配置スレッド | **メインスレッド完結** | audio thread に Container World を持つ | Container は「再生指示の解決ロジック」であり DSP を持たない。audio thread に流す必要がない。リアルタイム制約 (lock / alloc 禁止) を考慮する場所が増えない |
| ハンドル型 | **独自 `ContainerId`** | `EntityId` を流用 | audio thread に流れないので EntityId の二層 ID 設計とは意味的に別物。混同を避けるため新規型 |
| 子の型 | **`enum ContainerChild { Source(BufferId) }`** | `Vec<BufferId>` 直 | 将来 `Container(ContainerId)` を足すときに破壊的変更を回避。今 PR では `Source` バリアントのみ受理 |
| スロット管理 | **generation 付き Vec<Slot>** (BufferPool 同型) | スパースセット (dense 配列) | Container は数が少なく random access 中心。dense packing の利点 (一括イテレーション) が活きない。BufferPool と同パターンで揃える |
| Random 選択 | **xorshift64 + avoid-last** | `rand` クレート / `Vec` シャッフルバッグ | 依存追加なし、状態 8 バイト、判定分岐ゼロで高速。avoid-last は再抽選方式 (子 2 個以上で常に終了) |
| PRNG seed | **時刻 (ns) ⊕ container index** | グローバル決定的 seed | 個体差 + 起動ごとの差をつけたいが、テスト容易性のため後で seed override API を足せる構造にする (今 PR ではしない) |
| `play_container` の意味論 | **メインスレッドで子を 1 つ選び `Command::PlayToBus` を発行** | 専用 Command を audio thread に送る | audio thread 側に追加コード不要。既存の Source 再生経路をそのまま再利用 |
| 0 子のときの挙動 | **`create_*` を `None` で拒否** | 作れるが `play` が no-op | 0 子 Container は意味がない。作成時に弾く |
| 子 1 個のときの avoid-last | **無効化** (常にその 1 個を返す) | 再抽選で無限ループ | 自明な防御 |

---

## アーキテクチャ全体図

```
[main thread]
SoundEngine
  ├─ create_random_container(&[BufferId]) ─→ ContainerWorld.spawn_random()
  │                                          ContainerId 返却
  │
  └─ play_container(id, vol, pitch, bus, looping)
       ↓
       ContainerWorld.pick(id) ─→ BufferId
       ↓
       既存 play_to_bus / play_with_handle 経路に委譲
       ↓
       Command::PlayToBus / SpawnSource ─→ [audio thread]
```

audio thread 側には新規コマンド・新規 World は **一切追加しない**。

---

## データ構造

### `ContainerId`

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContainerId {
    pub index: u32,
    pub generation: u32,
}
```

`BufferId` と同じ generation 付きハンドル。FFI 層との互換のため `#[repr(C)]` を付与。

### `ContainerChild`

```rust
pub(crate) enum ContainerChild {
    Source(BufferId),
    // Container(ContainerId), // 将来用
}
```

Phase 4-2 第一弾では `Source` のみ。`Container` バリアントの追加で破壊的変更にならないよう enum 化しておく。

### `RandomContainer`

```rust
pub(crate) struct RandomContainer {
    children: Vec<ContainerChild>,
    last_picked: Option<usize>,
    rng_state: u64,
}
```

- `children`: 1 個以上 (作成時に保証)。
- `last_picked`: 直前に返したインデックス。avoid-last 用。
- `rng_state`: xorshift64 状態。0 にならないよう初期化時に保証。

### `ContainerWorld`

```rust
pub(crate) struct ContainerWorld {
    slots: Vec<Slot>,
    free_list: Vec<u32>,
    next_index: u32,
}

struct Slot {
    generation: u32,
    occupied: bool,
    container: Option<RandomContainer>, // Switch/Sequence を足すなら enum 化
}
```

`MAX_CONTAINERS` 上限あり (=128)。

---

## 主要 API

```rust
impl SoundEngine {
    /// Random Container を生成する。子は 1 個以上必須。
    /// `BufferId` の有効性は呼出側責任 (将来は resolve チェックも入れる)。
    #[must_use]
    pub fn create_random_container(&mut self, children: &[BufferId]) -> Option<ContainerId>;

    /// Container を破棄する。再生中の Source には影響しない (既に独立した Source として走っている)。
    pub fn destroy_container(&mut self, id: ContainerId) -> bool;

    /// Container から子を 1 つ選んで指定バスに再生する (fire-and-forget)。
    #[must_use]
    pub fn play_container(
        &mut self,
        container: ContainerId,
        vol: f32,
        pitch: f32,
        bus: EntityId,
        looping: bool,
    ) -> bool;

    /// Container から子を 1 つ選んでハンドル付きで再生する。
    /// 返るのは選ばれた **その 1 つの Source の EntityId**。
    /// Container 自体のハンドルは `ContainerId` のまま。
    #[must_use]
    pub fn play_container_with_handle(
        &mut self,
        container: ContainerId,
        vol: f32,
        pitch: f32,
        bus: EntityId,
        looping: bool,
    ) -> Option<EntityId>;
}
```

---

## Random 選択アルゴリズム

```
fn pick(&mut self) -> ContainerChild:
    if children.len() == 1:
        return children[0]                  # avoid-last 不要

    loop:
        let r = xorshift64(&mut rng_state) % children.len()
        if last_picked != Some(r):
            last_picked = Some(r)
            return children[r]
        # 同じインデックスを引いたら再抽選
```

- xorshift64 は 1 サイクルで `state ^= state << 13; state ^= state >> 7; state ^= state << 17;` の 3 演算。
- 子 2 個のとき、再抽選確率は 1/2 なので期待ループ回数は 2。子 3 個以上では 1.5 以下。最悪のケースでも O(1) 期待値で終了する。

---

## 設計上のガードレール

[ロードマップのガードレール](../../roadmap/guardrails.md) を遵守:

1. **既存 ECS / SoA / コマンドパターンを壊さない** — Container はメインスレッド側のみで完結し、audio thread には影響しない。
2. **サウンドスレッドのリアルタイム制約** — そもそも audio thread に Container コードが入らないので無関係。
3. **最速経路を保つ** — Container を使わない既存ユーザーには影響なし。
4. **API はメジャー実装に寄せる** — Wwise の Random Container / FMOD Multi Instrument の最低機能セットに揃える。

---

---

## Unity 統合での露出 (参考: `Nezia.Unity` リポジトリで実装)

core API のみを今 PR で出す。Unity 側の実装は別リポジトリだが、core 側の
`enum ContainerChild` の設計判断は Unity 側のクラス階層と同型である必要があるため、
方針だけここに記録する。

### A 経路 (ドロップイン互換)

**共通抽象基底 `NeziaSoundAsset` を介して Single / Random を統一的に扱う**:

```csharp
public abstract class NeziaSoundAsset : ScriptableObject {
    internal abstract void Resolve(NeziaSoundEngine engine);
    internal abstract bool PlayTo(NeziaAudioSource src, /* vol / pitch / ... */);
}

public class NeziaAudioClip : NeziaSoundAsset {
    [SerializeField] AudioClip clip;        // or byte[]
    BufferId resolvedBuffer;
}

public class NeziaRandomContainer : NeziaSoundAsset {
    [SerializeField] NeziaSoundAsset[] children;  // ← 基底型配列
    ContainerId resolvedContainer;
}

public class NeziaAudioSource : MonoBehaviour {
    [SerializeField] NeziaSoundAsset sound;       // Inspector D&D
    public void Play() => sound?.PlayTo(this, ...);
}
```

**設計判断**:
- `NeziaAudioSource.sound` は **基底型 `NeziaSoundAsset`** を受ける。Single でも Random でも
  Inspector 操作・コード側の `Play()` 呼び出しは同一。AudioSource 互換の体験を保つ。
- `NeziaRandomContainer.children` も **基底型 `NeziaSoundAsset[]`**。これにより:
  - 今は子に `NeziaAudioClip` のみ指定可 (`Resolve` で検証してエラー表示)。
  - 将来 core 側が `ContainerChild::Container(ContainerId)` を受け付けたとき、
    Inspector 構造を変えずにネストが組めるようになる (C# 側のクラス階層と
    core 側の `enum ContainerChild` の予約が同型になっている)。

### B 経路 (プロジェクトファイル)

オーサリングツールが論理 ID 文字列で Container を定義し、JSON にシリアライズ。
ランタイムロード時に `create_random_container` を呼んで物理 ID に解決し、
`HashMap<HashId, ContainerId>` に登録する。ゲームコードは
`engine.Play("sfx/footstep_random")` のように論理 ID 経由で発火する。

詳細は将来の `docs/design/authoring/` で扱う。

---

## Switch Container (0.3.x)

> **0.3.x 目標設計** (2026-12-20 決定)。
>
> **実装状況** (作業キュー 12 を 3 分割):
> - **12-1 済 (core + FFI)**: Switch Group と Switch Container、Sequence の Step。末尾の「12-1 の実装メモ」
> - **12-2 済 (core + FFI)**: Sequence の Continuous。末尾の「12-2 の実装メモ」
> - **12-3 済 (Unity)**: `NeziaSwitchContainer` / `NeziaSequenceContainer` / `NeziaSwitchGroup` (Nezia.Unity リポジトリ)

### Switch Group: Wwise の Switch と State を 1 つにまとめる

Wwise では **Switch** (Game Object ごとの値) と **State** (全体で 1 つの値) が別の概念だが、
どちらも「値によって鳴らす音を変える」もので経路が 2 本ある。NEZIA では **Switch Group** 1 つにまとめる
(C'「経路は 1 本」)。

- 各 Group は **全体の値** を持つ (State に当たる)。
- エミッターごとに、その値を **上書き** できる (Switch に当たる)。
- 値を決めるときは、エミッターに上書きがあればそれ、なければ全体の値。

| データ (制御スレッド) | 形 | メモリ |
|---|---|---|
| 全体の値 | Group ごとに u16 | Group 256 個で 512 B |
| エミッターごとの上書き | **エミッター 1 つにつき最大 4 件** の (Group u16, 値 u16) | 4 B × 4 × 1024 = 16 KB |

- 「全エミッター × 全 Group」の 2 次元表 (1024 × 256 × 2 B = 512 KB) にはしない。
  1 つのエミッターが使う Group は数個なので。5 件目の上書きはエラーを返す。
- `SetSwitch(group, value, emitter?)` はゲームスレッド → 制御スレッドのコマンド (値を読むのは
  制御スレッドだけ)。`PostEvent` と同じコマンドバッファを通るので、呼んだ順に反映される。

### 定義と解決

- 定義: Group、(値 → 子) の対応 (平らな配列)、既定の子。
- 解決は **再生する時点で 1 回だけ**。遅延付きの場合は `PostEvent` を呼んだ時点の値
  ([event.md](event.md))。
- **鳴っている途中で値が変わっても切り替えない** (0.3.x の範囲)。Wwise の再生中の切り替え
  (Continuous Play と切り替え時のフェード) は実例が出てから追加する。

## Sequence Container (0.3.x)

> **0.3.x 目標設計** (2026-12-20 決定)。

### モード

| モード | 動き | 例 |
|---|---|---|
| **Step** | 呼ぶたびに次の子を 1 つ鳴らす | コンボ攻撃のボイス |
| **Continuous** | 子を続けて鳴らす (間隔、クロスフェード、ループ) | BGM のイントロ → ループ、環境音の連続再生 |

- Step の進み具合は **Container ごとに 1 つ** (どのエミッターから呼んでも同じ順番で進む)。
  エミッターごとの進み具合は実例が出てから検討する。

### Continuous のつなぎ目はサウンドスレッドでサンプル単位に合わせる

- 開始時刻を前もって計算して全部予約する方法は、**ピッチが変わると長さが変わる** ので使えない
  (エミッターの pitch は再生中も変えられる)。
- **サウンドスレッドが子の終わりを検出したフレームから、次の子を鳴らす**。ピッチが変わっても
  継ぎ目は必ずサンプル単位で合う。
- **ボイスのスロットは 2 つを交互に使う**。Sequence の再生 1 回につき、制御スレッドがスロットを
  2 つ先に割り当てる。クロスフェードで重なるのは最大 2 本なので足りる。サウンドスレッドで確保しない。
- **クロスフェードは長さが分かっている静的バッファの子だけ**。ストリーミングの子は実際に
  終わった時点で、クロスフェードなしですき間なくつなぐ。

| `SequenceWorld` (サウンドスレッド、ECS) | |
|---|---|
| 同時に再生できる Sequence | 64 (上限、`EngineConfig`) |
| 1 再生あたり | 解決済みの子のリスト (最大 64 件 × 4 B) + カーソル・ループ・クロスフェードの状態 |
| 合計 | **約 24 KB**、初期化時に確保 |

### 入れ子の子は投稿時に解決する

- Continuous の子に Random などが入れ子になっていた場合、**`PostEvent` を呼んだ時点で全部を
  解決して平らなリストにする** (入れ子の Event と同じ方針)。
- **代償**: ループしても選ばれる子は毎回同じ (Wwise はループのたびに選び直す)。影響が大きいのは
  「Random を含む環境音のループ」。必要になったら「ループの切れ目で制御スレッドに選び直しを
  依頼する」拡張を足す。

---

## 12-1 の実装メモ

- **Group の登録**: `register_switch_group(初期値)` で世代付きの `SwitchGroupId` を得る。値は u16 で、
  意味 (名前との対応) は呼び出し側が決める。Group を解除すると、その Group の上書きも消える。
- **上書きの上限を呼び出し時に返す**: 値を書くのは要求を処理する `update()` だが、4 件の枠の
  割り当てだけは呼び出し時に行い、5 件目は `set_emitter_switch` が `false` を返す。そのため
  「枠を使っている Group」の表 (8 B × エミッター) を別に持つ。どちらの表も、初めて上書きしたときに
  使ったエミッターの番号まで伸ばす (Switch を使わなければ 0 B)。
- **エミッターの破棄**: 上書きを外すのも要求の列を通す。同じフレームの「上書き → 再生 → 破棄」
  (撃ちっぱなし) では、その再生に上書きが効く。
- **当てはまる子が無い場合**: 既定の子があればそれを鳴らす。無ければ何も鳴らさず、`PlayFailed` も
  出さない (そう作られているので失敗ではない)。Playing は `EventStarted` → `EventEnded` で終わる。
- **`ContainerPicked` の `index`**: Switch は `cases` の何番目か、既定の子なら `cases` の件数。
- **子の配列**: Container を解除したら子を取り除いて詰める (0.2.x からの Random では、解除しても
  子の配列が残って増え続けていたのを合わせて直した)。

## 12-2 の実装メモ

- **API**: `register_sequence_continuous(children, &SequenceParams { join, looping })`。つなぎ方は
  `SequenceJoin::Gap(秒)` (0 ならすき間なし) か `Crossfade(秒)` (等パワー)。子は入れ子を平らにして
  64 個まで (登録時に確認する)。
- **継ぎ目**: 子が終わったフレームをミックスの結果から知り、同じコールバックのそのフレームから次の子を
  鳴らす。端数 (1 フレーム未満の行き過ぎ) も次の子へ引き継ぐ。1 つの音を分けて登録し、つないで
  鳴らすと、元の音とサンプル単位で一致する。
- **ボイスの行**: 出番を待つ行は `Scheduled` のまま置いておき、次の子は始める瞬間に読み込む。
  そのため、ループやエミッターの設定の変更は次の子から効く。
- **ゲームからは 1 つのボイスに見える**: `VoiceStarted` / `VoiceEnded` は 1 回ずつ。仮想化の通知は
  今の子のもの。`LoopWrapped` は子のループに加えて、Sequence が先頭へ戻ったときも届く。
- **ループする子はそこにとどまる** (イントロ → ループの BGM)。`set_playing_loop(p, false)` で今の回の
  終わりに抜けて次の子へ進み、Sequence 全体のループも切れる。`true` は全体のループだけを有効にする。
  エミッターのループの上書きも、子ではなく全体に効く。
- **Playing の操作**: 音量・ピッチなどは、ゲームが設定するまでは子ごとの値を使い、設定した後は残りの
  子にも効く。ゲームが付けた Send とエフェクトは今の子に付いて回る。Seek は今の子の中だけを動かす。
- **クロスフェードの長さ** は、どちらの子でも長さの半分まで (3 つ同時に重ならないように)。前の子の
  残りからゲインを決めるので、途中でピッチが変わっても前の子は必ず終わりで 0 になる。ループする子と
  ストリーミングの子の前後では重ねず、すき間なくつなぐ。
- **鳴らせない子は飛ばす**: 再生中に登録を解除した Clip・解放したバッファ。
- **ストリーミングの子** は鳴り終わるたびにワーカが先頭へ巻き戻す。依頼に気づくまで最大 10 ms ほど
  かかるので、短いストリーミングの子だけでループさせると間が空くことがある。
- **上限**: 同時に `EngineConfig::max_sequences` (既定 64、`0` なら使わない)。超えると
  `PlayFailed` (`VoiceLimit`)。ボイスは 1 再生につき 2 つ使う。

---

## 関連ドキュメント

- [ロードマップ](../../roadmap/roadmap.md) — Phase 4-2 の位置付け
- [Source ワールド](source.md) — Container が解決した結果として spawn される Source の寿命モデル
- [統合戦略](../integration/CONCEPT.md) — A/B 二経路ワークフローの全体像
