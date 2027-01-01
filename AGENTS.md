# AGENTS.md — NEZIA ENGINE

## プロジェクト概要

NEZIA ENGINE はデータ指向設計によるサウンドミドルウェアライブラリ（Rust）。
ゲームエンジンやオーサリングツールから利用されることを想定する。

## ビルド・テスト

```bash
cargo build          # ビルド
cargo test           # テスト実行
cargo clippy         # lint
cargo fmt --check    # フォーマットチェック
```

- Rust edition: 2024
- MSRV: 未定（edition 2024 対応版）
- 配布用ビルドとCIのテストは、最新の stable を使う。速度が落ちても古い版に固定せず、コード側を直す。CIの Lint だけは 1.89.0 に固定している。
- ミックスや ADPCM の展開を変えたら、配布用と同じ最新の stable でも速度を測る。

## アーキテクチャ

### データ指向設計 — スパースセット方式

すべてのサウンドオブジェクト（バス、Source、エフェクト等）はスパースセットで管理する。
データはコンポーネント種別ごとに密配列（dense array）に格納し、キャッシュ効率の高い一括処理を行う。

### 二層ID設計

ID は**論理ID（Hash ID）**と**物理ID（Entity ID）**の二層構造をとる。

#### 論理ID（Hash ID）
- オーサリングツール側で定義される文字列（例: `"MasterBus"`, `"sfx/explosion"`）をハッシュ化した `u32` 値。
- JSON 等のアセットデータに紐づく不変の識別子。同じ文字列からは常に同じ値が得られる。
- 値域が巨大（最大 ~4G）なので、配列インデックスとしては使用できない。
- 用途: アセット参照、永続化、デバッグ表示。

#### 物理ID（Entity ID）
- スパースセットが内部で発行する `(index: u32, generation: u32)` の組。
- `index` は 0 始まりの連番で、密配列への O(1) アクセスに使用する。
- `generation` はスロット再利用時にインクリメントされ、古いハンドルの無効化検出に使う。
- ゲーム再起動やオブジェクト再生成で変わり得る一時的な値。
- 用途: ランタイムでの高速アクセス、ハンドルの有効性検証。

#### ID 間のマッピング

```
論理ID (Hash ID)  ──→  ソート済み配列 (二分探索)  ──→  物理ID / アセット
     0x3F8B2A1C                        (index: 5, generation: 2)
```

- Sound Dictionary (ハッシュ値でソートした配列 + 二分探索) でルックアップする。アセットの読み込み単位で一括登録する。
- 通常のフレーム処理では物理IDのみを使い、論理 ID の検索は登録時・`PostEvent` 時に限定する。
- ハッシュは FNV-1a 32bit (ASCII を小文字化してから計算)。Rust / C# / Go で同じ値になること。

## 設計ドキュメント

詳細な設計は `docs/design/{core,authoring,daemon,ffi,integration,cli}/` に分離している。実装時に該当領域のドキュメントを読むこと。

