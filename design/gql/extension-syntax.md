# Gleaph GQL extension syntax

The Gleaph-specific GQL a user writes, beyond ISO/IEC 39075. Why the dialect is declarative syntax
rather than procedures is [ADR 0034](../adr/0034-gleaph-gql-extension-syntax.md). Every extension name
is registered in `gleaph_graph_kernel::gql_dialect`; which crate owns each meaning follows
[layers.md](layers.md).

## Namespace policy

Everyday query syntax does not use `GLEAPH.*`:

- `SEARCH` for vector retrieval (and hybrid vector and text retrieval), `text_score(...)` for
  full-text relevance;
- ordinary property access for inline edge values, and `COST BY e.prop` for shortest-path cost;
- `MSG_CALLER()` for the caller and `IC.PRINCIPAL` for principal values.

`GLEAPH.*` is reserved for operational procedures (`CALL GLEAPH.FINALIZE_BULK_INGEST(...)`,
`CALL GLEAPH.FINALIZE_FORWARD_EDGE_SPAN(...)`, `CALL GLEAPH.DRAIN_DEFERRED_MAINTENANCE()`,
`CALL GLEAPH.VERTEX_LIST(...)`) and for the compatibility helpers `GLEAPH.COST` and
`GLEAPH.VECTOR.*`. Removed surfaces (`GLEAPH.WEIGHT`, `GLEAPH.SEQUENCE`) are not parsed.

## IC extensions

`IC.PRINCIPAL` is a value type for Internet Computer principals, usable for parameters and property
values. `MSG_CALLER()` is the principal that called the Router:

```gql
MATCH (a:Account)
WHERE a.owner = MSG_CALLER()
RETURN a
```

A shard's own caller is always the Router, so the Router sends the end user's principal beside the
plan, not inside it; one decoded plan serves every caller. Conditional grant policies resolve
`MSG_CALLER()` at the Router instead ([ADR 0075](../adr/0075-conditional-policies-constant-pushdown.md)).

## Edge inline properties

`INLINE` is a storage modifier on one edge-label property in a `CREATE GRAPH TYPE`, not a logical
type. Queries read and write it as an ordinary property:

```gql
CREATE GRAPH TYPE RoadGraph {
  NODE City AS city,
  DIRECTED EDGE Road LABEL ROAD {
    distance FLOAT32 INLINE
  } CONNECTING (city -> city)
}

MATCH ANY SHORTEST (a)-[e:ROAD]->{1,5}(b)
COST BY e.distance
RETURN b, e.distance
```

- Each edge label has at most one inline slot. Several values go into one fixed-size struct:
  `stats { score FLOAT32, confidence FLOAT32, updated_at UINT64 } INLINE`, read as
  `e.stats.score`.
- Only fixed-width scalars are inline: the signed and unsigned integers up to 128 bits, `FLOAT16`,
  `FLOAT32`, `FLOAT64`. Strings, blobs, arrays and embeddings are not. An inline value, scalar or
  struct, is at most 16 bytes: the graph keeps it in the adjacency row and reads it on every
  traversal, so `FIXED32`, `FIXED64` and wider structs are refused and belong in ordinary
  properties. A node `INLINE` property is at most 8 bytes.
- Writing an inline property fails before any write when the value is missing, duplicated, `NULL`,
  out of range or non-finite. `REMOVE e.prop` on an inline property is rejected, because an inline
  slot has no absent state.
- Redeclaring a label's inline slot is idempotent only for the identical declaration; anything else
  is a conflict.
- An inline scalar or struct leaf can carry an edge property index; a leaf is indexed under its
  dotted name (`stats.score`) ([ADR 0073](../adr/0073-vertex-nested-property-indexes-share-dotted-path-domain.md)).
- `COST BY` takes exactly `e.<inline property>` (or a struct field) over one concrete edge label.

`GLEAPH.VECTOR.L2_SQUARED(e, $q) <= t`, `GLEAPH.VECTOR.COSINE_DISTANCE(e, $q) <= t` and
`GLEAPH.VECTOR.DOT(e, $q) >= t` score an edge's inline bytes as a vector. They are accepted only where
the planner can fuse them into a fixed-label expansion; they are not vertex embedding search.

## Edge insertion order

