# Graph mutation journals are bounded by the Router's retired watermark

A Graph shard's mutation journal is the only evidence that tells a Router re-dispatch from a first attempt, so evicting an entry the Router can still send would re-apply the write. The Router therefore keeps an index of its unsettled mutations (a record that is not terminal, or that still owes a Graph a retirement). The lowest of these is the *retired watermark*. Every retirement call carries it as `retired_below`. Graph evicts journal entries below the watermark in bounded steps, and refuses any request for a mutation below it. This bounds each journal by the work in flight, not by a clock.

## Considered Options
- An age window on Graph (nine days, set above the Router's seven-day receipt TTL): dropped. Unfinished Router records have no time bound, so an entry could age out while the Router could still replay it. A replayed `SET`, or a count of zero, then ran as a fresh write.
- Evicting when `ack_label_stats_deltas_through` passes the entry's delta sequence: rejected. Mutations that emit no deltas are never acked, and the projection high-water mark can be advanced by later mutations.
- A count or LRU cap: rejected. It does not track replay permission, so it can evict an entry the Router can still replay.

## Consequences
- Graph takes its retention rule from the Router, and a Graph receives the watermark only on retirement calls. A shard that receives no retirements keeps its journal until one arrives.
- A single suspended PlanExecution attempt is still refused after nine days. This limits one attempt and does not set how long journal entries are kept.
