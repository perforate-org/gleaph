# A MERGE across shards creates its far end with the near end

A `MERGE` of one edge from a vertex its read prefix binds to a vertex it creates when nothing
matches, such as `MATCH (a:Person {name: 'ann'}) MERGE (a)-[:KNOWS]->(b:Person {name: 'bob'})`,
can run on a graph of several live shards. Its write walks (ADR 0168) the read prefix and then the
pattern as an optional match (ADR 0167), with nothing written: the pattern's hop may finish on
another shard, and a row that no shard matched comes back padded. Each matched row goes, like any
walked write, to the shards its `ON MATCH` writes. Each padded row goes to the near end's shard
(the bound vertex's), which creates the far end and the edge there, so the edge lives with its
near end and the far end is local to it. That shard reads the pattern again from its own store
inside its atomic segment before it creates, so rows of one statement that repeat a far end, and
two such writes to the same shard, create it once.

The pattern must be one hop in one direction (right, left or undirected) that binds only the
edge and its ends; it may filter the far end. The `MERGE` must start the write's tail.

## Considered options
- Creating the far end on the latest shard, where new vertices go (ADR 0170): the edge would cross
  shards from the start, and it would need a mirror and a write on two shards.
- Probing every shard first (ADR 0170): the walk already crosses where the hop leads, and a probe
  per shard cannot see a match whose edge is on one shard and far end on another.

## Consequences
- A match made on another shard between the walk and the write is not seen, and the near end's
  shard may create the pattern too (as ADR 0170).
- Like other walked writes, it needs an index anchor to be routed on a graph of several shards.
- A walk may now end at an optional match: padded rows resume at the end of the read.
- Rows that every shard yields alike (from `FOR`, `LET`, `FILTER`) joined with a scan meet each
  shard's vertices on that shard only; before, every shard also sent them to every other, and a
  read returned each row once per shard.
- A `MERGE` of a longer path, or one whose `ON CREATE` inserts another vertex, is still refused on
  several shards.
