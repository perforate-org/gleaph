# A shortest path across shards is chosen by the Router among candidates

A shard cannot tell alone which path is shortest when a shorter one may run through another shard.
So a shortest-path search inside a walk (ADR 0162) does not choose. Every path it finds to a
destination becomes a candidate: the shard hands it to the Router with the row the search began
from, the destination and the path's cost (its hops, or the sum of its `COST BY` values). A path that reaches a vertex of another shard goes
there with what it walked (as in ADR 0163) and the search goes on from that vertex, where the
destination's scan and the conditions on it run again to find that shard's destinations. When
nothing else is left to run, the Router keeps for each origin row and destination the shortest
candidate (every one as short for `ALL SHORTEST`) and sends those on, from the operator after the
search, to the shard that found them.

Each shard searches cheapest first and lets a vertex in only at the least cost it reaches it (for
`ALL SHORTEST`, at that cost by every path), and a path carries its cost so far to the next shard;
the Router, comparing costs as GQL numbers, drops a search that reaches a vertex no cheaper than an
earlier one reached it. No shortest path is lost, and none is walked twice.

## Considered Options
- The Router advancing a breadth-first search one hop at a time on every shard: the first
  arrival is the shortest and no work is wasted, but it costs a round per hop instead of a round
  per crossing, and a round between canisters is most of a query's latency.

## Consequences
- A shortest path on a sharded graph costs one round per crossing and one more to choose.
  Paths a shard finds that turn out longer are walked and discarded.
- `SHORTEST k` and a lower bound above one hop need more than the cheapest way to a vertex
  (ADR 0165).
