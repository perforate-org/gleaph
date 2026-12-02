# Router owns edge inline property schema; graph receives it on the wire

An edge label's inline property schema (`EdgeInlinePropertySchemaRecord`: scalar or fixed-size struct, from which the physical `EdgeInlinePropertyProfile` is derived) is logical-graph metadata, so the Router stores it per `(GraphId, EdgeLabelId)` next to the label catalog and attaches the resolved schema to every graph-facing plan and mutation (`ResolvedEdgeLabel::inline_property_profile` / `inline_schema`). Graph shards keep no schema in stable memory: they hold only the inline property bytes and read the profile from the execution context, so shards cannot diverge on width or encoding for the same label id.

## Considered Options
- Graph keeps the schema in its own stable map (the original layout), or as a synced cache of the Router's: two owners of one fact, drift between shards, and an extra graph region with no hot-path gain.
- Derive the schema from the LARA bucket's physical byte width: width alone loses the encoding (for example `F32` versus raw integer), which decoding and `COST BY e.prop` need.
- A separate schema canister: edge labels are already Router-owned; a fourth canister adds a hop for a small map.

## Consequences
- Every plan and mutation wire grows by the resolved schema of the labels it touches, and graph-only tests must inject a resolved label table instead of installing profiles locally.
- Wildcard or negated label expressions must get their candidate label set from the Router's plan resolution, not from a shard-local scan.
