# A MERGE across shards asks every shard before the latest creates

A shard runs `MERGE` against its own store (ADR 0151), so on a graph of several live shards each
shard would miss the matches on the others and create the pattern again. For a vertex `MERGE`
after a read prefix that reads no graph (`FOR`, `LET`, `FILTER`), the Router first asks every live
shard, with nothing written, which of the prefix rows the pattern matches there
(`WalkPurposeV1::MergeProbe`); the prefix yields the same rows in the same order on every shard.
It then dispatches the write, through the same envelope, journal and roll-forward saga as any
federated write (ADR 0029), to each shard that matched a row and to the latest shard, where new
vertices go (`SeedBindingsWire::Merging`). Every shard runs the statement on all rows: `ON MATCH`
runs on its own matches, and `ON CREATE` is dropped for every row another shard matched, so only
the latest shard creates, and only the rows no other shard holds. The latest shard is left out
when every row matched elsewhere and nothing matched it.

The latest shard decides its own matches when it writes, inside its atomic segment, so two such
`MERGE`s never both create a vertex there, and rows of one statement with the same key create it
once.

## Considered options
- Probing the older shards and creating on the latest without probing it: the latest shard would
  have to be dispatched on every `MERGE`, which a uniqueness claim (ADR 0030) refuses whenever
  another shard matched too.
- Moving every match to one shard first: a write that changes where a vertex lives.
- Keeping `MERGE` refused on several shards.

## Consequences
- Such a write costs one round more than a write on its anchors' shards.
- A vertex of an older shard that comes to match between the probe and the write (a `SET` of its
  key) is not seen, and the latest shard may create the pattern too. A shard added between the
  two is not the latest the probe saw.
- An edge `MERGE` between bound vertices runs on the edge's home shard instead (ADR 0171), and
  one that creates its far end creates it with the near end (ADR 0172); any other `MERGE` whose
  pattern is a path, or a vertex `MERGE` after a read prefix that
  reads the graph, is still refused on several shards.
- A retry dispatches the shares its envelope saved instead of probing again.