- [ECS アーキテクチャ](docs/design/core/ecs.md) — Entity/Component/System の役割定義、命名規則、update() パターン、データ構造の使い分け (ECS / 登録簿 / 任意コンポーネント) とメモリのガードレール
- [スレッドモデル](docs/design/core/threading.md) — ゲーム / 制御 / サウンドの 3 層 (0.3.x)、リアルタイム制約、経路の振り分けと順序柵
- [Source ワールド](docs/design/core/source.md) — コンポーネント定義、ピッチ内部表現の設計判断
- [バスルーティング](docs/design/core/bus.md) — バスの木構造ルーティング、ミキシングフロー、処理順序
- [3D サウンド](docs/design/core/spatial.md) — 距離減衰・パンニング・リスナー管理・ドップラー効果、2 段階の空間計算・サウンドコーン・ボイス内蔵 LPF (0.3.x)
- [エミッター](docs/design/core/emitter.md) — 音を出す主体 (0.3.x)。共有 atomic SoA の位置、鳴っているものだけのスパースセット、ライフサイクル
- [サウンドオブジェクト](docs/design/core/sound-object.md) — Clip / Container の定義を core に (0.3.x)。64 B の ClipDef、定義をサウンドスレッドと共有し再生コマンドは 1 件
- [DSP パイプライン](docs/design/core/dsp.md) — バス単位エフェクトチェーンの土台、種別別 World 構造、パラメータ更新経路
- [プロシージャルサウンド (Synth)](docs/design/core/synth.md) — 構想段階。トポロジ固定・パラメータとモードで自由度を出す汎用シンセをサウンドオブジェクトとして。複数フィルタ種類 (Biquad / SVF / Ladder / Comb)、stage-major の SoA 処理
- [ストリーミング再生](docs/design/core/streaming.md) — 長尺 BGM のストリーミング再生、ミラーバッファ方式 SPSC リング、DoD 維持戦略
- [非同期ロード](docs/design/core/async-load.md) — ロード用スレッド 1 本でデコードと圧縮 (0.4.x)。ID は終わったときに発行し、結果は通知、ロード中の再生は待って鳴らす
- [圧縮保持と Audio LOD (層つき ADPCM)](docs/design/core/adpcm.md) — 静的バッファを Base 3bit + Mid 1bit + High 2bit の上乗せ層で保持 (0.3.x)。64 フレーム独立ブロックを全ボイスぶんまとめて SIMD 展開、出力に出るノイズの大きさで使う層を選び、連続的にフェード
- [Mixer Snapshot](docs/design/core/snapshot.md) — ミキサーパラメータの宣言的 Snapshot とクロスフェード補間 (Phase 3-2)
- [Send / Sidechain Ducking](docs/design/core/send.md) — バス間副ルート (DAG 化) と Sidechain 駆動 Compressor (Phase 3-3)
- [PlayScheduled](docs/design/core/scheduling.md) — サンプル精度の予約再生 (Phase 3-4、`SourceState::Scheduled` + サブ callback offset)
- [Container (Random / Switch / Sequence)](docs/design/core/container.md) — Random (実装済み)、Switch Group (Switch と State を統合) / Sequence (Step・Continuous) は 0.3.x
- [ゲームパラメータ](docs/design/core/game-parameter.md) — ゲームの値で音量・ピッチ・こもりを連続的に動かす (0.4.x)。値の列とつなぎのコンポーネントに分け、サウンドスレッドで評価。全体の値 + エミッターの上書き + 自動の値 (距離・向き)
- [Event 層](docs/design/core/event.md) — Event (アクションのリスト) / Playing / 時刻付きアクション (0.3.x)。遅延は DSP フレームでサウンドスレッドが実行
- [Sound Dictionary](docs/design/core/dictionary.md) — 論理 ID (FNV-1a 32bit、小文字化) → Event / サウンドオブジェクト。ソート済み配列 + 二分探索 (0.3.x)
- [マスター出力キャプチャ](docs/design/core/capture.md) — Unity Recorder 等向けの master post-fader PCM タップ (lock-free SPSC + DSP クロック)
- [Notification](docs/design/core/notification.md) — エンジンからの通知。状態共有 (ビットセット) + 小リング、FFI は一括コピー、コールバックの振り分けはラッパー (0.3.x)
- [統合戦略](docs/design/integration/CONCEPT.md) — エンジン標準サウンド API（Unity AudioSource / UE AudioComponent 等）とのドロップイン互換方針
- [authoring-core コンセプト](docs/design/authoring/CONCEPT.md) — 音を設計するときの処理を置くクレート。core に依存し、core からは見えない。画面は別クレート (authoring-gui)、外からは nezia-cli → daemon 経由
- [意図マクロ (Intent Macro)](docs/design/authoring/intent-macro.md) — 「こもり」などの意図と強さから、エフェクトの設定を作る (柱2)。編集のときだけの機能で、アセットには計算後の数値を保存する
- [nezia-cli コンセプト](docs/design/cli/CONCEPT.md) — daemon の front door となる Go 製 CLI。AIエージェント特化 + エディタ拡張フレンドリー（Process 起動 + stdout 1 行 JSON、gRPC は cli↔daemon に閉じる）

