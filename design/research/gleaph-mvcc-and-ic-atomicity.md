# Gleaph のトランザクション境界と IC のメッセージ実行特性

Gleaph は MVCC を持たない。1 つのグラフシャード上の 1 メッセージ実行をそのまま原子性の境界とし、
キャニスターをまたぐ状態はロールフォワードで収束させる(決定は
[ADR 0029](../adr/0029-shard-local-atomicity-and-cross-canister-consistency.md))。このメモは、その
モデルが依拠している IC 側の性質を一次資料に対応づける。

## IC のメッセージ実行特性との対応

出典: [ICP Message Execution Properties](https://docs.internetcomputer.org/references/message-execution-properties.md)

| Property | 内容 | Gleaph が依拠している点 |
|---|---|---|
| 1 | 1 キャニスターで同時に走るメッセージ実行は 1 つだけ | シャード内の直列化は IC が保証するので、キャニスター内ロックを持たない |
| 2 | inter-canister call の `await` の前後は別のメッセージ実行になる | canonical mutation segment の中に `await` を置かないことが、そのまま原子性境界の定義になる |
| 3 | 成功したリクエストは送信順に実行される | mutation journal の順序と Router saga の再実行順序の前提 |
| 4 | 複数のメッセージ実行はインターリーブしうる | projection の watermark 判定と冪等な retry で吸収する |
| 5 | トラップすればそのメッセージ実行の変更は破棄される | 事前検査・canonical write・projection intent を 1 segment に閉じ込めれば、トラップで全体が巻き戻る |
| 6/7 | inter-canister call の配送と応答はそれぞれ高々 1 回 | durable journal、repair journal、冪等 retry が必要になる理由 |
| 8/9 | bounded-wait call は結果不明(`SYS_UNKNOWN`)を返しうる | bounded-wait を使う saga は不明応答を前提に設計する |

## ここから出てくる制約

- **原子性の検証は PocketIC でしか完結しない。** ホスト上の単体テストの in-memory store は
  panic で巻き戻らないので、Property 5 に依拠する性質はホストテストでは示せない。
- **`MutationToken` はスナップショット時刻ではない。** 1 つの mutation の projection watermark
  の集合でしかなく、複数 mutation をまたぐ read-your-writes はクライアントがトークンを合成する
  必要がある。
- **canonical storage は複数バージョンを保持せず、version フィールドを先取りで予約もしない。**
  クラスタ全体の point-in-time read や multi-version CAS を要求する不変条件が具体化した時点で、
  専用の ADR で導入する。必要にならないかもしれないコストを払い続けないため。
- **強いクロスシャードプロトコルは、名前のついた不変条件ごとにだけ足す。** 最初の例は一意性制約の
  TCC 予約([ADR 0030](../adr/0030-cross-shard-uniqueness-tcc-reservation.md))で、各シャードの
  手順はそれぞれ shard-local segment のまま。

## 参考(一次資料)

- [ICP Message Execution Properties](https://docs.internetcomputer.org/references/message-execution-properties.md)
- [ICP Execution layer](https://docs.internetcomputer.org/concepts/protocol/execution.md)
- [ICP Orthogonal persistence](https://docs.internetcomputer.org/concepts/orthogonal-persistence.md)
- [ICP Security best practices: inter-canister calls](https://docs.internetcomputer.org/guides/security/inter-canister-calls.md)
