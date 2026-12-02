# Gleaph's GQL extensions are declarative syntax, and operations stay procedures

Gleaph extends GQL for IC values, inline edge data, vector search and operations. Everyday query syntax is declarative and close to ordinary GQL. Vector search is a `SEARCH ... IN (VECTOR INDEX ...) SCORE AS` subclause, inline edge values are ordinary `e.prop` access declared `INLINE` in the graph type, and path costs use `COST BY e.prop`. Imperative maintenance stays under `CALL GLEAPH.*`. The generic `gleaph-gql` and `gleaph-gql-planner` crates carry only dialect syntax, never Router, Graph, canister or IC meaning, and every extension name is registered in one manifest (`gleaph_graph_kernel::gql_dialect`).

## Considered Options
- Expose every extension as a `CALL GLEAPH.*` procedure: the least parser work, but vector search would not compose with `MATCH`, `WHERE` and ranking. Neo4j moved from vector procedures to a `SEARCH` subclause for the same reason.
- Decide syntax feature by feature: names and boundaries drift, and storage details (such as the removed `GLEAPH.WEIGHT(e)`) leak into queries.

## Consequences
- `SEARCH` is lowered internally to the Router's vector search. That lowering is not the public contract.
- Whether a result is exposed with `SCORE AS` or `DISTANCE AS` depends on the metric. An index exposes only the shape it can define honestly.
