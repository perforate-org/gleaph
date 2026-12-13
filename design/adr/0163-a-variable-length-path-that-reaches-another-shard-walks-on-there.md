# A variable-length path that reaches another shard walks on there

A variable-length expand lists every path within its bounds that repeats no vertex. When one of
those paths reaches a vertex of another shard, the shard hands the row to the Router as it hands a
single hop (ADR 0162), and with it the path so far: the global ids of its vertices, and the values
the expand binds for them (the edge group, the endpoint groups, the per-hop bytes and the path).
The receiving shard walks on from the vertex the path arrived at, at the depth it arrived with,
skipping vertices the trail already holds; it emits the paths that end within the bounds, puts
its own part after the trail's, and hands on paths that leave again. A path that returns to a
shard reads that shard's vertices in place again, as any walk does.

The Router no longer stops a walk after as many rounds as the plan has operators: a path can come
back to the same expand many times. Each round's rows stand further down the plan than the last
round's, by operator or, at the same expand, by a longer path, and no path repeats a vertex, so
the walk ends; the Router rejects a round that does not move on.

## Considered Options
- Sending the frontier back to the Router after every hop: one round per hop instead of per
  crossing.
- Sending only the vertex ids and building the groups and the path at the end: one more round to
  read what each shard holds.

## Consequences
- A path costs one Router round per crossing. The groups and path of a row that crossed are
  values, as anything a walk carries is; later operators read them as lists and paths.
- An edge's element id on a path is the one the shard that walked it gives it, so the same remote
  edge walked from either side has two ids, as for single hops.
- Shortest paths still stay on their shard; they choose among paths, which needs every shard's
  candidates first.
