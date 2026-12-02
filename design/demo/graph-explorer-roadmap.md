# Graph Explorer

The Graph Explorer shows a whole demo graph and runs real prepared queries over it, presenting each
result as an overlay on the same picture. It sits above a general-purpose renderer: the Gleaph Rust
SDK is its only path to Gleaph, and the renderer knows nothing about Gleaph. Where its web backend
runs is [ADR 0076](../adr/0076-explorer-web-worker-backend.md); the console's graph panel is hosted on
Rune over a renderer-agnostic core ([ADR 0103](../adr/0103-console-host-on-rune.md)), while the
landing page stays on GPUI WASM.

## Persistent scene, transient overlays

The viewer must read a query as "the same graph seen through another query", not "a new graph
appeared". So:

- the complete graph is loaded once and laid out once; a query never rebuilds the scene or reruns
  layout, and node positions stay put across queries unless the topology itself changes;
- a query result is a style overlay (dim the context, emphasize matches and results) that replaces
  or transitions from the previous one; changing it is a style-only invalidation;
- query emphasis, selection and hover are separate, composable states, so a result node can also be
  selected;
- the graph stays visible and interactive while a query runs and after one fails; a failure keeps the
  previous valid overlay and shows a short error.

## Logical results, not physical traces

The overlay shows what the query means: returned vertices, edges and paths, variable bindings, and
relevant property values. It never fabricates provenance the response does not carry; when the
response cannot tell matched elements from returned ones, the two collapse into one class. Storage
reads, index probes and execution order belong to a separate profiling surface, not to the graph
overlay.

## Invariants

- The Rust SDK is the only Gleaph communication layer; the renderer stays Gleaph-agnostic and the
  explorer stays content-agnostic (a demo graph is described by data, not code in the crate).
- Landing and console share behavior, not composition; the landing binary stays small.
- Demos use real Gleaph execution; mocks are for tests only.

## Open

- An arbitrary-query workflow that shares the result presentation.
- Console observability and local analytics, without making the explorer depend on an analytics
  engine.
