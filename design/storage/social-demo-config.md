# Social demo data

The social demo's graph is authored as per-entity YAML under `demo/social/config/` and turned by
`demo/social/scripts/build-config.mjs` into committed artifacts (the `gleaph load` NDJSON pair,
the graph manifest and the generated scenario files), so the frontend and the CLI flow run without
regenerating them. The build is deterministic: re-running it reproduces every artifact byte for
byte.

## Why the data looks the way it does

- **Feed edges are derived, not authored.** `IN_PUBLIC_FEED` and `IN_HOME_FEED` are materialized
  from `POSTED`, `FOLLOWS` and `is_public` in an author-mixed order, and the graph type declares
  both labels `ORDER BY INSERTION`; the feed queries ask for `ORDER BY INSERTION(e) DESC`. A plain
  scan order is not a contract once ordinary labels reuse holes
  ([ADR 0052](../adr/0052-per-label-adjacency-order-and-tombstone-reuse.md)), so a feed label that
  is not insertion-ordered must sort by a property instead.
- **The home-feed queries keep `WHERE p.is_public = TRUE`** although the derivation already
  excludes private posts, so the visible read contract fails closed if the derivation changes.
- **The loader never resolves edge endpoints through `demo_id`, a property index or element-id
  queries.** Edge rows name application source ids, and `gleaph load` maps them to vertex ids
  only from replayed bulk-load receipts; the post index is application schema, not recovery
  authority.
- **Users are identified by `user_id`;** the numeric `demo_id` is a fixture-local display value
  and must not identify a user in a scenario query.
- **The CLI interns properties before applying `CREATE INDEX` migrations and before loading,**
  because the Router rejects a missing property while preparing an index
  ([ADR 0059](../adr/0059-create-index-migration-backfill.md)) and the demo's properties are
  data-driven.
- **Replies render only from rows in the current feed:** a reply whose parent is not in the feed
  shows as a root rather than disappearing.
- **The page size appears twice** (`LIMIT 20` in the prepared queries and `PAGE_SIZE` in
  `SocialDemo.tsx`) and the two must change together.

## Why TopicPath is four hops

`TopicPath` deliberately walks follow → follow → posted → has-topic, the workload shape where a
graph store helps: a normalized relational schema answers it with repeated joins that build
intermediate rows, and indexes cut lookup cost without removing that fan-out. The claim is
workload-specific, not that graph databases always win. An independent study found SQL Server
competitive on simple, low-join queries and Neo4j faster on multi-join recommendation queries at
larger sizes, and a 1-million-user friends-of-friends benchmark reports MySQL vs Neo4j times of
0.016 s / 0.010 s at depth 2, 30.3 s / 0.17 s at depth 3, 1,544 s / 1.36 s at depth 4, and
unfinished after an hour / 2.1 s at depth 5. These numbers illustrate how depth scales; they are
not a benchmark of every engine.

- [Neo4j, Graph database vs. relational database](https://neo4j.com/blog/graph-database/graph-database-vs-relational-database/)
- [Stanescu, A Comparison between a Relational and a Graph Database in the Context of a Recommendation System](https://annals-csis.org/proceedings/2021/pliks/33.pdf), DOI 10.15439/2021F33