## コーディング規約

- `unsafe` は音声バッファ操作など性能上不可避な箇所に限定し、必ず `// SAFETY:` コメントを付ける。
- パブリック API には `#[must_use]` を適切に付与する。
- エラー処理は `Result` を返す。`unwrap()` / `expect()` はテストコードに限定する。

## 設計の判断基準

- ECS の一番の強みは、多数の音源を種類ごとにまとめて計算し、**各音源に個別のエフェクトをしっかりかけられる**こと。機能の足しやすさは副産物として扱う。
- 音源ごとの処理を「重い」と決めて共有バスに逃がす前に、音源をまたいだ一括処理（SIMD）の速さを測る。
- 設計案には、どの処理が ECS で速くなるか、オブジェクトごとの処理と何が違うか、増えるメモリを書く。ECS と関係のない工夫は、そう明記する。
- 置き場所は次の順で決める。
  1. 再生中に必要な処理、または core に置くと速くなる処理は `core`
  2. 音を設計するときだけ使う処理は `authoring-core`（外からは `nezia-cli` 経由）
  3. エンジンごとのアセットや API の扱いは、各エンジンのパッケージ
  4. なくても困らない便利機能は、別配布のプラグイン

## 作業の進め方

- 数分以上かかる処理（ベンチ、CI 待ちなど）は、開始時に内容・件数・所要時間の目安を伝える。待機、停止、エラーになったら、聞かれる前に理由を報告する。
- 設計や最適化を提案する前に、該当する設計ドキュメントと `docs/design/core/ecs.md` の「メモリのガードレール」を確認する。方針に反する案は、反する点を明記し、方針を守る代案も示す。
- 最適化は、実際のゲームで効くものを選ぶ。提案には、効く条件、その条件が実際の使い方で成り立つ根拠、効かない場面を書く。ベンチのシナリオでだけ大きく効く特殊化は提案しない。
- 見つけた問題は、直す手間ではなく影響の大きさで順位をつける。クラッシュ、音切れ、データの破損、メモリの増え続け、サウンドスレッドの禁止操作（`docs/design/core/threading.md`）は最優先で報告する。
- こうした問題を直すときは、同じ原因の箇所がほかにないかも調べ、できれば再発を検出するテストを足す。
- 修正や実装を頼まれたら、テストが通った時点で確認を待たずにPRまで出す。調査や試作だけを頼まれたときは、結果を報告して止まる。マージはオーナーが行う。
- 別の作業中に、公開版や開発ブランチにもある重大な不具合（クラッシュ、音切れ、違う音や位置で鳴る、データの破損）を見つけて直し方も確かめたら、確認を待たずに開発ブランチ向けの独立した PR を出す。試作のコードは混ぜない。使い方や互換性が変わる直し方なら、先に聞く。
- 新しい機能を模索するときは、オーナーが決めたテーマと合格の基準を最初に書き、途中で変えない。満たせないときは、基準を下げずに、足りない点と次の手を示す。
- 試作で負けたら、次の案に移る前に、何が原因で負けたか、比べ方に不備がなかったか、まだ単独で試していない要素は何かを整理する。中止は、根拠を示してオーナーに決めてもらう。
- 強みが固まる前に、編集ツールや作業フローを作り込まない。
- 他社のサウンドミドルウェアを調べるときは、公開されているドキュメントだけを使い、出典を示す。手元にある SDK のヘッダー、ソース、バイナリは、設計や実装の参考にしない。ベンチで SDK を組み込んで動かすのは別の扱いとし、規約の判断が要るときはオーナーに確認する。
