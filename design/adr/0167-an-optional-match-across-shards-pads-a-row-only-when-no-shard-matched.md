# An optional match across shards pads a row only when no shard matched

`OPTIONAL MATCH` pads a row with nulls when its pattern matches nothing, and inside a walk
(ADR 0162) the pattern's expands may finish on other shards, so the shard where the row began
cannot know alone. Each row walks the pattern on its own, its expands crossing as a plan's do; only
expands cross inside the pattern (joins, shortest paths and nested optional matches stay local).
A row whose pattern completes here goes on; one that neither completes nor crosses is padded here.
One that crossed and completed nowhere here leaves its padded row with the Router, named by its
shard and the row it began from. The rows inside the pattern carry that name and the optional
match's op. Each shard that completes the pattern for such a row tells the Router, then runs the
rest of the plan on what it completed. Once nothing runs, the Router sends back each padded row no
shard matched, to go on after the optional match on the shard where it began.

## Considered Options
- The Router running the pattern hop by hop for each row: one round per hop for every row, and the
  Router would run plan ops, which only shards run.
- Padding on every shard and removing the paddings of matched rows afterwards: the rest of the
  plan (aggregates, writes) would already have run on rows that must not exist.

## Consequences
- A row whose pattern crossed and matched nowhere costs one more round, after every other walk.
- The Router's progress check starts again after each settle: rows held at an optional match (or a
  shortest search) go on from an op that rows which ran on meanwhile may have passed.
- An optional pattern that starts by scanning a fresh variable still meets only this shard's
  vertices.
