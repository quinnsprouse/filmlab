# Tone curve

Levels 0-255, applied after the film print, in order: regions (`curve.highlights`, `lights`, `darks`, `shadows`, splits; set through `values`), then `rgb`, then `red`, `green`, `blue`.

## Editing

`edit {curve: ...}` shares one step with `values` and `film`:

- `{rgb: [[in, out], ...]}` replaces the points.
- `{rgb: {"64": "+8", "255": 240}}` moves the point within 3 levels of each input, or adds one on the line.
- `{red: null}` makes a channel linear.
- `{preset: "Medium Contrast"}`: also `Linear`, `Strong Contrast`, or a curve the user saved.

Keep a curve only when the user asks: `profiles save {name, groups: ["toneCurve"]}`. It then shows in the curve menu and as the state's preset.

## Recipes

- Lift shadows: rgb `{"46": 69, "140": 145}`
- Fade blacks: `{"0": 26, "77": 82}`
- Soften highlights: `{"153": 153, "255": 230}`
- Split tone: red `{"158": 168}`, blue `[[0, 18], [128, 125], [255, 237]]`

## Reading the answer

A curve edit adds: tones in as was→now, black, white, and slope at the photo's p10, p50 and p90 (over 1 means more contrast); neutral (a grey's a* b*); notes (banding, flattened, reversal, crossover, matte, highlight edge) with pixel shares. The scene decides.

`look {mode: "analyze", scopes: ["curve"]}` gives points, map, and histogram in and out. With a region (a face, a sky): its in/out p5, p50, p95 and where a point lands. `image: "curve"` draws it from a ghost. Trials and compare take `curve`; fit takes `control: "curve.rgb@128"`.
