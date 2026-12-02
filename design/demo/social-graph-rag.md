# Social graph comparison demo

The social demo (`demo/social`; its README is the runbook) compares a relational social application,
modelled on the Singularity Society
[Twitter clone with Supabase tutorial](https://singularitysociety.github.io/societys_statement/development/twitter_supabase/README.html),
with Gleaph's graph and vector retrieval. It is public, read-only and deterministically seeded. The
[knowledge demo](knowledge-graph-demo.md) shows the graph-native differentiators; this one is the
honest comparison.

## What the demo may claim

> Relational storage handles the basic social application well. Gleaph makes changing, multi-hop
> relationships directly queryable, can explain results as paths, and can combine those paths with
> semantic vector retrieval to produce a bounded evidence subgraph for an external LLM.

It must not claim that graph storage is inherently better for CRUD or chronological scans, that
Gleaph implements Supabase-compatible row-level security, or that Gleaph provides Internet Identity,
OAuth, sessions, realtime subscriptions, embedding generation or LLM answer generation.

## The application owns authentication

The application integrates Internet Identity, owns the login session and the identity-bearing agent,
and maps a principal to its own `User` vertex. Gleaph owns only the database side after the call
arrives: the Router sees the caller principal, authorization decides what it may run, `MSG_CALLER()`
exposes it to queries, and data may store `IC.PRINCIPAL` values.

```text
Internet Identity -> application session -> authenticated IC call -> Router caller
  -> prepared-query and grant authorization
```

Gleaph tooling may accept an already configured agent, generate typed prepared-query wrappers and
encode principals, but never persists application sessions, chooses an identity provider, or turns a
principal into a `User` vertex on its own.

Because the demo has no login, the selected scenario user (Alice, Yui) is a subject, not the caller.
The UI never shows a fake login or implies that the scenario user is `MSG_CALLER()`, and its query
predicates are not presented as an RLS-equivalent security proof.

## Rules

- Gleaph results are the source of truth for nodes, edges, paths and retrieval results; scenario
  definitions choose a starting subject or question but never contain result rows.
- The frontend calls only the Router, only through named prepared queries; it exposes no ad-hoc GQL,
  graph selection or mutation.
- A future GraphRAG orchestration service also calls only the Router, and generated LLM prose is never
  canonical graph data.

## Materialized feeds

The public timeline and home feed read materialized edges written at seed time: `IN_PUBLIC_FEED` from
each public post to one `public-feed` vertex, and `IN_HOME_FEED` to the author and each follower. Each
feed is then one fixed-label expansion with `LIMIT`, newest first through labeled-edge insertion order
with no runtime sort key. The cost: a post with `n` followers writes up to `n + 1` feed edges, the
`public-feed` vertex is a hot spot as data grows, and any write (post, follow, visibility change)
must update or re-derive feed edges.

## Open

- Runtime feed maintenance, a celebrity or hybrid read-time merge, and time-bucketed public feeds
  for the hot vertex.
- GraphRAG orchestration: an application-owned service that serializes bounded evidence subgraphs
  with element and path provenance, then calls an embedding provider and `ic-llm`; retrieval stays
  deterministic and bounded, and arbitrary GQL is not an LLM tool. Open questions: which embedding
  provider and model to start with, and what evidence-subgraph row format suffices without a new
  Router API.
- Authenticated ownership: Internet Identity in the frontend, a principal-to-`User` mapping,
  caller-aware prepared queries, and private drafts only after adversarial authorization tests. The
  demo must not claim ownership isolation before this.
