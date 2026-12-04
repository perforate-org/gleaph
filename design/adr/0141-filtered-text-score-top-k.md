# Filtered text_score top-k widens the TEXT request, and only small prefixes are scored as candidates

A `text_score` top-k with graph filters must return the best `k` filtered documents, but the TEXT index ranks without seeing the filters, the caller's grants or the graph. When the filters only test the scored vertex, the Router asks TEXT for its best `k` hits (OFFSET included), seeds the plan with them, and doubles the request while the filters keep fewer than `k` rows, up to the per-call hit cap and the query instruction budget: the deepening vector `SEARCH` already uses (ADR 0078). TEXT running out of hits is a complete answer; reaching the cap or the budget short of `k` marks the result truncated. When the prefix traverses to the documents, a global top-k cannot be filtered into the answer, so Graph runs the whole authorized prefix, the Router sends its deduplicated document keys to the controller-guarded `search_candidates(query, keys)`, drops rows without a hit, ranks `(score DESC, key ASC)` keeping row multiplicity, and applies the limit. A filter-only prefix that exceeds the candidate cap (an index-anchored filter matching many documents) takes the widening path instead of failing; any other over-cap prefix fails rather than return a partial top-k. `text_score` stays a search hit, not a total scalar: a non-matching or unindexed document is excluded, never scored 0.

## Considered Options
- One fixed TEXT window, filtered afterwards: a filter that keeps few of the window's hits returns fewer than `k` rows that are not the filtered top-k.
- Graph enumerates the whole filter set and hands TEXT a compressed bitmap to filter inside its top-k: exact for any selectivity, but a loose filter makes Graph enumerate and ship most of the collection for every query, where widening needs one or two rounds; it can be added for strict filters over huge collections if measurements show the need.
- Score every filter-only prefix as candidates: exact, but bounded by the candidate cap, so a loose indexed filter fails.
- Identity-only prefix, candidate scoring, then a second Graph call to hydrate the winners: a third remote call and a second, possibly different, read of canonical state.

## Consequences
- A strict filter over a large collection can stop at the hit cap with fewer than `k` rows, marked truncated.
- Prefix rows are materialized before LIMIT, so the Router caps prefix rows and bytes (it runs the prefix one row past the cap) and TEXT caps the candidate key count.
- `search_candidates` is a more powerful membership oracle than top-k search, so it accepts only the stored controller (the Router).
