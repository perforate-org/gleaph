# On the web, the graph explorer's backend runs in a dedicated worker

On `gpui_web`, scene ownership, ForceAtlas2 layout and paint-frame construction all ran on the browser main thread, so beyond a couple of thousand nodes input and compositing froze. A `FrameSource` seam lets a view take its `PaintFrame` either from the synchronous in-process build (the default, and the only mode natively and in tests) or from a dedicated worker. The worker owns the scene, layout stepping and paint-geometry build. The main thread keeps rendering, label measurement, input, and hit testing against a position snapshot shipped with the last frame. Frames cross as `PaintFrameWire`: structure-of-arrays planes in transferable buffers, not structured-cloned objects. Pan and zoom transform the last frame immediately while the worker rebuilds. Since ADR 0103 this applies to the landing demo; the console uses the `graph-view-core` host.

## Considered Options
- Status quo plus level-of-detail tuning: serial main-thread work still grows with the graph and input still freezes.
- wasm threads on the main thread: unlocks the existing rayon phases but still saturates the main thread.
- GPU compute for layout and rendering: the largest rewrite, and GPUI's web renderer is not wgpu-based.

## Consequences
- Hover and drag targets can be one frame stale during fast motion, and drags make a round trip to the worker.
- The worker keeps only the latest interaction snapshot and drops older ones, while scene mutations queue in order and are never dropped.
- Running the existing rayon phases inside the worker would need SharedArrayBuffer, so the demo host would have to serve COOP/COEP headers, and COEP blocks every cross-origin resource that does not opt in.
