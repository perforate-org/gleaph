# An edge MERGE across shards runs on the edge's home shard

A `MERGE` of one edge between two vertices its read prefix binds, such as
`MATCH (a …), (b …) MERGE (a)-[:KNOWS]->(b)`, can run on a graph of several live shards: the
edge's home shard (its source's, or the greater end's of an undirected edge, ADR 0161) holds
every copy of it that a match could find. So such a write walks its read prefix like any write
across shards (ADR 0168), and each row goes to the edge's home shard alone. That shard reads the
pattern from the end it holds: when the pattern starts at a vertex another shard carried, the
executor flips the hop to start from the other end, against the edge. It then runs `ON MATCH`
or creates the edge, pinning its mirror, inside its atomic segment, so two such writes never
both create the edge.

The pattern must be one hop in one direction (right, left or undirected) that binds only the
edge and its ends and filters neither end, and `ON CREATE` must insert no vertex.

## Considered options
- Probing every shard first, as a vertex `MERGE` does (ADR 0170): a probe on a shard other than
  the edge's home could find only a mirror, which the home copy already answers for, and would
  cost another round.

## Consequences
- A row whose `MERGE` writes another shard as well (an `ON CREATE SET` of the far end, say) is
  refused before anything is written: its match is read on the home shard only.
- Like other walked writes, it needs an index anchor to be routed on a graph of several shards.
- A `MERGE` that creates a new vertex with the edge walks its pattern and creates on the near
  end's shard instead (ADR 0172).
