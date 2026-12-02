# The grant row is the elevation record; expired rows are garbage-collected after a review window

Elevation grant rows already carry requester, approver, justification, scope and window, so they serve as the review record and no separate audit-log store exists. Rows whose `expires_at` has passed are kept for a fixed 90-day review window (`EXPIRED_ROW_RETENTION_NS`) and then removed by an autonomous Router timer (`retention.rs`) that sweeps the grant store a bounded slice per tick behind a heap cursor, which bounds the store without a second write path.

## Considered Options
- A separate audit-log store with grant, revoke and caps history: no committed need yet (it waits for governance design) and it would duplicate the rows.
- Keep expired rows forever: unbounded growth in principle.
- Lazy GC when a mutation touches a row: authorization checks also run in queries, which cannot write, so coverage would depend on access patterns.
- A secondary index keyed by expiry: a new stable region and a second write on every grant, to speed up a daily pass over a small store.
- Ride an existing maintenance tick: the recovery timer arms only when saga work exists and deferred maintenance is operator-driven, so boundedness would depend on unrelated activity.

## Consequences
- `GrantKey` carries no issuance time, so re-elevating the same subject on the same scope overwrites the prior row's evidence even inside its review window; keeping full history would need issuance-time keys, a layout change.
- Elevation history older than the review window is not queryable.