```gql
CREATE GRAPH TYPE Social {
  DIRECTED EDGE FeedMembership LABEL IN_PUBLIC_FEED ORDER BY INSERTION
    CONNECTING (User) -> (Post)
}

MATCH (u)-[e:IN_PUBLIC_FEED]->(p)
RETURN p
ORDER BY INSERTION(e) DESC
```

`ORDER BY INSERTION` in a graph type lets one edge label keep insertion order
([ADR 0052](../adr/0052-per-label-adjacency-order-and-tombstone-reuse.md)). `ORDER BY INSERTION(e)`
asks for that order; it is not a stored property. It requires one fixed label declared that way, and
is rejected for unordered labels, ambiguous label expressions, or an edge binding a subplan
overwrote, rather than returning physical slot order. Ordering by time stays ordinary property
ordering (`ORDER BY e.created_at DESC`).

## Changing a graph type

```gql
ALTER GRAPH TYPE Social
  ALTER NODE TYPE User ADD PROPERTY bio STRING,
  ALTER NODE TYPE User ALTER PROPERTY name SET NOT NULL,
  ADD NODE Group LABEL Group { title STRING },
  DROP EDGE TYPE Blocks
```

A graph type changes one difference at a time, and every graph bound to it sees the change
([ADR 0146](../adr/0146-graph-types-change-in-place.md)). `ALTER GRAPH <name> …` takes the same
changes for the type a graph has of its own, which SQL `CREATE/ALTER/DROP TABLE` also changes. A type is named by its type name or
alias, or else by its only label, which names every edge type that carries it. Making a property
`NOT NULL` or adding an `INLINE` property needs labels with no live elements. Dropping a property
or a type drops only the declaration: stored values stay and read as undeclared properties. Node
properties cannot be `INLINE` yet.

## Vector search

### Index DDL

```gql
CREATE VECTOR INDEX document_embedding IF NOT EXISTS
FOR (d:Document)
ON d.embedding
OPTIONS { indexConfig: { dimensions: 768, similarity_function: "cosine", encoding: "f32", algorithm: "ivf_flat" } }

DROP VECTOR INDEX document_embedding IF EXISTS
```

`ON d.embedding` names a Router-owned embedding field, not a Graph property: embedding bytes live in
the Vector canister ([ADR 0064](../adr/0064-vector-canister-redesign-ownership-layout-fencing-ingest.md),
[ADR 0065](../adr/0065-create-vector-index-ddl.md)). One index covers exactly one vertex label.
`OPTIONS` may be flat or nested under `indexConfig`; `metric` is an alias of `similarity_function`
(giving both is an error), and keys are unprefixed. `ivf_flat` is the only algorithm.

`model: 'bekko-embedding-v1-a8m'` records the embedding model the index's vectors come from; then
`dimensions` may be omitted and, if given, must equal the model's. Such an index is searched with
text: a string `FOR` is embedded with that model by the inference canister
([ADR 0149](../adr/0148-query-embedding-in-the-inference-canister.md)). Without `model`, `FOR` must be
a vector.

Dropping an index whose canister has unresolved ingestion fails with a conflict. A drop that fails
part-way leaves the index dropping; repeating the statement resumes it, and until then creating a
vector index on that graph is a conflict. After a drop, `SEARCH` on the name fails; it never falls
back to a scan.

### `SEARCH`

```gql
MATCH (a:Author)-[:WROTE]->(d:Document)
  SEARCH d IN (
    VECTOR INDEX document_embedding
    FOR $query
    WHERE d.category = $category
    LIMIT 10
  ) SCORE AS similarity
RETURN a, d, similarity
ORDER BY similarity DESC
```

- The searched variable is a vertex bound by the enclosing `MATCH`, either by the scan right before
  `SEARCH` or earlier in the pattern. There is one top-level `SEARCH` per query and no mutation
  after it. `FOR` and `LIMIT` are literals or parameters, the same for every row.
- `SCORE AS` (higher is better) or `DISTANCE AS` (lower is better) binds the result. An index exposes
  only the shape its metric defines honestly: a cosine index gives a score, an L2-squared index only
  a distance. There is no implicit `score` or `distance` binding.
- `FOR` is a little-endian f32 vector (bytes), or a string when the index names a `model`. A string
  is at most 2 KiB and 128 tokens; it is embedded once per query, with no prefix.
