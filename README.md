# Filmlab

Filmlab is a macOS photo editor that makes raw files look like film. In Develop, set **Film → Process** to
**Physical** and choose Portra 400, Gold 200, Pro 400H, CineStill 800T, Ektachrome E100 or Tri-X 400.

The physical process starts with linear light from LightCraft. It models lens scatter, exposure of the
emulsion layers, halation, development and grain. Choose RA-4 for a print or a slide on a lightbox, or
Noritsu or Frontier for a scan. These are approximations of film and lab processes. Film format controls
the scale of grain and diffusion. Filmlab seeds grain from the source file's bytes. Renames and sidecar
edits keep the same seed. Rewriting embedded metadata can change it.

You open a folder and edit in place. Edits go into XMP sidecars next to the originals, and exports land in an
`Exports` folder beside them. The interface is GPUI with Liquid Glass, and the film stage runs on the GPU
through wgpu and Metal.

## Requirements

- macOS 26.
- [mise](https://mise.jdx.dev), which installs the Rust and Node versions pinned in `mise.toml`.

The six Physical stocks are built in. The optional **LUT** process uses FilmVision Pro installed in
DaVinci Resolve. Filmlab reads its LUTs from
`/Library/Application Support/Blackmagic Design/DaVinci Resolve/LUT/FilmVision Pro`. Set `FILMVISION_DIR` to
read them from somewhere else. FilmVision Pro has its own license, so this repo doesn't include the LUTs.

## Build and run

```sh
mise install
scripts/setup.sh
cd native && cargo run --release
```

`scripts/setup.sh` points Git at the hooks in `.githooks`.

## Check

`scripts/check.sh` runs clippy with warnings denied and the tests for both crates. The pre-push hook runs it too.

`engine/tests/parity.rs` exports a Ricoh GR III raw to PNG and compares it with LightCraft desktop's render of the
same settings. Every pixel has to match. `scripts/fixtures.sh` downloads that raw from
[raw.pixls.us](https://raw.pixls.us), where it's released as CC0, and checks its SHA-256.

`engine/tests/darkroom.rs` checks the physical process on a real raw file. It also measures diffuse RMS
granularity on uniform patches through a simulated 48 µm aperture at grain strength 1.0. The targets are
17 for [Tri-X 400](https://www.kodakprofessional.com/sites/default/files/wysiwyg/pro/resources/f4017_TriX.pdf#page=6)
and 4 for [Pro 400H](https://asset.fujifilm.com/www/au/files/2020-09/f9ca811fa0f0b92fbaebc3547fb2c56c/films_pro-400h_datasheet_01.pdf#page=7)
at a density of 1.0 above base and fog. [Ektachrome E100](https://www.kodakprofessional.com/sites/default/files/wysiwyg/pro/resources/e4000_ektachrome_100.pdf#page=3)
uses a target of 8 at a total visual density of 1.0.

`native/scripts/e2e.sh <photo folder>` runs the app on a copy of a folder, saves screenshots and compares
GPU and CPU renders in two successive runs. Its LUT checks need FilmVision Pro.

## Profile

The release build keeps line tables, so samply and Instruments name Filmlab's own functions:

```sh
cd native && cargo build --release
samply record ./target/release/filmlab
xcrun xctrace record --template 'Time Profiler' --launch -- ./target/release/filmlab
```

Two cargo features add profilers. Neither is in the default or the shipped build.

- `--features profile` sends zones to [Tracy](https://github.com/wolfpld/tracy) 0.14 (`brew install tracy`). Zones
  cover decodes, develop renders, the film stages, export stages, GPU programs, present, thumbnails and MCP tool calls.
  Each GPU pass is a GPU zone, each presented photo frame is a frame, and the heap's allocations are tracked. Run
  `cargo run --release --features profile`, then connect Tracy to 127.0.0.1. `tracy-capture -o run.tracy` records the
  same thing to a file. The client speaks Tracy 0.14's protocol, so update `tracing-tracy` together with the profiler.
- `--features dhat` records the heap with [dhat](https://docs.rs/dhat) and writes `dhat-heap.json` to the working
  folder when Filmlab quits. Open the file in the
  [DHAT viewer](https://nnethercote.github.io/dh_view/dh_view.html) to see the peak and the stacks that allocated it.

## Package

`native/scripts/bundle.sh` builds `Filmlab.app`, a zip and a DMG in `native/target-dist/bundle`. Set
`FILMLAB_SIGN` to your signing identity, or the script signs the app ad hoc.

## Agents

While Filmlab runs, it serves MCP at `http://127.0.0.1:47428/mcp`. Seven tools let an agent open folders and photos,
grade them and export: `guide`, `status`, `photos`, `edit`, `look`, `view` and `profiles`. Each change is one undo
step and goes into the sidecar, the same as an edit by hand. The server only listens on loopback and refuses requests
that carry a browser `Origin` header.

To add it to Claude Code:

```sh
claude mcp add --transport http filmlab http://127.0.0.1:47428/mcp
```

Every edit answers with what it did, in words (brighter, warmer, more texture) and with only the numbers that moved,
so an agent checks its work without a second call. `look` shows photos without changing them: previews, a numbered
contact sheet of several, colourist scopes (tonal zones, hues, skin, clipping, highlight tail, waveform), alternatives
side by side, and `compare`, which diffs any two states of a photo and says where the change is and by how much. A
region renders at actual size, losslessly. `edit` can also fit one control until a measurement hits a target, and
paste one photo's look onto others without saving a profile.

Set `FILMLAB_MCP_PORT` to move it, or `FILMLAB_MCP=0` to turn it off. `node native/scripts/mcp.mjs <tool> '<json>'`
calls one tool from a shell. `node native/scripts/mcp_e2e.mjs <photo folder>` tests the tools against a release build
and checks that every control changes the photo.

## Layout

- `engine/` wraps LightCraft. `engine/src/darkroom/` models the physical process and `engine/vendor/` holds the modified LightCraft crates.
- `native/` is the app. `native/src/film.wgsl` and `native/src/darkroom.wgsl` run the film stage on the GPU. `native/src/mcp/` is the MCP server.
- `scripts/` holds the check, the fixture download and the hook setup.

`engine/` and `native/` are separate Cargo workspaces with their own lockfiles. Run cargo inside the one you're
changing.

## Contributing

Read [AGENTS.md](AGENTS.md) first. It's written for coding agents, and the rules apply to people too. Commits
follow Conventional Commits, like `fix(native): keep the crop inside the frame`, with no Co-Authored-By trailer.
The commit-msg hook checks both, and `scripts/check.sh` has to pass.

## License

Filmlab is under the [MIT license](LICENSE). The vendored LightCraft crates are MIT OR Apache-2.0. Open Runde, the
interface font, ships with its SIL Open Font License 1.1 in `native/assets/fonts/LICENSE.txt`. The Hugeicons icons
are MIT, with their notice in `native/assets/icons/LICENSE.md`.
