# プロシージャルサウンド (Synth)

> **構想段階** (2026-12-22)。実装時期は未定 (M4 以降を想定)。型名・API 形・容量は仮の値で、
> 着手時に PoC のベンチ結果を見て確定させる。

録音素材を持たず、**オシレーター・ノイズ・フィルタ・エンベロープを組み合わせて音を合成する**
サウンドオブジェクト `Synth` を定義する。特定の音 (風・打撃など) 専用のモデルではなく、
**汎用の部品をパラメータで組み、一定の自由度で音を作れる** ことを目指す。

このドキュメントの目的は個別の音作りレシピではなく、**「どこまで自由にするか」の線引きと、
それを SoA / スパースセットの上にどう載せるか** を確定することにある。

---

## 立ち位置

### 他ミドルウェアとの比較

| | 合成方式 | フィルタ | 自由度 | 大量のボイス |
|---|---|---|---|---|
| Wwise | 用途別プラグイン (Synth One / SoundSeed Air・Impact・Grain / Impacter) | Synth One は簡素 | 低〜中 (プラグインごとに構成固定) | 売りにしていない |
| FMOD | Oscillator DSP を Core API の DSP グラフで接続 | Multiband EQ (biquad 系 + one-pole) | 中〜高 (プログラマが組む) | DSP ノード単位。DoD ではない |
| Unreal MetaSounds | 任意のノードグラフ (サンプル精度) | Biquad / Ladder / SVF / One-pole など豊富 | 最高 | グラフのインスタンス単位で重い。UE 専用 |
| Unity | 標準なし (`OnAudioFilterRead` で自作) | LPF / HPF のみ | 自作次第 | マネージドの制約 |
| **NEZIA** | **トポロジ固定の汎用シンセ** | **複数種類 (Biquad / SVF / Ladder / Comb …)** | **中〜高 (パラメータとモードで出す)** | **SoA で数百〜数千ボイス** |

NEZIA は **Wwise (固定モデル) と MetaSounds (自由グラフ) の中間** に立つ。
打ち出しは「MetaSounds に近い音作りの幅を、エンジン非依存かつ大量ボイスで」。

### 3 本柱・横断テーマとの関係

- **柱1 (データ指向)**: 合成は状態が小さく (位相・エンベロープ・フィルタ状態で数百 B)、
  全ボイスが同じ処理をする計算律速の処理。サンプル再生 (メモリ律速) よりも SoA とボイス方向の
  SIMD が効く。
- **柱2 (意図マクロ)**: トポロジが固定なのでパッチは「パラメータの集合」になり、
  意図マクロの curve の行き先にそのまま使える。
- **柱3 / AI**: パッチはデータなので、LLM が生成・調整しやすい (グラフ生成よりずっと扱いやすい)。
- **横断テーマ「メモリ優位」**: 合成音は PCM を持たない。「波形を持たない音」は最も強い
  メモリ優位になる。

---

## 線引きの原則 — トポロジ固定、パラメータとモードは自由

自由度を絞るための判断基準を 1 つに決める。

| 入れる | 入れない |
|---|---|
| 固定の段に **モード enum を 1 つ足すだけ** で表現できるもの | インスタンスごとに **処理の形 (グラフ) が変わる** もの |
| 段の **有効 / 無効** の切り替え | **サンプル単位で分岐** するもの |
| モジュレーション行列の **固定数スロット** | 任意の演算ノード・任意のフィードバック網 |

モードごとにボイスを束ねれば、ホットループ内に分岐は残らず SoA と SIMD が保てる。
インスタンスごとにグラフの形が違うと SoA の均質性が崩れ、ノード単位の動的ディスパッチが要る。
これは [dsp.md](dsp.md) で `Box<dyn Effect>` を不採用にし enum + match にした判断と同じ理由で避ける。

さらに自由度が必要になったら、グラフ化ではなく **トポロジの種類を増やす**
(`SynthArch::Subtractive | Fm4Op | Modal | Waveguide`)。[dsp.md](dsp.md) の
「閉じた enum + 種別ごとの World」と同じ考え方。初期実装は `Subtractive` のみ。

---

## 設計判断サマリ

