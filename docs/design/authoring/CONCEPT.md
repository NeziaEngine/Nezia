# authoring-core — コンセプト

**音を設計するときに使う処理** を置くクレート (`crates/authoring-core`、パッケージ名 `nezia-authoring-core`)。
編集ツールが共有し、ゲームには入らない。

```
core ◀── authoring-core ◀── daemon ◀─(gRPC)─ nezia-cli ◀── Unity Editor / AI エージェント
              ▲
              └── authoring-gui (将来のオーサリングツールの画面)
```

## 決めたこと

| 判断点 | 採用 | 理由 |
|---|---|---|
| 依存の向き | authoring-core は core に依存する。**core は authoring-core を知らない** | core はすべての土台。編集用の処理をゲームに入れない |
| 外からの使い方 | **`nezia-cli` → daemon → authoring-core** | 外部の窓口は cli に揃える ([ガードレール 8](../../roadmap/guardrails.md))。cli は Go で、処理を持たない薄い層のままにする |
| 画面 | **持たない**。GUI は別のクレート (`authoring-gui`) に置く | 画面の部品に依存すると、daemon や cli から使えなくなる |
| 結果の形 | **core が普通に扱える設定** (エフェクトやカーブの数値) | ランタイムに編集用の概念を持ち込まない |

GUI は Rust で書くなら authoring-core を直接呼んでよい。試聴は、ほかのツールと同じく daemon を使う。

## 入れるもの、入れないもの

| 入れる | 入れない |
|---|---|
| [意図マクロ](intent-macro.md) (実装済み) | 音を鳴らす処理 → core |
| プロジェクトファイルの読み書きと検証 (M4) | 画面 → authoring-gui |
| ランタイム用データへの変換 (M4) | Unity のアセットの扱い → Unity パッケージ |

M4 の分は置き場所だけを決めておき、必要になってから作る。