- `FOR` may take the anchor from a stored embedding instead of a client vector: `$anchor.embedding`
  for an element-id parameter, or `anchor.embedding` for one anchor bound by a preceding `MATCH`. The
  anchor is read under the caller's authorization and fetched from the Vector canister, so it cannot
  drift from the index's embedding space ([ADR 0121](../adr/0121-anchor-embedding-vector-search.md)).
  A missing or deleted anchor fails.
- A vertex may hold several passage vectors in the index (a long document embedded as passages);
  it ranks by its nearest passage and appears once
  ([ADR 0152](../adr/0152-a-vertex-holds-several-passage-vectors.md)).
- `WHERE` inside `SEARCH` filters before ranking: the result is the exact top-k among vertices that
  match, never a post-filter of the unfiltered top-k. It accepts equalities and one-sided or
  two-sided ranges on the searched vertex's own properties, against literals or parameters, combined
  by `AND` across distinct properties or by `OR` of simple comparisons. Every property needs an
  active property index for the searched label. The candidate set is bounded; a larger one is an
  error, not a truncation. Any other predicate is rejected rather than becoming a post-filter.
- Results are also filtered by the caller's grants
  ([ADR 0078](../adr/0078-authz-aware-vector-search.md)).

### Hybrid `SEARCH`

```gql
MATCH (d:Document)
  SEARCH d IN (
    VECTOR INDEX document_embedding FOR $vec,
    TEXT INDEX document_body FOR $query WEIGHT 0.5
    WHERE d.category = $category
    LIMIT 10
  ) SCORE AS score
RETURN d, score
ORDER BY score DESC
```

A `TEXT INDEX` after the vector index makes the search hybrid: both indexes rank the searched
vertices and the two rankings are fused
([ADR 0153](../adr/0153-hybrid-search-fuses-normalized-scores-by-default.md)).

- By default (`FUSE BY SCORE`), each index's scores over its window are min-max normalized to
  `[0, 1]` (a vector hit by its distance, so the metric does not matter) and `score` is
  `0.7 × vector + 0.3 × text`; a document missing from one list earns 0 there. Ties rank by
  element key. A hybrid search binds `SCORE AS`, never `DISTANCE AS`.
- `FUSE BY RANK` after the text index's `FOR` (and `WEIGHT`) fuses positions instead, by
  reciprocal rank fusion: a document at rank `r` earns `1 / (60 + r)` from each list.
- `WEIGHT w` after either index's `FOR` replaces that list's default weight: 0.7 for the vector
  and 0.3 for the text index under `FUSE BY SCORE`, 1 for each under `FUSE BY RANK`
  (`VECTOR INDEX e FOR $vec, TEXT INDEX t FOR $q WEIGHT 0.5`). A weight is a positive number,
  literal or parameter; a vector `WEIGHT` needs a `TEXT INDEX`.
- Each index ranks its best `max(LIMIT, 20)` documents, so a document that one index ranks just
  outside the limit still fuses; graph filters after `SEARCH` double that window like a vector
  search does, up to 4096.
- The text query is a literal or parameter string read as in `text_score`, quoted phrases
  included. The text index must be ready and cover the label the vector index covers.
- `WHERE` inside `SEARCH` keeps its meaning: both indexes rank only the filtered candidates.
- Like `text_score`, a graph with more than one live shard is not supported yet.

## Full-text search

```gql
CREATE TEXT INDEX docs FOR (d:Document) ON (d.body) ANALYZER japanese

MATCH (d:Document)
WHERE text_score(d.body, $query) > 0.5
RETURN d, text_score(d.body, $query) AS score
ORDER BY text_score(d.body, $query) DESC
LIMIT 10
```

`text_score(prop, query)` is an ordinary function call to the parser and planner; the Router gives it
meaning ([ADR 0077](../adr/0077-text-index-engine.md)). Full-text relevance uses this function;
`SEARCH` names a `TEXT INDEX` only to fuse it with a vector index (hybrid `SEARCH` above).

- It resolves only against a ready text index on that label and property; otherwise the function is
  unknown. There is no sequential-scan fallback, and the graph executor never evaluates it.