| 判断点 | 採用 | 不採用 | 理由 (要約) |
|---|---|---|---|
| 自由度 | トポロジ固定 + モード + 固定スロットのモジュレーション | 任意のノードグラフ | SoA / SIMD を保つ。グラフ形が揃わないと DoD の利点が消える |
| 位置付け | **サウンドオブジェクトの一種** (`Clip` / Container と並ぶ `Synth`) | 独立したサブシステム / エフェクトの一種 | Event・エミッター・3D・Send・仮想化・ボイスのエフェクトチェーンをそのまま使える |
| 定義の置き場 | `SynthDef` を登録簿に置き、サウンドスレッドと共有 (`ClipDef` と同方式) | 再生コマンドにパッチを載せる | 再生コマンドを 1 件に保つ ([sound-object.md](sound-object.md)) |
| フィルタ | **複数種類を公開** (Biquad / SVF / Ladder / Comb …) | 1 種類に絞る | 線形でクリーンなフィルタだけでは、太さ・攻撃性・金属感・声らしさが出せない |
| フィルタ種類の公開 | 物理的な種類をそのまま公開 | 論理種別と物理アルゴリズムを分離 ([dsp.md](dsp.md) 方式) | シンセのフィルタは **種類そのものが音色**。dsp.md の方針との違いとして明記する |
| フィルタ種類の変更 | **パッチ単位で固定** (発音後はパラメータのみ動く) | 発音中に切り替え可 | 種類間で状態に互換性がなく、切り替えでクリックが出る |
| 処理順序 | **段ごとに全ボイスを処理** (stage-major) | ボイスごとに全段を処理 | 同じ処理が連続し、ボイス方向に SIMD を効かせられる |
| 変調のレート | コントロールレート (サブブロック 64 フレーム) + ブロック内線形補間 | 全変調をオーディオレート | CPU の大半はここで決まる。FM / Ring / Sync だけはオーディオレート |
| 変調するフィルタ | SVF / Ladder を主力にする | Biquad で統一 | direct form の biquad は高速なカットオフ変調でジッパーノイズや不安定化が出る |
| 音源 | Osc の音源に **Buffer / Wavetable も選べる** | 純粋な合成のみ | ゲームでの需要が最も大きいのは「録音素材をパラメータで加工する」混成 |
| ボイスのチャネル | モノラル (Spatial に渡す) + 任意の Unison / Spread 段 | 全段ステレオ | 3D 音源はモノラルが前提。ステレオが要るのはパッド系の限られた用途 |

---

## ボイス構成 (`Subtractive`)

```
            ┌──────── FM / Ring / Sync (オーディオレート) ────────┐
            ▼                                                      │
Osc A ──┐                                                          │
Osc B ──┼─▶ Mix ─▶ Drive ─▶ Filter 1 ─┬─(直列)─▶ Filter 2 ─┐       │
Noise ──┘                             └─(並列)─▶ Filter 2 ─┴─▶ VCA ─▶ [Unison / Spread] ─▶ ボイスのエフェクトチェーン ─▶ Spatial ─▶ Bus
                                                                ▲
                                                             AmpEnv (ADSR)

変調源: LFO ×2, Env ×2, ゲームパラメータ ×N, ノートごとの乱数
変調先: 固定 8 スロットの行列 (source → dest, depth, curve)
```

### 段の一覧

| 段 | モード / 中身 | 備考 |
|---|---|---|
| Osc A / B | `Sine / Saw / Square(pulse width) / Triangle / Buffer / Wavetable` | Saw / Square は PolyBLEP でエイリアシングを抑える。`Buffer` は既存の `AudioBuffer` を音源にする |
| Osc 間の相互作用 | `None / Fm / Ring / Sync` | オーディオレートで処理する唯一の変調 |
| Noise | `White / Pink` | ボイスごとのシードで決定的に生成 |
| Mix | 3 入力のレベル | — |
| Drive | `Off / Tanh / Fold / Bitcrush` | フィルタの前段の非線形処理 |
| Filter 1 / 2 | 種類は下記。`Serial / Parallel` を選ぶ | Filter 2 は無効にできる |
| VCA | AmpEnv (ADSR) × velocity | ノートオフで Release に入る |
| Unison / Spread | ボイス数 (1〜4)、デチューン、左右の広がり | 有効時はステレオで出力し、Spatial は 2D 扱い。初期実装では見送り可 |

段の有効 / 無効はパッチの **feature mask** で表す。同じ mask のボイスを束ねて処理するか、
段ごとに有効なボイスのインデックス配列を持つ (どちらにするかは PoC で決める)。

---

## フィルタの種類

