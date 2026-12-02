# Gleaph GQL extension syntax

Last updated: 2026-09-07 (plan 0339 docs-sync)
Anchor timestamp: 2026-08-23 12:26:48 UTC +0000

## Status

**Dialect contract with a canonical Rust manifest and implemented pieces. ADR 0034 Slice 6 leading labeled `SEARCH ... WHERE` equality filter through Slice 19 bounded heterogeneous equality/range `OR` disjunctions are implemented; **Slice 20 scalar `INLINE` edge-property schema registration inside `CREATE GRAPH TYPE` edge definitions, Slice 21 ordinary read access (`e.property`, `WHERE e.property`, `ORDER BY e.property`), Slice 22 ordinary mutation packing (`INSERT ... {distance: 7}`, `SET e.distance = 9`), Slice 23 ordinary `COST BY e.distance` shortest-path cost of scalar values into the inline property bytes, Slice 24 fixed-size inline struct schema registration inside `CREATE GRAPH TYPE` edge definitions, Slice 25 ordinary read access, nested fixed-size record paths, struct mutation, and field-level `COST BY`, and Slice 26 inline struct leaf-property indexes are implemented**; the narrow `CREATE VECTOR INDEX` vendor parser, Router targetless registration, and logical-index-name resolution for GQL/direct vector search are implemented; a focused PocketIC ingress E2E test passed; remote provisioning, backfill, activated ANN success, and `DROP VECTOR INDEX` remain deferred; the ADR 0074 slice 2a `GRANT`/`REVOKE` data-plane grammar (generic parsing behind the `gleaph` feature), slice 2b plan-time privilege enforcement, and the slice 3 `EXECUTE ON PREPARED QUERY` publication form with invariant-7-bounded gates are implemented.** The ISO/GQL-core `IN` predicate parses across dialects (cypher-dialect acceptance landed 2026-08-24) and non-negated scannable `IN` lists anchor index scans as unions of point probes — see [plan-format.md](plan-format.md) § `ScanValue` bounds; the ADR 0075 conditional policy selector surface (`FOR … WHERE …`, AND-only DSL with `MSG_CALLER()`) is implemented per the section below, extended by the ADR 0082 bounded `EXISTS` traversal clause inside conditional policies.** This document
is the steady-state public syntax contract for Gleaph-specific GQL extensions.

- [layers.md](layers.md), which defines crate and execution boundaries.
- [ADR 0034](../adr/0034-gleaph-gql-extension-syntax.md), which accepts a dedicated dialect contract.
- [vector-index.md](../index/vector-index.md), which defines the vector-index storage and canister
  architecture.

Implementation status in this document is explicit per feature. Planned syntax is not implemented
runtime behavior until marked implemented.

## Goals

1. Keep graph queries readable and close to ordinary GQL.
2. Avoid exposing low-level execution concepts as query-time functions.
3. Treat vector search as a first-class search operation, not as a public procedure call.
4. Treat edge-local fast values as ordinary property access with an inline storage modifier.
5. Keep operational and maintenance procedures under the `GLEAPH.*` namespace.
6. Keep `gleaph-gql` and `gleaph-gql-planner` general-purpose: Gleaph/IC-specific backend meaning
   belongs in Router/Graph integration layers.

## Rust manifest

The canonical Rust registry for Gleaph GQL extension names lives in `gleaph-graph-kernel::gql_dialect`.
It records canonical names, syntax classes, implementation status, owners, and documentation anchors.
It is a registry and recognizer layer, not an execution dispatcher. Router, Graph, planner
integration, `gleaph-gql-ic`, and `gleaph-graph-vector-index` continue to own their respective
semantics.

## Syntax classes

