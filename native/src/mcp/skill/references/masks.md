# Masks

Inspect, try, commit. Nothing writes history until `edit`.

## Inspect

`look {mode: "mask"}` lists masks. `args: {id}` gives coverage, bbox and soft-edge share; `detail: true` adds components and refiner. Add `overlay` for a PNG cropped to the mask (≤512 px; `focus: "frame"` for all of it):

- `on_black`: halos on bright sky and hair. `on_white`: dark halos, skin gaps.
- `rubylith` / `rubylith_bw`: placement and bleed. `matte`: soft alpha. `contour`: the edge.

## Find the subject

- `look {mode: "people", args: {labels: true}}`: `people` numbered 1, 2, ... left to right, and `people_rev`. Pass `people_rev` back so a changed detection fails instead of picking someone else.
- `look {mode: "depth", args: {points: [[x, y]], map: true}}` returns `z` (0 near, 1 far). Only metric maps include metres `m`. Sample `z` before setting a depth band.

## Sources

- `{kind: "portrait", person: 1 | "all", people_rev, target}`; target `person`, `face_skin`, `body_skin`, `hair`, `eyes`, `eyebrows`, `lips`, `teeth`, `neck`, `ears`, `clothes`.
- `{kind: "sam3", text?, points?, exclude?, box?, scope?: part | whole | broad}`: anything named or pointed at.
- `{kind: "depth", lo, hi, feather?}`: a band of `z`.

Edge: `edge: {shift, feather, refine: {method: auto | off | guided | vitmatte, amount}}`, applied shift → refine → feather. `vitmatte` for hair, fur, foliage; `guided` for hard edges.

## Try, then commit

1. `look {mode: "compare", image: "pair", args: {patch, overlay: "on_black"}}` returns the alpha change and a `trial` (`"mT..."`), saving nothing.
2. Recheck: `look {mode: "mask", args: {trial, overlay: "on_white"}}`.
3. `edit {action: "mask", args: {trial}}` commits it as one undo step, or send `args: patch` directly.

A patch gives `id?` (none: new), `delete?: true`, `name?`, `visible?`, `invert?`, `source?`, `edge?`, `values?` for the local grade (`{exposure: 0.4}`), and `components?: [{op: "add"|"subtract"|"intersect", source, invert?} | {op: "set", component, source?, invert?, combine?} | {op: "delete", component}]`. Without values a mask changes no pixels.

Coordinates: `bbox` and `region` are 0-1 of the cropped frame; `people` boxes, `sam3` `points`/`exclude`/`box`, and `depth` `points` are 0-1 of the uncropped photo.

Linear, radial and range masks: `guide schema command.mask`.
