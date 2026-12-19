# Many photos

## Carry a look

- `edit {paste: {from, groups?, amount?, match?}, photo: [targets]}` puts a look on other photos without a profile and keeps each photo's own exposure and white balance. `groups` defaults to `look`; `amount` 1-200 (film stocks switch at 50).
- `match: ["exposure", "wb"]` also fits exposure and white balance to the source. Use it only for the same scene and light.
- Check the targets beside the source in one contact sheet: `look {mode: "preview", photo: [ids]}`. Fix any that stand out.

## Cull

- Look a dozen at a time in contact sheets; look at one alone, with a region, only to check focus or eyes. Put near duplicates in one sheet before choosing.
- `photos {action: "flags", args: {ids, flag?: pick | reject | none, rating?: 0-5, label?}}`. Reject missed focus, blur, closed eyes and duplicates.
- `photos {action: "list", args: {filter: "picks"}}` reads them back.

## Profiles

The user's saved looks. `profiles list`; `profiles apply {photo?, id | name, amount?: 0-200}`. Save or delete only when the user asks.

## Export

`photos {action: "export", args: {...}}` never overwrites:

- `ids?` (default the open photo), `format?: jpeg | png | tiff`, `bit_depth?: 8 | 16`, `quality?: 1-100` (90)
- `color_space?: "srgb" | "displayP3" | "adobeRgb"` (exactly these spellings)
- `long_edge?`, `sharpen?: none | screen | matte | glossy`, `sharpen_amount?: low | standard | high`
- `metadata?: all | copyright | none`, `remove_location?: bool`
- `folder?` (default `<photo folder>/Exports`, made if missing), `name?` (one photo only)
