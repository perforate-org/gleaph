# Edge indexes declare a direction and serve queries whose storage classes they cover

`CREATE INDEX ... FOR () -[e:L]-> () ON (e.p)` takes the edge direction from the same bracket pattern `MATCH` uses, and the direction is part of the index's identity, so one label and property can have several indexes. CSR stores directed and undirected edges under different wire labels, so postings are keyed by the wire label (`wire_label_id`, directed bit included), and an index with direction I serves a query with direction Q only when Q's storage classes (directed, undirected) are a subset of I's (`index_applies_to_query`). A lookup probes one or two wire prefixes (`wire_labels_for_query`).

## Considered Options
- Catalog-only `label_id` in posting keys: cannot tell directed from undirected edges, so seed binding had to guess.
- A separate `WITH EDGE DIRECTEDNESS` clause: a second way to say what the pattern already says.
- Exact direction match only: an `AnyDirection` index would be useless for a `->` query, which forces redundant indexes.
- `EdgeDirection` in the posting key: splits keys seven ways when two storage classes are enough.
- Slash patterns (`-/L/->`) in `FOR`: rejected because they bind no edge variable for `ON (e.p)`.

## Consequences
- A leading `EdgeIndexScan` is planned only for `PointingRight`, `PointingLeft` and `Undirected` hops. Mixed directions use expand-path index fusion or a scan.
