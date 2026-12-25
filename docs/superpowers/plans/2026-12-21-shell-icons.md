# Shell icons and the Start menu restyle — Implementation plan

Spec: `docs/superpowers/specs/2026-12-21-shell-icons-design.md`. One commit
per task. Gates after every task: `cargo fmt --all`, `cargo clippy
--workspace --all-targets -- -D warnings`, and the touched crates' tests;
the whole suite (`cargo gc nextest run --workspace`) at the end. Every new
test is mutation-checked (break the code it guards, see it fail).

## Task 1 — extract `icedtea-icons`

- New crate `icons/` (`icedtea-icons`): `ui/src/icons/{lookup,render,symbolic,theme}.rs`
  move verbatim; the old `ui/src/icons/mod.rs` minus `builtin` becomes
  `icons/src/lib.rs`.
- `Rgba` moves from `ui/src/css/value/color.rs` to `icons/src/color.rs`;
  `ui` re-exports it there (`pub use icedtea_icons::Rgba`), so the CSS
  engine and the icon engine share one type.
- `Palette::from_style` reads CSS, so it stays in `ui` as the
  `PaletteFromStyle` extension trait (`ui/src/icons/mod.rs`), with its five
  tests. `ui::icons` re-exports the crate (`pub use icedtea_icons::*`) plus
  `builtin`.
- `IconTheme::render_path`, `Palette::key` and `svg_parse_logged` become
  `pub` (the toolkit's paint code calls them across the crate boundary).
- The `mini-icon-theme` fixture moves to `icons/tests/fixtures/`; `ui`'s
  tests point there.
- Tests: the moved suites run in the new crate unchanged; the whole `ui`
  suite stays green (no behaviour change).

## Task 2 — app id to icon

- `icons/src/desktop.rs`: a minimal, bounded `.desktop` reader for the keys
  icon resolution needs (`Icon`, `StartupWMClass`, `Hidden`), the XDG
  application dirs, and `AppIcons` (an index keyed by lower-cased desktop id
  and `StartupWMClass`, rescanned when the dirs' mtimes change).
- `AppIcons::icon_for(app_id, theme)`: desktop id match → WM class match →
  `app_id` itself if the theme has it → `application-x-executable`.
- The launcher's own `DesktopEntry` already parses `StartupWMClass`
  (`wm_class`) and keeps its richer parser; `AppIcons` is the one resolver
  for app ids (panel, compositor, notifications).
- Tests (fixture XDG dir): id match (case-insensitive, `.desktop`
  stripped), WM-class match, a bare icon name, the generic fallback, a
  rescan after a new file.

## Task 3 — Start menu restyle (mockup Option A)

- `shell/src/launcher_view.rs`:
  - `spec()` grows by `SHADOW_INSET` (24 px) right and top; the input
    region is the 640×600 panel.
  - `view()`: `#launcher_panel` inside the surface; the rail (48 px,
    bottom-aligned) holds the user avatar, Files, Settings and Power as
    icon-only buttons with accessible names; `rail_power()`'s row is
    removed; Power opens a `PowerMenu` popup through the context-menu path
    with five icon rows (the logout-arm confirmation stays).
  - Search gets a leading `edit-find-symbolic`.
  - The header row: "Pinned" left, "All apps ›" right (a flat button).
  - Pinned apps render as a 4-column tile grid (96 px tiles, a 32 px app
    icon top-left, the label bottom-left); lists use 24 px icons.
- `shell/style.css`: `#launcher` rules for the panel, rail, tiles, rows,
  flyout; all flat (no Adwaita bevel); hover `#26262e`; the accent focus
  outline. Padding and box spacing only, no margins on box children.
- Tests (`shell/src/launcher_view.rs`, `shell/tests/launcher.rs`): the rail
  has four icon buttons with accessible names; the power flyout lists five
  actions and each dispatches; pinned tiles carry 32 px icons in a
  4-column grid; the shadow inset is outside the input region; existing
  keyboard-navigation tests stay green.

## Task 4 — panel and taskbar icons

- `shell/data/icons/hicolor/scalable/apps/icedtea-start-symbolic.svg` (an
  original tea cup with an ice cube); installed by
  `vagrant/provision-build.sh`; the panel also finds it from the source
  tree for tests via the theme's extra roots.
- `shell/src/panel.rs`: `start_button` shows the logo (accessible name
  "Start"); `windows` puts a 16 px app icon (Task 2) before each title and
  collapses crowded buttons to the icon with a tooltip; `clip_button`
  shows `edit-paste-symbolic` (accessible name "Clipboard").
- Tests: the logo and clipboard icon nodes exist with their accessible
  names; a window button carries the icon `AppIcons` resolves; a crowded
  taskbar collapses to icons.

## Task 5 — compositor title-bar icons

- `compositor` depends on `icedtea-icons`.
- `compositor/src/state.rs`: `ensure_button_glyphs` renders
  `window-minimize-`, `window-maximize-`, `window-restore-` and
  `window-close-symbolic` at 16 px into the existing premultiplied button
  cells (falling back to the current font glyph when the theme lacks the
  icon); a maximized window draws `window-restore-symbolic`.
- A per-window 16 px app-icon raster (`AppIcons` from Task 2), memoised
  like `title_rasters` and keyed by icon name, placed 8 px from the bar's
  left; the title raster starts after it.
- Tests: the icon cells are non-empty and memoised; a maximized window
  uses the restore cell; the app icon raster is memoised and the title
  starts right of it; a palette change invalidates both.
