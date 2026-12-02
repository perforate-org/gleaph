# ic-stable-vec-deque is a ring of fixed-size blocks

A contiguous ring routed by `(head + i) % capacity` must relocate its wrapped elements whenever capacity grows, so a push into a full deque costs work proportional to its length and, past a size set by the per-message instruction limit, cannot complete. `ic-stable-vec-deque` stores elements in fixed-size blocks (about 256 KiB each) mapped by a directory in the header region: a push into a full deque adds one block, reused from a free list of drained blocks when possible, and no element is relocated in bulk, so every operation's cost is bounded independently of `len`.

## Considered Options
- Keep the contiguous ring and document a size limit: leaves a trap that appears with growth.
- Rotation-free doubling of the contiguous ring: impossible, wrapped elements would be routed to slots they do not occupy.
- A tree directory: would avoid occasional directory doubling copies; premature.

## Consequences
- Growth rotates the directory (and at most doubles it) and migrates at most one block of boundary slots; both are constants for a given element type.
- Partly filled head and tail blocks waste space, and every access pays one directory load.