| Class                         | Public shape                                                              | Status                                                                                                                                                                                                                                                                                               | Owner of meaning                                                                            |
| ----------------------------- | ------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------- |
| IC value type                 | `IC.PRINCIPAL`                                                            | Implemented                                                                                                                                                                                                                                                                                          | `gleaph-gql-ic-wire` value extension (re-exported by `gleaph-gql-ic`)                     |
| IC runtime function           | `MSG_CALLER()`                                                            | Implemented                                                                                                                                                                                                                                                                                          | Graph execution context                                                                     |
| Edge inline property             | `e.distance`, `e.stats.score` with `INLINE` schema modifier               | **Scalar/struct `INLINE` schema registration inside `CREATE GRAPH TYPE` edge definitions, nested read access, mutation packing, shortest-path `COST BY e.property`/`COST BY e.stats.field`, and scalar/struct-leaf inline property indexes implemented** | Router schema/catalog + Graph edge inline property execution                                        |
| Shortest-path cost            | `COST BY e.distance`                                                      | **Implemented** for the bounded direct-property shape: one concrete edge label, one declared edge variable, and exactly `e.<inline-property>`; compound expressions and label-expression costs remain planned | Graph query planner/executor                                                                |
| Legacy edge weight function   | `GLEAPH.WEIGHT(e)`                                                        | Removed (ADR 0051 Phase B); use ordinary `e.<inline-property>` access and `COST BY e.<inline-property>`                                                                                                                                                                                        | Graph query executor                                                                        |
| Edge insertion-order capability | Graph Type `ORDER BY INSERTION`; query `ORDER BY INSERTION(e)`          | Implemented (ADR 0052 Slices 1+2): Graph Type declaration resolves per label in the Router; `GLEAPH.SEQUENCE(e)` is removed; the query executes only for a single fixed label whose resolved policy is `Insertion` (fail-closed otherwise)                                                                                                                  | Router schema resolution + Graph edge storage/execution                              |
| Edge-inline-property vector predicate | `GLEAPH.VECTOR.L2_SQUARED(e, $q) <= threshold`                            | Implemented compatibility surface                                                                                                                                                                                                                                                                    | Planner fusion + Graph edge inline property executor                                                |
| SQL-compat string predicates  | `x LIKE pattern [ESCAPE char]` / `x ILIKE pattern [ESCAPE char]` (`[NOT]` forms) | **Implemented:** SQL wildcard semantics over Unicode scalars (`%` any run, `_` one scalar, escape character escapes the next pattern scalar, omitted `ESCAPE` clause selects the default backslash, explicit `ESCAPE` replaces it so `\\` becomes ordinary). `LIKE` is case-sensitive; `ILIKE` folds both operands (and the escape scalar) with Unicode lowercase first. The escape must be a single character: empty/multi-scalar literal escapes warn at type check (strict mode → `TypeError`) and always fail closed per-row at execution (`NULL` escape → UNKNOWN; non-`Text` values — including bad `$param` escapes — → error; fold-collapse under `ILIKE` → error). `ESCAPE` is LIKE/ILIKE-only (`CONTAINS ... ESCAPE` fails at parse). Neither keyword exists in GQL core (which has `STARTS WITH`/`ENDS WITH`/`CONTAINS` only) — this is a SQL-compat dialect extension behind the `cypher` feature. Fusion: non-negated vertex `x LIKE <Text literal> [ESCAPE <single-char Text literal>]` with a non-empty escape-resolved literal prefix fuses into the existing `TextPrefix` anchor (full pattern stays residual for rechecking); `ILIKE`, `$param` LIKE, `$param`/bad-literal escapes, NOT LIKE, and leading-wildcard/empty-prefix LIKE stay residual-only (`STARTS WITH` keeps its own prefix-index path); non-negated edge `e.prop LIKE <Text literal> [ESCAPE <literal>]` with a non-empty escape-resolved prefix fuses into `EdgeIndexScan { TextPrefix }` symmetrically with the vertex path (full pattern stays residual; ambiguous edge labels and unindexed properties stay residual-only; vertex/edge coexistence is exclusive to the leading-edge slot). GQL text has no `\%` string escape; prefer `ESCAPE '#'` for literal matching (`LIKE 'a#%b%' ESCAPE '#'` matches literal `a%b…`) — the legacy backslash spelling (`LIKE 'a\\%b%'` in query text) still works under the default escape. Migration note: `ILIKE` previously matched whole-string equality with literal `%`/`_`; those patterns are wildcards now, use `\%`/`\_` (spelled `\\%`/`\\_` in GQL text) or `ESCAPE` for literals | Parser + Graph string-predicate executor |
| Vector index DDL             | `CREATE VECTOR INDEX name FOR (v:Label) ON v.embedding OPTIONS { ... }` / `DROP VECTOR INDEX name [IF EXISTS]` | **Partially Implemented:** vendor parser, Router targetless registration, logical-index-name resolution for GQL/direct vector search, and `DROP VECTOR INDEX` (a targeted definition is retired on the graph's shared vector canister) are implemented; focused PocketIC ingress E2E passed; remote provisioning, backfill, and activated ANN success remain deferred | Router vendor DDL + vector-index catalog                                                     |
| Vertex vector search          | `MATCH ... SEARCH d IN (VECTOR INDEX ... FOR ... LIMIT ...) SCORE AS ...` | Implemented for one top-level `SEARCH`: leading `DISTANCE AS` / `SCORE AS` on exact-scan cosine, leading `SEARCH ... WHERE` with one to sixteen `AND`-connected same-binding equality predicates on distinct properties backed by active vertex property indexes, one or two same-binding range predicates on the same property (one lower `>`/`>=` and one upper `<`/`<=`, intersected into one encoded interval), one to sixteen equality predicates plus one one- or two-sided range predicate on a distinct property, two to sixteen `OR`-connected same-binding same-property equality predicates backed by one active vertex property index (union of `lookup_equal_page` streams with global deduplication and the 4096 candidate bound), two to sixteen `OR`-connected same-binding cross-property pure equality predicates backed by active vertex property indexes (one `lookup_equal_page` stream per distinct `(property_id, encoded_value)` source, with the same union, deduplication, label filtering, and candidate bound), two to sixteen `OR`-connected same-binding same-property range predicates (one one-sided range per arm, union of `lookup_range_page` streams with interval merge within the property, global deduplication, and the 4096 candidate bound), two to sixteen `OR`-connected same-binding cross-property range predicates (one one-sided range per arm, per-property interval merge, union of `lookup_range_page` streams across distinct property ids, global deduplication, and the 4096 candidate bound), two to sixteen `OR`-connected same-binding heterogeneous equality/range predicates (each leaf independently equality or one-sided range, per-property range interval merge, union of `lookup_equal_page` and `lookup_range_page` streams with global deduplication and the 4096 candidate bound), and non-leading `SEARCH` inner-joined on a bound vertex with the same filtered shapes; a parameter or single-prefix bound anchor source `FOR ...embedding` resolves the anchor through the Vector canister (ADR 0121); `SCORE AS` rejected for distance-only metrics; `WHERE` is fail-closed and index-owned; edge subjects, nested/multiple search, correlated `FOR`/`LIMIT`, boolean/collection/path range predicates, mixed OR/AND remain planned, and seventeen-or-more disjunctive arms are rejected fail-closed | Router vector-index catalog + vector canister + Graph seed hydration / resolved-search join |
| Operational procedures        | `CALL GLEAPH.FINALIZE_*`, `CALL GLEAPH.DRAIN_DEFERRED_MAINTENANCE()`      | Implemented                                                                                                                                                                                                                                                                                          | Graph mutation executor / Router orchestration                                              |
| Data-plane authorization      | `GRANT <privilege> ON GRAPH <graph> <selector> TO <subject>`; `GRANT EXECUTE ON PREPARED QUERY <name> TO <subject>`; `REVOKE ... FROM <subject>` (ADR 0074 §5) | **Implemented (ADR 0074 slices 2a–3):** parsing, owner/caps-gated Router execution with catalog/schema validation, grant introspection with the implicit-root marker, revoke, invariant-7-bounded publication, and plan-time enforcement of granted privileges against queries are all implemented | Router control path (`gql_grants`) + `gleaph-auth` grant storage                                     |
| Authorization diagnosis       | `EXPLAIN AUTHORIZATION FOR PREPARED QUERY <name> [BY PRINCIPAL '<principal>']` (ADR 0084 §1) | **Implemented:** statement parses behind the `gleaph` feature gate, round-trips the formatter, classifies as a pure diagnostic read (zero modification flags), and renders the requirement-set × coverage join on the Router with visibility-only authority and per-mode redaction — see [rbac-and-prepared.md](../security/rbac-and-prepared.md) § EXPLAIN AUTHORIZATION | Router report mode (`authz`) + `gleaph-auth` evaluation seams                                        |

## Namespace policy

Daily query syntax should avoid `GLEAPH.*` when the concept is part of the Gleaph GQL dialect:

- Use `SEARCH` for vector retrieval.
- Use ordinary property access for inline edge values.
- Use `COST BY e.distance` for shortest-path cost.
- Use `MSG_CALLER()` for caller context.
- Use `IC.PRINCIPAL` for principal values.

Reserve `GLEAPH.*` for operational procedures and compatibility surfaces:

```gql
CALL GLEAPH.FINALIZE_BULK_INGEST(...)
CALL GLEAPH.FINALIZE_FORWARD_EDGE_SPAN(...)
CALL GLEAPH.DRAIN_DEFERRED_MAINTENANCE()
```

Compatibility surfaces also include existing query-time helpers whose current semantics are
intentionally Gleaph-specific. `GLEAPH.COST` and `GLEAPH.VECTOR.*` remain compatibility surfaces;
`GLEAPH.SEQUENCE(e)` has been removed by ADR 0052 Slice 2 and is no longer parsed or executed,
because backward-compatible parsing is not required. The legacy `GLEAPH.WEIGHT(e)` surface has
been removed (ADR 0051 Phase B).

## IC extensions

### `IC.PRINCIPAL`

**Status:** Implemented.

`IC.PRINCIPAL` is a GQL extension value type for Internet Computer principals. It is encoded and
decoded by `gleaph-gql-ic-wire` (single-sourced) and re-exported by `gleaph-gql-ic`; `gleaph-gql`
remains free of IC dependencies.

Use it for parameters and property values that must carry a principal:

```gql
MATCH (a:Account)
WHERE a.owner = $caller
RETURN a
```

The parameter value may be an `IC.PRINCIPAL` extension value.

### `MSG_CALLER()`

**Status:** Implemented.

`MSG_CALLER()` evaluates to the principal that called the Router. It is unqualified and takes no
arguments:

```gql
MATCH (a:Account)
WHERE a.owner = MSG_CALLER()
RETURN a
```

The graph shard evaluates it at execution time. A shard's own message caller is always the Router,
so the Router sends the caller beside the plan in `ExecutePlanArgs::caller`
(`crates/graph-kernel/src/plan_exec.rs`), and the shard puts it into the execution context. The plan
blob does not contain the caller, so one decoded plan serves every caller. Conditional policies
resolve `MSG_CALLER()` separately, at the Router ([ADR 0075] §5).

This function is an execution-context extension, not portable GQL core. Host tests without caller
context must provide one or receive a runtime-function error.

## Edge inline properties

### Target syntax

**Status:** Implemented. Scalar and fixed-size struct `INLINE` schema registration, nested fixed-size
record read reconstruction, ordinary read access, mutation packing, and `COST BY e.<inline-property>`
(including struct fields) are implemented. The legacy
`GLEAPH.WEIGHT(e)` surface has been removed (ADR 0051 Phase B).

`INLINE` is a storage/layout modifier for one edge-label property. It is not a logical type. The
logical query surface is ordinary property access:

```gql
CREATE GRAPH TYPE RoadGraph {
  NODE City AS city,
  DIRECTED EDGE Road LABEL ROAD {
    distance FLOAT32 INLINE
  } CONNECTING (city -> city)
}

MATCH (a)-[e:ROAD]->(b)
RETURN b, e.distance
ORDER BY e.distance ASC
```

### One inline slot per edge label

Each edge label may define at most one `INLINE` field. The inline slot may be a scalar or a fixed-size
struct.

Allowed:

```gql
CREATE GRAPH TYPE LikedGraph {
  NODE User AS user,
  DIRECTED EDGE Liked LABEL LIKED {
    score FLOAT32 INLINE
  } CONNECTING (user -> user)
}
```

Allowed:

```gql
CREATE GRAPH TYPE AffinityGraph {
  NODE User AS user,
  DIRECTED EDGE Affinity LABEL AFFINITY {
    stats {
      score FLOAT32,
      confidence FLOAT32,
      updated_at UINT64
    } INLINE
  } CONNECTING (user -> user)
}
```

Not allowed:

```gql
CREATE GRAPH TYPE InvalidGraph {
  NODE User AS user,
  DIRECTED EDGE Liked LABEL LIKED {
    score FLOAT32 INLINE,
    confidence FLOAT32 INLINE
  } CONNECTING (user -> user)
}
```

Use a fixed-size struct instead:

```gql
CREATE GRAPH TYPE LikedGraph {
  NODE User AS user,
  DIRECTED EDGE Liked LABEL LIKED {
    stats {
      score FLOAT32,
      confidence FLOAT32
    } INLINE
  } CONNECTING (user -> user)
}
```

Inline structs are restricted to fixed-size fields. Variable-length strings, blobs, arrays, and
embeddings are not inline by default.

### Scalar schema registration (Slice 20)

**Status:** Implemented.

The Router now accepts scalar `INLINE` schema declarations inside `CREATE GRAPH TYPE` edge definitions:

```gql
CREATE GRAPH TYPE RoadGraph {
  NODE City AS city,
  DIRECTED EDGE Road LABEL ROAD {
    distance FLOAT32 INLINE
  } CONNECTING (city -> city)
}
```

For each edge label, exactly one inline slot is allowed; in Slice 20 it is a scalar. The Router owns the canonical schema
record `(graph_id, edge_label_id) → { property_id, scalar_type, derived EdgeInlinePropertyProfile }` in the
existing `ROUTER_EDGE_INLINE_PROPERTY_PROFILES` stable region. The physical profile is derived from the scalar
type; Graph receives it on the existing `ResolvedEdgeLabel` wire and stores/executes inline property bytes
with that width and encoding.

Accepted scalar types are the fixed-width forms that map losslessly to an existing
`EdgeInlinePropertyProfile`: `UINT8`, `UINT16`, `UINT32`, `UINT64`, `INT8`, `INT16`, `INT32`, `INT64`,
`UINT128`, `INT128`, `FLOAT16`, `FLOAT32`, `FLOAT64`, `FIXED32`, and `FIXED64`. Every other type
(including fixed-size structs, strings, variable-width blobs, arrays, embeddings, and weight encodings) is
rejected fail-closed in this slice.

The Router DDL is idempotent for the exact same declaration and returns `Conflict` for any
incompatible redeclaration (different property, scalar type, or a label that already has a legacy
unnamed inline property profile installed through the admin API). Authorization follows the same
admin/manager-with-prepare-register policy as index and constraint DDL.

Slice 21 adds ordinary `e.distance` property access for scalar inline slots
(`e.property`, `WHERE e.property`, `ORDER BY e.property`). Slice 22 adds ordinary mutation packing
of scalar values into the inline property bytes (`INSERT ... {distance: 7}`, `SET e.distance = 9`,
`SET e = {distance: 9, ...}`), with fail-closed rejection of missing, duplicate, `NULL`, overflowing,
non-finite, and malformed fixed-byte values before any canonical write. This section does not add
`COST BY e.distance`, fixed-size struct inline slots, nested fixed-size records, or `INLINE` inside
generic `CREATE GRAPH TYPE` definitions. Those remain planned.

### Struct schema registration (Slice 24)

**Status:** Implemented.

The Router now accepts fixed-size inline struct declarations inside `CREATE GRAPH TYPE` edge definitions:

```gql
CREATE GRAPH TYPE AffinityGraph {
  NODE User AS user,
  DIRECTED EDGE Affinity LABEL AFFINITY {
    stats {
      score FLOAT32,
      confidence FLOAT32,
      updated_at UINT64
    } INLINE
  } CONNECTING (user -> user)
}
```

For each edge label, exactly one inline slot is allowed; it may be a scalar (Slice 20) or a
fixed-size struct (Slice 24), but not both. The Router owns the canonical schema record
`(graph_id, edge_label_id) -> { property_id, declaration-ordered logical field specs [name, scalar_type] }`
in the existing `ROUTER_EDGE_INLINE_PROPERTY_PROFILES` stable region. The physical profile sent to Graph is
`EdgeInlinePropertyProfile::opaque_bytes(total_byte_width)`; Graph receives only the existing top-level
inline property identity and the derived opaque `RawBytes` profile in this slice. Struct fields are
stored in declaration order with no padding. Bounds are enforced fail-closed: non-empty struct,
unique field names within the struct, accepted fixed-width scalar field types only, field count
limit, checked offset/width arithmetic, a conservative execution-safe total byte width limit, and an
encoded stable-record size limit.

Field specs are comma-separated; missing commas and trailing commas are rejected. The stored record
persists only the declaration-ordered logical `(field_name, scalar_type)` pairs; byte offsets, widths,
and total width are deterministically derived by the owner, so the stable record cannot hold inconsistent
derived state.

Exact replay is idempotent only when the same top-level property name, the same field names in the
same declaration order, and the same field scalar types are supplied. Any incompatible
redeclaration, any scalar/struct conflict, any legacy unnamed inline property profile, and any property-index
conflict on the same (label, property) are rejected before any catalog or schema mutation. Struct
field reads (`e.stats.score`), nested fixed-size record paths, struct mutation packing, and `COST BY`
over a struct field are accepted only on edge properties inside `CREATE GRAPH TYPE` definitions.
Scalar inline properties may be registered as edge property indexes and are maintained from the
canonical inline bytes. An index on a struct leaf uses the Router-interned dotted field property
identity (for example `stats.score`) and Graph decodes only that leaf from the canonical inline
property bytes before emitting the ordinary edge posting.

### Relationship to the removed `GLEAPH.WEIGHT`

`GLEAPH.WEIGHT(e)` was the legacy compatibility surface for fixed-width edge inline property weights.
It has been removed in ADR 0051 Phase B. The ordinary inline property access (`e.distance`) and the
edge-inline-property predicate surface (`e.distance = ...`) now share the same Router-resolved
`EdgeInlinePropertyProfile` and the same Graph inline-aware read helper. The supported dialect shape
is:

```gql
MATCH ANY SHORTEST (a)-[e:ROAD]->{1,5}(b)
COST BY e.distance
RETURN b
```

The previous implementation-era shape (`GLEAPH.COST BY GLEAPH.WEIGHT(e)`) is no longer accepted.

## Edge insertion-order capability

### Graph Type `ORDER BY INSERTION` and query `ORDER BY INSERTION(e)`

**Status:** Implemented (Slices 1+2, 2026-08-01): the Graph Type `ORDER BY INSERTION` declaration
parses (gql, opaque key) and resolves to a per-label `EdgeOrderingPolicy` in the Router (ADR 0052
§1/§2/§4), and the query form `ORDER BY INSERTION(e)` executes with Graph-executor fail-closed
acceptance (single fixed label whose resolved policy is `Insertion`). `GLEAPH.SEQUENCE` is removed
(ADR 0052 §3).

`ORDER BY INSERTION` in a Graph Type declares that one edge label preserves bucket-local insertion
order. `ORDER BY INSERTION(e)` in a query requests that order for a bound edge variable. It is not
a persisted numeric property, an inline-property lookup, or a property-store lookup.

Use it when a query needs deterministic ascending or descending edge order:

```gql
CREATE GRAPH TYPE Social {
  DIRECTED EDGE FeedMembership
    LABEL IN_PUBLIC_FEED
    ORDER BY INSERTION
    CONNECTING (User) -> (Post)
}

MATCH (a)-[e:FOLLOWS]->(b)
RETURN b
ORDER BY INSERTION(e) ASC
```

Descending order is explicit:

```gql
MATCH (a)-[e:FOLLOWS]->(b)
RETURN b
ORDER BY INSERTION(e) DESC
```

The planner requires one fixed edge label whose Graph Type policy is `ORDER BY INSERTION`.
Unordered labels, ambiguous label expressions, and edge bindings overwritten by a subplan are
rejected rather than silently using physical slot order. `ASC` and `DESC` select scan direction;
the Graph Type declaration only enables the capability.

Future property ordering remains ordinary GQL property ordering, for example
`ORDER BY e.created_at DESC`. A future Graph Type storage capability may reserve
`ORDER BY PROPERTY(created_at)` without changing the query form.

## Edge-inline-property vector predicates

**Status:** Implemented compatibility surface.

`GLEAPH.VECTOR.*` is implemented as SIMD scoring over fixed-width **edge inline property** bytes, not vertex
embedding ANN search:

```gql
MATCH (a)-[e:SIMILAR_TO]->(b)
WHERE GLEAPH.VECTOR.L2_SQUARED(e, $q) <= 4.0
RETURN b
```

Supported functions:

- `GLEAPH.VECTOR.L2_SQUARED(e, query) <= threshold`
- `GLEAPH.VECTOR.COSINE_DISTANCE(e, query) <= threshold`
- `GLEAPH.VECTOR.DOT(e, query) >= threshold`

The planner accepts these only when it can fuse them into a fixed-label edge expansion predicate.
Unfused use is rejected. Do not reuse this surface for vertex embedding search.

## Embeddings and vector indexes

### Embeddings are not inline properties

**Status:** Planned schema syntax; the active storage contract is ADR 0064 and the current Router
vector catalog/search surface is partial. It is not a prerequisite for the implemented v1 `CREATE VECTOR
INDEX` contract.

Embeddings are derived model outputs, not edge inline properties and not ordinary variable-size
property-store values. Under ADR 0064, the vector canister owns indexed embedding bytes after delivery;
Router MemoryId 53 owns pending/retry payload bytes until exact marker retirement. Router owns definition
metadata and validates public value dimensions/finiteness, while Graph supplies vertex/label facts and
validates payload-independent embedding metadata without becoming a byte store.
The stamp request carries metadata and the Router-issued stamp only; Router sends embedding bytes
directly to the vector canister.

Possible later standalone schema shape:

```gql
CREATE VERTEX LABEL Document {
  title STRING,
  body STRING,
  embedding EMBEDDING<FLOAT32, 768>
}
```

Alternative spelling such as `VECTOR<FLOAT32, 768> EMBEDDING` may be considered later if it fits the
parser/type system better, but the semantic owner remains the embedding store, not the property store.

### Vector index DDL

**Status:** Partially Implemented. The v1 vendor parser, Router-owned targetless registration,
logical-index-name resolution for GQL/direct vector search, and `DROP VECTOR INDEX` (targetless
and targeted) are implemented. The parser's 30 tests,
check, clippy, format, and diff checks pass; focused PocketIC ingress test
`gql_create_vector_index_nested_options_is_idempotent_and_fail_closed` passed (1 passed, 0 failed,
6 filtered). Remote provisioning, backfill and activated ANN success remain deferred.

`DROP VECTOR INDEX <name> [IF EXISTS]`: unknown names (or names owned by another index kind) report
`NotFound` unless `IF EXISTS` suppresses. A targetless `Registered` definition is removed at once. A
targeted definition shares the graph's vector canister with the graph's other vector indexes, so
the drop retires the index on that canister ([ADR 0065](../adr/0065-create-vector-index-ddl.md)
amendment 2026-11-22): unresolved MemoryId 53 direct-ingestion intents for the target reject with
`Conflict` before any mutation; otherwise the definition becomes `Dropping`, the Vector canister
purges the index, and the row is removed. A failed purge leaves the definition `Dropping`, and the
same statement resumes it; until then `CREATE VECTOR INDEX` on that graph reports `Conflict`. The
canister is not deleted, even for the graph's last vector index. Post-DROP, SEARCH resolves the
logical name to unknown-index fail-closed with no scan fallback.

Target shape:

```gql
CREATE VECTOR INDEX document_embedding IF NOT EXISTS
FOR (d:Document)
ON d.embedding
OPTIONS {
  indexConfig: {
    dimensions: 768,
    similarity_function: "cosine",
    encoding: "f32",
    algorithm: "ivf_flat"
  }
}
```

The public DDL names a logical vector index and a distinct Router-owned typed embedding field. In the
first slice, the Router definition owns that embedding field plus immutable `dimensions` and
`encoding` type/shape metadata; no standalone embedding-schema catalog is required. `ON d.embedding`
does not create a Graph property or Graph-side byte storage, and each definition accepts exactly one
known vertex label. The Router remains the source of truth for the definition, graph-scoped names,
activation state, policy, and target resolution. CREATE registers a targetless `Registered` definition
only; it makes no Graph or vector-canister call, does not provision remotely, and does not activate
dispatch, train storage, or backfill existing vertices. See
[ADR 0065](../adr/0065-create-vector-index-ddl.md).

The final parser subset accepts either the flat `OPTIONS { dimensions, metric|similarity_function,
encoding, algorithm }` Gleaph shorthand or the nested `OPTIONS { indexConfig: { dimensions,
metric|similarity_function, encoding, algorithm } }` form. Only unprefixed keys are accepted.
`metric` aliases `similarity_function`; specifying both is a duplicate conflict. String values accept
single or double quotes. Backticked/dotted `vector.*` keys, including `vector.dimensions` and
`vector.similarity_function`, are unsupported in this slice.

`algorithm: "ivf_flat"` is the baseline. Other algorithms such as HNSW are future options and must not
be implied by the initial syntax.

## `SEARCH` subclause

### Target vector-search syntax

**Status:** Parser and planner representation implemented. Router lowering to the existing vector search API is implemented for the narrow accepted shape: a leading `NodeScan(variable = d, label: optional)` immediately followed by `PlanOp::Search { binding = d, provider: VectorIndex, output: DISTANCE AS alias or SCORE AS alias }`, and one top-level non-leading `PlanOp::Search` after preceding graph operators have bound the vertex variable. Both shapes are vertex-only. Both leading and non-leading shapes accept `SEARCH ... WHERE` with one same-binding labeled equality predicate, one to sixteen `AND`-connected same-binding labeled equality predicates on distinct properties, one same-binding range predicate (`<`, `<=`, `>`, `>=`), exactly two same-property range predicates forming a two-sided range, one to sixteen equality predicates on distinct properties plus one one- or two-sided range predicate on a distinct property, two to sixteen `OR`-connected same-binding same-property equality predicates, two to sixteen `OR`-connected same-binding pure equality predicates where property names may repeat or differ, two to sixteen `OR`-connected same-binding same-property range predicates, two to sixteen `OR`-connected same-binding cross-property range predicates, or two to sixteen `OR`-connected same-binding heterogeneous comparison predicates where each leaf is independently an equality or a one-sided range comparison (ADR 0034 Slices 6-19); every other `WHERE` predicate is rejected. `SCORE AS` is accepted only for indexes whose metric exposes a score (currently exact-scan `Cosine`, `nlist == 1`); it is rejected for distance-only metrics such as `L2Squared`. Unsupported shapes (multiple `SEARCH`, nested `SEARCH`, edge subjects, `WHERE` filtering beyond the implemented equality, numeric-range, mixed equality-plus-range, same-property/cross-property equality-disjunction, and same-property/cross-property range-disjunction shapes, `OR` with mixed logical operators, two numeric ranges on different properties in a conjunction, correlated `FOR`/`LIMIT`, or any mutation tail) fail closed with an explicit `InvalidArgument` error.

Current runtime exposes vector search through Router Candid API `vector_search(RouterVectorSearchRequest)`.

Vector search is a first-class `MATCH` / `OPTIONAL MATCH` subclause:

```gql
MATCH (d:Document)
  SEARCH d IN (
    VECTOR INDEX document_embedding
    FOR $query
    LIMIT 100
  ) SCORE AS similarity
RETURN d, similarity
ORDER BY similarity DESC
```

This follows the graph-query shape used by modern Cypher-style vector search: the enclosing `MATCH`
introduces a node or relationship variable, and `SEARCH` constrains that binding to the vector-index
neighborhood.

### Binding rule

The `SEARCH` binding variable must be a node or relationship variable introduced by the enclosing
`MATCH` / `OPTIONAL MATCH` pattern.

Initial implementation covers two shapes.

The simplest leading shape:

```gql
MATCH (d:Document)
  SEARCH d IN (
    VECTOR INDEX document_embedding
    FOR $query
    LIMIT 100
  ) SCORE AS similarity
RETURN d, similarity
```

And one non-leading shape where the search variable is bound by preceding graph operators:

```gql
MATCH (a:Author)-[:WROTE]->(d:Document)
SEARCH d IN (
  VECTOR INDEX document_embedding
  FOR $query
  LIMIT 10
) SCORE AS similarity
RETURN a, d, similarity
ORDER BY similarity DESC
```

### Anchor vector source

**Status:** implemented for a parameter anchor and a single-prefix MATCH-bound anchor (ADR 0121).
Index-backed anchor predicates are resolved by Router seed anchors before the Graph prefix dispatch.

In addition to a client-supplied vector expression, `FOR` accepts the virtual embedding field of
an anchor parameter or a bound anchor variable:

```gql
MATCH (f:Film)
  SEARCH f IN (
    VECTOR INDEX film_embedding
    FOR $anchor.embedding
    LIMIT 8
  ) SCORE AS similarity
RETURN f.title_ja AS title, f.year AS year, similarity
ORDER BY similarity DESC
```

For the parameter form, `$anchor` is a `Value::Bytes` parameter holding the anchor's 8-byte encoded
`ELEMENT_ID`. For the bound form, a single preceding anchor scan resolves the anchor:

```gql
MATCH (anchor:Film { title_ja: $anchor })
MATCH (f:Film)
  SEARCH f IN (
    VECTOR INDEX film_embedding
    FOR anchor.embedding
    LIMIT 8
  ) SCORE AS similarity
RETURN f.title_ja, similarity
```

The Router executes the anchor prefix through the Graph under the caller's normal row
authorization, projects `ELEMENT_ID(anchor)`, and asks the Vector canister (the owner of embedding
bytes, ADR 0064) for the live row's canonical F32 bytes. The request is then searched against the
same index generation, so a client never carries an anchor vector and the anchor cannot drift from
the indexed embedding space. The bound prefix is exactly one anchor scan plus the searched binding's scan. An index-backed anchor predicate is resolved by
the Router's seed-anchor path before the Graph prefix dispatch. Direct `anchor.property`
expressions in the query's `RETURN` are resolved in the authorized prefix and injected into the
search-only tail as literals; other anchor references fail closed. Multiple anchors and additional
prefix bindings are rejected explicitly. Missing, deleted, or stale anchors fail closed, and the
bound form applies the anchor-read gate through the prefix execution.

`gleaph gql --param-bytes anchor=<base64 ELEMENT_ID>` exposes the parameter form; the movie demo's
`films-similar-to-ja` prepared query uses the bound `title_ja` form; `films-similar-to-en` uses `title_en`.

More complex patterns — multiple `SEARCH`, nested `SEARCH`, correlated `FOR`/`LIMIT`,
`OR`/`XOR`/`NOT` `SEARCH ... WHERE` except the supported two-to-eight same-property or cross-property
pure equality `OR` shape or the supported two-to-eight same-property or cross-property
range `OR` shape, `OR` with mixed logical operators inside the disjunction, two ranges on
different properties in a conjunction, text/bytes/temporal/boolean/collection/path/extension-value range predicates,
four-or-more conjuncts, other three-leaf equality/range mixtures, repeated equality properties in a
conjunction, duplicate-direction range arms, other bindings in the predicate, edge subjects, and
compound vector shapes — remain staged until the planner can reason about the interaction between
vector candidate generation, post-filtering, and traversal:

```gql
MATCH (u:User { id: $user_id })-[e:LIKED]->(d:Document)
  SEARCH d IN (
    VECTOR INDEX document_embedding
    FOR $query
    LIMIT 100
  ) SCORE AS similarity
RETURN d, similarity, e.score
```

### `SCORE AS` and `DISTANCE AS`

Similarity metrics naturally expose `SCORE AS name`, where higher is better:

```gql
MATCH (d:Document)
  SEARCH d IN (
    VECTOR INDEX document_embedding
    FOR $query
    LIMIT 100
  ) SCORE AS similarity
RETURN d, similarity
ORDER BY similarity DESC
```

Distance metrics naturally expose `DISTANCE AS name`, where lower is better:

```gql
MATCH (d:Document)
  SEARCH d IN (
    VECTOR INDEX document_embedding
    FOR $query
    LIMIT 100
  ) DISTANCE AS distance
RETURN d, distance
ORDER BY distance ASC
```

An index definition must expose only the scoring shape it can define honestly. For example, an
`L2Squared` index can expose `DISTANCE`; a cosine-similarity index can expose `SCORE`. If a future
index supports both a raw distance and a normalized score, it may expose both through explicit aliases,
but there must be no implicit `distance` or `score` binding.

### Optional in-index filtering

`SEARCH ... WHERE` is implemented for one same-binding labeled equality predicate, any number
of `AND`-connected same-binding equality predicates on **distinct** properties up to the
execution bound of 16 arms, exactly one same-binding range predicate (`<`, `<=`, `>`, `>=`),
exactly two same-property range predicates forming a two-sided range, one to sixteen equality
predicates plus one one- or two-sided range predicate on a distinct property, two to sixteen
`OR`-connected same-property equality predicates, two to sixteen `OR`-connected pure equality
predicates on **distinct** or repeated properties, two to sixteen `OR`-connected same-binding range
predicates on the same or different properties, or two to sixteen `OR`-connected same-binding heterogeneous
predicates where each leaf is independently an equality or a one-sided range comparison, on both
leading and non-leading `SEARCH`. The accepted leading shapes are:

```gql
MATCH (d:Document)
  SEARCH d IN (
    VECTOR INDEX document_embedding
    FOR $query
    WHERE d.category = $category
    LIMIT 100
  ) SCORE AS similarity
RETURN d, similarity
```

The accepted two-equality conjunction shape is:

```gql
MATCH (d:Document)
  SEARCH d IN (
    VECTOR INDEX document_embedding
    FOR $query
    WHERE d.category = $category AND d.tenant_id = $tenant
    LIMIT 100
  ) SCORE AS similarity
RETURN d, similarity
```

The accepted N-equality conjunction shape (2..=16 arms) is:

```gql
MATCH (d:Document)
  SEARCH d IN (
    VECTOR INDEX document_embedding
    FOR $query
    WHERE d.category = $category
      AND d.tenant_id = $tenant
      AND d.org_id = $org
      AND d.region_id = $region
    LIMIT 100
  ) SCORE AS similarity
RETURN d, similarity
```

The accepted range shape is:

```gql
MATCH (d:Document)
  SEARCH d IN (
    VECTOR INDEX document_embedding
    FOR $query
    WHERE d.price >= $minimum_price
    LIMIT 100
  ) SCORE AS similarity
RETURN d, similarity
```

The accepted mixed equality-plus-range shape is:

```gql
MATCH (d:Document)
  SEARCH d IN (
    VECTOR INDEX document_embedding
    FOR $query
    WHERE d.category = $category AND d.price >= $minimum_price
    LIMIT 100
  ) SCORE AS similarity
RETURN d, similarity
```

The accepted same-property range-`OR` shape is:

```gql
MATCH (d:Document)
  SEARCH d IN (
    VECTOR INDEX document_embedding
    FOR $query
    WHERE d.price < $low OR d.price >= $high
    LIMIT 100
  ) SCORE AS similarity
RETURN d, similarity
```

Either operand order is accepted for the range comparison (`d.price >= 10` and `10 <= d.price`
are equivalent). The predicate must be a single equality comparison, a single range comparison, an `AND` of one to sixteen equality comparisons
between distinct properties of the searched binding and a literal or parameter (either operand order
is accepted), an `AND` of exactly two range comparisons on the same property (one lower `>`/`>=` and one upper `<`/`<=`), an `AND` of one to sixteen equality comparisons on distinct properties together with one or two range comparisons on the same property with every equality property distinct from the range property, an `OR` of two to sixteen equality comparisons on the same property, an `OR` of two to sixteen same-binding equality comparisons where property names may repeat or differ, an `OR` of two to sixteen same-binding same-property range comparisons, an `OR` of two to sixteen same-binding cross-property range comparisons, or an `OR` of two to sixteen same-binding heterogeneous comparison predicates where each leaf is independently an equality or a single one-sided range comparison. Every disjunction arm must be either a pure equality comparison or a single one-sided range comparison; nested logical operators and two-sided range disjuncts remain unsupported. Range literals are resolved through the canonical comparison-domain bounds helper (`gleaph_gql::range_bounds`): NUMERIC (all widths), TEXT, BYTES, and TEMPORAL Date/Time/LocalTime/DateTime/LocalDateTime/ZonedDateTime/ZonedTime values are supported, while Bool, List, Record, Path, Extension, Null, and Duration values are rejected fail-closed (`ValueIndexKeyError::UnsupportedRangeDomain`). Boolean,
collection, path, record, and extension-value ranges remain planned. The property or properties must
have active vertex property indexes for the exact `(graph, label, property)` tuple; for a non-leading
search the label is proved from the statically known prefix. Otherwise the query fails explicitly. The
result is the exact vector top-k over the property-index candidate set, not a post-filter over the
unrestricted top-k. Candidate sets are bounded to `MAX_VECTOR_SEARCH_FILTER_CANDIDATES` (4096)
distinct subjects; larger sets fail explicitly. Empty candidates preserve the global aggregate dispatch
contract for both leading and non-leading search. Unsupported predicate forms — two ranges on different properties in a conjunction,
text/bytes/temporal/boolean/collection/path/extension-value ranges, compound
`OR`/`XOR`/`NOT` other than the supported same-property or cross-property pure equality `OR`, the supported same-property or cross-property range `OR`, or the supported same-binding heterogeneous equality/range `OR`, seventeen or more syntactic disjunction arms, two-sided range disjuncts, nested logical operators inside a disjunction, mixed equality/range forms outside the accepted shapes, repeated equality properties, duplicate-direction range arms, `NULL`, functions, computed
expressions, other bindings, and edge subjects — remain planned and are rejected fail-closed rather than
becoming post-filters.

The accepted non-leading shape binds the searched variable earlier in the graph pattern:

```gql
MATCH (a:Author)-[:WROTE]->(d:Document)
  SEARCH d IN (
    VECTOR INDEX document_embedding
    FOR $query
    WHERE d.category = $category
    LIMIT 100
  ) SCORE AS similarity
RETURN a, d, similarity
```

The same one-equality, two-equality `AND`, N-equality `AND` (2..=16 arms), single range, same-property two-sided-range, mixed equality-plus-range, same-property equality-`OR`, cross-property pure equality-`OR`, same-property range-`OR`, cross-property range-`OR`, and heterogeneous equality/range-`OR` shapes apply to non-leading
search.

### Internal lowering

Slice 3 lowers a leading `NodeScan(variable = d, label: optional)` followed by `PlanOp::Search`
to the existing Router/vector-index API and then dispatches the remaining graph-tail plan from
row-shaped vector-search seeds. Slice 5 lowers one top-level non-leading `PlanOp::Search` to a
Router-resolved global top-k relation that is partitioned by live shard and inner-joined against the
already-bound vertex rows in Graph execution. ADR 0034 Slice 6 and Slice 7 add a filtered path for
leading and non-leading search: the planner validates expression shape, the Router proves exact
label/property index coverage and resolves a bounded candidate allowlist from the Property Index,
and Vector Index ranks exactly over that allowlist. Slice 8 generalizes the accepted filter to one
same-binding equality or up to sixteen `AND`-connected same-binding equalities on distinct properties.
For one equality arm the Router resolves the property, proves coverage, encodes the value, and
collects candidates through paginated `lookup_equal_page`; for two to sixteen arms it collects through
the server-side paginated `lookup_intersection_page`, which canonicalises the walk arm by
`(property_id, encoded_value)` order and materialises all sieve arms per page. Slice 9 adds a
single same-binding range predicate. The Router resolves the property, proves an active
vertex property index for the exact `(graph_id, label_id, property_id)` tuple, resolves the comparison
value once, and derives a finite half-open encoded comparison-domain interval through the canonical
`gleaph_gql::range_bounds` helper. It then collects label-qualified candidates through the
paginated `lookup_range_page` path with `PostingRangeRequest::Between { low, high }`. Property Index
owns structural validation and ordered scanning over opaque encoded bytes; `gleaph-gql` owns the
comparison-domain mapping. For a non-leading filtered search the Router additionally proves
one positive simple label for the searched binding from the top-level prefix.
The Router:

1. Resolves `<name>` as a logical vector-index name and obtains its typed embedding-field metadata
   from the same Router definition.
2. Evaluates `FOR $query` and `LIMIT n` from literals or parameters; both must be row-invariant.
3. For a filtered search, proves an active vertex property index for the exact
   `(graph_id, label_id, property_id)` tuple for every equality arm and for the range property
   (for non-leading search `label_id` comes from the statically proved prefix label). Equality
   arms are encoded with `gleaph_gql::value_to_index_key_bytes`. One equality arm is collected
   through paginated `lookup_equal_page`; two to sixteen equality arms are collected through
   paginated `lookup_intersection_page`. Seventeen or more equality arms are rejected with
   `InvalidArgument`. One to sixteen equality arms combined with one range dimension are
   collected through paginated `lookup_range_intersection_page`, which walks the finite range and
   sieves each page by every equality arm server-side while preserving the range cursor. A single
   range arm is converted to a finite half-open interval by
   `gleaph_gql::range_bounds` and collected through paginated `lookup_range_page` with
   `PostingRangeRequest::Between { low, high }`. Two range arms on the same property are intersected into one finite half-open interval (`low = max(first.low, second.low)`, `high = min(first.high, second.high)`) and collected through a single paginated `lookup_range_page` stream; if the intersection is empty the candidate set is empty before any Property Index or Vector Index call. Two to sixteen same-property or cross-property equality arms inside an `OR` are collected through the Router-owned `EqualityDisjunction` path: each arm resolves one `(graph_id, label_id, property_id)` tuple, each tuple must have an active vertex property index, and the candidate set is the union of paginated `lookup_equal_page` results for every distinct `(property_id, encoded_value)` source, label-filtered per page and deduplicated globally by `(shard_id, vertex_id)`. Every path collects at most
   `MAX_VECTOR_SEARCH_FILTER_CANDIDATES` (4096) distinct candidate subjects. Two to sixteen
   same-property or cross-property range arms inside an `OR` are collected through the Router-owned
   `RangeDisjunction` path: each arm resolves one `(graph_id, label_id, property_id)` tuple, each tuple must have an active vertex property index, the arms for each property are converted to finite half-open encoded intervals via
   `gleaph_gql::range_bounds`, merged so that overlapping and touching intervals become a
   single interval **within that property id**, and the candidate set is the union of paginated `lookup_range_page` results for
   each merged interval across all involved properties, label-filtered per page and deduplicated globally by `(shard_id,
   vertex_id)`. An empty candidate set
   skips the vector canister. For a leading search the stripped plan is dispatched with an empty seed
   relation to every live shard; for a non-leading search the full plan is dispatched with an empty
   resolved-search relation to every live shard. A non-empty set is forwarded as
   `VectorSearchRequest.candidate_subjects`.
4. Calls the vector canister exactly once per query to obtain hits; `candidate_subjects = None` keeps
   the existing unrestricted search semantics.
5. Leading and non-leading search share the same derived-index staleness contract: a hit whose
   owning shard is no longer live is ignored rather than failing the query. The remaining hits form
   the global top-k relation according to the configured metric.
6. For a leading search, builds per-shard row-shaped seeds carrying the matched vertex binding and the
   `DISTANCE AS` / `SCORE AS` scalar alias; strips the `NodeScan + Search` prefix and dispatches the
   tail plan to graph shards with the row-shaped seeds.
7. For a non-leading search, converts raw hits to finite user-visible scalar values, partitions them
   by owning shard, and attaches an explicit per-shard resolved relation to the normal read dispatch;
   shards with no local hit receive an explicit empty relation, so empty hits still run any remaining
   plan (e.g., a global aggregate returns one zero row). Graph executes the operator as an inner
   join/filter (`input_rows[d] = H.subject`) that preserves row multiplicity and binds the scalar
   alias.

For this slice the accepted shape is intentionally narrow:

- vertex-only (`d` must be a vertex binding);
- one `SEARCH` per plan, at the top level (no nested or repeated search);
- leading `NodeScan + Search` or one non-leading `SEARCH` after a bound vertex;
- both leading and non-leading `SEARCH ... WHERE` are limited to vertex-only, one same-binding property
  equality predicate, one to sixteen `AND`-connected same-binding property equality predicates on
  distinct properties, exactly one same-binding range predicate (`<`, `<=`, `>`, `>=`)
  between a property of the searched binding and a literal or parameter, exactly two
  `AND`-connected same-binding range predicates on the same property (one lower `>`/`>=`
  and one upper `<`/`<=`) forming a two-sided range, one to sixteen same-binding property equality
  predicates on distinct properties together with one one- or two-sided range predicate on
  a distinct property, two to sixteen `OR`-connected same-binding same-property equality predicates,
  two to sixteen `OR`-connected same-binding pure equality predicates where property names may repeat or differ,
  two to sixteen `OR`-connected same-binding same-property range predicates, or two to sixteen `OR`-connected same-binding cross-property range predicates, and every property must have an active vertex property index for the same
  label (non-leading search obtains the label from the statically proved prefix);
- non-leading `SEARCH` requires row-invariant `FOR` and `LIMIT` (literals or parameters);
- `DISTANCE AS` accepted for all metrics;
- `SCORE AS` rejected when the metric has no natural score (e.g. `L2Squared`);
- no other `WHERE` in-index filtering (compound `OR`/`XOR`/`NOT` other than the supported
  same-property or cross-property pure equality `OR`, the supported same-property or cross-property range `OR`,
  or the supported same-binding heterogeneous equality/range `OR`, two ranges on different properties in a
  conjunction, boolean/collection/path/extension-value/Duration ranges, two-sided range disjuncts,
  nested logical operators inside a disjunction, mixed equality/range forms outside the accepted shapes,
  repeated equality properties, duplicate-direction range arms, functions, other bindings, edge subjects,
  correlated/per-row predicates);
- no correlated/per-row top-k or `FOR`/`LIMIT`;
- no mutation tail;
- hits for non-live shards are ignored consistently for both leading and non-leading search.

A raw `PlanOp::Search` that reaches the graph executor without matching Router-resolved context fails
closed with an explicit error.

This is an internal execution detail. Public GQL should not expose `CALL GLEAPH.VECTOR_SEARCH(...)` as
the primary syntax.

## Data-plane authorization statements (`GRANT` / `REVOKE`)

Status: **Implemented** for grammar, storage, introspection, plan-time enforcement
(ADR 0074 slice 2b), caller-bounded prepared-query publication (slice 3), and conditional
policy selectors with constant pushdown ([ADR 0075], Phase 2a).

### Target syntax

```gql
GRANT <privilege> ON GRAPH <graph-name> <resource-selector> [ <condition> ] TO <subject>;
REVOKE <privilege> ON GRAPH <graph-name> <resource-selector> [ <condition> ] FROM <subject>;
GRANT EXECUTE ON PREPARED QUERY <query-name> TO <subject>;    -- subject may be PUBLIC
REVOKE EXECUTE ON PREPARED QUERY <query-name> FROM <subject>;

<privilege>         ::= MATCH
                      | TRAVERSE [ OUTGOING | INCOMING ]
                      | READ [ '{' property (',' property)* '}' ]
                      | CREATE | UPDATE | DELETE
<resource-selector> ::= ( NODES | VERTICES ) label | EDGES label
<condition>         ::= FOR ( v : label ) WHERE <policy-predicate>
                      | FOR ()-[ e : label ]-() WHERE <policy-predicate>
                      | FOR ()-[ e : label ]->() WHERE <policy-predicate>
                      | FOR <-[ e : label ]-() WHERE <policy-predicate>
<policy-predicate>  ::= <comparison> ( AND <comparison> )*        -- ADR 0075 §2, AND-only
<comparison>        ::= v . property <cmp-op> <value>
<value>             ::= literal | MSG_CALLER()
<subject>           ::= PRINCIPAL '<principal-text>' | PUBLIC
```

- Both `NODES <label>` and `VERTICES <label>` are accepted; the canonical form is
  **`NODES`** (the codebase vocabulary is vertex). The formatter always emits `NODES`,
  regardless of which keyword was parsed.
- Property lists are only valid with the `READ` privilege on a vertex selector; each listed
  property lowers to its own stored `READ_PROPERTY` row for that `(graph, label, property)`.
- An omitted direction on a declared `DIRECTED` edge label grants BOTH directions, stored as
  two directional rows (`OUTGOING`, `INCOMING`) so evaluation can probe one direction at a
  time. Directional modifiers are rejected at grant time for labels declared `UNDIRECTED`
  and for labels whose directedness the graph schema does not declare.
- The graph form and the prepared-query form are one discriminated AST target, so a graph
  privilege can never pair with a prepared-query resource or vice versa.
- `PRINCIPAL '<text>'` is parsed generically in `gleaph-gql`; binding the literal to an IC
  principal is an integration-layer concern (ADR 0034), owned by the Router. The anonymous
  principal can never hold a stored grant (ADR 0074 invariant 2); `PUBLIC` is the virtual
  subject for unauthenticated callers.

### Conditional policy selectors ([ADR 0075] §3, extended by [ADR 0082] §2 — implemented)

A graph grant may carry one conditional selector: `FOR (p:Post) WHERE …` narrows what that
row grants. The predicate DSL is deliberately minimal and deterministic:

- **AND-only** ([ADR 0075] §2): comparisons joined by `AND`. `OR`, `NOT`, `XOR`,
  arithmetic, `PROPERTY_EXISTS`, `EXISTS { subquery }`, and property-to-property
  comparisons each fail with their own distinct parse error; conjunction depth is capped
  at 8.
- Each comparison is `<selector-variable>.<property> <op> <literal | MSG_CALLER()>` with
  the standard six comparison operators. `MSG_CALLER()` is accepted case-insensitively,
  takes no arguments, and never carries `DISTINCT`.
- **Bounded EXISTS chains** ([ADR 0082] §2, implemented): one `EXISTS { <pattern> }` clause
  may be AND-composed with (or fully replace) the property conjuncts. The pattern must be a
  plain 1–2 hop vertex chain starting at the selector variable —
  `(d)-[:GRANTED_TO]->(a:Acct)` or `(d)-[:SHARED_TO]->(g:Group)<-[:MEMBER_OF]-(a:Acct)` —
  where every hop enumerates one concrete edge label, one direction spelling (`->`, `<-`,
  `-`; compound directional modifiers are outside the grammar), and one concrete labeled
  destination with a fresh variable. The pattern-level `WHERE` is terminal-only and reuses
  the comparison DSL against the terminal variable; intermediate vertices carry a label
  only. Unlabeled/wildcard destinations, quantifiers, edge variables or properties,
  duplicate variables, second chains, and 3+ hops each reject with distinct errors.
- Catalog-checked at GRANT time: the selector label must match the granted vertex label,
  every comparison property must exist, literal kinds must be compatible with the
  property's declared scalar type (undeclared properties stay open-world), every chain edge
  and destination label must exist, and direction spellings follow ADR 0074 §2 directedness
  (directional spellings over UNDIRECTED or undeclared labels fail closed). `MSG_CALLER()`
  requires a character-string-typed (or undeclared) property; string literals are bounded
  at 15 bytes by the stable row encoding.
- Phase-2a scope: conditions bind **vertex labels** under the `MATCH`/`READ` privileges.
  Edge-pattern selectors are recognized syntactically but rejected with a distinct error;
  other privileges reject conditional selectors outright.
- Re-granting the same canonical `(privilege, subject)` key replaces the stored condition
  (last write wins); `REVOKE` removes rule and condition together and addresses only the
  canonical key — its condition text is validated syntax, not key material.

Evaluation semantics live in `design/security/rbac-and-prepared.md` (§ Conditional policy
pushdown, § ReBAC bounded EXISTS traversal): per-row AND composition, union across
applicable rows, Router-side `MSG_CALLER()` constant substitution into ordinary plan
machinery, and the shard-executed semi-join probe for the traversal clause.

### Prepared-query publication gates (ADR 0074 §1b)

`EXECUTE ON PREPARED QUERY <name>` lowers to one `EXECUTE PreparedQuery` row and passes two
gates before any write:

1. **Authority**: the registry owner of the query's resolved bound graph — ownership is the
   implicit root of data-plane authority (§3 invariant 3) — or a principal holding
   `PREPARE_REGISTER`. Graph admins are not publishers.
2. **Invariant 7** (`GRANT` only): the granter's effective privileges
   (`caller ∪ PUBLIC ∪ ownership`) must cover every row of the record's statically extracted
   requirement set — PUBLIC never exceeds its publisher. A granter missing even one
   requirement receives the uniform non-disclosing `Forbidden`.

Revocation is symmetric in authority but never gated by invariant 7 (removal cannot widen
privileges) and addresses the exact canonical row: a revoke whose row does not exist removes
nothing and reports the miss. Registration publishes nothing; replacing or dropping a record
cascades its stale EXECUTE rows so a re-registered name never inherits grants issued against
superseded requirements.

### Fail-closed bounds

- Only the graph's **registry owner** may grant, revoke, or list graph-scoped rows (Phase 1
  authority, ADR 0074 §5). Non-tenants receive the ADR 0028 indistinguishable `NotFound`;
  tenants that are not the owner receive `Forbidden`.
