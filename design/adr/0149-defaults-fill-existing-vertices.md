# A new default fills the vertices a label already has

A property added with a `DEFAULT` (`ALTER … ADD PROPERTY p T DEFAULT v`, SQL `ADD COLUMN … DEFAULT v`, or a first declaration of a label that already has vertices) gives the default to the label's existing vertices that have no value for it, as PostgreSQL does for `ADD COLUMN … DEFAULT`. New rows get it when they are written (leaph plans `INSERT` and `SET v:Label` with the declared defaults). Old rows get it from a background fill, so the `ALTER` itself stays one bounded message.

## Decision

- **Router job.** Before the catalog changes, the Router compares the type before and after each `ALTER` for every bound graph. A node property newly declared with a default on a label with live vertices (label stats projection) plans a fill. After the catalog commits, the Router stores a job in `ROUTER_DEFAULT_FILLS` (graph, label, property, the default as `Value` bytes, the graph's shards at that moment) under an id from a never-reused counter, and arms the recovery timer.
- **Recovery lane.** Each tick sends one step to every pending shard of a few jobs: `default_fill_step` with `Advance { max_vertices }` while the job fills. A shard leaves the job when it reports `Finished` or `Aborted`, or when it no longer serves the graph; a failed call keeps it. A job with no pending shards, or whose graph has no shards, is deleted. While any job runs, the timer ticks at its floor delay.
- **Shard fill.** A shard's first step records the fill in `DEFAULT_FILLS` with a watermark, the next vertex id it would allocate. Each step walks the label's postings from its cursor and writes the default into each live vertex below the watermark that has no value for the property. The fill's writes are ordinary property writes, so index and text maintenance follow them.
- **Writes win.** While a fill of a property runs on a shard, every write that sets or removes that property records the vertex as touched, and the fill skips touched vertices. A value set while the fill ran stays, and so does a `REMOVE` (an explicit null). Once the cursor passes the watermark, steps drop the touched rows in bounded batches and then report `Finished`.
- **Dropping stops it.** When the property or its label leaves the type, the job turns to `Aborting` and the lane sends `Abort`: the shard stops writing and drops its touched rows. Values already written stay, as dropping a declaration leaves values in place (ADR 0146). A fill of the same property waits on a shard until the earlier one has finished or aborted.
- **Only literals.** The default of a filled property must be a literal (optionally negated or parenthesized). A default such as `CURRENT_TIMESTAMP` would give every old vertex the time of the fill, so it is refused while the label has vertices.

## Considered Options

- **Read-time defaults (PostgreSQL's `attmissingval`).** Readers would see the default without a write, but every reader of a property (executor, index, text, export) would need the missing-value rule, and an index on the property would still need a backfill.
- **Refuse the default while the label has vertices.** Simple, but `ADD COLUMN … DEFAULT` on a populated table is the common case.
- **Fill inside the `ALTER` call.** Unbounded work in one message, across every shard.

## Consequences

- Between the catalog commit and a shard's first step, a write that removes an old vertex's value is not recorded and the fill can give it the default. The window is one recovery tick.
- An edge property newly declared with a default is refused while its label has live edges; filling edges is left for later.
- A node type with more than one label cannot get a filled default: the shard fills by one label.
- `NOT NULL` still needs an empty label. Allowing it after a fill finishes would need a scan that proves no vertex lacks the value.
