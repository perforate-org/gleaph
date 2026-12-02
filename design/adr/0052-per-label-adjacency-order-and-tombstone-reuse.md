# Edge labels are unordered unless the Graph Type asks for insertion order

Keeping every adjacency bucket in insertion order means a removed edge's hole can never be reused, which only feeds, event streams and similar labels need. Edge labels are therefore unordered by default and inserts reuse holes (`Placement::ReuseHoles`); a label keeps insertion order only when its Graph Type declares `ORDER BY INSERTION`, and then inserts append (`Placement::Append`). A query asks for that order explicitly with `ORDER BY INSERTION(e)`, which the Graph executor accepts only for one fixed edge label whose resolved policy is insertion order.

## Considered Options
- Insertion order for every label: holes accumulate and capacity cannot be reused.
- A per-edge insertion-sequence table: a second source of edge identity.
- The `GLEAPH.SEQUENCE(e)` query helper: mixed a storage capability with a query-time request and gave Graph no declaration to choose a cheaper placement from; replaced by the Graph Type declaration and `ORDER BY INSERTION(e)`.

## Consequences
- Changing a label's ordering policy is rejected while the label has live edges.
- An undeclared label resolves to unordered; insertion order cannot be requested on it.
