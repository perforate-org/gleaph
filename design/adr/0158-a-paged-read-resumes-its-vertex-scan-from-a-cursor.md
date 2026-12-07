# A paged read resumes its vertex scan from a cursor instead of skipping with OFFSET

`gleaph embed text --query` reads every vertex a query matches, a page at a time. With `LIMIT n OFFSET m` each page walked the scan from its start and dropped the first `m` rows again: on 100,000 documents the first page took 1.2M instructions, the middle one 281M and the last one 593M (about 5,900 per skipped row, canbench `bench_graph_doc_pages_100k`), so reading them all cost about 460B instructions, and past roughly 850,000 documents one page would exceed a query call's 5B.

`gql_query_page(query, params, read_mode, after)` returns the query's `LIMIT` rows after the cursor `after` and, in `next_page`, the cursor for the page that follows (`None` once the rows run out). The cursor names where the page ended in the query's leading vertex scan: the vertex, and how many rows it had produced, since an expansion can produce several. The shard starts the scan at that vertex (label postings and vertex ids are in ascending, never reused, id order) and skips that many of its rows through the same sink that applies `OFFSET`. A page then costs what the first does wherever it starts: 2.2M to 2.5M instructions for the middle and last pages above.

When a property index answers the leading pattern (one equality, range or prefix anchor, with at most one label), the Router reads the index's postings in batches of 256 in index key order and seeds the shard with them; the shard runs the page over the seeds in that order and says where it ended as above. The cursor then names the posting its first batch started after, how many of that batch's postings came before the one the page ended on (so the next page still finds its place when that vertex left the index), and the shard's position on that vertex. The next page reads that batch again, drops what came before, and reads one more batch when fewer than 128 postings remain. Rows come in index key order, so `WHERE d.updated_at >= $since` returns the changed documents oldest first. A page costs about 0.8M instructions on the shard (canbench `doc_page_index_batch_*`) plus one or two index batch reads, wherever it starts; before, every page read every matching posting from the index and skipped the earlier rows with `OFFSET`.

The cursor's vertices are encoded with the graph's element-id key, as `ELEMENT_ID` encodes them, so no local vertex number leaves the Router; a cursor that names another shard is refused.

## Considered Options
- Keyset paging in the query (`WHERE ELEMENT_ID(d) > $after ORDER BY ELEMENT_ID(d)`): element ids are encrypted, so their order is not the scan's, and the planner would have to sort every row.
- Skipping `OFFSET` rows cheaply in the postings: still linear in the offset, and a filter or an expansion between the scan and the `LIMIT` would need every skipped row evaluated anyway.
- Keeping the position in the shard between calls: a query call's state changes are discarded.
- For an index page, a cursor at the exact posting the page ended on: the index returns a cursor only for a batch's last posting, not for each, so the page's place is found by reading its batch again.

## Consequences
- A page is a read whose first operator is a vertex scan (by label or of every vertex) or one property index walk, whose rows reach a `LIMIT` without `OFFSET` in scan order: filters and expansions may come between, `ORDER BY`, aggregates and `DISTINCT` may not, nor `SEARCH`, `text_score`, an intersection or union of index anchors (`AND` of two indexed properties, `IN`, `OR`), or several graphs. Other queries are refused with `NotImplemented`.
- A graph on several shards is refused for now; walking the shards' scans in turn is the cross-shard work.
- Pages are not a snapshot: a vertex inserted behind the cursor is not returned, one inserted ahead of it is, and one deleted is not. A vertex whose rows changed between pages may lose or repeat rows of it.