| 種類 | 性格 | 得意な音 | 状態サイズ | レイアウト |
|---|---|---|---|---|
| `Biquad` (RBJ cookbook: LP / HP / BP / Notch / Peak / Shelf) | 線形・クリーン | 静的な音色補正・EQ | 小 | 細粒度 SoA |
| `Svf` (TPT / Zavalishin 型) | 線形・変調に強い | LP → BP → HP のモーフィング。汎用の主力 | 小 | 細粒度 SoA |
| `Ladder` (4-pole + tanh) | 非線形・太い | ベース・リード・自己発振 | 小〜中 | 細粒度 SoA |
| `Korg35` (Sallen-Key 系) | 非線形・攻撃的 | 叫ぶようなレゾナンス | 小 | 細粒度 SoA |
| `Comb` (FF / FB) | 金属的 | 金属音・フランジャー風・Karplus-Strong の撥弦 | **大** (遅延線) | AoS + 遅延線プール |
| `Formant` (BP の並列バンク) | 声らしい | 母音のモーフィング・ロボット声 | 中 | AoS |
| `OnePole` / DC blocker | 補助 | 前後処理・DC 除去 | 極小 | 細粒度 SoA |

初期セットは **Biquad / SVF / Ladder / Comb** の 4 種。

本質は「自然音か非自然音か」ではなく **線形でクリーンか、非線形で癖があるか** にある。
biquad は線形で色を付けない。シンセらしい太さや攻撃性は、飽和 (drive)・自己発振する
レゾナンス・コム・フォルマントから生まれる。

### 共通のパラメータ

モジュレーション行列が種類を意識しなくて済むよう、全種類に共通の 4 本を持たせる。

| パラメータ | 意味 |
|---|---|
| `cutoff` | カットオフ / 中心周波数 (Comb では遅延時間に換算) |
| `resonance` | Q / レゾナンス / フィードバック量 |
| `drive` | フィルタ内部の飽和量 (線形フィルタでは無視) |
| `character` | 種類固有の 1 軸 (SVF: morph、Formant: vowel、Comb: FF ↔ FB、Biquad: gain) |

### 注意点

- **非線形フィルタのエイリアシング**: Ladder / Korg35 は drive を上げると 2 倍の
  オーバーサンプリングがほぼ必要。品質設定を種類ごとに持ち、ボイス数を優先する場合は切れるようにする
  ([dsp.md](dsp.md) の「アルゴリズム自動切替」と同じ余地)。
- **自己発振と安定性**: resonance は上限で clamp する。デノーマル対策 (FTZ / DAZ) は必須。
  減衰していくフィードバック経路は CPU スパイクの典型的な原因になる。
- **係数計算**: Biquad はコントロールレートで係数を再計算し、サブブロック内は補間する。
  係数計算は [dsp.md](dsp.md) の LPF World (`BiquadCoeffs`) と共通化する。

---

## モジュレーション

| 変調源 | 内容 |
|---|---|
| LFO ×2 | `Sine / Triangle / Saw / Square / SampleHold`、rate、テンポ同期は将来 |
| Env ×2 | ADSR (AmpEnv とは別) |
| ゲームパラメータ ×N | エミッター単位の連続値 (エンジン回転数・速度・風の強さ) |
| ノートごとの値 | velocity、ノートごとの乱数 (発音ごとのばらつき) |

- 行列は **固定 8 スロット**。1 スロット = `(source, dest, depth, curve)`。
  `curve` は [意図マクロ](../authoring/intent-macro.md) のカーブ表を共用する。
- 評価は **コントロールレート** (サブブロック 64 フレームごと)。値はサブブロック内で線形補間する。
- 変調先は各段のパラメータ (Osc の pitch / pulse width / level、Drive 量、フィルタの共通 4 本、
  VCA の gain、Spread)。

### 依存: ゲームパラメータ

0.3.x ではエミッター単位の連続パラメータ ([ゲームパラメータ](game-parameter.md)) を入れていない ([event.md](event.md))。0.4.x の最初の項目として予定している。
Synth の価値の大半は「ゲームの状態で音が連続的に変わる」ことにあるので、
**ゲームパラメータの導入が Synth の前提条件** になる。共有の atomic SoA (エミッターの位置と同じ方式、
[emitter.md](emitter.md)) が第一候補。

---

## 再生モデルへの統合

### サウンドオブジェクトとして

