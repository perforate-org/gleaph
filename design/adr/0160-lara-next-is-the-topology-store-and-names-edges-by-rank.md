# lara-next is the Graph shard's topology store, and an edge is named by its other end and rank

A Graph shard stores its vertices, edges, edge labels, inline edge values and vertex inline columns in the external, formally verified `lara-next` store (git dependency pinned by `rev`), in one stable memory. Only `crates/graph/src/facade/topology` imports it (enforced by `scripts/check-dependency-direction.sh`), and Gleaph keeps its own vocabulary: `VertexId` is a lara-next node id, and the tagged edge label `u16` (directed bit plus catalog label) is translated to lara-next's `(Label, Direction)` at that boundary. lara-next keeps an owner's edges of one label sorted by their other end, with no positions, so Gleaph names an edge by `(owner, label, other end, rank)`, where the rank is its place among the parallel edges to the same other end, ordered by value. Both halves of an edge have the same rank. Adding, removing or rewriting an edge shifts the ranks of its parallel edges alone, and the change reports every shift so sidecar properties and index postings are rekeyed in the same step.

## Considered Options
- Keep `lara-graph`: it addressed edges by bucket position, which needed holes, caller-driven compaction and a durable list of buckets to compact; lara-next is faster on reads, writes and deletes and is verified end to end against its `Memory` contract.
- A per-edge serial number as the edge's name: rejected, it costs bytes on every edge for what only parallel edges need, and nothing could look an edge up by it without another index.
- Ranking parallel edges in insertion order: rejected, lara-next keeps no insertion order, and keeping one would bring back the positions it removed.
- Keeping `ORDER BY INSERTION` for edge labels by storing a sequence number in the inline value and a per-label index from sequence to edge: rejected, it spends 8 of the 16 inline bytes and a second index on one feature; a feed orders by a property such as a timestamp instead.
- Persisting `(Label, Direction)` instead of the tagged `u16`: rejected, it would change every key and wire format for a lossless re-encoding.
- One-sided remote edges (a flagged target id resolved through a map): rejected, nothing would index the local edges that point at a remote vertex, so deleting it needs a scan, and it breaks the store's rule that every edge has both halves.

## Consequences
- Edge labels have no storage order: a Graph Type that declares `ORDER BY` on an edge is refused, and `ORDER BY INSERTION(e)` is not a query form.
- An edge's inline value is at most 16 bytes and a vertex inline column at most 8, lara-next's widths; a wider value is declared as a sidecar property. A label's width is fixed on first use.
- Edge sidecar properties are packed in buckets keyed by `(owner, label, first other end)` and split by size, with entries as `(other-end delta, rank)` varints, so an owner's run of edges stays in few buckets whatever its degree.
- An encoded edge id names a rank, which a later insert or delete of a parallel edge can change, so it is not a durable key.
- The store keeps no queue, so Gleaph owns the maintenance work list (`topology::work`, its own memory): the vertices whose edges are detached in bounded steps. There is nothing to compact.
- The store's buffered pages are flushed by `pre_upgrade`.
- Vertex labels live with their postings in the store, updated by one call, and a membership check is a node read.
- Remote edges, once sharding writes them, go through proxy nodes in the store's own id range, so a traversal recognizes a remote neighbor from its id and the local half stays canonical. What a proxy stands for lives in Gleaph tables.