- Referenced edge/vertex labels and properties must exist in the target graph's catalogs;
  resolution happens fully before the first stable write, so a rejected statement leaves no
  row behind.
- `GRANT`/`REVOKE` must be issued as standalone statements; mixing them with other GQL
  statements is rejected before dispatch, and they never reach the planner.
- Revocation addresses exact canonical keys. A revoke whose lowered rows do not all exist
  removes nothing and reports the missing key.

### Storage and observability

Grant rows live in the Router's stable grant collection (`ROUTER_AUTH_GRANT_ROWS`,
MemoryId 55) beside the principal-capability rows (`ROUTER_AUTH_PRINCIPAL_RECORDS`,
MemoryId 0); the two collections are independently readable across upgrades. The owner-only
Candid query `list_graph_grants(graph_name)` leads with the synthesized **implicit-root**
marker of the registry owner (operation `ImplicitRoot`, whole-graph resource — ownership is
never stored as a row, invariant 3) followed by that graph's stored rows as
`(subject, operation, direction, resource {kind, label, property}, expires_at, predicate)`.
The `predicate` field carries the condition inline in canonical text — e.g.
`WHERE visibility = 'public' AND owner = MSG_CALLER()` — with property names resolved
through the graph catalogs ([ADR 0075] §1).

### Authorization diagnosis (`EXPLAIN AUTHORIZATION`, [ADR 0084] — implemented)