- `SynthDef` (パッチ) を登録簿に置く。`ClipDef` と同じく **チャンク方式の共有表** で
  サウンドスレッドから読み取り専用で参照し、再生コマンドは 1 件のままにする
  ([sound-object.md](sound-object.md))。
- Event の `Play` アクション、暗黙の Play、Container の子として、Clip と同じように扱える。
- Clip と同じく、ボイスのエフェクトチェーン・Aux Send の雛形、3D の設定、出力バスを持つ。
  Synth 内部のフィルタとは別物で、ボイスのエフェクトチェーンは **Synth の後段** に付く。

### ボイスの音源の種類

ボイスは「何から鳴らすか」を持つ。

```
VoiceSource = Buffer(BufferId) | Stream(StreamId) | Synth(SynthVoiceIndex)
```

ボイスの音源ごとにミキシング前の処理を分け、`Synth` のボイスは `SynthSystem` が
ボイスのスクラッチにモノラル (または Unison 時ステレオ) で書き出す。以降の Spatial・
エフェクトチェーン・バスへの加算は既存の経路をそのまま通る。

### 寿命

- 自然に終わる音 (打撃音など): AmpEnv が Release を終えたら終了。
- 持続する音 (風・エンジン): `Stop` でノートオフ → Release を経て終了。即時停止も選べる。
- 再トリガー (retrigger): 同じボイスのエンベロープだけを頭から鳴らし直すアクション。
  新しいボイスを作らずにリズムを刻む用途。

### 仮想化

Synth のボイスを仮想化するときは **合成を止め、位相とエンベロープの時間だけ進める**。
サンプル再生の仮想化よりずっと安い。物理ボイスに戻るときはフィルタ状態をリセットし、
短いフェードインで戻す。

---

## データ構造

### World の構成

```
SynthSystem
  ├── SynthVoiceWorld (スパースセット、細粒度 SoA)
  │     ├── osc_phase_a[], osc_phase_b[], noise_state[]
  │     ├── amp_env_stage[], amp_env_level[], env_state[][2], lfo_phase[][2]
  │     ├── mod_value[][8]               … コントロールレートで評価した変調値
  │     ├── feature_mask[], patch_slot[] … どの段を通すか / 元の SynthDef
  │     └── filter_ref[][2]              … (FilterKind, 種類 World 内の index)
  │
  ├── 種類ごとのフィルタ World
  │     ├── BiquadWorld / SvfWorld / LadderWorld (細粒度 SoA、ボイス方向に SIMD)
  │     └── CombWorld (AoS + 遅延線プール、固定数 MAX_SYNTH_COMBS)
  │
  └── スクラッチ: MAX_SYNTH_VOICES × SUB_BLOCK (64) × 段数ぶん、初期化時に確保
```

### 処理順序 (stage-major)

```rust
for sub_block in callback.chunks(SUB_BLOCK) {
    eval_modulation(&mut voices);                 // コントロールレート
    for osc_mode in OscMode::ALL { process_osc(osc_mode, &active[osc_mode]) }
    process_mix_and_drive(&active_drive);
    for slot in 0..2 {
        for kind in FilterKind::ALL {
            kind_world(kind).process(&active_filter[slot][kind], &mut scratch);
        }
    }
    process_vca(&active_voices);                  // → ボイスの出力スクラッチ
}
```

- 種類ごと・モードごとに有効なボイスのインデックス配列を持ち、ホットループ内で分岐しない。
- サウンドスレッドでは確保しない。容量はすべて `EngineConfig` の上限から算出して初期化時に確保する
  ([guardrails.md](../../roadmap/guardrails.md))。
- 種類 World の despawn と index の再マッピングは [dsp.md](dsp.md) と同じ方式。

### 容量とメモリ見積もり (仮)

| 項目 | 計算 | 合計 |
|---|---|---|
| ボイスの状態 | 約 256 B × `MAX_SYNTH_VOICES` (256) | 約 64 KB |
| フィルタの状態 (Biquad / SVF / Ladder) | 約 32 B × 256 × 2 スロット × 3 種 | 約 48 KB |
| Comb の遅延線 | 4096 サンプル × 4 B × `MAX_SYNTH_COMBS` (32) | 約 512 KB |
| スクラッチ | 256 × 64 フレーム × 4 B × 4 本 | 約 256 KB |
| `SynthDef` | 1 件 128 B 程度 (要詰め)、登録数に比例 | — |

