# A remote edge keeps a copy on each shard, behind a proxy node

New elements collect on the newest shard, so an edge from a new vertex to an old one usually
joins two shards. A remote edge `u -> v` is stored on both: on `u`'s shard as the edge from `u` to
a proxy node for `v`, on `v`'s shard as the edge from a proxy node for `u` to `v`. Inside each
shard it is an ordinary edge, both of its halves in the topology store, so every rule of the store
holds per shard. A proxy is an ordinary lara-next node with no labels and no columns; the shard's
proxy table maps it to the `GlobalVertexId` it stands for and back, so each remote vertex has at
most one proxy per shard, and the proxy is removed once its last edge is. An edge names a proxy as
a remote `VertexRef` whose handle is the proxy's node, so readers tell a remote neighbour from a
local one without a lookup. Both copies carry the label and the inline value, so a parallel edge
has the same rank in both. Only the home copy, the source's for a directed edge and the larger
end's (by `GlobalVertexId`) for an undirected one, carries the edge's sidecar properties and index
postings; the mirror copy lets a walk leave from the other end.

The two copies are written by a Router saga keyed by `mutation_id`, each copy one shard-local
canonical segment (ADR 0029), never by a two-phase commit. The shard that writes the first copy
pins the other, in the same segment, as an effect in its outbox (as ADR 0030's unique-effect
outbox does); the Router delivers it to the other shard, which applies it idempotently by effect
id, and then acks it; only after the ack does the Router tell the other shard to forget the
id, so a copy whose ack was lost is never written twice. The first public path is the ordered
edge batch: the Router sends it to the home shard, whose items may name a remote target, and an
edge label that constrains its endpoints does not yet join two shards. The recovery timer delivers what a client left behind, so a copy never stays
alone for good although the driver never re-dispatches canonical DML.

## Considered Options
- A one-sided remote edge (a flagged target resolved through a map): nothing indexes the edges
  that point at a remote vertex, so deleting it, or expanding its incoming edges, needs a fan-out
  to every shard.
- Proxies in their own id range of the store (the top bit), so a traversal tells a remote
  neighbour from its id alone: every proof in lara-next assumes dense node numbers, and the proxy
  table has to be read for the remote vertex anyway.
- The `GlobalVertexId` itself as the edge's other end: every edge target in the store would widen
  from 4 to 8 bytes for the sake of the few that cross shards.
- Both copies carrying properties and postings: an index scan would return a remote edge twice,
  and every property write would be a saga.
- Two-phase commit of both copies: needs prepared state held across `await`s and a coordinator
  recovery the IC gives no help with; ADR 0029 keeps that for named invariants only.
- Moving the new vertex to its neighbour's shard: one vertex has neighbours on many shards.

## Consequences
- While the saga runs, one copy can be visible without the other; `ReadMode::AtLeast` on the
  mutation waits for both.
- Proxies take node ids, which lara-next never reuses; a shard that churns remote edges spends
  ids faster than one that only adds them.
- DETACH DELETE of a vertex finds every shard holding a proxy of it from its own edges and pins
  one copy for each that says the vertex is gone. There the proxy detaches like a vertex, in
  steps, the home copies among its edges taking their sidecars and postings with them; the
  detaching gate (ADR 0021) hides its edges until then. The shard remembers the vertex as gone,
  so a copy that names it and arrives late writes nothing. A proxy goes with its last edge.
- Deleting a remote edge deletes its home copy and pins its mirror's removal; a request that
  names the mirror copy is refused, since the home shard owns the edge.
- A traversal that reaches a proxy continues on the proxy's shard: the Router collects the remote
  frontier of each hop by shard and sends each shard only its own vertices, as it does for index
  seeds. A shard still never calls another shard; a walk confined to one shard passes proxies by.
- A proxy holds no labels, and a mirror copy no sidecar properties, so a label test on a remote
  neighbour, or a sidecar property read from the mirror side, costs the hop to the other shard.
- A hub stays whole on its shard; its edges are not spread over its neighbours' shards.
