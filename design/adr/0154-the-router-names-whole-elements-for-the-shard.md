# The Router sends every name for a plan that hands over whole elements

A graph shard stores labels and properties by id; their names live only in the Router's catalog. The Router sends a shard the names a plan lists, so a plan that hands over a vertex, edge or path whole (`RETURN n`, `collect(n)`, `keys(n)`, `properties(n)`) would otherwise come back with label and property numbers where names belong. For such a plan (leaph reports it as `PropertyNameUse::Every`), the Router resolves every property and label of the graph. The shard names the records it builds from those tables: in expressions and in the final result alike. An id missing from the tables still falls back to its number.

## Considered Options
- Renaming in the Router after the shard answers: a result value has no element type, only a record shaped like one, so the Router could not tell an element from a user's record of the same shape. Values the shard computes from names (`'name' IN keys(n)`) would still be wrong.
- Keeping names on every shard: a second copy of the catalog to keep in step, for every graph.

## Consequences
- Such a plan's request grows with the number of property and label names in the graph. It is resolved once per plan shape and cached with the plan.
- Authorization is unchanged: a whole-value use already demands every declared property, and listing the names discloses no more than reading the values.