```gql
EXPLAIN AUTHORIZATION FOR PREPARED QUERY <name>;                    -- self mode (default)
EXPLAIN AUTHORIZATION FOR PREPARED QUERY <name> BY PRINCIPAL '<p>'; -- owner mode
```

- Parses behind the `gleaph` feature gate as a top-level statement
  (`Statement::ExplainAuthorization`); the formatter round-trips both modes; classification
  produces zero modification flags. The statement must be issued standalone — mixing it
  with other GQL statements is rejected before dispatch, and it never reaches the planner.
- **Self mode** explains the asker's own coverage; **owner mode** (`BY`) explains another
  principal and requires registry tenancy of every touched graph. Self mode requires only
  settled graph visibility. Any invisible touched graph or unknown record fails with the
  same indistinguishable `NotFound`, so the diagnostic cannot become an existence oracle;
  administrative capabilities confer no explain authority.
- The report joins the record's stored requirement set (live-walk drift fallback identical
  to execution) with coverage: conjunctive rows with covering sources, alternatives as
  any-of groups, unattributed residue as "requires graph tenancy (owner/admin)", metadata
  rows included, policy predicates never shown. Self mode redacts to source classes
  ("your grant" / "PUBLIC grant" / "graph tenancy"); owner mode renders full row
  identities.
