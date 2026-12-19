# Film

Expose and balance first, then judge the film. Light contrast, whites and blacks act as film contrast and print or scan levels.

## Physical darkroom

`edit {film: {physical: {stock, output_mode, paper, format, ...}}}`; `physical: null` turns it off.

- Starts from the clean linear raw. Crop, optics, detail, spots and masks stay; digital Light, white balance, Curve, Mixer and Grading are bypassed.
- Stocks: `portra400`, `gold200`, `fuji400h`, `cinestill800t`, `ektachrome100`, `trix400`.
- `output_mode`: `ra4` (optical darkroom print, or slide on a lightbox), `noritsu` (Noritsu HS-1800 scan), `frontier` (Fuji Frontier SP-3000 scan).
- `format`: `mm35`, `mm6x7`, `mm4x5`. `auto_print` is on by default.
- Print controls: `enlarger_ev` (print exposure), `paper_grade` (contrast), `enlarger_cmy` (dichroic filtration). Negative controls: `film_ev` (rating), `push_stops`. `depth_sculpt` shapes light by depth.

## FilmVision LUT film

`edit {film: {negative, print}}`; `negative: null` turns the film off. Ids come from `guide film`.

- Default pairing: Vision3 250D with Print SA1 Kodak 2393.
- `gauge` 16, 35, 65 or 120 sets grain, halation radius and blur for that format: 120 fine, 16 heavy. New film starts at 35. Changing it jumps; it doesn't slide.
- Also `halation`, `grain`, `blur`, `dust`. All fields: `guide schema film`.
