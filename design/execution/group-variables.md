# Group variables

Outside a quantified segment, a variable bound inside a variable-length pattern is a **group
variable**: a list in hop order, not a single element, as GQL specifies. This is the contract a
query author relies on.

## Semantics

- In `MATCH (a)-[e:L]->{m,n}(b)`, `e` is the list of edges along the path. In the quantified subpath
  `MATCH (a)((u)-[e:L]->(v)){m,n}(c)`, `u` and `v` are the per-hop near and far vertices, and the
  inner `(u)` and `(v)` are not scanned separately.
- A zero-length match (`m = 0`) binds empty groups.
- `MATCH p = (a)-[e:L]->{m,n}(b)` binds `p` to the path. `SHORTEST k` returns one row per path;
  `SHORTEST k GROUP` returns one row per input row, with `p` the list of paths and `e` the list of
  last-hop edges.
- `ELEMENT_ID(e)` and `ELEMENT_ID(u)` on a group return one element id per hop, in hop order.
  `ELEMENT_ID(p)` on a path is rejected: a path is not an element.
- `e.prop` on an edge group is the list of per-hop values; `SUM(e.prop)` folds over that row's
  hops.
- `WHERE e.prop = …` on an edge group holds only if every hop satisfies it, whether the planner
  pushes it into the expand or evaluates it afterwards.
- Indexing a group (`e[-1].prop`, `u[0]`) uses Cypher list indexing; the canisters enable it,
  while the portable `gleaph-gql` crates keep it optional.
- Inside `SHORTEST … COST BY e.prop`, `e` is the single edge being costed, not a group.