- Results return as one `explanation` text column per report line on the ordinary read
  transport (`gql_query`); evaluation semantics live in
  [rbac-and-prepared.md](../security/rbac-and-prepared.md) § EXPLAIN AUTHORIZATION.

## Full-text, property, and hybrid search

`SEARCH` is a general search shape, but only vector search is in scope for that clause.
Full-text relevance uses the scalar `text_score(prop, query)` function instead (plan 0297),
which rides the ordinary generic function-call syntax — it parses as a standard function
call and carries no dedicated grammar. Covered uses are lowered by `gql-planner` into a
leading `PlanOp::TextScan`; the Router owns all remaining TEXT-specific semantics
(definition resolution, composite dispatch to the definition canister, deterministic
merge, seed emission); `gleaph-gql` stays provider-neutral.

### TEXT_SCORE

```gql
-- Top-k mode
MATCH (d:Document)
RETURN d, text_score(d.document_text, $query) AS score
ORDER BY text_score(d.document_text, $query) DESC
LIMIT 20

-- Threshold mode
MATCH (d:Document)
WHERE text_score(d.document_text, $query) > 0.5
RETURN d

-- Compound threshold-top-k mode (plan 0329): fused into ONE scan
MATCH (d:Document)
WHERE text_score(d.document_text, $query) > 0.5
RETURN d, text_score(d.document_text, $query) AS score
ORDER BY text_score(d.document_text, $query) DESC
LIMIT 10

-- Candidate-scoped non-leading top-k (plan 0344): the score variable is bound by
-- the graph prefix; TEXT scores only graph-qualified candidates
MATCH (u:User {id:$user_id})-[:MEMBER_OF]->(p:Project)
MATCH (p)-[:HAS_DOCUMENT]->(d:Document)
RETURN d.title, text_score(d.body,$query) AS score
ORDER BY score DESC LIMIT 20
```

