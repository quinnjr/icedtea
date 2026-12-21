# Shell icons and the Start menu restyle — Design

**Date:** 2026-12-21
**Status:** proposed; awaiting approval.
**Parent:** `2026-08-20-icedtea-de-roadmap.md`.
**Builds on:** `2026-09-21-win10-start-menu-design.md` (structure stays; this
document replaces its look) and the B3 notification popups branch.
**Mockup:** "icedtea start menu redesign" canvas, Option A (chosen).

## Goal

Icons throughout the desktop, from one source, plus a Start menu that looks
designed rather than assembled from stock buttons. Today the toolkit has a
complete freedesktop icon engine (`ui/src/icons`: theme lookup, PNG/SVG,
symbolic recolouring) and Adwaita is installed, but nothing in the shell uses
it: the panel's `start` and `clip` are words, taskbar buttons have no app
icon, the launcher's rail and power actions are text buttons, and the
compositor's title bars draw hand-made glyphs.

Success is:

1. **One icon vocabulary.** Interface icons are Adwaita `-symbolic` icons,
   recoloured to the surrounding text colour; app icons are the app's
   `.desktop` `Icon=` from the installed theme chain (user theme, Adwaita,
   hicolor). The only custom asset is an icedtea logo for the Start button.
2. **The Start menu matches mockup Option A.**
3. **No regressions:** existing launcher, panel, compositor and notification
   tests keep passing; every new behaviour has tests.

## Non-goals

- No bundled icedtea icon set beyond the logo (Adwaita symbolic was chosen
  over a custom set and over Papirus).
- No icon-theme picker in Settings (the toolkit already honours
  `gtk-icon-theme-name` from `settings.ini`).
- No live tiles, tile resizing or drag-to-reorder (unchanged from the Win10
  spec).
- No compositor-side window shadows (only the launcher's own surface draws
  its shadow).

## Architecture

### 1. `icedtea-icons` crate

