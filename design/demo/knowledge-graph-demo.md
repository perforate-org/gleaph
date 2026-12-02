# Knowledge graph demo

The knowledge demo (`demo/knowledge`; its README is the runbook) exists because the social demo
frames Gleaph as a relational and vector comparison, and everything it shows (feeds, vector search,
one fixed path) a relational or vector database can also do. The knowledge demo foregrounds what they
cannot express directly:

- variable-length path matching (`-[e]->{1,5}`), which a normalized RDB answers only with ever
  heavier joins;
- shortest-path search (`MATCH ANY SHORTEST`);
- structure, vector similarity and access control composed in one query plan;
- authorization a visitor can watch: operations start default-deny and become runnable for an
  anonymous browser only when published `TO PUBLIC`.

Its primary surface is the [Graph Explorer](graph-explorer-roadmap.md). LLM answer generation is out
of scope; retrieval and traversal are the subject.

## Embeddings are ingested after the load

Embeddings reach the Vector canister through a separate CLI step after the bulk load completes, not
inside the bulk-load artifact. The Vector canister is the sole owner of embedding bytes
([ADR 0064](../adr/0064-vector-canister-redesign-ownership-layout-fencing-ingest.md)), and carrying
them through the durable load would touch the Router's chunk-commit, sizing, recovery and GC paths.
If loading and embedding ever need to be atomic, that needs its own ADR.

## Edge element ids in `citation-reach`

`citation-reach` deliberately projects edge element ids, because the page draws the citation trail
from them, even though the CLI warns that edge element ids are query-time handles rather than stable
references ([rbac-and-prepared.md](../security/rbac-and-prepared.md#what-a-query-demands)).
