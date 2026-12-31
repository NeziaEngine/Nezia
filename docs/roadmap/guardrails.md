# 設計上のガードレール

[ロードマップ](roadmap.md) のすべてのマイルストーンで守る原則。

## 全般

1. **既存 ECS / SoA / SIMD / リングバッファコマンドのパターンを壊さない。** 新機能は原則、
   既存 ECS 上に SoA 列追加 + コマンド追加で実装する。
   - 新しい同期機構の導入は **デフォルトでは避ける**が、完全には禁じない。リングバッファ
     コマンドより明確に有利な性能・遅延特性が**実測で**示せる場合 (Triple Buffer による
     リスナー状態のロックフリー共有など) は導入を検討してよい。
   - 導入する場合は (a) サウンドスレッドのリアルタイム制約 (ロック・確保・syscall なし) を
     破らないこと、(b) ベンチマークで既存方式との比較を残すこと、(c) 設計ドキュメントに
     採用理由を明記すること、を満たす。
   - 「なんとなく速そう」での追加は不可。**新しい同期機構は 1 つ増やすたびに正味の利得を
     説明できる状態**を保つ。
2. **サウンドスレッドはロック・確保・syscall を行わない** ([threading.md](../design/core/threading.md))。
   新機能でも例外を作らない。preview daemon の高頻度 telemetry も共有メモリ side-channel で
   この制約を守る (daemon CONCEPT.md「将来拡張」)。
3. **`spatial_enabled = false` / `effect_enabled = false` などの最速経路を保つ。**
   機能追加で 2D ソースや素通しバスが遅くならないこと。
4. **Unity 標準にある機能は Unity 互換のデフォルト値で動く。** 新規パラメータは
   「設定しなければ Unity と同じ挙動」を維持する。
5. **API 形はメジャー実装に寄せる。** Cone は OpenAL/FMOD/Web Audio、HRTF は
   Steam Audio/Resonance Audio、Effects は AudioMixer の語彙に揃え、学習コストを
   ゼロに近づける。
6. **二経路ワークフロー (CONCEPT.md A/B) を常に意識する。** 機能追加時に「ドロップイン
   互換側でどう見えるか」「プロジェクトファイル側でどう設定するか」を両方検討する。
7. **core の機能漏れを Integration で補わない。** parity gap は core 側で埋める。
   Integration は「鳴らしやすさ」に専念する (順序逆転による保守不能を防ぐ)。
8. **外部フロントは `nezia-cli` を front door とし、gRPC を直接話さない。** Unity Editor /
   authoring tool / LLM・エージェントはすべて `nezia-cli` 経由で daemon を叩く。gRPC は
   daemon ↔ cli の内部プロトコルに閉じ、GUI フロント側に gRPC / HTTP2 / protobuf の依存を
   持ち込まない (Editor 統合は標準 `Process` 起動 + stdout のみ、追加 DLL ゼロ)。
   これにより 1 つの core backend を複数フロントが言語・ランタイム制約なく共有できる。


## メモリ

- サウンドスレッドの容量はすべて `EngineConfig` の上限から算出して初期化時に確保する。
  各設計ドキュメントに **算出式とバイト数の表** を書く。
- アセット (バッファ・サウンドオブジェクト・Event・Dictionary) は **登録量に比例** させ、
  最大数ぶんを先取りしない。
- 任意機能は遅延確保 (例: プロファイラ、v0.2.1、録音用リング)。
- 設定から決まる量は、起動前に `EngineConfig::memory_budget()` で求められる。実行中に増えるのは、
  そこに別枠で出る任意機能、登録したアセット、制御側の要求の待ち列 (1 フレームの要求数に応じて
  伸びる、通常は数十 KB 以下) だけ。既定 (48 kHz / 2ch) は次のとおり。

  | 枠 | 既定 | 増え方 |
  |---|---|---|
  | 固定 (起動時に確保) | 約 3.84 MB | バス 1 本 約 33 KB、Reverb 1 個 約 102 KB、Compressor 1 個 約 33 KB |
  | 録音用リング (初回の有効化で確保) | 384 KB | サンプルレート × チャンネル数 × 4 B |
  | プロファイラ (初回の有効化で確保) | 約 0.79 MB | `max_sources` に比例 |

  バス・Reverb・Compressor の上限 (既定 32 / 4 / 4) は `EngineConfig` で変える。上限を超えた追加は
  `None` で断り、黙って捨てない。
- `memory_stats()` の内訳を新しい構造に追従させる。事前確保が実際に効いていること
  (triple buffer の clone で capacity が失われる等) をテストで担保する。