The TEXT definition itself is declared with the vendor DDL
`CREATE TEXT INDEX [IF NOT EXISTS] <name> FOR (<var>:<Label>) ON (<same var>.<prop>) [ ANALYZER <ident> [ WITH DICTIONARY <ident> ] ] [ WITH POSITIONS ]`
and removed with `DROP TEXT INDEX <name> [IF EXISTS]`.

### ANALYZER clause (plan 0331, default promotion plan 0332)

The optional `ANALYZER <ident>` clause (case-insensitive keyword, identifier token — never a
numeric id) pins the tokenization pipeline at creation, mirroring MySQL's `WITH PARSER`:

| Name | Id | Pipeline |
|---|---|---|
| `multilingual` | 0 | **DEFAULT** (plan 0332, branded koine): the script-dispatched composite — NFKC+lowercase pre-pass → UAX #29 → deterministic script dispatch: {kanji∪kana} runs through the mecab engine, pure-Han runs through bigram, Hangul runs through the 조사/어미 strip (surface+stem), Latin words through surface+Porter stem. Carries the dictionary (`DICT_REQUIRED`) |
| `unicode_bigram` | 1 | Unicode segmentation + per-segment shared pre-pass (NFKC + lowercase + variation-selector strip) + kana counter-variant fold (ヶ/ヵ → ケ) before CJK-run bigram formation; ASCII words whole. No rule layers |
| `mecab` | 2 | MeCab-format ipadic 2.7.0 Viterbi lemma units over the morph-dict engine (走った ⇄ 走る recall, whole-text); shared pre-pass (NFKC + lowercase + variation-selector strip) + kana counter-variant fold (ヶ/ヵ → ケ) on the EMITTED units only; carries the dictionary |

```gql
CREATE TEXT INDEX jp_docs FOR (v:Document) ON (v.body) ANALYZER mecab
```

