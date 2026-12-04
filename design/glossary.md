# Gleaph

Gleaph is a property-graph database that runs as canisters on the Internet Computer and is queried
in GQL. A **Router** fronts each deployment; graph data lives on **Graph shards**, and indexes are
derived from it.

## Language

### Deployment

**Account**:
A developer or organization known to Gleaph, which owns one or more **Routers**.

**Deployment**:
The set of canisters issued for one **Account**'s **Router**, with its owner, controller mode and
cycles credit.

**Provision**:
The canister that creates and installs every other canister of a **Deployment**.

**Router**:
The canister a client talks to: it owns a **Deployment**'s graph catalog, authorization and
routing, and dispatches work to **Graph shards**.
_Avoid_: coordinator, gateway

**Graph shard**:
A canister holding one partition of a **Graph**'s vertices, edges and properties, and the
authority on whether they exist.
_Avoid_: graph canister, partition

**Property Index**:
The canister that holds the **Postings** of a **Graph**'s indexed properties and labels across
its **Graph shards**.
_Avoid_: graph index, index canister

**Vector canister**:
The canister that owns the embeddings of a **Graph**'s vertices and answers vector search.

**Text canister**:
The canister that holds a **Graph**'s full-text index and answers text search.

**Index cluster**:
The set of **Property Index** canisters serving one **Graph**.

### Graphs and schema

**Graph**:
A named property graph registered on a **Router**, spread over one or more **Graph shards**.
_Avoid_: logical graph, database

**Graph Type**:
A named schema of vertex labels, edge labels and their properties that a **Graph** can be bound
to.

**Home graph**:
The **Graph** a caller's query targets when its program names no graph.

**Effective graph**:
The **Graph** a query runs against, after session settings, `USE GRAPH` and the **Home graph**
are applied.

**Insertion-ordered label**:
An edge label whose **Graph Type** declares `ORDER BY INSERTION`, so its edges keep the order in
which they were inserted; other labels have no defined order.

**Inline property**:
The one property of an edge label stored next to the edge itself rather than with the edge's other
properties, required on every edge of that label.
_Avoid_: payload, edge weight

**Schema migration**:
An immutable, checksummed set of additive catalog statements applied to a **Router** in order.

### Identity

**Shard id**:
The number of a **Graph shard** within its **Graph**, never reused after the shard is retired.

**Local vertex id**:
A vertex's number within its **Graph shard**, never reused after the vertex is deleted.

**Global vertex id**:
A vertex's identity within a **Graph**: its **Shard id** and **Local vertex id**.

**Global edge id**:
An edge's identity within a **Graph** at query time: its **Shard id**, owning vertex, label and
slot; it is not stable across **Compaction**.

**Element id**:
The opaque bytes a client sees for a vertex or edge, an encoding of its **Global vertex id** or
**Global edge id** under the **Graph**'s own key.
_Avoid_: encoded id, node id

**Proxy node**:
A placeholder in a **Graph shard**'s topology that stands for a vertex on another **Graph shard**,
so a remote edge still has two local halves.

### Indexes and derived state

**Canonical state**:
The data a **Graph shard** owns outright: its vertices, edges, labels and properties.

**Projection**:
State derived from **Canonical state** on another canister (postings, label stats, embeddings,
text index), brought up to date by rolling forward rather than in the same transaction.
_Avoid_: replica, cache

**Posting**:
One entry in an index that maps an indexed value or label to a vertex or edge.

**Label stats**:
The **Router**'s per-label vertex counts, a **Projection** of every **Graph shard**'s label
changes.

**Index anchor**:
The indexed predicate or label at the start of a query that the **Router** looks up to decide
which **Graph shards** run it and from which vertices.

**Seed**:
The **Local vertex ids** a **Router** sends a **Graph shard** as the result of an **Index anchor**
lookup.

**Derived index outbox**:
A **Graph shard**'s durable log of **Projection** work produced by its writes, drained by
delivery to the owning canisters.

**Plane**:
One family of **Projection** work (property index, text, vector, unique effects) with its own
per-message budget.

**Page**:
The entries of a **Derived index outbox** that one delivery carries and the receiver applies in
one message.

### Mutations and consistency

**Canonical mutation segment**:
The part of one **Graph shard** message that writes **Canonical state**, with no inter-canister
call inside it, so it commits or rolls back as a whole.

**Mutation id**:
The **Router**-issued identity of one mutation, used to apply it at most once per **Graph shard**
and to order its **Projections**.

**Mutation journal**:
A **Graph shard**'s record of the mutations it has applied, which lets it tell a retry from a
first attempt.

**Retired watermark**:
The lowest **Mutation id** the **Router** may still send; **Mutation journal** entries below it
can be dropped.

**Saga**:
A **Router**-driven mutation spanning several **Graph shards**, each step atomic on its shard and
the whole converging by rolling forward.

**Mutation token**:
What a client gets back from a mutation, naming the **Projection** progress a later read must
wait for to see that mutation.

**Read mode**:
Whether a read accepts **Projection** lag (`Eventual`) or waits for a **Mutation token**
(`AtLeast`).

**Atomic insert**:
A bounded insert that runs on one **Graph shard** and commits all or nothing.

**Bulk load**:
A durable, client-driven job that loads a large dataset into one **Graph shard** as a sequence of
**Atomic inserts**.

**Maintenance work list**:
A **Graph shard**'s queue of deferred storage work (**Detach** steps and **Compactions**), drained
in bounded steps.

**Compaction**:
Closing the holes deleted edges leave in a vertex's edges of one label, which moves edges to new
slots.

**Detach**:
Removing a deleted vertex's edges in bounded steps after the vertex is marked deleted.

### Queries and access

**Prepared operation**:
A GQL program registered on the **Router** under a global name and executed by name with
parameters.
_Avoid_: stored procedure, prepared statement

**Hybrid search**:
A `SEARCH` that ranks the same vertices by a vector index and a text index and fuses the two
rankings by reciprocal rank fusion into one score.
_Avoid_: semantic search (it names the vector half only), mixed search

**Group variable**:
A variable bound inside a variable-length pattern, which outside it is the list of its per-hop
values.

**Grant**:
A per-**Graph** privilege given to a principal or to everyone, possibly with a row condition.

**Admin capability**:
A global administrative right on a **Router**, separate from and never implying a **Grant**.
