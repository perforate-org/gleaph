# Nested vertex property indexes share the edge dotted-path leaf domain

An index on a nested vertex record field (`stats.score`) uses the same domain as edge inline struct leaves: the Router interns the dotted leaf path as its own `PropertyId`, the membership carries `field_path` and the `ancestor_property_id` that holds the root record, and Graph walks the stored record along the path with the same posting encoding and old-key/new-key transitions as any scalar property. A missing node or a non-record node on the path means "no value", never an error, so record shape drift cannot leave a stale posting, and the Router stays the schema authority.

## Considered Options
- A separate record-index key domain: a second encoding and transition contract, and planner and statistics knowledge split across two key spaces.
- Flattening records into synthetic top-level properties at write time: persists derived copies beside canonical data, all rewritten whenever an ancestor changes shape.

## Consequences
- The declared path depth is bounded and list or container leaves are rejected at DDL; a path that resolves to a list posts nothing.
