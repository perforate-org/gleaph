# Edge inline properties

An edge label may carry one inline property, a scalar or a fixed-size struct, stored as fixed-width
bytes next to the edge in the shard's topology store instead of in the edge property sidecar, so
traversals that filter or weigh by it (`COST BY e.weight`) read it without a second lookup. The
Router owns the inline schema and sends it with every operation
([ADR 0008](../adr/0008-edge-inline-property-profile-router-ssot.md)); the shard persists none.

## Invariants

- The inline bytes are the only stored value of the inline property. A write never also puts it
  in the sidecar, and a read never falls back to the sidecar: malformed bytes or a projection that
  does not fit the byte width is an error, not `NULL`.
- Every read path (projection, filter, comparison, aggregate input, `ORDER BY`, shortest-path
  cost) goes through one inline-aware read, so the precedence and fail-closed rules hold everywhere.
  A `COST BY` property that is not the label's inline property fails before any adjacency is read.
- A label's byte width is fixed on first use; every edge of the label stores the same width
  ([ADR 0160](../adr/0160-lara-next-is-the-topology-store-and-names-edges-by-rank.md)).
- Struct fields are decoded in declaration order into a GQL record; an unknown nested field reads
  as `NULL`. Indexed struct leaves share the dotted-path property domain
  ([ADR 0073](../adr/0073-vertex-nested-property-indexes-share-dotted-path-domain.md)) and their
  postings are decoded from the same inline bytes.

## GQL semantics

- The inline property is required on `INSERT` and cannot be `NULL`; `REMOVE e.<inline property>`
  is rejected, because there is no absence representation.
- Every assignment of a mutation is evaluated and encoded before the first storage write, so an
  invalid value never leaves a half-written edge, stale inline bytes or a stale posting.
- `SET` on the inline property updates every physical copy of the edge, so reads give the same
  value from either direction. An indexed inline value changes its posting as remove-old,
  insert-new, and an unchanged value changes nothing.
- Other properties of the same edge stay in the sidecar with ordinary index maintenance.
