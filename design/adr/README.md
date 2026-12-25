# Architecture Decision Records

An ADR records why Gleaph made one decision that is hard to reverse, surprising without context, and
chosen over real alternatives. The code says what Gleaph does; an ADR adds only why. Write and change
ADRs with the [`domain-modeling`](https://github.com/mattpocock/skills/tree/main/skills/engineering/domain-modeling)
skill (see `AGENTS.md`): a title and a few sentences, with Considered Options or Consequences only when
they help, and no status, dates or progress. When the code moves on from an ADR, a new ADR records the
new decision and the old one is deleted; git keeps it.

Numbers are never reused, so gaps in the list are deleted ADRs.

## Index

| ADR | Decision |
| --- | --- |
| [0004](0004-label-index.md) | Federated label membership lives in graph-index, and the query shape picks the source |
| [0005](0005-vertex-identity.md) | Vertices are keyed by their physical location; clients see encoded ids |
| [0007](0007-stable-memory-layout.md) | One stable-memory region per ownership boundary |
| [0008](0008-edge-inline-property-profile-router-ssot.md) | Router owns edge inline property schema; graph receives it on the wire |
| [0009](0009-edge-property-index-and-index-ddl.md) | Edge property postings live on graph-index, and indexes are opt-in by DDL |
| [0011](0011-gql-graph-resolution-and-catalog-scoping.md) | Graph context comes from the GQL program, resolved by the Router |
| [0012](0012-edge-index-direction-in-ddl.md) | Edge indexes declare a direction and serve queries whose storage classes they cover |
| [0013](0013-gql-graph-type-catalog-on-router.md) | The GQL graph-type catalog lives on the Router |
| [0015](0015-label-stats-projection-log.md) | Router label stats are a projection of per-shard delta logs |
| [0017](0017-graph-vertex-existence-ssot.md) | Vertex existence is decided on the graph shard, not by a Router registry |
| [0018](0018-graph-scoped-label-property-catalogs.md) | Label and property ids are scoped per graph |
| [0019](0019-graph-local-shard-id-and-index-clusters.md) | Graph-local shard ids and one index cluster per logical graph |
| [0020](0020-deferred-maintenance-timer-drain.md) | Maintenance work drains on a self-rescheduling timer |
| [0021](0021-resumable-supernode-detach-delete.md) | DETACH DELETE marks the vertex first and purges its edges in bounded steps |
| [0023](0023-federated-index-consistency-upgrade-compaction.md) | Shards get the index catalog from the Router per operation and repair postings from a durable journal |
| [0025](0025-client-mutation-journal-retention-sweep.md) | Bound the client-mutation journal on the write path, without a timer or a time index |
| [0028](0028-per-graph-tenancy-metadata-reads.md) | Per-graph tenancy on Router metadata reads |
| [0029](0029-shard-local-atomicity-and-cross-canister-consistency.md) | Atomic only inside one graph-shard message; cross-canister state rolls forward |
| [0030](0030-cross-shard-uniqueness-tcc-reservation.md) | Graph-wide uniqueness by Router-local TCC reservation |
| [0034](0034-gleaph-gql-extension-syntax.md) | Gleaph's GQL extensions are declarative syntax, and operations stay procedures |
| [0035](0035-provision-canister-and-issuance-protocol.md) | Provision canister owns canister issuance; Router owns topology |
| [0036](0036-versioned-wasm-artifact-catalog.md) | Release manifests pin one compatible artifact set |
| [0041](0041-router-graph-batch-mutation-dispatch.md) | Router-to-Graph mutation batches are transport aggregation, not atomic units |
| [0049](0049-input-order-preserving-batch-graph-mutations.md) | Atomic insert is one ordered, single-shard, all-or-nothing request |
| [0053](0053-prepared-query-codegen-and-client-runtime-boundary.md) | Prepared-query codegen emits typed wrappers over the SDK runtimes |
| [0054](0054-provisioned-logical-graph-topology-and-resource-activation.md) | Graphs bootstrap indexless; derived indexes are added on demand |
| [0055](0055-exact-scalar-types-at-router-api-boundary.md) | Router API values keep the exact GQL scalar type |
| [0056](0056-router-api-surface-layering-and-consolidation.md) | The Router's public surface is layered: client, control, federation |
| [0057](0057-router-operation-api-and-durable-bulk-load.md) | Atomic insert and durable bulk load are separate Router operations |
| [0058](0058-versioned-additive-schema-migrations.md) | Schema migrations are immutable artifacts with a Router-owned ledger |
| [0059](0059-create-index-migration-backfill.md) | CREATE INDEX builds online in an unpublished namespace |
| [0060](0060-instruction-budget-driven-durable-bulk-load.md) | Bulk load commits a budget-bounded prefix per call |
| [0061](0061-prepared-cli-registration-and-batch-catalog-api.md) | Prepared queries are registered from source files by a dedicated CLI, in all-or-nothing batches |
| [0063](0063-prepared-query-global-names-and-gql-graph-resolution.md) | Prepared operation names are Router-global; the graph comes from the hidden GQL |
| [0064](0064-vector-canister-redesign-ownership-layout-fencing-ingest.md) | The vector canister owns embedding bytes; Router stamps order ingest |
| [0065](0065-create-vector-index-ddl.md) | CREATE VECTOR INDEX is a named Router definition, separate from its embedding field |
| [0068](0068-account-canister-and-per-developer-router-issuance.md) | A separate Account canister owns developers and issues each one's first Router |
| [0069](0069-rust-client-sdk-and-shared-router-wire.md) | Router wire types live in a neutral crate shared by the canister and client SDKs |
| [0070](0070-create-graph-provisions-shards-and-sets-home.md) | `CREATE GRAPH` provisions the graph's shard and claims the home graph |
| [0073](0073-vertex-nested-property-indexes-share-dotted-path-domain.md) | Nested vertex property indexes share the edge dotted-path leaf domain |
| [0074](0074-data-plane-authorization-core.md) | Data-plane privileges are per-graph grants, separate from administrative capabilities |
| [0075](0075-conditional-policies-constant-pushdown.md) | Row-level policies are grant predicates the Router compiles into the plan |
| [0076](0076-explorer-web-worker-backend.md) | On the web, the graph explorer's backend runs in a dedicated worker |
| [0077](0077-text-index-engine.md) | The Text Index is a custom immutable-segment inverted index, not SQLite FTS5 |
| [0078](0078-authz-aware-vector-search.md) | Vector search filters candidates through the plan, deepening until k are visible |
| [0080](0080-jit-metadata-elevation.md) | Cross-tenant metadata access is a time-boxed, approved grant |
| [0082](0082-rebac-bounded-exists-traversal.md) | Relationship-based grant conditions as a bounded EXISTS chain |
| [0083](0083-authorization-audit-log.md) | The grant row is the elevation record; expired rows are garbage-collected after a review window |
| [0084](0084-explain-authorization-diagnosis.md) | EXPLAIN AUTHORIZATION diagnoses coverage without weakening uniform denial |
| [0086](0086-stable-vec-deque-segmented-block-ring.md) | ic-stable-vec-deque is a ring of fixed-size blocks |
| [0087](0087-wasm-ingestion-operations-model.md) | Artifacts are pushed by an operator tool and approved by hash |
| [0089](0089-permission-aware-label-bucket-restriction.md) | Unconstrained vertex scans see only the caller's granted labels |
| [0090](0090-edge-element-id-label-attribution.md) | Edge element ids include the edge label |
| [0092](0092-chain-survivor-receipts-for-nonleading-search-deepening.md) | Chain-survivor receipts decide NonLeading SEARCH deepening |
| [0103](0103-console-host-on-rune.md) | The console's graph panel is hosted on Rune, over a renderer-agnostic core |
| [0104](0104-verus-owns-implementation-proofs.md) | Verus owns implementation proofs; Lean keeps models; Creusot is not adopted |
| [0105](0105-linear-statements-one-container-derived-kind.md) | Linear statements are one container with a derived kind |
| [0108](0108-implicit-match-mode-and-no-op-prefixes.md) | The implicit GQL match mode is REPEATABLE ELEMENTS |
| [0110](0110-glev-model-repository-boundary.md) | The routing model lives in the glev repository; its canister and wire contract stay in Gleaph |
| [0111](0111-router-bound-inference-canister.md) | One Router-bound inference canister per deployment |
| [0114](0114-general-schema-conditioned-routing.md) | Natural-language routing selects from each graph's own prepared-query catalog |
| [0115](0115-graph-owner-routing-authority.md) | Graph tenants manage their own graph's prepared operations; names stay global |
| [0116](0116-query-only-general-routing.md) | General routing is a composite query with no quota and no tokenizer |
| [0117](0117-parameter-value-domains.md) | Parameter value domains are graph-scoped routing data |
| [0121](0121-anchor-embedding-vector-search.md) | Vector search takes its anchor from the Vector canister through a virtual `embedding` field |
| [0123](0123-shard-local-label-postings.md) | A shard keeps label membership in both directions, and labeled scans read the postings |
| [0126](0126-operating-entity-managed-hosting-and-fiat-billing.md) | An operating company, not the DAO, is the customer counterparty |
| [0127](0127-provision-deployment-record-and-service-config.md) | Deployment-scoped controller mode, owner and credit in Provision |
| [0128](0128-billing-credit-grants.md) | Fiat payments become Provision credit through an idempotent grant by one billing authority |
| [0130](0130-billing-grant-reversals.md) | Billing grants are reversed in full or not at all |
| [0132](0132-provision-fee-and-reserve-withdrawal.md) | Withdraw withheld fees by debiting first and never restoring an uncertain transfer |
| [0133](0133-fiat-order-service-and-refund-policy.md) | Fiat orders live off-chain, and only an unused grant is reversed on-chain |
| [0134](0134-deployment-suspension-and-termination.md) | Deployment shutdown is a reversible suspension, then a guarded deletion |
| [0135](0135-pre-launch-format-version-policy.md) | Before launch, every format and contract has one version: 1 |
| [0137](0137-graph-journals-bounded-by-router-retired-watermark.md) | Graph mutation journals are bounded by the Router's retired watermark |
| [0138](0138-provision-deletes-add-on-canisters.md) | Provision deletes add-on canisters; the Router drives the retry |
| [0139](0139-virtual-memories-grow-in-doubling-extents.md) | Virtual memories grow in doubling extents from a per-region first extent |
| [0140](0140-vector-state-in-a-verified-core.md) | Vector canister state changes go through a Verus-verified core |
| [0141](0141-filtered-text-score-top-k.md) | Filtered text_score top-k widens the TEXT request, and only small prefixes are scored as candidates |
| [0143](0143-routing-student-ranks-frozen-router-sets-confidence.md) | The routing student ranks the operations and the frozen router sets the confidence |
| [0144](0144-prefix-and-typo-operators-in-text-score.md) | Prefix and typo tolerance are operators in the text_score query string |
| [0145](0145-sql-lowers-into-the-gql-pipeline.md) | SQL is a second entry that lowers into the GQL pipeline |
| [0146](0146-graph-types-change-in-place.md) | Graph types change in place, one difference at a time |
| [0147](0147-edge-endpoints-are-checked-when-written.md) | Edge endpoints are checked when written |
| [0148](0148-query-embedding-in-the-inference-canister.md) | A vector index names its embedding model, and the inference canister embeds query text with it |
| [0149](0149-defaults-fill-existing-vertices.md) | A new default fills the vertices a label already has |
| [0151](0151-cypher-reads-into-the-gql-pipeline.md) | Cypher is a third entry that reads into the GQL pipeline |
| [0152](0152-a-vertex-holds-several-passage-vectors.md) | A vertex holds several passage vectors, and a vector index ranks it by its nearest |
| [0153](0153-hybrid-search-fuses-normalized-scores-by-default.md) | Hybrid SEARCH fuses normalized scores by default, 0.7 vector to 0.3 TEXT |
| [0154](0154-the-router-names-whole-elements-for-the-shard.md) | The Router sends every name for a plan that hands over whole elements |
| [0155](0155-an-inference-canister-holds-two-model-images.md) | An inference canister holds two model images, and each vector index embeds with the one it recorded |
| [0156](0156-search-expands-to-neighbours-by-a-bounded-walk.md) | SEARCH expands its hits to their neighbours by a page rank push with a budget |
| [0157](0157-search-reranks-its-hits-by-late-interaction.md) | SEARCH reranks its hits by late interaction over stored token vectors |
| [0158](0158-a-paged-read-resumes-its-vertex-scan-from-a-cursor.md) | A paged read resumes its vertex scan from a cursor instead of skipping with OFFSET |
| [0160](0160-lara-next-is-the-topology-store-and-names-edges-by-rank.md) | lara-next is the Graph shard's topology store, and an edge is named by its other end and rank |
| [0161](0161-a-remote-edge-keeps-a-copy-on-each-shard-behind-a-proxy-node.md) | A remote edge keeps a copy on each shard, behind a proxy node |
| [0162](0162-a-walk-that-reaches-another-shard-continues-there-with-what-it-carries.md) | A walk that reaches another shard continues there, carrying what it read |
| [0163](0163-a-variable-length-path-that-reaches-another-shard-walks-on-there.md) | A variable-length path that reaches another shard walks on there |
| [0164](0164-a-shortest-path-across-shards-is-chosen-by-the-router-among-candidates.md) | A shortest path across shards is chosen by the Router among candidates |
| [0165](0165-a-k-shortest-or-bounded-search-across-shards-keeps-paths-others-cannot-stand-in-for.md) | A k-shortest or bounded search across shards keeps the paths no others can stand in for |
| [0166](0166-a-join-across-shards-meets-every-shard-with-its-left-rows.md) | A join across shards meets every shard with its left rows |
| [0167](0167-an-optional-match-across-shards-pads-a-row-only-when-no-shard-matched.md) | An optional match across shards pads a row only when no shard matched |
| [0168](0168-a-write-across-shards-reads-everything-before-writing.md) | A write across shards reads everything before writing |
| [0169](0169-a-read-across-shards-finishes-on-the-router.md) | A read across shards finishes on the Router |
| [0170](0170-a-merge-across-shards-asks-every-shard-before-the-latest-creates.md) | A MERGE across shards asks every shard before the latest creates |
| [0171](0171-an-edge-merge-across-shards-runs-on-the-edges-home-shard.md) | An edge MERGE across shards runs on the edge's home shard |
| [0172](0172-a-merge-across-shards-creates-its-far-end-with-the-near-end.md) | A MERGE across shards creates its far end with the near end |
| [0173](0173-a-per-vertex-edge-index-lives-on-the-shard-beside-its-edges.md) | A per-vertex edge index lives on the shard, beside its edges |
| [0174](0174-numbers-are-kept-as-the-declared-type.md) | Numbers are kept as the type their property declares |
