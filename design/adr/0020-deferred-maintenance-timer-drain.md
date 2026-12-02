# Maintenance work drains on a self-rescheduling timer

A graph shard defers physical work (compaction, DETACH DELETE steps, migrations) to a stable work list, and draining a large backlog inside one mutation message can exceed the instruction limit and roll the mutation back. Mutations therefore drain at most one bounded pass, once at the end of the message, and arm a one-shot `ic-cdk-timers` timer that keeps running bounded passes (`crates/graph/src/facade/maintenance_timer.rs`): the next delay comes from the finished pass (about 1 s when the budget was exhausted, 5 s for a small tail), and no timer exists while the list is empty. The timer is re-armed from `init` and `post_upgrade`, because timers do not survive upgrades.

## Considered Options
- Inline unbounded drain: a hub's backlog can trap and roll back a valid mutation.
- `#[heartbeat]`: deprecated, and pays every round even when idle.
- A fixed `set_timer_interval`: polls an empty list forever and cannot be both prompt under backlog and cheap when idle.
- Draining on every edge insert: made a hot bucket's own compaction most of the insert's cost.

## Consequences
- A tick is asynchronous: it fetches the Router's indexed-property catalog so compaction moves re-key index postings in the same tick, and it defers rather than compacting without the catalog.
- A failed step stays on the list and is retried by a later tick; it never fails the user mutation.
- Native builds drain fully so tests see reclaimed state; the canister budget is checked by canbench.
