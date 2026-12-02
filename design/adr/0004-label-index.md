# Federated label membership lives in graph-index, and the query shape picks the source

Vertex labels are kept as their own `LabelPostingKey { label, shard, vertex }` set on graph-index, apart from property postings. The Router picks the label source by whether the query needs vertex ids. It pages per-shard exports only to build seeds (`lookup_label_page`). It answers label-only `count(*)` from the label stats projection. For a label combined with an indexed property, it walks the property and uses the label postings only as a membership sieve (`filter_hits_by_label`, `count_postings_by_value_for_label_page`). This is because exporting every vertex of a large label is the expensive case, and most labeled queries do not need it.

## Considered Options
- Use `lookup_label` for every labeled seed and aggregate: rejected. It exports whole labels for counts and `GROUP BY`, which only need a sieve or a count.
- Fall back to unseeded all-shard execution when a label's hit list is large: dropped. Scanning every shard without seeds costs more than shipping a large, paged seed list. The 10,000-hit cap now only sends the C1 aggregate filter to generic federated execution.
- Merge label and property postings under one key: rejected. Labels and properties are separate axes. The property gives the scan order and the label only filters it.
- Use the label stats projection for `GROUP BY`: rejected. It has counts per label and shard, with no per-value dimension.

## Consequences
- Label postings and label stats are both maintained from Graph DML and must agree. No drift check exists.
- Inside one shard, a labeled `NodeScan` reads the shard-local label postings instead (ADR 0123). The graph-index copy serves only Router seeding.
