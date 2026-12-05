# Graph types change in place, one difference at a time

A graph type can change after it is created. `ALTER GRAPH TYPE <name>` changes a named type and every graph bound to it; `ALTER GRAPH <name>` changes the type a graph has of its own, and gives a graph without a type one. Both are Gleaph extensions that leaph-gql parses, and both list changes: add or drop a node or edge type, add or drop a property, and set or drop a property's default or `NOT NULL`. SQL `CREATE/ALTER/DROP TABLE` lowers to `ALTER GRAPH <default graph>` and takes the same catalog path, so SQL DDL has no rules of its own (ADR 0145). It never changes a named type, which other graphs may share. `leaph_gql::validate::alter_graph_type` applies them to the stored definition and checks that the result is still a valid graph type. The catalog stores the result as formatted source text, as it stores every definition.

Before the catalog changes, the Router checks the data of every graph bound to the type. A change is one of three kinds:

- **Free:** a new type, a nullable property, a default, or dropping `NOT NULL`. A new property with a default on a label that has vertices also starts a fill of those vertices (ADR 0149).
- **Depends on the data:** `NOT NULL` (added or set) and `INLINE` need labels with no live elements, read from the label stats projection.
- **Declaration only:** dropping a property or a type removes the declaration. Stored values stay and read as undeclared properties.

A changed type invalidates every plan derived from the old one: the prepared-operation caches and the lowered plans. They rebuild from their source on next use. Per-ingress plan caches never outlive a catalog change.

## Considered Options

- **`CREATE OR REPLACE GRAPH TYPE` as the only way to change a type.** A whole new definition hides intent (a renamed property looks like a drop and an add), so every data check would first have to diff two definitions.
- **A version number in every plan cache key.** Prepared plans already rebuild from source on a cache miss, so clearing them gives the same guarantee without a key that every cache must carry.

## Consequences

- An `INLINE` node property, like `NOT NULL`, needs labels with no live vertices; its values live in a vertex column (ADR 0150).
- A type created earlier in the same statement block cannot be altered in that block: the checks read the stored catalog.
- Schema migrations accept `ALTER GRAPH TYPE <name>` (ADR 0058), which makes them forward-only instead of additive-only.
- SQL DDL refuses what no Gleaph catalog keeps yet (generated defaults, `STRICT`, `ON DELETE CASCADE`) instead of dropping it.
- A SQL primary key or `UNIQUE` column of a vertex table is a unique constraint (ADR 0030), named as PostgreSQL names it: `<table>_pkey`, `<table>_<column>_key`. The constraints are admitted before the graph type changes and registered right after it, in the same message. Declare-on-empty proves a label empty by its never having been interned, and declaring the table interns it, so the keys of a table go in its `CREATE TABLE`; a later `ADD COLUMN … UNIQUE` is refused once the label is interned. Dropping a column or a table begins dropping the constraints on it. `UNIQUE` on an edge table is refused, since constraints cover vertex properties only.
