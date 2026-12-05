# Inline vertex values live in a column per property

A vertex property that a node type declares `INLINE` gets one lara-graph node column for the whole shard: every vertex whose value for it has the declared scalar type keeps that value in the column, whatever its labels, and any other value stays in the property rows. A write moves the value to its home and takes it out of the other, so a vertex has one value per property in exactly one place.

The column follows the property, not the label, because GQL gives a vertex one value per property: a column per label would hold a vertex's value twice when two of its labels declare the property, and would have to move values whenever a label is added or removed. The scalar type decides membership because a value of another type (a string written to an `INT64` property of an open graph) has to be kept as written.

The Router checks that every node type declaring a property `INLINE` gives it the same fixed-width scalar, and sends the column with each plan that writes the property; a shard declares the column before it writes and keeps it.

## Considered Options

- **A column per label (`label × property`).** Matches Kùzu's node tables, but duplicates multi-label vertices and makes label changes rewrite values.
- **A slot in the 24-byte LARA node record.** Free reads, but every node pays for every inline property of the shard.

## Consequences

- Each read of a vertex property asks the column catalog first, and each read of all of a vertex's properties reads every column; both are cheap while few properties are inline.
- Values already in the rows when a property becomes inline are swept into the column by the maintenance timer, 512 vertices a step, and the column's record keeps how far the sweep got. Only timer passes sweep: the passes at the end of a message share that message's instructions.
- A vertex whose value of the property stays in the rows (another type) is noted as a stray of the column (`VERTEX_COLUMN_STRAYS`, a superset kept with the rows). Once the sweep is done, the column and its strays hold every vertex with a value, which is what a scan of the column needs.
- Column values are stored order-preserving, so lara-graph's per-block minimum and byte truncation also serve range filters: a node scan followed by a property filter that compares a swept integer column with an integer reads only the column's values in range (blocks outside it are skipped) and the column's strays, and the filter still decides. Float columns do not narrow scans, because `-0.0 = 0.0` and NaN do not follow the byte order.
