---
name: develop
description: Edit raw photos in the open Filmlab app through its MCP tools — exposure, white balance and film looks, masks for skies, skin, people and depth, culling and rating, carrying a look across photos. Use for any task on Filmlab or its photos.
---
# Develop in Filmlab

A raw developer with darkroom and FilmVision film, live in a window the user may watch. Follow their intent; numbers diagnose, the scene decides.

## Workflow

1. `status`; `photos {action: "folder", args: {path}}`; `photos {action: "list"}`. `photo` takes an id or a list, so no photo needs opening unless the user should see it.
2. Look first: `look {mode: "preview"}`, `look {mode: "analyze"}` for numbers, `region: [x0, y0, x1, y1]` (0-1) for full detail.
3. One idea per `edit`: `values` (`guide controls`), `curve` and `film` together. It answers with only the numbers that moved, so don't re-measure; `watch` adds readings.
4. Choosing: `look {mode: "trials"}` shows up to 8 options unsaved; commit one with `edit` and `if_state`. Landing a number: `edit {fit: {control, measure, to | like}}`.
5. Finish with `look {mode: "compare", from: "before", image: "pair"}`, full-detail checks of skin, skies and highlights, and a note of what changed and why.

## Rules

- Each change is one undo step saved to the photo's XMP sidecar.
- Give each change a new `request_id`. If the answer is lost, resend with the same id and `retry: true`; it never runs twice.
- An `if_state` conflict means the photo changed: read it again. After losing context, read `status` state.
- Profiles are the user's: save or delete only when asked. Carry looks with `edit paste`.

## References

[references/film.md](references/film.md) film · [references/curves.md](references/curves.md) tone curve · [references/masks.md](references/masks.md) skies, skin, people, depth · [references/crop.md](references/crop.md) crop · [references/metrics.md](references/metrics.md) numbers · [references/batch.md](references/batch.md) paste, cull, profiles, export

Live: `guide controls`, `guide film` (stocks), `guide schema <prefix>`.
