# Edge element ids include the edge label

Edge slot indices are positions within one `(owner, label)` bucket, so two edges from the same vertex under different labels can share a slot index. An edge id of `(shard, owner, slot)` therefore gave them identical `ELEMENT_ID` bytes. `GlobalEdgeId` is `(shard_id, owner_vertex_id, label_id, edge_slot_index)`: the `u16` label is widened to a `u32` word whose high half must be zero, and the canonical and encoded edge ids grow from 12 to 16 bytes. Cross-label uniqueness is an identity concern, so it is fixed in the identity rather than in storage.

## Considered Options
- Make slot indices unique per owner across labels: rejected, since it would break the per-bucket storage layout or need a global-slot translation table on every insert and scan.
- Pack the label into the slot's high bits to keep 12 bytes: rejected, since only a couple of bits are free, far too few for a `u16` label, and every slot reader would have to mask them out.
- Keep 12-byte ids: this was the earlier decision, and it is dropped because it cannot identify an edge uniquely.

## Consequences
- Every edge `ELEMENT_ID`, `GraphPathEdgeId` and `EdgePathElementId` is 16 bytes.
- Decoding rejects a label word whose high 16 bits are not zero, so that no two byte strings decode to the same edge.
