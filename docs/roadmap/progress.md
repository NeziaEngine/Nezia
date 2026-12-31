# 進捗の詳細

[ロードマップ](roadmap.md) の各マイルストーンについて、実装項目・状態・関連 PR を記録する。
Authoring 側の `IP-n` は Unity 統合ロードマップ ([`integration-experience.md`](../../../Nezia_Integration/Packages/jp.nezia.unity/docs~/roadmap/integration-experience.md)) のフェーズ番号。

## トラック別の到達度

| トラック | 到達度 | 補足 |
|---|---|---|
| **Runtime (鳴らす力)** | **M2 相当まで到達**。M3 の一部も先取り | DSP/Send/Snapshot/PlayScheduled/Voice Virtualization まで実装済。Listener Focus 等の差別化機能も既にある |
| **Authoring — Config 設計** | **成立** | Mixer / Snapshot / Clip-centric authoring が Inspector で組める (Unity IP-1〜4 完了) |
| **Authoring — 試聴 (試す)** | **完成** | daemon + `nezia-cli` (Tier 2 + streaming/curve/peaks #59〜#63)、Unity IP-6 全スコープ (#69〜#74)。▶ 試聴・波形・Clip 音響パラメータ込みで完結 |
| **Authoring — 可視化 (観る)** | **成立** (v0.2.0) | プロファイラ FFI (core #65/#69) + Profiler ウィンドウ (Unity #76/#78) で master dB メーター / Snapshot 進行 / バスツリー (親子 + gain・mute) / アクティブソース (Clip 名・進捗・position・Override) が Play 中に見える。v0.2.1 (#71) でプロファイラ領域を遅延確保化 |
| **Authoring — 本格オーサリング (B経路)** | **未着手** | M4。プロジェクトファイル方式・`.nez` 形式は構想段階 |

## M1 — 鳴らせる・試聴できる

**主張**: 音を鳴らせ、編集中にその場で試聴できる。

| トラック | 項目 | 状態 |
|---|---|---|
| Runtime | ECS / バス / Source / Spatial 基本 / DSP (LPF/HPF/Reverb) / Ogg・MP3 ストリーミング | **済** |
| Authoring・Experience | **preview daemon + `nezia-cli`** (backend) — core を別プロセスで駆動し試聴 | **済** (0.2.x #50〜#57) |
| Authoring・Experience | **Unity IP-6 Asset Preview** (Editor UI) — Project ビューで ▶ 試聴 | **済** (Unity #69〜#74、v0.2.0) |

- daemon の責務・IPC 設計は [daemon CONCEPT.md](../design/daemon/CONCEPT.md) で確定済み
  (gRPC over loopback TCP / per-Editor-session spawn / parent PID 監視)。
- core 側スコープ (**完了**): `proto/nezia/v1/daemon.proto` → daemon binary 骨格 →
  `LoadBuffer`/`Play`/`Stop` (#49) → **`nezia-cli` front door** (#50/#51) →
  Bus/Mixer ロード (#54) → Clip-centric パラメータ反映 (#55) → Random Container
  プレビュー (#56) → `SubscribeEvents` (#52)。daemon CONCEPT.md の「0.2.0 スコープ (Tier 2)」
  はすべて完了。
- Unity 側ペア (**完了**): **IP-6 Asset Preview** — `nezia-cli` を `Process` 起動して
  試聴する (Editor 側に gRPC / HTTP クライアントを持たない。追加 DLL ゼロ)。
  Effects/Sends の preview 反映・減衰カーブ・波形表示・バイナリ同梱まで完了。

**M1 が揃う条件**: アーティストが Project ビューで ▶ を押すと daemon 経由で
**Clip の音響パラメータ込みの音が出る**。← **成立** (v0.2.0)。

## M2 — Unity から移行できる

**主張**: Unity 標準 Audio + AudioMixer の置き換えとして実用十分。既存プロジェクトを移行できる。

| トラック | 項目 | 状態 |
|---|---|---|
| Runtime | Doppler / Voice Virtualization / Custom Attenuation Curve / Mixer Snapshot / Send・Sidechain Ducking / PlayScheduled / ParamEQ・Compressor・Limiter | **済** |
| Authoring・Experience | Mixer アセット化 (IP-1) / Effect type-safe (IP-2) / Snapshot アセット化 (IP-3) / **Clip-centric 責務再設計 (IP-4)** | **済** |
| 残 parity gap | Exposed Parameters / Chorus・Flanger・Distortion / Spread | **未 (低〜中優先)** |

- ランタイムの parity はほぼ達成済み。Clip-centric authoring (IP-4) により
  「鳴り方は Clip が持ち、Source は『いつ・どこで』だけ」という業界標準の責務分離が成立した。
- 残る parity gap は採用判定の致命傷ではないものが中心。M1 (試聴) と M3 (可視化) を
  優先し、ここは個別に随時埋める。

**M2 が揃う条件**: Unity プロジェクトの実例の大部分が、`ReplaceAudioSources` 相当の
移行操作で NEZIA バックエンドに載る。

## M3 — Unity より良いと言える

**主張**: Unity 単体ではできないことが標準で書け、移行する積極的動機がある。

| トラック | 項目 | 状態 | 連動 |
|---|---|---|---|
| Authoring・Experience | **ランタイムプロファイラ FFI + デバッグビジュアライザ基盤** (バスツリー/アクティブソース/dB メーター) | **済** (core #65/#69/#71 + Unity #76/#78、v0.2.0〜0.2.1) | Unity IP-10 |
| Runtime (基盤) | **再生モデル** — Event / エミッター / Notification ([方針](../design/core/CONCEPT.md#再生モデル--event--エミッター--サウンドオブジェクト--notification)) | **済** (0.3.x) | Unity 露出 (`NeziaAudioSource` = エミッター) |
| Runtime (露出) | **PlayScheduled の Unity 露出** | **済** (0.3.x) | Unity IP-7 |
| Runtime (露出) | **論理ID / Sound Dictionary 経路** (Hash ID ↔ EntityId の二層を実プロダクトで活かす。論理 ID は Event とサウンドオブジェクトを指す) | **済** (0.3.x) | Unity IP-8 |
| Runtime (差別化) | **Switch / Sequence Container** ([設計](../design/core/container.md)、Random は実装済) | **済** (0.3.x) | Unity Container Inspector |
| Runtime (差別化) | **Sound Cone (SP-11)** 指向性音源 | **済** (0.3.x) | Unity 露出 (薄い) |
| Runtime (差別化) | **意図マクロ (Intent Macro)** — アルゴリズム非依存エフェクト ([設計](../design/authoring/intent-macro.md)) | **済** (0.4.x) | Unity 露出 (意図ノブ) — 実装済み |

順序の判断:

- **可視化 (プロファイラ) を差別化機能より前**に置く。データ指向設計の利点は
  可視化で初めて伝わり、[`post-unity-performance.md`](post-unity-performance.md) の
  「測ってから書く」前提でもある。Sound Cone 等の性能影響もこの上で測りたい。
- **PlayScheduled 露出**はコスト小・core 完了済で Unity IP-7 を即解除できる cheap win。
- **再生モデル** を Sound Dictionary より前に置く。論理 ID の参照先 (Event /
  サウンドオブジェクト) と、エミッター単位の制御が先に決まっている必要がある。
- **Sound Dictionary** は CLAUDE.md が掲げる二層 ID 設計の真価が現れる箇所。
  IP-4 (Clip-centric) 完了で前提が揃った。
- **Switch/Sequence** と **Sound Cone** は純粋差別化として可視化基盤の上に積む。

**M3 が揃う条件**: 「Unity 単体ではスクリプトを書かないとできないこと
(指向性・Cue 系コンテナ・ミキサー可視化)」が NEZIA では標準機能として書ける。
**この時点で「Unity より良い」を最短で主張可能になる。**

## M4 — 本格制作できる

**主張**: サウンド専門スタッフが、専用オーサリングツール上で本格的なサウンド設計を回せる
(CONCEPT.md B 経路)。

| 項目 | 内容 |
|---|---|
| **プロジェクトファイル方式オーサリング** | 論理 ID 体系・バス階層・Event ([再生モデル](../design/core/CONCEPT.md#再生モデル--event--エミッター--サウンドオブジェクト--notification))・ランダム化を専用ツールで設計し、プロジェクトファイルとして出力。ランタイムがロードしてプレイ |
| **`.nez` 独自フォーマット** | loop point・メタを埋め込んだ独自コンテナ ([検討メモ](nez-format.md)) |
| **ホットリロード / 編集時プレビュー** | preview daemon (M1) の上に構築 |
| **大型差別化 (ターゲット層で分岐)** | Occlusion / HRTF / 5.1・7.1 サラウンド。両方やるとフェーズが伸びすぎるため案件で分岐 |

- M4 は preview daemon (M1) と可視化基盤 (M3) が揃ってから本格化する。
  daemon は「Editor とオーサリングツールが同じバックエンドを共有する」土台であり、
  authoring tool も Editor と同じく **`nezia-cli` 経由で daemon にアクセスする**
  (GUI フロントを問わず front door を `nezia-cli` に統一)。M1 で作る daemon + cli が
  そのまま M4 の前提になる。
- 大型差別化の分岐方針:
  - **モバイル / カジュアル / TPS・FPS 向け**: Occlusion (SP-12) + Reverb Zone
  - **VR / コンソール / ヘッドフォン主体向け**: HRTF (SP-13) + サラウンド
  - 判断は M3 完了時のターゲット案件次第。


## 作業キュー

現在地の非対称から導かれる優先順。上から着手する。

**バージョンラインの区切り** (2026-12-18 決定):

- **0.2.x = 項目 1〜5** — 「試聴 (M1) + 可視化基盤 (M3 IP-10)」まで。項目 5 の残スコープを
  閉じた時点で 0.2.0 をリリースする。
- **0.3.x = 項目 6 以降** — 再生モデル (Event / エミッター / Notification) と
  PlayScheduled 露出 / Sound Dictionary / Switch・Sequence / Sound Cone (M3 差別化)。
  daemon の 0.3.x 検討事項 (Addressables 等のインメモリプレビュー、
  [daemon CONCEPT.md](../design/daemon/CONCEPT.md)) もこちらに含める。
  再生モデルの順序は 2026-12-20 に追加・決定。i16 化 (項目 6) も同日追加。
- **0.4.x = 項目 15 以降** (2026-12-30 決定) — 「鳴っている音を、ゲームの状況に合わせて変える」。

1. ~~**preview daemon — `daemon.proto` 確定 + daemon binary 骨格**~~ **(完了 #49)**
   gRPC server + port discovery file + parent PID 監視 + `LoadBuffer`/`Play`/`Stop`。
2. ~~**`nezia-cli` — daemon gRPC を叩く薄いクライアント**~~ **(完了 #50/#51)**
   `load` / `play` / `stop` + `daemon start/stop/status` / `batch` / `schema`。Unity Editor・
   LLM/エージェント・authoring tool 共通の front door。結果は stdout に JSON で出す。
   これで Editor 側は `Process` 起動だけで試聴でき、gRPC/HTTP クライアントを持たずに済む。
3. ~~**preview daemon — Bus/Mixer ロード + Clip-centric 反映 + Random + `SubscribeEvents`**~~
   **(完了 #52/#54/#55/#56)** Unity IP-6 を解除する最小スコープ (daemon CONCEPT.md の
   Tier 2) が全て完了。`SubscribeEvents` は `nezia-cli subscribe` の stdout ストリーム
   として露出。#57 で Unity Process 起動時の孤児化バグも修正済み。
4. ~~**Unity IP-6 Asset Preview (Editor 側試聴 UI)**~~ **(全スコープ完了)**
   `nezia-cli` を `Process` 起動して Project ビューで ▶ 試聴 (Nezia.Unity #69)。UI Toolkit/UXML・
   非同期再生・daemon プリウォーム込み。長尺 BGM の streaming ロード (core #59 + Unity #70) で
   初回再生を ~6.5s → ~0.5s に短縮。残課題 4 件も完了:
   Clip Effects/Sends 反映 (core #60 + Unity #71) / バイナリ同梱 Editor/Bin~ (core #61 +
   Unity #72) / カスタム減衰カーブ (core #62 + Unity #73) / 波形表示 (core #63 + Unity #74)。
   **M1「鳴らせる・試聴できる」が両トラックで完成。**
5. ~~**ランタイムプロファイラ FFI + デバッグビジュアライザ基盤**~~ **(完了 — 0.2.x の最終項目、v0.2.0)**
   triple buffer publish + FFI (core #65、OFF 時のサウンドスレッド追加コストは atomic load 1 回)、
   バスツリー (親バス) とソース position (core #69)、Profiler ウィンドウ (Unity #76: dB メーター /
   Snapshot 進行 / バス / ソース、Unity #78: バスツリー表示 / Position / Override 列)。
   v0.2.1 (core #71) でフレーム領域を初回 enable 時の遅延確保に変更し、事前確保が効かず
   サウンドスレッドで再確保が起きていた問題も修正。共有メモリ side-channel (daemon CONCEPT.md
   「将来拡張」) は Play 中のインプロセス FFI で足りるため、非 Play 時に daemon 状態を観る
   必要が出る M4 まで見送る。
6. **(完了)** **静的バッファの i16 化** (メモリ優位テーマの第一歩) — **ここから 0.3.x**
   静的 PCM を f32 → i16 で保持し、メモリを半減する。i16 → f32 変換はゲインに
   スケールを畳み込んでミックス時に吸収する (追加乗算なし)。デコードも i16 へ直接行い、
   ロード時のピークメモリも下げる。
7. **(完了)** **`Event` → `Notification` 改名** (再生モデルの前提、破壊的変更)
   core の通知型 / イベントリング / FFI コールバック系 / daemon `SubscribeEvents` / Unity 受け口を
   一括で改名する。FFI・proto が変わるため 0.3.0 の早い段階で済ませる。
8. **(完了)** **PlayScheduled Unity 露出** (M3、Unity IP-7、cheap win) — core 実装済み。
9. **(完了)** **エミッター + Event 層** (再生モデル本体) — Event 定義 (閉じたアクション集合) /
   暗黙の Play・Stop / Playing ID / 入れ子制限・循環検出。メインスレッドで解決し、
   既存コマンドとしてサウンドスレッドへ流す。core → ffi → daemon → Unity
   (`NeziaAudioSource` をエミッターとして露出)。
10. **(完了)** **Notification の拡充** — Event インスタンス (開始 / アクション実行 / 終了 / 失敗)、
   ボイス (発音開始 / 理由付き停止 / 仮想化・復帰 / ループ境界)、Snapshot 遷移、
   ボイス上限による発音失敗など ([notification.md](../design/core/notification.md) の計画中
   イベントを含む)。高頻度のものは購読制。
11. **(完了)** **Sound Dictionary 経路の整備** (M3、Unity IP-8) — 論理 ID → Event / サウンドオブジェクト。
12. **(完了)** **Switch / Sequence Container** (M3)
13. **(完了)** **Sound Cone (SP-11)** (M3)
14. **(完了)** **圧縮保持と Audio LOD (層つき ADPCM)** (メモリ優位テーマの第 2 段、2026-12-23 追加、12-27 改訂、
   [設計](../design/core/adpcm.md)) 静的バッファを Base 3bit + Mid 1bit + High 2bit の上乗せ層で保持する。
   全層で i16 の 1/2.13、Base + Mid で 1/3.2。静的バッファの既定にし、使い分けは求めない。形式 → SIMD → 組み込み → LOD →
   ロード API → Unity の 6 PR。項目 11〜13 とは依存がない。
15. **(完了)** **ゲームパラメータ** ([設計](../design/core/game-parameter.md)) — **ここから 0.4.x**
   ゲームの値で、音量・ピッチ・フィルタなどを連続的に動かす。値はエミッター単位と全体の 2 通りを想定。
   意図マクロと [Synth](../design/core/synth.md) の前提になる。
   手順 1 (core: 値・上書き・自動の値・Clip のつなぎ)、手順 2 (core: バスの音量・エフェクトのつなぎ)、
   手順 3 (C ABI と名前での指定)、手順 4 (Unity)、手順 5 (試聴) まで済み。
   音量や、音量を決めるエフェクトのパラメータを動かしたときの段差のノイズも直した。
16. **(完了)** **意図マクロ** (柱2、M3 の最後の項目、[設計](../design/authoring/intent-macro.md)) — 編集のときに、意図と強さから
   エフェクトの設定を作る。`authoring-core`、`nezia-cli macro`、Unity の Macros 欄まで済み。数値も聴いて確定した。
   あわせて core で、音を変えないエフェクトを飛ばし、オン・オフの段差と、前の残響が鳴る不具合を直した。
17. **(完了)** **非同期ロード** (M2 の残り、[設計](../design/core/async-load.md)) — 音声の読み込みでメインスレッドを止めない。
   手順 1 (core と C ABI)、手順 2 (Unity の `LoadAsync`) とも済み。これで 0.4.x の予定の項目がそろった。

**優先度の低い候補**: ADPCM の層の自動ロード (2026-12-30 に 0.4.x の必須から外した。
[見積もりと着手の条件](../design/core/adpcm.md#層の自動ロード-優先度低))。

---