- Leading forms: top-k (`ORDER BY ... DESC LIMIT k`, with an optional literal `OFFSET`), threshold
  (`WHERE text_score(...) > t`), and both on the same call fused into one scan. Filters on the
  scored vertex (`WHERE d.lang = 'ja'`) keep the best `k` filtered documents: the text index is
  asked for more hits until they fill the window, up to its per-call cap
  ([ADR 0141](../adr/0141-filtered-text-score-top-k.md)). A result short of the window with hits
  left beyond the cap is marked truncated.
- After a graph prefix (`MATCH (u)-[:MEMBER_OF]->(p)-[:HAS_DOCUMENT]->(d) RETURN text_score(d.body,
  $q) AS s ORDER BY s DESC LIMIT 20`), only the prefix's candidates are scored, and the result is
  exact. A prefix over the candidate cap fails, unless it only filters the scored vertex (an
  indexed `WHERE d.year > 2000`), which then ranks like a leading form.
- Ties rank by `(score DESC, element key ASC)`. Over an `OPTIONAL MATCH` prefix, unmatched rows get a
  `NULL` score and sort last even under `DESC`, which deliberately differs from the GQL default; an
  explicit `DESC NULLS FIRST` is rejected.
- A graph with more than one live shard is not supported yet; the query fails rather than returning
  partial results.

`text_phrase_score(prop, query)` is the same function for a phrase: a document matches only when it
holds the query's words next to each other and in order. It takes the same arguments and runs in
every form above.

```gql
CREATE TEXT INDEX doc_body FOR (d:Document) ON (d.body) WITH POSITIONS

MATCH (d:Document)
RETURN d, text_phrase_score(d.body, $phrase) AS score
ORDER BY text_phrase_score(d.body, $phrase) DESC
LIMIT 20
```

- A phrase needs positions, which an index keeps only when it is created `WITH POSITIONS` (fixed at
  creation, like the analyzer; the default keeps none). Over an index without them the query fails
  before any text call, naming `WITH POSITIONS`; it is never answered as a term query.
- A threshold, an ordering and a projected score fuse only when they call the same function: a
  `text_score` half and a `text_phrase_score` half over the same property and query fail rather than
  mix.
- The phrase is the query's surface units: words (not stems or lemmas) and CJK bigrams. A one-unit
  phrase matches like `text_score`. Scores are BM25 over the phrase's terms, so a phrase score and a
  term score compare only as numbers.
- Inside `text_phrase_score` the whole query is the phrase, so quotes are punctuation.

Inside a `text_score` query string, an ASCII double-quoted run is a phrase
(`text_score(d.body, '"quick brown" fox')`):

- With a quoted run, a document matches only if it holds every phrase; the words outside the quotes
  filter nothing and add to the score of documents that hold them. Without one, the query is
  unchanged: documents holding any of its words.
- The score is BM25 over the phrases' surface units and the other words' analyzed terms, each
  distinct term once.
- An unclosed quote, or quotes around text that analyzes to nothing, is punctuation, so text typed
  into a search box never fails to parse.
- A quoted phrase also needs `WITH POSITIONS`; without it the query fails in the text canister.
- Only the text canister parses quotes; the planner and the Router pass the string through, so every
  `text_score` form accepts them.

Outside the quotes, a trailing `*` or `~` changes what a word asks for
(`text_score(d.body, 'graph databse~ quer*')`):

- `word*` matches every word that starts with `word`; `word~` matches the words nearest to `word`
  within a few typos (insertions, deletions, substitutions, adjacent swaps): none up to 2
  characters, 1 up to 5, 2 beyond. `word~0`, `word~1` and `word~2` set the number; a larger number
  means 2. A word the index holds matches only itself.
- The expanded words are alternatives for one word: their scores share that word's weight, so a
  prefix that matches many words does not outweigh the rest of the query.
- A word with an operator is analyzed alone and the operator applies to the last word it analyzes
  to. In a CJK, Hangul or Thai run, `*` matches the units starting with the run's last character
  and `~` adds nothing.
- `*` or `~` with nothing before it, inside a word, or followed by anything but digits is
  punctuation. Inside quotes, and in `text_phrase_score`, both are punctuation.

`text_snippet(prop, query [, length])` and `text_highlights(prop, query)` show where a query
matched in the rows a query returns:

