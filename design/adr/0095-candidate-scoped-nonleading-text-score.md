# Non-leading text_score ranks a Graph-produced candidate set

A query that traverses to documents and ranks only those by `text_score` cannot be answered by a global TEXT top-k followed by a graph filter. Graph executes the whole authorized prefix without the ranking LIMIT and returns the projected rows with `ELEMENT_ID`; the Router sends the deduplicated document keys to the controller-guarded TEXT query `search_candidates(query, keys)`, which returns every matching candidate's score; the Router drops rows without a hit, sorts by score descending then key ascending, keeps row multiplicity, and applies the row LIMIT. `text_score` therefore stays a search-hit, not a total scalar: a non-matching or unindexed document is excluded rather than scored 0 or NULL, and every incomplete path (over-limit prefix, malformed hits, transport errors) fails the query rather than returning a partial top-k.

## Considered Options
- Global TEXT top-k, then filter by the traversal: loses candidates outside the global window.
- Identity-only prefix, candidate scoring, then a second Graph call to hydrate the winners: smaller first payload, but a third remote call and a second, possibly different, read of canonical state.
- Pausing Graph execution at a remote scoring operator, or persistent paginated candidate sessions: new orchestration and durable state with no demonstrated need.
- Reuse the vector chain-survivor deepening: it counts authorization survival independently of the prefix join, so it does not establish this candidate set.

## Consequences
- Prefix rows are materialized before LIMIT, so the Router caps prefix rows and bytes and TEXT caps the candidate key count.
- `search_candidates` is a more powerful membership oracle than top-k search, so it accepts only the stored controller (the Router).
