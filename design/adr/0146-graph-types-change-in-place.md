# Graph types change in place, one difference at a time

A graph type can change after it is created. `ALTER GRAPH TYPE <name>` (a Gleaph extension that leaph-gql parses) lists changes: add or drop a node or edge type, add or drop a property, and set or drop a property's default or `NOT NULL`. `leaph_gql::validate::alter_graph_type` applies them to the stored definition and checks that the result is still a valid graph type. The catalog stores the result as formatted source text, as it stores every definition.

Before the catalog changes, the Router checks the data of every graph bound to the type. A change is one of three kinds:

- **Free:** a new type, a nullable property, a default, or dropping `NOT NULL`.
- **Depends on the data:** `NOT NULL` (added or set) and `INLINE` need labels with no live elements, read from the label stats projection.
- **Declaration only:** dropping a property or a type removes the declaration. Stored values stay and read as undeclared properties.

A changed type invalidates every plan derived from the old one: the prepared-operation caches and the lowered plans. They rebuild from their source on next use. Per-ingress plan caches never outlive a catalog change.

## Considered Options

- **`CREATE OR REPLACE GRAPH TYPE` as the only way to change a type.** A whole new definition hides intent (a renamed property looks like a drop and an add), so every data check would first have to diff two definitions.
- **A version number in every plan cache key.** Prepared plans already rebuild from source on a cache miss, so clearing them gives the same guarantee without a key that every cache must carry.

## Consequences

- An `INLINE` node property is refused until Gleaph stores inline vertex values.
- A type created earlier in the same statement block cannot be altered in that block: the checks read the stored catalog.
