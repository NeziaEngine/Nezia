# Unity 標準とのギャップ分析

[ロードマップ](roadmap.md) の M2 (Unity から移行できる) / M3 (Unity より良いと言える) の判断根拠となる、領域別の機能比較。

## A. Spatial Audio (3D サウンド)

| 機能 | Unity 標準 | NEZIA | 区分 |
|------|-----------|-------|------|
| 距離減衰 (3 モデル) | ○ | **○** | 実装済 (SP-01, SP-04) |
| ステレオパン | ○ | **○** | 実装済 (SP-02、後方連続化済 #8) |
| リスナー管理 | ○ | **○** | 実装済 (SP-03) |
| 2D/3D 切替 | ○ | **○** | 実装済 (SP-05) |
| Listener Focus (仮想リスナー) | ✕ | **○** | **差別化 (実装済 SP-06)** |
| Doppler 効果 | ○ | **○** | 実装済 (SP-10) |
| Custom Attenuation Curve | ○ | **○** | 実装済 |
| Spread (ステレオ広がり) | ○ | ✕ | Parity gap (低優先) |
| Sound Cone (指向性音源) | ✕ | **○** | **差別化 (実装済 SP-11)** |
| Occlusion | ✕ | ✕ | M4 差別化候補 (SP-12) |
| HRTF | ✕ (要プラグイン) | ✕ | M4 差別化候補 (SP-13) |

## B. DSP / エフェクト

| 機能 | Unity 標準 | NEZIA | 区分 |
|------|-----------|-------|------|
| Bus 単位エフェクト挿入 | ○ (Mixer) | **○** | 実装済 |
| Reverb / SFX Reverb | ○ | **○** | 実装済 (Bus 専用、Send で共有) |
| LPF / HPF / ParamEQ | ○ | **○** | 実装済 (PeakingEq 含む) |
| Compressor / Limiter | ○ | **○** | 実装済 (Compressor / 単体 Limiter / master soft limiter) |
| Chorus / Flanger / Distortion | ○ | ✕ | Parity gap (中優先) |
| Source 単位 LPF (距離・遮蔽連動) | ✕ (要 Mixer 経由) | ✕ | 差別化候補 |
| プラグイン SDK (ユーザー定義 DSP) | ○ (Native Audio Plugin) | ✕ | M4 |

## C. アセット / ストリーミング

| 機能 | Unity 標準 | NEZIA | 区分 |
|------|-----------|-------|------|
| WAV / PCM 読込 | ○ | **○** | 基本 |
| Vorbis / Ogg | ○ | **○** | 実装済 |
| MP3 | ○ | **○** | 実装済 (symphonia 経由) |
| Opus | △ | ✕ | 差別化候補 (BGM 圧縮率) |
| ストリーミング再生 (BGM 用) | ○ | **○** | 実装済 |
| 非同期ロード | ○ | ○ | 0.4.x で実装 ([設計](../design/core/async-load.md)) |
| メモリ常駐圧縮 (ADPCM 等) | ○ | **○** | 実装済 ([設計](../design/core/adpcm.md)) |

## D. Mixer / ルーティング

| 機能 | Unity 標準 | NEZIA | 区分 |
|------|-----------|-------|------|
| バス階層 | ○ | **○** | 実装済 |
| Source → バスルーティング | ○ | **○** | 実装済 |
| バス音量・ミュート | ○ | **○** | 実装済 |
| **Send / Receive** (副ルート) | ○ | **○** | 実装済 |
| **Snapshot** (バス状態のスムーズ補間) | ○ | **○** | 実装済 |
| Exposed Parameters | ○ | ✕ | Parity gap |
| Sidechain Ducking | ○ (Send 経由) | **○** | 実装済 |
| バスの動的追加・削除 | ✕ (Editor 編集のみ) | △ (要確認) | 差別化候補 |

## E. 再生制御

| 機能 | Unity 標準 | NEZIA | 区分 |
|------|-----------|-------|------|
| Play / Stop / Pause | ○ | **○** | 実装済 |
| Loop | ○ | **○** | 実装済 |
| 音量 / ピッチ | ○ | **○** | 実装済 |
| **PlayScheduled (サンプル精度)** | △ (dspTime 制約あり) | **○** | 実装済 |
| **Voice Virtualization** (発音数超過時) | ○ | **○** | 実装済 |
| Priority (発音優先度) | ○ | **○** | 実装済 |
| **Random / Switch / Sequence Container** | ✕ (要スクリプト) | **○** | **差別化 (実装済)** |
| ループ点 (loop start/end) | △ | ✕ | M4 (`.nez` と対で実装) |

## F. 出力 / プラットフォーム

| 機能 | Unity 標準 | NEZIA | 区分 |
|------|-----------|-------|------|
| ステレオ出力 | ○ | **○** | 実装済 |
| 5.1 / 7.1 サラウンド | ○ | ✕ | M4 (コンソール向け) |
| サンプルレート可変 | ○ | △ (要確認) | 基本 |
| バックエンド抽象 (CoreAudio / WASAPI / ALSA) | ○ | △ (`audio.rs` 要確認) | 基本 |
| モバイル (iOS / Android) | ○ | ✕ | M4 |

## G. オーサリング / ツーリング

| 機能 | Unity 標準 | NEZIA | 区分 |
|------|-----------|-------|------|
| 編集中の試聴 (preview) | △ (Editor 内蔵) | ○ (daemon + Unity IP-6、波形・Clip パラメータ込み) | M1 (済) |
| ランタイムプロファイラ | △ (素朴) | ○ (IP-10) | M3 (済) |
| デバッグビジュアライザ (バス・Source 一覧) | ✕ | ○ (バスツリー / Source position・Override) | M3 (済) |
| プロジェクトファイル方式 (本格オーサリング) | ✕ | ✕ | **M4 (CONCEPT.md B 経路)** |
| ホットリロード | △ | ✕ | M4 |
| Unity Inspector 上の表示 | ○ | **○** | 実装済 (Nezia.Unity 側 IP-1〜4) |

## H. 統合 (Unity / Unreal)

| 機能 | Unity 標準 | NEZIA | 区分 |
|------|-----------|-------|------|
| `AudioSource` ドロップイン互換 | — | **○** | IP-4 完了 (Clip-centric) |
| `AudioListener` 互換 | — | △ | Parity |
| `AudioMixerGroup` 相当 | — | **○** | IP-1 完了 |
| `AudioReverbZone` 相当 | — | ✕ | M4 |
| Unreal `UAudioComponent` 互換 | — | ✕ | M4 |


## メモリ設計の比較

[横断テーマ「メモリ優位」](roadmap.md#横断テーマ--メモリ優位) の前提となる比較。

| | 確保方式 | ボイスあたり | 音声データ |
|---|---|---|---|
| Wwise | 動的 (カテゴリ別管理、アロケータ差し替え可) | デコーダ状態 + 中間バッファ (KB オーダー) | 圧縮のまま保持 (ADPCM / Vorbis / Opus 等) |
| CRI ADX | 初期化時に作業メモリを算出して一括確保 | ボイスプール × 最大フォーマットのデコードバッファ | 圧縮のまま保持 (ADX / HCA / HCA-MX) |
| Unity (FMOD) | 実/仮想ボイス上限ぶんを事前確保、アセット側は動的 | チャンネルごとの状態・バッファ | Decompress On Load (PCM16) / Compressed In Memory / Streaming |
| **NEZIA** | **サウンドスレッドは全量を初期化時に固定確保 (実行中確保ゼロ)** | **SoA 数百 B のみ** (中間バッファなし、バスへ直接ミックス) | 0.3.x: 静的バッファを [層つき ADPCM](../design/core/adpcm.md) のまま保持 (0.2.x は f32 PCM で全展開) |

ボイスあたりコストと確保量の予測可能性では既に優位。一方、メモリの大半を占めるのは
管理構造ではなく音声データであり、0.2.x の f32 全展開は Unity (PCM16) の 2 倍、圧縮保持の
10〜40 倍になる。ここを埋めることが本テーマの本丸で、
0.3.x で圧縮保持に変えた。



---

## 旧 Phase 番号との対応

旧 `better-than-unity-audio.md` の Phase 番号を参照している設計ドキュメントのために、
対応関係を残す。

| 旧 Phase | 内容 | 新マイルストーン |
|---|---|---|
| Phase 1 | ECS / バス / Source / Spatial 基本 / Listener Focus | M1 (Runtime) |
| Phase 2 | Doppler / Voice Virtualization / DSP 土台 / Ogg ストリーミング | M1〜M2 (Runtime) |
| Phase 3 | Custom Attenuation / Snapshot / Send / PlayScheduled / ParamEQ・Compressor・Limiter | M2 (Runtime) |
| Phase 4-α | daemon CONCEPT + preview IPC 仕様 | **M1 (Authoring — 試聴)** |
| Phase 4-3 | プロファイラ + ビジュアライザ基盤 | M3 (Authoring — 可視化) |
| Phase 4-7 | PlayScheduled Unity 露出 | M3 (Runtime 露出) |
| Phase 4-8 | Sound Dictionary | M3 (Runtime 露出) |
| Phase 4-2 | Switch / Sequence Container | M3 (Runtime 差別化) |
| Phase 4-1 | Sound Cone | M3 (Runtime 差別化) |
| Phase 5 | Occlusion / HRTF / Reverb Zone / サラウンド | M4 (大型差別化・分岐) |
| Phase 6 | プラグイン SDK / B経路オーサリング / `.nez` / Unreal | M4 |

> 設計ドキュメント内の「Phase 3-3」「Phase 4-α」等の表記は当面そのまま有効。
> 段階的に新マイルストーン表記へ寄せる。

