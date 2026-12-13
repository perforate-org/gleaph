# A k-shortest or bounded search across shards keeps the paths no others can stand in for

`SHORTEST k`, or a lower bound above one hop, cannot keep only the cheapest path to each vertex
as ADR 0164 does: the second cheapest may be the only one that can still go on without repeating
a vertex, and the cheapest may have too few hops to meet the bound. So each shard, and the Router
across shards, lets a path to a vertex go on unless `k` paths already let in (one for `ANY` and
`ALL SHORTEST`) can each stand in for it: no costlier (cheaper for `ALL SHORTEST`), with no vertex
it lacks, and with as many hops or at least the lower bound and no more. Such a path can go on
every way the dropped one could, so no path among the `k` cheapest is lost. At the end the Router
keeps the `k` cheapest candidates for each origin row and destination.

## Considered Options
- Letting a vertex in up to `k` times, as for walks: it can lose a path that only a costlier way
  to a vertex can complete without repeating a vertex.
- Yen's algorithm, deviating from each path found: exact, but each deviation is a new search
  across shards, a round each.

## Consequences
- Searches that need more than the cheapest way to a vertex walk more paths, each checked against
  the paths kept at its vertex.
- For `SHORTEST k GROUP` the Router sends the kept paths of each origin row and destination
  together to the shard that found the cheapest, which gathers them into the one row the search
  binds, its edge and path variables as lists.