Contract:

- An absent clause defaults to the `multilingual` composite (id 0) — the plan 0332 breaking
  change (V1 fresh-install policy; pre-0332 declarations pinned 1). The DEFAULT index path now
  requires the dictionary upload flow (the same MPD container as id 2).
- Names are implementation names resolved at Router admission, ids stay internal (MySQL
  `WITH PARSER ngram/mecab` precedent).
- Unknown names fail closed at admission with `unknown ANALYZER name \`<name>\`
  (admitted set: multilingual, unicode_bigram, mecab)` — no durable or remote effect precedes
  the check.
- The analyzer is creation-fixed: a later migration statement's clause must resolve to the
  same pinned id or the admission rejects it; changing analyzers requires a new index +
  re-backfill.
- For the dictionary-carrying analyzers (ids 0 and 2), backfill registration holds fail-closed
  until the dictionary is finalized
  (`admin_upload_dict_chunk` ≤ 1 MiB chunks → `admin_finalize_dict_upload` verifying the
  xxh3_128 streaming identity); the hold surfaces as retryable migration progress, never a
  silent skip.

Contract:

- `text_score(v.<prop>, <query>)` resolves against a `Ready` TEXT definition covering
  `(v`'s label, `<prop>`)` for the current graph. Non-`Ready` definitions (`Registered`,
  `Backfilling`) are invisible to queries by catalog contract, so an unmatched call resolves
  as "function unknown" — fail-closed, with no sequential-scan fallback.
- Both ranked modes execute (planner 0297 lowering + Router execution): **top-k**
  (`ORDER BY text_score(...) DESC LIMIT k`) lowers into a bounded ranked scan, and
  **threshold** (`WHERE text_score(...) > t`, `>= t`, reversed operand forms included)
  lowers into a filtered scan inside the bounded canister window; results beyond that
  window mark the result truncated. The **compound threshold-top-k** shape (plan 0329) —
  the WHERE-threshold and ORDER BY top-k halves referencing the same
  (variable, property, query) — fuses into one scan that retains the threshold on the
  score-ranked window and then truncates to the literal limit; disagreeing halves stay
  unfused and fail closed. Results rank by engine score descending with
  deterministic key tie-breaks `(score DESC, element-key ASC)`. The **candidate-scoped
  non-leading** shape (plan 0344, ADR 0095) — one trailing `Project` carrying at most one
  residual `text_score` call on a prefix-bound `(variable, property, query)` — lowers to a
  ranking barrier *after* the graph prefix. The barrier also accepts the **threshold**
  form (`WHERE text_score(...) > t` on the prefix-bound variable, no `ORDER BY`/`LIMIT`):
  TEXT already returns every candidate match, so threshold filtering after the join is
  exact and the result reports `truncated=false` — unlike the leading threshold scan,
  whose bounded canister window can mark truncation. Threshold bounds resolve to `f64`
  (`Int64` converts via `as f64`, exact within ±2^53; `NaN` matches nothing, yielding the
  exact empty set), and the
  `RETURN` may omit the score call entirely (threshold-only projection). The barrier keeps
  the scored variable's vertex binding against projection pushdown (a projected record
  drops the identity the Router's key projection needs). Execution is candidate-first: the authorized
  prefix runs through the canonical read pipeline (user LIMIT never pushed into it), the
  Router deduplicates document keys (row multiplicity preserved), TEXT scores only the
  bounded candidate set (`search_candidates`, all-match, same scoring), and the Router
  joins scores to retained rows, drops scoreless rows, orders `(score DESC, key ASC)`
  stable, and applies the row LIMIT. Admission caps: 256 distinct keys, 1024 prefix rows,
  1 MiB prefix plan/payload, 32 KiB candidate call, query ≤ 4096 B, LIMIT ≤ 1024, ≤ 16
  retained user columns (the LIMIT cap applies to the top-k form only; threshold keeps
  every surviving row). The **candidate compound** form — `WHERE text_score(...) > t`
  and `ORDER BY` score `DESC LIMIT k` on one triple after a prefix — fuses into a single
  `ThresholdTopK` barrier: the Router retains the threshold on the complete candidate hit
  set first, then truncates ranking to the row limit (the plan 0329 order, candidate-scoped),
  exact with `truncated=false` — unlike the leading compound, whose bounded canister window
  can mark truncation. The LIMIT cap (1..=1024) is reapplied to the compound limit.
  Overflow, incomplete prefix, payload excess, or TEXT failure
  fails closed — never a silent partial top-k. A fused `OFFSET n` rides in the top-k
  and compound forms: the planner consumes `TopK{k, offset:n}` into a `k + n` ranking
  window plus a pure trailing skip-`Limit`, and the Router skips after ranking (never
  before) — exact with `truncated=false`; a skip past the end is the exact empty set.
  The `k + n` window reuses the 1..=1024 row LIMIT gate. `OFFSET` without `LIMIT`, a
  parameterized or negative offset, and an offset after a threshold-only barrier stay
  unsupported and fail closed. A `RETURN DISTINCT` tail is accepted in the top-k,
  threshold, and compound forms alike: the Router dedups the fully projected rows
  (whole-row equality, first occurrence wins, rank order preserved) after ranking
  and before skip/take — a pre-dedup window is never exact, so a DISTINCT tail
  bypasses the `k + n` ranking window and takes `window − skip` after dedup, still
  exact with `truncated=false`. The dedup key is the whole projected row (a shared
  title with different scores keeps both rows; only byte-identical rows collapse),
  so no cap changes: rows only shrink. The barrier also accepts a **same-variable
  dual-score** tail — `RETURN ..., text_score(d.a,$q) AS s1, text_score(d.b,$q) AS s2
  ORDER BY s1 DESC LIMIT k` — where one triple feeds the ranking and a second bare
  call on the same variable and query contributes the extra column. The Router
  resolves the second triple's index before any TEXT I/O (an uncovered second
  property fails closed with function-unknown, never a partial single-score frame),
  then runs the barrier twice over the same candidate keys (`TEXT(a)` → join →
  `TEXT(b)` → join → rank by `s1` → project both): no prefix re-run, no TEXT or wire
  change, per-call caps independent, and rows missing either score drop symmetrically.
  The barrier also accepts a **two-variable dual-score** tail — `RETURN ...,
  text_score(d.body,$q) AS s1, text_score(s.text,$q) AS s2 ORDER BY s1 DESC LIMIT k`
  — where `s` is a second prefix-bound variable with a single prefix-proven label.
  The planner hook keeps the second binding a full vertex (`ELEMENT_ID(s)` must
  survive projection), the Router carries it as a second internal identity column
  (internal only, wire unchanged) and keys the second round trip off it
  (`TEXT(body)` → join → `TEXT(s.text)` → join → rank by `s1`): the label is
  proven from the prefix with the planner's own helper, and the second triple is
  resolved before any I/O.
  Compound (`s1+s2` ordering), threshold-mixed, DISTINCT-mixed, third-call, and
  multi-shard duals stay rejected and fail closed. An `OPTIONAL MATCH` prefix is
  TopK-only with a single score column (DISTINCT accepted with the null-row
  contract below); the threshold form is accepted with the null-drop contract
  below, and the compound form with drop-then-truncate (exact-only: no
  DISTINCT, no OFFSET). The planner proves the
  scored label descending one optional level (ambiguous or unlabeled optional
  bindings fail closed) and accepts an explicit `NULLS LAST` as a no-op
  restatement, while an explicit `NULLS FIRST` refuses to lower and fails closed.
  The barrier keeps OPTIONAL MATCH miss rows (null identity, never sent to TEXT)
  after the scored `(score desc, key asc)` group in prefix order, projects a NULL
  score for them, and applies skip/take to the final column — so `LIMIT k`
  consumes null slots; the TEXT window stays scored-only and `truncated` stays
  TEXT-owned. This nulls-last default deliberately deviates from the GQL DESC
  default and a prepared-manifest covering the shape must declare the score
  column nullable. A threshold predicate over an optional-bound variable
  (`OPTIONAL MATCH ... WHERE text_score(d.body,$q) > t`) is evaluated after
  optional padding with SQL three-valued logic: `NULL > t` is UNKNOWN, so the
  barrier drops miss rows before TEXT and rank (`truncated` stays `false` — a
  drop is filtering, not truncation). The planner hoists the subplan-trailing
  single-predicate threshold filter to the top-level barrier; the hoist is
  meaning-preserving because a residual `text_score` call fails closed in
  Graph execution (`UnsupportedExpression`), so lifting turns error into drop
  and never turns a keep into a drop. Multi-predicate, multi-optional, and
  second-call shapes stay residual and fail closed. Dual combinations
  with an optional prefix stay rejected, as do compound barriers carrying
  DISTINCT or OFFSET (dedup bypasses the row cap; OFFSET over a null-padded
  set has no stable meaning). A `RETURN DISTINCT` tail over an `OPTIONAL MATCH`
  prefix dedups the fully projected rows with the null-safe whole-row key
  (`Null == Null`, SQL DISTINCT semantics): byte-identical miss rows collapse to
  one while scored rows keep score-separated identity (a miss never merges with
  a scored row — `Null` vs `Float64` score); skip/take still apply after dedup. Multi-shard,
  mismatched-triple halves, and unlabeled/uncovered scans stay unsupported.
  `ORDER BY` score `ASC` lowers into the same barrier with an ascending rank: the barrier
  returns the *least* relevant candidates first under the same null contract (`ASC` keeps
  nulls last; an explicit `ASC NULLS FIRST` sweeps misses to the head in prefix order, so
  `LIMIT k` consumes null slots from the head). `DESC NULLS FIRST` still refuses to lower
  and fails closed — no barrier honors desc-first nulls. The threshold and compound hoists
  store the TopK half's rank, so `WHERE s > t ... ORDER BY s ASC` truncates the filtered
  set from the least-relevant end. The second-score join stays DESC-only: an `ASC` barrier
  carrying a second `text_score` call fails closed rather than reordering the frame the
  join keys off. A leading-shape `ASC` (bare `NodeScan` prefix) rides the same barrier by
  prefix enumeration — exact or fail-closed through the 1024-row admission cap — so the
  separate bottom-k TEXT driver stays a pure scale optimization for larger labels.
- A projected aliased call (`RETURN ..., text_score(...) AS score`) rides along with either
  mode: the seed binds the alias as a Float64 column so ordinary plan machinery projects it.
- Non-leading/nested placements and aggregates over scores remain deferred until their
  triggers land; multi-shard text fan-out is likewise deferred (a single live shard is
  required today rather than silently returning partial results).
- The graph executor never evaluates `text_score`: covered calls lower into `TextScan`
  seeds (same-subnet composite query to the definition canister), and any unlowered
  residual mention is rejected fail-closed by the Router before dispatch instead of
  reaching the graph executor.

