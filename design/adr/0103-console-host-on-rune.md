# The console's graph panel is hosted on Rune, over a renderer-agnostic core

The developer console must keep a 10k-node / 100k-edge graph interactive beside an editor, results table and inspector. GPUI cannot hold that: it has no retained geometry or caller-supplied vertex buffers, so every rotated edge is re-tessellated on the CPU each frame. The visualization logic (scene, layout session, paint frame, culling, LOD, label budgets, hit testing, viewport, styling) was therefore extracted into the toolkit-free `graph-view-core`, and the console is built on Rune (`graph-view-rune`, `gleaph-console`). Rune draws retained, instanced edges with the camera in a uniform. Hosts are thin adapters, and no rule may live in an adapter.

## Considered Options
- Staying on GPUI and optimizing its paint path: rejected. No optimization removes the per-frame geometry build, because GPUI has no retained geometry.
- Writing our own wgpu renderer now: deferred. It has the highest ceiling, but needs text, input, accessibility and IME before the console shows a query. Start it (`graph-view-wgpu`, a third adapter) only on a measured trigger: console p95 frame CPU above 16.7 ms after LOD tuning, live updates with more than ~50k visible edges, or a host that cannot update positions without rebuilding geometry.
- A second renderer beside GPUI without a shared core: rejected. It would put culling, LOD, label priority and staleness rules in two places.

## Consequences
- Rune is a pre-release dependency pinned by revision. A breaking change touches only the adapter.
- Text measurement stays in each host, so label placement differs slightly between hosts. The core publishes the label priority order they follow.
