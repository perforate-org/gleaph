# Numbers are kept as the type their property declares

A graph type could say `price DECIMAL(10, 2)` and a write could still leave a `FLOAT64` there: the GQL literal `2.50` is a float, and so is a number that comes from JSON. Sums then went by binary fractions, and `2.5` came back where the column promises `2.50`. A write now keeps a number as the type that the graph type declares for the property: `2.50`, `2.5e0` and `5 / 2.0` all become the decimal 2.5, and `3` in a `FLOAT64` property becomes 3.0.

A number the type cannot say is kept as written: a fraction in an `INT64`, 300 in an `INT8`, a decimal with too many digits before its point. So is every value that is not a number. A graph type still describes values instead of refusing them, and a string written to an `INT64` property stays a string (ADR 0150). Digits after those that a `DECIMAL(p, s)` or a `FLOAT32` has are rounded away, as leaph's `store` rounds them for every host.

The shard converts, because only it knows which labels a matched vertex has. It keeps no schema (ADR 0013), so the Router sends the number types with the property table of each write (`ResolvedPropertyTable::declared_numbers`), one for each label that declares one. GQL, SQL, Cypher, ordered batches and bulk loads all resolve that table. When two labels of a vertex declare the property as different number types, the value is kept as written. The Router converts in two places where it needs the kept value itself: the key a unique constraint reserves, and the default that fills existing vertices (ADR 0149).

## Considered Options

- **Refuse what does not fit, as Oleaph's tables do.** It is the stricter promise, but it breaks graphs that rely on a type only describing them, and it would have to hold for strings, dates and lists too. It can still be added on top.
- **Convert in the planner.** It knows the labels a pattern names, not the labels a vertex has, and it does not see the values of `SET v = $map`.
- **Convert when reading.** Every reader, index and export would need the rule, and a rounded value would not match its own index key.

## Consequences

- Values already stored stay as they are, also when a later `ALTER` or a new label declares their property.
- `MERGE (p:Item {price: 2.505})` looks for 2.505 and creates 2.51 in a `DECIMAL(10, 2)`, so running it again creates another.
