# Metrics

All numbers diagnose; none is a target on its own.

## Glance (every edit's answer)

- `p5 p50 p95 p99`: code luma, 0-1.
- `white% black%`: clipped pixels (any channel >= 254; all <= 1).
- `cast_a cast_b`: mean a* b* of near-neutral mid tones. Absent when they cover under 2% of the frame.
- `chroma90`: Lab chroma p90.

A delta shows a number only when it moves at least: luma .001, clip .01%, cast .1, chroma .1. Smaller changes can still show at full size.

`fit` and `watch` also take `p1 p25 p75 mean chroma50`, zone colour `sh.a`, `sh.b`, `mid.a`, `mid.b`, `hi.a`, `hi.b`, and `texture`.

## Scopes

`look {mode: "analyze", scopes: [...]}` returns only those asked for, with the sample size.

- `glance`: as above.
- `zones`: shadows, mid tones, highlights by luma (under .3, .3-.7, over .7). Each: share %, mean luma y, mean a* b*, chroma p90 c90.
- `hues`: each hue sector with at least half a percent of the frame: share, mean hue h, chroma c50 and c90.
- `skin`: against the vectorscope skin line (Cb/Cr, about 123°). With a region on a face it reads every mid tone there; without one, only skin-coloured candidates (walls and wood too). `dh` is the mean angle off the line: negative toward magenta, positive toward yellow-green. `spread` is how far most stray; c50 and c90 are saturation.
- `clip`: R, G, B pixel counts at the top and bottom.
- `tail`: luma p99, p99.9, max, and pixels over .9, .95, .98.
- `wave`: 8 vertical strips' luma p1, p50, p99, left to right.
- `texture`: edge and grain energy, for comparing a region before and after.
- `curve`: the tone curve's points, map, histogram in/out, slope, neutral and notes (see curves.md).
