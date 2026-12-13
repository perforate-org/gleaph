# A write across shards reads everything before writing

A write's read prefix may walk to other shards (ADR 0162), and if each shard wrote the rows that
reached it as they arrived, a later step of the walk could read what an earlier one wrote. So on a
graph of several live shards the Router first walks the prefix of a write whose prefix may cross
(an expand, a shortest path, a join or an optional match) with nothing written. Each row that
finishes the prefix leaves for the shard that holds every element its write changes, and the Router
holds it; an inserted edge counts as its home copy's shard, which pins the mirror for the other
(ADR 0161). Once every walk has ended, the Router dispatches each such shard its rows as the write's
seeds, through the same envelope, journal and roll-forward saga as any federated write
(ADR 0029). Each shard writes its rows in one atomic segment; a written value may read elements
other shards carried in the row.

## Considered Options
- Writing where each row stopped: one round fewer, but a write could be read back by the same
  statement's walk.
- Keeping cross-shard writes rejected: an anchored write could not follow an edge to another
  shard.

## Consequences
- Such a write costs the prefix's rounds plus one, even when no row crosses.
- A row that writes elements of more than one shard, or an edge another shard carried, is refused
  before anything is written. An edge whose label constrains its ends needs the labels the other
  end carried.
- A write whose tail matches a pattern of its own (`MERGE`), calls a procedure or uses another
  graph does not walk and stays on its anchors' shards.
- A retry dispatches the rows its envelope saved instead of walking again.