Comb を使わなければ全体で数百 KB。同数のボイスでサンプル再生する場合の PCM と比べ、
桁違いに小さい。

---

## MetaSounds でできて Synth でできないこと

| 表現 | Synth での扱い |
|---|---|
| 音の内部でのトリガー論理・シーケンス (アルペジオ、ランダムリズム) | **別層で実現**: Sequence Container + PlayScheduled ([container.md](container.md) / [scheduling.md](scheduling.md))。同じボイスの再トリガーは retrigger アクション |
| FM / Ring / Sync | **段で実現**: Osc 間の相互作用モード |
| オーディオレートでのカットオフ変調 | **失う** (コントロールレート設計と衝突)。FM で代替できる範囲は代替 |
| 録音素材とシンセの混成 | **段で実現**: Osc の `Buffer / Wavetable` モード |
| 非線形処理 (waveshaper・bitcrusher) | **段で実現**: Drive 段 |
| 直列 / 並列のフィルタ配置 | **段で実現**: `Serial / Parallel` |
| 帯域分割して帯域ごとに任意処理 | **失う** |
| ステレオのパッド (デチューン・左右の広がり) | **段で実現**: Unison / Spread |
| 任意のフィードバック網・導波管の物理モデル | **失う**。Comb で Karplus-Strong まで。必要になれば `Waveguide` アーキテクチャを足す |
| 音の内部での解析 (エンベロープフォロワー・ピッチ検出) | **失う**。バス単位の Sidechain は別途ある ([send.md](send.md)) |
| パラメータへの任意の演算 | **失う** (実害は小)。カーブと行列で大半は足りる。足りなければゲーム側で計算して渡す |
| 内部の値をゲームへ返す (エンベロープでライトを点滅) | **後で足せる**: ボイスごとの出力値を読む API / Notification |

最も重要なのは **録音素材との混成** で、MetaSounds の実際の使われ方の多くは純粋な合成ではなく
「録音素材をパラメータで加工する」こと。これを最初から構成に含めておけば、実用面で大きく劣らない。

---

## 進め方

1. **PoC — 大量ボイスのベンチ**: Ladder / SVF を含む `Subtractive` を 1,000 ボイス同時に鳴らし、
   同数のサンプル再生と CPU 時間・メモリを比較する。stage-major と voice-major の比較もここで行う。
2. **[ゲームパラメータ](game-parameter.md)** の導入 (Synth の前提条件)。
3. `SynthDef` の登録・`VoiceSource::Synth`・初期フィルタ 4 種・モジュレーション行列。
4. Osc の `Buffer / Wavetable` モード (録音素材との混成)。
5. Unison / Spread、Formant / Korg35、オーバーサンプリングの品質設定。
6. 意図マクロとの接続、`.nez` / オーサリングツールでのパッチ編集。

## 未決事項

- feature mask ごとに束ねるか、段ごとのインデックス配列か (PoC で決める)。
- `SynthDef` のサイズとレイアウト (`ClipDef` の 64 B に倣うか、Clip とは別の表か)。
- Unity 統合での見え方 (ドロップイン互換の `NeziaAudioSource` からパッチをどう指定するか)。
- Unison 時のステレオ出力と Spatial の関係 (2D 扱いで割り切るか、2 点音源にするか)。

## 設計上の非目標

- 任意のノードグラフ (MetaSounds / Pure Data 型) の提供。
- ユーザー定義の DSP ノード・プラグイン SDK による段の追加 ([dsp.md](dsp.md) と同じく core 内の有限 enum)。
- サンプル単位の論理・分岐を音の内部に持つこと (Event / Container 層の責務)。
- 音楽制作用シンセとしての完成度 (MIDI 入力・マルチティンバー・パッチブラウザ等)。

## 関連ドキュメント

- [DSP パイプライン](dsp.md) — 種別ごとの World、Biquad 係数、enum + match のディスパッチ
- [サウンドオブジェクト](sound-object.md) — `ClipDef` と共有表、再生コマンド 1 件
- [エミッター](emitter.md) — 共有 atomic SoA (ゲームパラメータの置き場の候補)
- [意図マクロ](../authoring/intent-macro.md) — amount → curve → 複数パラメータ
- [Event 層](event.md) / [Container](container.md) / [PlayScheduled](scheduling.md) — 音の外側の論理とシーケンス
- [ECS アーキテクチャ](ecs.md) / [スレッドモデル](threading.md) — SoA の原則とリアルタイム制約
