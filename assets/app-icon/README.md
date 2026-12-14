# App icon

`glitcherz-icon.svg` is the artwork of record: a mirror-Z mark with the letter
punched out of a gold tile. Edit a copy in Inkscape, then fold the change back
into these files (they are kept as flat single-path SVGs so an inlined copy in
HTML cannot collide on clip-path or gradient ids).

| File | Role |
| :--- | :--- |
| `glitcherz-icon.svg` | shipped mark: gold gradient plate, near-black letter |
| `glitcherz-icon-ink.svg` | alternate: ink plate, amber letter |
| `glitcherz-icon-mono.svg` | `currentColor`, no plate — tray / menu bar / about panel |
| `glitcherz-icon-flat.svg` | control version, straight diagonal instead of the kink |
| `glitcherz-icon-small.svg` | 24-grid hint used for 16/24/32, not a scaled copy |

Rebuild every raster after touching a vector:

```
python build_icons.py      # png/{16..512}, glitcherz.ico, glitcherz.icns, window-icon-64.rgba
```

`build_icons.py` reads two pre-rasterised sources, both of which have to be
regenerated with an SVG rasteriser when the art changes:

- `glitcherz-icon-1024.png` — from `glitcherz-icon.svg` at 1024 px
- `glitcherz-icon-small-768.png` — from `glitcherz-icon-small.svg`, 24-grid × 32

`window-icon-64.rgba` is straight-alpha RGBA, not a PNG: `egui::IconData` takes
raw bytes only (see `window_icon()` in `crates/glitcherz-ui/src/lib.rs`).
`glitcherz.ico` is stamped into the executable by `crates/glitcherz-app/build.rs`,
and `glitcherz.icns` is copied into `GlitcherZ.app/Contents/Resources` by the
release workflow.
