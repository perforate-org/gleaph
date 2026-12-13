# A walk that reaches another shard continues there, carrying what it read

A hop across a remote edge (ADR 0161) reaches a vertex this shard cannot read: its properties,
labels and further edges live on its own shard. The shard does not call that shard. It stops the
row and returns it to the Router with the point to resume at, and the Router sends each shard the
rows that stopped at its vertices, with the same plan. That shard runs the rest of the plan over
them and may stop rows again; the Router merges every shard's rows as it merges any fan-out.

A row stops as soon as its hop lands on another shard, before the destination's filter, so every
operator that reads the destination runs where it lives. It also stops before an expand whose
source is a vertex of another shard, which happens when a pattern goes on from a vertex the row
left behind. When a row leaves, every vertex and edge of the sending shard that it binds is read
into what later operators can ask of it: its element id, its labels, the properties the plan
names, and what `RETURN` gives for it. A row that comes back to a vertex's shard reads that
vertex in place again.

A row stops only while every operator before it takes rows one at a time: the plan's leading
scans, expands, filters and `LET`. The first operator that needs every row at once (an
aggregate, a sort, a limit, a join, a shortest path) ends the walk; rows reach it on the
shard they ended on, and the Router merges per-shard results as it does for a fan-out.

## Considered Options
- Sending only ids and fetching the properties later operators read at the end: one more round
  per shard, and a filter that compares a later vertex with an earlier one cannot run until then.
- Stopping a row only at the next expand from a remote vertex: a filter or a projection of that
  vertex in between would read nothing.
- Letting a shard call the next shard directly: a shard would hold an `await` on another shard in
  the middle of a query, and the Router could no longer bound or merge the walk.
- Carrying only the properties later operators read (the planner's property projection): less to
  send, a refinement once measured.

## Consequences
- Each hop that leaves a shard costs one Router round to that shard and none back. A resumed row
  runs past the operator it stopped at, so the rounds end within the plan's length (a
  variable-length expand can take several rounds; ADR 0163).
- A carried element reads as it was where it was stored, when the row left; a federated read has
  no shared snapshot (ADR 0029). An edge reached through its mirror carries only what the mirror
  holds (topology and its inline value).
- Only a one-statement read crosses shards; writes and paged reads still stay on their shard.
- Variable-length expands that cross shards come in ADR 0163; shortest paths and joins wait for a
  later step.
