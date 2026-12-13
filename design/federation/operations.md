# Federation operations

## Shard wiring

- A Graph shard learns its Router and shard id only from its install arguments; it never accepts
  caller-asserted routing afterwards. Derived-index canisters (property, vector, text) are attached
  later by the Router, and a shard without a property index stores the anonymous principal as its
  index canister ([ADR 0054](../adr/0054-provisioned-logical-graph-topology-and-resource-activation.md)).
- The anonymous principal is never a trusted Router or vector/text target: the shard rejects it
  when it validates routing, and graph-index rejects an anonymous Router before writing any state.

## Placement of new elements

The Router, not the shard, decides placement. A write anchored on existing data runs on the
anchor's shard or shards ([ADR 0029](../adr/0029-shard-local-atomicity-and-cross-canister-consistency.md)),
or, when its read prefix walks to other shards, on the shards of the elements each row changes
([ADR 0168](../adr/0168-a-write-across-shards-reads-everything-before-writing.md)).
A write that only inserts (no operator reads existing graph state) runs whole on the graph's
latest shard, the live shard with the greatest shard id, which keeps it atomic and gives it
read-your-own-writes between its statements. New elements therefore collect on the newest shard
until another is added (the graph grows by adding shards) rather than being balanced by hash.
`bulk_load` picks its shard the same way.

## Open

- Moving a vertex between shards: no runtime state or protocol exists; it needs an explicit
  placement-transition state shared by the Router and the shards.