```gql
MATCH (d:Document)
RETURN d.title, text_snippet(d.body, $q) AS snippet
ORDER BY text_score(d.body, $q) DESC
LIMIT 10
```

- `text_snippet` gives a record `{text, highlights}`: the window of the value, at most `length`
  characters (160 by default, 1000 at most), that best covers the query's rarer words, with `…`
  where it cuts the value, and the matches in it as `[start, end]` pairs. `text_highlights` gives
  every match in the value as such pairs. Offsets count Unicode code points, so a client can cut a
  string with them in any language. A value that is not text gives `NULL`.
- The query reads as in `text_score`, quoted phrases and `*` / `~` words included. A match is any
  unit the index would have made that the query asks for (a word, its stem or lemma, or a CJK
  bigram), mapped back to the characters it came from in the original value (before NFKC and
  lowercasing). A `*` or `~` word marks every unit it reaches, not only the few nearest the search
  scored.
- The index stores no offsets. The value is analyzed again, only for the returned rows, in the text
  index's canister, which holds the analyzer and dictionary; the Router projects the property and
  sends the final rows' values there. Each value is read up to its first 64 KiB.
- The call must be a whole column of the final `RETURN`, with an alias. A text index on the
  variable's label and property must be ready; a single-graph query only, like `text_score`.

`ANALYZER` fixes tokenization when the index is created, and changing it needs a new index:
`multilingual` (the default; script-dispatched), `unicode_bigram`, `japanese`, `korean`. An unknown
name fails before anything is written. `WITH DICTIONARY` names the dictionary an analyzer loads:
`japanese`, `korean`, `thai` or `chinese` (`thai` and `chinese` with `multilingual` only). The dictionary-backed analyzers hold their backfill until the
dictionary is uploaded, reporting retryable progress rather than skipping.

Property equality and range lookups stay ordinary `MATCH` and `WHERE`, not `SEARCH`.

## Authorization statements

```gql
GRANT <privilege> ON GRAPH <graph> <selector> [ <condition> ] TO <subject>
REVOKE <privilege> ON GRAPH <graph> <selector> [ <condition> ] FROM <subject>
GRANT EXECUTE ON PREPARED QUERY <name> TO <subject>
REVOKE EXECUTE ON PREPARED QUERY <name> FROM <subject>
EXPLAIN AUTHORIZATION FOR PREPARED QUERY <name> [ BY PRINCIPAL '<principal>' ]

<privilege> ::= MATCH | TRAVERSE [ OUTGOING | INCOMING ] | READ [ { prop, ... } ]
              | CREATE | UPDATE | DELETE
<selector>  ::= ( NODES | VERTICES ) label | EDGES label
<condition> ::= FOR ( v : label ) WHERE v.prop <op> ( literal | MSG_CALLER() ) [ AND ... ]
                [ AND EXISTS { <1-2 hop chain from v> } ]
<subject>   ::= PRINCIPAL '<text>' | PUBLIC
```

The semantics are in [rbac-and-prepared.md](../security/rbac-and-prepared.md) and ADRs
[0074](../adr/0074-data-plane-authorization-core.md), [0075](../adr/0075-conditional-policies-constant-pushdown.md),
[0082](../adr/0082-rebac-bounded-exists-traversal.md) and
[0084](../adr/0084-explain-authorization-diagnosis.md). Syntax rules a user meets:

- `NODES` and `VERTICES` are synonyms; the formatter writes `NODES`.
- A property list is valid only with `READ` on a vertex selector.
- An edge privilege with no direction on a directed label grants both directions. A direction on an
  undirected label, or on one whose directedness the schema does not declare, is rejected.
- A condition is `AND` only: `OR`, `NOT`, arithmetic and property-to-property comparisons are
  rejected. An `EXISTS` chain has one or two hops, each with one concrete edge label and one labeled
  destination; only its last vertex may carry a `WHERE`.
- Conditions apply to vertex labels under `MATCH` and `READ`.
- Labels and properties are checked against the graph's catalog at grant time. Re-granting the same
  privilege to the same subject replaces its condition. A revoke names the exact row, and a revoke
  that matches nothing removes nothing and says so.
- These statements, and `EXPLAIN AUTHORIZATION`, stand alone and cannot be mixed with other
  statements in one request.