### TEXT_PHRASE_SCORE and WITH POSITIONS (2026-12-02)

`text_phrase_score(v.<prop>, <query>)` is `text_score` for a phrase: a document matches only
when it holds the query's words next to each other and in order. It takes the same arguments
and lowers into every shape `text_score` lowers into (leading top-k, threshold and compound;
candidate-scoped top-k, threshold and compound; same- and two-variable dual scores). The
planner carries the difference as `TextQuery::matching` (`TextMatch::Terms` or
`TextMatch::Phrase`) on the `TextScan`, so a threshold, an ordering and a projected score fuse
only when they call the same function; a `text_score` half and a `text_phrase_score` half over
the same property and query stay unfused and fail closed.

```gql
CREATE TEXT INDEX doc_body FOR (d:Document) ON (d.body) WITH POSITIONS

MATCH (d:Document)
RETURN d, text_phrase_score(d.body, $phrase) AS score
ORDER BY text_phrase_score(d.body, $phrase) DESC
LIMIT 20
```

Contract:

- Phrases need positions, which an index keeps only when created `WITH POSITIONS`
  (creation-fixed like the analyzer; the default keeps none). Over an index without them the
  Router rejects the query before any TEXT call, naming `WITH POSITIONS`; it never answers a
  phrase query as a term query.
- `text_score` over a positional index is unchanged.
- The phrase is the query's surface units: words (not stems or lemmas) and CJK bigrams. A
  query of one unit matches like `text_score`. Scores are BM25 over the phrase's terms, so a
  phrase score and a term score are comparable only as numbers, not as meanings.
- The Router calls the definition canister's `search_phrase` (leading) or
  `search_phrase_candidates` (candidate-scoped); both share the key and size admission of
  their term twins.
- Inside a `text_score` query string, double-quoted runs are phrases (below);
  `text_phrase_score` takes its whole query as one phrase, so quotes are punctuation there.

### Quoted phrases in TEXT_SCORE (2026-12-02)

```gql
MATCH (d:Document)
RETURN d, text_score(d.body, '"quick brown" fox') AS score
ORDER BY score DESC LIMIT 20
```

Contract:

- An ASCII double-quoted run of a `text_score` query is a phrase. When the query holds one,
  a document matches only if it holds every phrase; the words outside the quotes filter
  nothing and add to the score of the documents that hold them. Without a quoted run the
  query is unchanged: documents holding any of its words.
- The score is BM25 over the phrases' surface units and the other words' analyzed terms
  (stems, lemmas, bigrams), each distinct term once.
- An unclosed quote, and quotes around text that analyzes to nothing, are punctuation, as
  every quote was before: text typed into a search box never fails to parse.
- A quoted phrase needs positions: over an index created without `WITH POSITIONS`, a query
  with one fails in the definition canister (`phrase queries need WITH POSITIONS`).
- Parsing lives in the definition canister alone (`state::quoted`); the planner and the
  Router pass the query string through, so every `text_score` shape accepts it.

Property equality/range lookup should usually remain ordinary GQL (`MATCH` pattern predicates and
`WHERE`) rather than being forced into `SEARCH`. A future `PROPERTY INDEX` provider must justify why
it is a search/ranking operation instead of standard indexed pattern matching.

## GraphRAG example

```gql
CREATE GRAPH TYPE GraphRagGraph {
  NODE Chunk AS chunk,
  DIRECTED EDGE Mentions LABEL MENTIONS {
    evidence {
      confidence FLOAT32,
      source_rank UINT16,
      observed_at UINT64
    } INLINE
  } CONNECTING (chunk -> chunk)
}

CREATE VECTOR INDEX chunk_embedding
FOR (chunk:Chunk)
ON chunk.embedding
OPTIONS {
  indexConfig: {
    dimensions: 768,
    similarity_function: "cosine",
    encoding: "f32",
    algorithm: "ivf_flat"
  }
}

MATCH (chunk:Chunk)
  SEARCH chunk IN (
    VECTOR INDEX chunk_embedding
    FOR $query
    LIMIT 100
  ) SCORE AS similarity
MATCH (chunk)-[e:MENTIONS]->(entity:Entity)
RETURN
  chunk,
  entity,
  similarity,
  e.evidence.confidence
ORDER BY
  similarity DESC,
  e.evidence.confidence DESC
LIMIT 30
```

This expresses the intended flow:

1. Vector search generates candidate chunks.
2. Graph traversal expands candidates to entities.
3. Inline edge evidence contributes fast traversal-time ranking signals.
4. Final ranking combines semantic similarity and graph-local evidence.

## Implementation staging

| Stage | Scope                                                                                                  | Status                                                                                                               |
| ----- | ------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------- |
| 1     | Document the dialect contract and keep existing behavior unchanged                                     | Implemented                                                                                                          |
| 2     | Add the Rust extension manifest for canonical extension names, classes, status, owner, and doc anchors | Implemented                                                                                                          |
| 3     | Add `SEARCH` parser/planner representation without backend-specific storage details                    | Implemented                                                                                                          |
| 4     | Add Router lowering from vector `SEARCH` to the existing vector search API                             | Implemented for leading `NodeScan + Search` prefix and non-leading `SEARCH` after a bound vertex, vertex-only, leading and non-leading `SEARCH ... WHERE` with one to sixteen `AND`-connected equalities on distinct properties, one numeric range, a two-sided numeric range, mixed equality-plus-one-sided-range, mixed equality-plus-two-sided-range, same-property equality disjunctions, cross-property pure equality disjunctions (where property names may repeat or differ), same-property pure numeric-range disjunctions, and cross-property pure numeric-range disjunctions, all backed by active vertex property indexes; `DISTANCE AS` and `SCORE AS` for cosine |
| 5     | Add result hydration from vector hits to graph vertex bindings                                         | Implemented via row-shaped `SeedBindingsWire`                                                                        |
| 6     | Add `SCORE AS` / `DISTANCE AS` validation from vector-index metric definitions                         | Implemented: shape validated against metric; `SCORE AS` works for exact-scan `Cosine`, rejected for `L2Squared`      |
| 7     | Add scalar `INLINE` edge-property schema syntax inside `CREATE GRAPH TYPE` edge definitions, ordinary read access (`e.inline_field`), ordinary mutation packing (`INSERT`/`SET`/`REMOVE` semantics), and bounded ordinary `COST BY e.inline_field` shortest-path cost into the inline property bytes; add fixed-size struct inline schema registration, nested fixed-size record paths, struct mutation, field-level `COST BY`, and leaf-field indexes | Implemented: scalar/struct schema registration, nested fixed-size record read reconstruction, full and field-level struct mutation, bounded `COST BY e.stats.field`, and nested struct leaf-property indexes are complete |
| 8     | Remove daily-query use of `GLEAPH.WEIGHT`; ordinary inline property access is now required              | Removed (ADR 0051 Phase B)                                                                                           |
| 9     | Add the ADR 0074 slice 2a `GRANT`/`REVOKE` data-plane grammar: feature-gated parsing, owner-only Router execution with catalog/schema validation, grant introspection, and revoke; plan-time enforcement stays deferred to slice 2b | Implemented                                                                                                          |
| 10    | Add the ADR 0074 slice 3 `GRANT`/`REVOKE EXECUTE ON PREPARED QUERY` publication form with invariant-7-bounded authority gates and the synthesized implicit-root introspection marker | Implemented                                                                                                          |
| 12    | Add the `ANALYZER <name>` clause to `CREATE TEXT INDEX` (plan 0331): optional clause after the ON group, admission-resolved names with fail-closed unknown-name rejection and creation-fixed pinning; analyzer-2 lands the MeCab-format ipadic Viterbi pipeline with the MORPHDICT1 container in region 16 (chunk upload ≤ 1 MiB + digest-verified finalize, backfill registration gated on finalize; plan 0334 rename `vibrato`→`mecab`, no aliases) | Implemented (mecab + unicode_bigram; backfill-hold + fail-closed admission legs in `text_score_query.rs`) |
| 13    | Plan 0332 default promotion: the script-dispatched multilingual composite (`multilingual`, id 0, branded koine) becomes the DEFAULT — absent clause, provision default, and admission default all resolve to 0; ids 1/2 stay registered and byte-unchanged; the `DICT_REQUIRED` gate widens to {0, 2} so the default index path carries the same dictionary upload + finalize flow as id 2; composite legs cover the four-language recall matrix (走った⇄走る, 학교에서⇄학교, running⇄run, 数据库⇄数据) on ONE index in `text_score_query.rs` | Implemented (`multilingual` legs in `text_score_query.rs`; composite module `analyzer_multilingual.rs`) |
| 11    | Add the `text_score(prop, query)` scalar function (plan 0297): generic function-call syntax end-to-end; planner lowering of covered uses into `PlanOp::TextScan` (top-k and threshold modes) with TEXT-coverage-gated seed selection; Router execution resolves `Ready` TEXT definitions, dispatches the definition canister as a same-subnet composite query, merges deterministically under `(score desc, key asc)`, and binds projected score aliases; fail-closed absent resolution with no sequential-scan fallback; vendor DDL `CREATE TEXT INDEX [IF NOT EXISTS] <name> FOR (<var>:<Label>) ON (<same var>.<prop>)` / `DROP TEXT INDEX <name> [IF EXISTS]`. Nested placements, aggregates over scores, and multi-shard text fan-out remain deferred with triggers | Implemented (top-k + threshold + compound threshold-top-k)                                                           |

Every stage that changes public syntax must update this document and add parser/planner/executor tests.

## Boundary rules

- Do not add IC canister calls, shard ids, stable-memory concepts, or vector-canister routing to
  `gleaph-gql`.
- Do not make `gql-planner` depend on GraphStore, Router stable state, or index/vector canister
  clients. `text_score(...)` is an ordinary generic function call to both crates: `gql-planner`
  lowers covered uses into a structured `PlanOp::TextScan`, and its TEXT semantics live entirely
  in the Router execution layer (`router/src/gql_text_scan.rs`).
- Router resolves logical vector-index names and owns their typed embedding-field metadata, graph
  context, activation gates, and target-canister routing.
- Graph executes shard-local property access, inline property bytes decode, runtime functions, and
  shortest-path cost evaluation.
- Vector Index executes ANN search and owns search/rebuild/maintenance internals.

## Related documents

- [GQL stack layers](layers.md)
- [Vector index](../index/vector-index.md)
- [Derived-state query semantics](../index/derived-state-query-semantics.md)
- [ADR 0031: Vertex embedding store and derived vector index canister](../adr/0031-vertex-embedding-store-and-derived-vector-index.md)
- [ADR 0034: Gleaph GQL extension syntax surface](../adr/0034-gleaph-gql-extension-syntax.md)