The compositor rasterises its title bars itself and does not depend on
`icedtea-ui`; pulling the whole toolkit into it for icons is the wrong
direction. The icon engine's coupling to the toolkit is small (`Rgba`,
`Rect`, `fill_paint`), so `ui/src/icons/{theme,lookup,render,symbolic}.rs`
move into a new workspace crate `icedtea-icons`, with its own minimal colour
and rect types. `ui` re-exports it under `ui::icons` so no call site changes.
`builtin.rs` (GTK's code-drawn check/radio shapes) stays in `ui`.

The crate's API:

- `IconTheme::from_env()`: the theme chain from `settings.ini`, then
  Adwaita, then hicolor.
- `IconTheme::lookup(name, size, scale) -> Option<IconFile>`.
- `render(&IconFile, size, scale, fg: Option<Rgba>) -> Option<Pixmap>`.
  `fg` recolours symbolic icons and is ignored for full-colour ones.
- A bounded per-process cache keyed by `(name, size, scale, fg)`.

### 2. App id to icon

`app_icon(app_id) -> Option<String>` in a new `shell/src/apps.rs`, shared by
the launcher, panel and notifications:

1. A `.desktop` entry whose id matches `app_id` (case-insensitive, with
   `.desktop` stripped), or whose `StartupWMClass` matches: its `Icon=`.
2. Otherwise `app_id` itself if the theme has an icon by that name
   (`foot`, `org.gnome.Nautilus`).
3. Otherwise `application-x-executable` (the theme's generic app icon).

It reuses `DesktopIndex` (`shell/src/launcher/mod.rs`), which gains
`StartupWMClass` parsing. The panel holds its own `DesktopIndex`, rescanned
on the same XDG-directory mtime trigger the launcher uses.

### 3. Start menu (Option A)

Layout and behaviour follow the Win10 spec; the look changes:

- **Surface.** `LAUNCHER_SIZE` grows by a 24 px shadow inset on the right and
  top (the layer surface draws its own shadow). The input region is the
  640×600 panel only, so clicks in the shadow reach the windows beneath.
  Panel: `#18181d`, a 1 px `rgba(255,255,255,.08)` border, and a box-shadow
  of `0 4px 20px rgba(0,0,0,.55)`, which fades out within the inset (the
  mockup's `0 16px 48px` would be cut off there).
- **Rail** (48 px, `#121216`), bottom-aligned, icon-only with tooltips and
  accessible names: user avatar (initial disc, `#3a5a8a`), Files
  (`folder-symbolic`), Settings (`preferences-system-symbolic`), Power
  (`system-shutdown-symbolic`).
- **Power flyout.** Power opens a popup (the context menu's `Cmd::OpenPopup`
  path) listing Lock, Log out, Suspend, Restart and Shut down, each with its
  symbolic icon (`system-lock-screen-`, `system-log-out-`, `weather-clear-night-`,
  `system-reboot-`, `system-shutdown-symbolic`). The existing logout-arm
  confirmation stays. The old power row is removed.
- **Search.** A 38 px field, `#24242c`, with `edit-find-symbolic` leading and
  a 2 px accent underline (`#6b9bd8`) while focused.
- **Header.** "Pinned" left-aligned (14 px, 600 weight); "All apps ›" a small
  flat button right-aligned in the same row. All apps shows "‹ Back" in the
  same place.
- **Pinned tiles.** A 4-column grid, 8 px gap; each tile 96 px tall, `#24242c`
  with a 4 px radius, the 32 px app icon top-left and the label bottom-left
  (single line, ellipsised). Hover lightens; keyboard selection uses the
  accent outline instead of today's bold blue fill. Tile groups render the
  same grid under their group header.
- **Lists** (Most used, Recently added, All apps, search results): 40 px rows,
  a 24 px app icon, the name; result rows keep their subtitle in secondary
  text (`#a0a0aa`). A–Z letter headers are 12 px secondary text.
- **Flat controls.** Every launcher control is styled by the shell
  stylesheet (no Adwaita button bevel/gradient inside `#launcher`): a
  transparent background, `#26262e` on hover, and the accent focus ring.

### 4. Panel and taskbar

- **Start button:** the icedtea logo (`icedtea-start`, a symbolic SVG shipped
  in `shell/data/icons/hicolor/scalable/apps/` and installed into hicolor)
  in place of the word `start`; the accessible name stays "Start".
- **Window buttons:** a 16 px app icon (section 2) before the title.
  Collapsed buttons (when the taskbar is crowded) show the icon alone, with
  the title as tooltip and accessible name.
- **Clipboard:** `edit-paste-symbolic` in place of `clip`.

### 5. Title bars (compositor)

- Minimise, maximise/restore and close use `window-minimize-symbolic`,
  `window-maximize-symbolic`/`window-restore-symbolic` and
  `window-close-symbolic`, rendered through `icedtea-icons` at 16 px and
  recoloured to the title text colour (focused and unfocused).
- A 16 px app icon (the same lookup, compositor side: `DesktopIndex`'s parser
  moves into `icedtea-icons` as `desktop::app_icon`, so the shell and
  compositor share one implementation) sits 8 px from the left of the title
  bar, the title text shifted to follow it.
- Rasters are memoised like `title_rasters`, keyed additionally by icon name
  and colour; a theme change (palette reload) invalidates them.

### 6. Notifications (B3 branch)

The card's icon already resolves from `app_icon`/`image-data`. It switches
its theme lookup to `icedtea-icons` and its app fallback to section 2's
`app_icon`, so a notification with no `app_icon` still shows the sending
app's icon instead of the letter glyph. This lands on
`feature/b3-notification-popups` after this crate exists, or with B3's merge
order reversed. The B3 review loop is not interrupted for it.

## Testing

- `icedtea-icons`: the existing icon tests move with the code. New tests
  cover the cache key (a recolour is a different entry) and the
  `StartupWMClass` match.
- `app_icon`: a desktop id match, a WM class match, an `app_id` that is
  itself an icon name, and the generic fallback (fixture XDG dirs).
- Launcher: view tests assert the rail has four icon buttons with accessible
  names, the power flyout lists five actions and dispatches each, tiles carry
  icons, and the shadow inset is excluded from the input region. The gallery
  and visual gate gain a Start-menu capture compared against a reference.
- Panel: the start logo and clipboard icon render; a window button carries
  its app's icon; a crowded taskbar collapses to icons with tooltips.
- Compositor: title-bar icon and glyph rasters are memoised and invalidated
  by a palette change; the title text shifts right by the icon's width.
- Manual check in the VM through `vagrant/verify.sh`, which gains a Start
  menu screenshot.

## Order of work

1. Extract `icedtea-icons` (no behaviour change; the whole suite stays green).
2. `app_icon` and `StartupWMClass`.
3. Start menu restyle and power flyout.
4. Panel and taskbar icons.
5. Compositor title-bar icons.
6. B3 notification alignment (on the B3 branch).
