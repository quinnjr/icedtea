# Windows-10-style Start menu — Design

**Date:** 2026-09-21
**Status:** approved in brainstorming; awaiting implementation plan.
**Parent:** `2026-08-20-icedtea-de-roadmap.md`.
**Supersedes:** the launcher layout in `2026-09-19-de-session-vm-design.md` §3
only insofar as the panel's Start *button*; the launcher surface itself is this
document's subject.

## Goal

Make the Start menu read as a **Windows 10 Start**: a fixed, icon-led panel with
a pinned app grid, resizable grouped tiles, a toggleable A–Z app list, a
search-first results mode, and right-click context menus — replacing today's
search-first rail-and-tiles box. The launcher's *brain* (ranking, recency,
pins, tiles, providers, power) already exists and is tested; this work adds the
Win10 **structure**, the **icon rendering** the launcher never had, and the
**context-menu** interaction, plus the one feature that genuinely reaches
outside the launcher: pinning an app to the taskbar.

Three outcomes define success:

1. **Structure** — the panel is recognisably Win10 Start: 640×600, left icon
   rail, pinned grid + grouped resizable tiles, `All apps ›` A–Z list,
   search-first results, sections above the grid when the query is empty.
2. **Interaction** — right-click is a first-class path: app rows and tiles each
   open a context menu with the actions the repo can actually back.
3. **No regressions** — the existing launcher model tests (ranking, recency,
   pins, tiles, providers, power, keyboard navigation) keep passing unchanged;
   the new behaviour is additive.

## Non-goals

- **No live tiles.** Tiles are a fixed icon + label; there is no feed, no
  animation, no "turn off live tile" item (the menu omits it rather than
  shipping a visible no-op).
- **No Uninstall.** No package-manager integration exists, the compositor has
  no install/uninstall cache-invalidation story, and a destructive
  distro-specific verb does not belong behind a launcher click.
- **No acrylic/blur.** The panel uses the same dark chrome the bar does
  (`rgba(20,20,24,0.96)`); there is no compositor blur path and this design
  does not add one.
- **No search-box voice/mic affordances**, no Cortana analogue, no "recommended
  files" beyond the existing files provider's results.
- **No drag-to-reorder of the pinned grid** in this pass (the tile store has
  `reorder`, but wiring DnD into the new grid is its own change); drag is
  carried by the tile pane only if it already works there.

## Background: today's launcher (observed)

- `shell/src/launcher_view.rs` (~2500 lines) renders `view(m)` as one vertical
  `box_`: `search_box`, then `body` (a horizontal split of `left_rail` — pinned
  rows above an `All` results list — beside a `tiles_pane`), then an optional
  status label, then `power_row()`.
- `spec(bar_position)` is a `Layer::Top` surface, anchored `Left|Bottom` (or
  `Left|Top`), `exclusive_zone: 0`, `KeyboardInteractivity::Exclusive`,
  `LAUNCHER_SIZE = (400, 500)`, namespace `icedtea-launcher`.
- `LauncherModel` carries the real state: `index: DesktopIndex`, `pins:
  PinStore`, `tiles: TileStore`, `recency: RecencyStore`, `query`, `selected`,
  `open`, `status`, `logout_armed`, `files: Option<FilesProvider>`, `wm:
  Rc<dyn CompositorCommands>`, and the injected `power_run` / `file_open` /
  `on_persist` seams. `open()` rescans the XDG dirs; `on_persist` writes
  `LauncherConfig` back on every close.
- `launcher/mod.rs` (the pure core): `DesktopIndex::scan/about`, `Matcher::rank`
  (recency-weighted), `RecencyStore::record/adaptive_score`, `PinStore::pin/
  unpin/is_pinned/pinned`, `TileStore::groups/assign/ingest/reorder`,
  `PowerAction` + `power_argv`, and `run_power_command`'s bounded runner.
- `launcher/provider.rs`: `ProviderKind { App, Settings, File }` and
  `SearchResult { kind, id, title, subtitle, score }` — **no icon field**.
- `icedtea-icons`' `entry.rs`: `DesktopEntry { id, name, exec, icon: Option<String>,
  categories, keywords, nodisplay, only_show_in, not_show_in }`. The `icon`
  name is parsed and **never drawn**.
- `registry-schema/src/launcher.rs`: `LauncherConfig { pinned: Vec<String>, tile_groups:
  Vec<TileGroup>, recency: HashMap<String,(u64,u64)> }`.
- `shell/src/taskbar.rs`: `TaskbarModel { windows: Vec<WindowInfo>, workspaces }`
  built purely from compositor updates. `shell/src/panel.rs`'s `windows(m)`
  renders one button per live window. **Nothing pins an app that is not
  running.**
- Icons are feasible: `ui/src/widgets/image.rs` exposes `image(IconRef)` →
  `IconTheme::render` → `paint::icon::paint_icon`, and `IconTheme` is already
  constructed in `ui/src/widgets/headless.rs`. The launcher simply never used
  it.

## Architecture

### 1. Panel shape

`LAUNCHER_SIZE` grows to **`(640, 600)`**; `spec()` is otherwise unchanged
(same layer, anchors, exclusive zone, keyboard interactivity, namespace). The
bigger surface is the only geometry change the surface needs; everything else
is inside `view()`.

`view(m)` becomes three stacked regions inside `#launcher`:

1. **Top strip** (`#launcher_top`) — the search box (`#launcher_search`,
   unchanged builder, placeholder `Search applications`) stretched across the
   width, and a **user chip** (`#launcher_user`) at its trailing edge: a
   circular initial from `$USER`'s first letter plus the user name. The chip is
   display-only in this pass (no menu); it exists because Win10's Start has it
   and the panel otherwise reads as a plain list.
2. **Middle** (`#launcher_body`) — a horizontal pair:
   - **Left rail** (`#launcher_rail`) — a narrow icon column on the far edge,
     bottom-aligned: the user's folders (below), **Files** (`xdg-open` on
     `$HOME`), **Settings** (`spawn_settings`'s existing path). **Power** is pinned to the rail's
     **bottom** (its own `#launcher_power` block inside the rail column), so
     the power row leaves the panel's bottom edge.
   - **Content** (`#launcher_content`) — one of three views, exclusive, driven
     by `model.mode` (below): the pinned grid + tiles, the A–Z list, or the
     ranked results.
     The **folders** are Documents, Downloads, Music, Pictures and Videos, as
     `user-dirs.dirs` of xdg-user-dirs has them: those that are not switched off
     (set to `$HOME/`) and exist, under the names that they have on the disk.
     Without that file it is those with the usual English names. They open like
     Files, and a search finds them. If `xdg-open` reports within 10 s that it could not
     open something (its codes 2 to 5: it is gone, no
     program could open it, that program failed, it may not be read), the menu that is open by then has it as its
     status line; most often there is none, as the menu closes at the click, and then it is a
     notification. They are read anew each time the menu opens,
     on threads of their own, as are the files to search: the menu opens with both
     as they were the last time, and a folder
     that does not answer within a second (a network disk) is left out until it
     does. With all of them the rail takes some 420 px of 600. A screen that is too
     low for the menu cuts off its top (with the bar at the bottom), and then
     the avatar goes first, and the folders from Documents down.
3. **Status** (`#launcher_status`) — the existing optional line, unchanged,
   rendered as the last child after the body when `m.status` is `Some`. With
   Power moved into the rail it is the panel's only bottom-edge content, so it
   occupies the place the power row used to.

### 2. Modes

`Mode { Pinned, AllApps, Results }`, a field on `LauncherModel`:

- **`Results`** is entered automatically whenever `query` is non-empty and left
  when it is cleared; it renders the existing ranked `results()` list (Apps,
  Settings, Files) as rows — today's `All` list, re-housed. The first one is
  marked until another is selected, so the first Down goes to the second. The `All apps ›`
  toggle is not offered here.
- **`Pinned`** is the default empty-query view: a header row (`Pinned`, and an
  `All apps ›` control that switches to `AllApps`), then — when the query is
  empty — two derived sections **Recent** and **Most used**, then the
  **pinned app grid** and the **tile pane**. As long as nothing is pinned, all
  apps are there as tiles instead, and the header says `Apps`; with the first
  pin they are the list under `All apps`.
- **`AllApps`** replaces the middle content with a single scrollable A–Z list:
  one header per starting letter, one row per app in `DesktopIndex` order. A
  back control (`‹ Back`) returns to `Pinned`. The existing **letter jump**
  (single letter selects the first app starting with it) stays valid here, and
  moves out of the old `left_rail` closure into the A–Z list.

Mode transitions are pure folds over `Msg`; `mode` never persists.

### 3. Derived data

Two derived collections, rebuilt when the index rescans (the same
`scanned: (usize, Option<SystemTime>)` trigger `open()` already uses):

- `sections: Vec<AppSection>` where `AppSection { title: &'static str, ids:
  Vec<String> }` and the titles are `"Recent"` (the highest
  `RecencyStore` *last-seen* sequence numbers — the store keeps a monotonic
  `seq`, not wall-clock time, so "recent" is "most recently recorded") and
  `"Most used"` (the highest `adaptive_score`s), each capped to a fixed small
  count. Empty when the store is empty, so a fresh install shows no headers
  rather than empty ones.
- `alphabet: Vec<(char, Vec<String>)>` — apps grouped by the uppercased first
  character of `name`, in `DesktopIndex` order, letters in ascending order.
  Non-alphabetic names bucket under `'#'` last.

Both are pure functions of `DesktopIndex` + `RecencyStore`, so they are unit
tested without a compositor.

### 4. Tiles

`tiles_pane` is rebuilt as a **grouped grid**: one section per `TileGroup`, a
header with the group name, then its tiles laid out in a row-major grid where a
tile of size `n` occupies `n` columns, or the whole row when there are fewer.
A tile is a button carrying an icon
(`image`) plus its label, its `TileGroup` size driving its width; `tile.active`-
class selection and the existing keyboard index space are preserved. The tiles
pane keeps whatever DnD it has today; this design adds no new drag behaviour.

**Arrow keys.** All that is shown is one order, from top to bottom: the tiles,
"Recent", "Most used", "All apps". Up and Down go through all of it line by line,
from pane to pane, and stop only at its first and last line; in a row of tiles
they go to the nearest one, the last where that row is shorter. With nothing
selected Down starts at the first line and Up at the last, and in a search both
go on from the best match, which is marked. Left and Right go through tiles in
reading order, from the end of one row to the start of the next and on into the
neighbouring pane, and in a list they jump to the start of the next pane; in a
search they too go on from the best match.
Tab and Shift+Tab go on and back from the selected row, and the arrow keys from
what those came to; while a search is typed the search box keeps the keyboard
until one of them leads to a row.

**Selection and focus.** An app can be shown several times: as a tile, under
"Recent" or "Most used", and in "All apps". Each of these is a row of its own.
- There is one selection, which is one row and not an app, and only that row is
  marked. There is one focus, and if it is on a row, that is the selection.
- The arrow keys and Tab go through all rows in the order shown. The arrow keys
  and letters move the selection, and the focus follows; Tab and the pointer
  move the focus, and the selection follows. While a search is typed the
  selection moves alone. A letter that no app begins with does nothing.
- When the lists change, the selection stays on what Enter would open: on the
  same row, or on another one of that app if the row is gone.
- The menu scrolls to the selection after an arrow key, a letter that finds an
  app, and a change of the lists, and Tab scrolls to what it comes to. The
  pointer never scrolls to anything.
- An app is a tile once, in the first group that has it.

**No tile resizing.** `TileGroup` carries a single `size` for the whole group
(`registry-schema/src/launcher.rs`), and there is no per-tile size anywhere in the schema, so
a Win10-style per-tile Resize cannot be expressed without a storage change.
Rather than ship a Resize that would resize a tile's neighbours, the tile
context menu omits Resize entirely; tiles render at their stored `group.size`
as they do today. Per-tile sizing is a candidate for its own spec (it is a
config-schema change with a migration path for the live redb).

### 5. Context menus

One popup mechanism for both targets, on the `Cmd::OpenPopup` path the
clipboard popover already uses (a `PopupKey`, a view payload, `PopoverOpened` /
`PopoverDismissed`). `LauncherModel` gains `menu: Option<ContextMenu>`:

```rust
struct ContextMenu {
    target: MenuTarget,               // App { id } | Tile { id }
    anchor: (f64, f64),               // window-frame click point, for the positioner
}
```

`ContextMenu::anchor` is a plain window-frame point rather than a
`PopupAnchorPoint` (`ui/src/view/cmd.rs`): `PopupAnchorPoint` has only the
`Node`/`Rect` variants, no point variant, so the call site wraps the point in a
1x1 `Rect` (`PopupAnchorPoint::Rect(Rect { x, y, width: 1.0, height: 1.0 })`),
exactly as the panel's clipboard popover does; the popup's `Positioner` then
places the menu there.

**The anchor is in window-frame space, not the handler's node-local space.**
`on_pointer_up_with_button` reports the point in the clicked row's/tile's own
border-box space, while `Positioner::anchor_rect` is window space; the launcher
therefore publishes the clicked row's/tile's border box in window space through
the `App::on_frame` hook (keyed by node id, the panel's `#clip` discipline —
`ui/src/window/mod.rs`'s `Window::allocation`) and lifts the local point by the
clicked node's origin before opening. The publication is on demand, gated by a
shared menu-open cell (the panel's `open_popover_cell` pattern): the hook does
no work while no menu is pending or open, so the All-apps list's hundreds of
rows cost nothing per frame, and the popup opens one frame later from a
`MenuAnchorReady` message once the box is published. Anchoring the raw local
point would place a menu opened near the window's bottom near its top.

`Msg::ContextMenuOpened { target, at, node }` opens it, `ContextMenuDismissed`
closes it, and every action closes it. The menus:

- **App row** — `Open` (`launch`), `Pin to Start` / `Unpin from Start`
  (`PinStore`), `Pin to taskbar` / `Unpin from taskbar` (`taskbar_pinned`),
  `Open file location` (the `.desktop`'s directory through the **existing**
  `file_open` seam — `xdg-open` opens a directory exactly as it opens a file,
  so no new seam is introduced).
- **Tile** — `Unpin from Start` (removes it from the `TileStore`). (No Resize: see §4.)

**Terminal apps.** An entry with `Terminal=true` opens in the terminal named by
`/org/icedtea/behavior/terminal` (`foot` unless set, or when blank). The setting
is a command line: the entry's program and arguments follow it as separate arguments, so a
terminal that needs an option for that gets it there (`alacritty -e`). No shell
reads any of it. When that terminal is not installed the menu says so by name,
unless the app would not start in any other either.
Super+Return (the `spawn:terminal` action, whatever key it is bound to) opens
the same terminal, without a trailing `-e`, `-x` or `--`. Settings has the
command on its Behavior page.

Right-click plumbing: the launcher's rows and tiles already receive pointer
events; a right-button press opens the menu at the click point. No new event
kind is needed — the existing pointer-button path carries the button.

### 6. Taskbar pins (the panel's part)

`LauncherConfig` gains `taskbar_pinned: Vec<String>` (mirrors `pinned`),
persisted through the same `on_persist` write-back. The panel renders
**pinned-but-not-running** apps in its window area as well:

- A pinned app with no live window renders one button whose label is its app
  id — the panel has no desktop index to resolve a display name — and whose
  click calls the compositor `spawn_app` path: the same call
  `LauncherModel::launch` makes, reached from the panel. The panel reuses its
  existing `wm: Rc<dyn CompositorCommands>` seam (the one window commands
  already use) rather than adding a second injected closure, so tests never
  exec.
- A pinned app **with** a live window is not duplicated: the live window button
  is the entry (deduped by app id).
- Duplicate ids in the stored pin list render one button, not two.
- Order: the pinned apps first, in the order they were pinned in, each as its
  button or as its live windows, then all other windows, matching Win10. So the
  button of an app stays where it is when the app starts.

`TaskbarModel` itself is untouched — the panel composes its pinned prefix from
config + the live window list, so no compositor protocol changes.

The prefix is not frozen at login: the launcher supervisor reports each close's
pin list to the panel as `Msg::TaskbarPinsChanged` (through the same panel inbox
`Msg::LauncherClosed` uses), and the panel folds it into
`model.taskbar_pinned`. A pin/unpin made in the Start menu therefore updates the
bar in the session it was made, not at the next login.

## Error handling

- A power action's failure keeps today's behaviour: a launcher status line
  (`m.status`), never a panic.
- A taskbar-pin spawn failure warns and logs (`tracing::warn!`) rather than
  panicking. The panel has no status surface, so it degrades the way
  `Msg::StartClicked`'s dead-supervisor warning does, not the way the
  launcher's status line does.
- A context-menu action on a target that has vanished (a tile whose app left
  the index) closes the menu and sets a status line rather than panicking.
- Write-back failures keep the existing retry-with-backoff and sticky streak
  counter; `taskbar_pinned` joins the same snapshot.

## Testing

- **Pure model (no compositor):** `Mode` transitions (`Pinned ⇄ AllApps`,
  `Results` entered/left on the query); `sections` derivation (recent vs most
  used, capped, empty when the store is empty); `alphabet` bucketing
  (ascending, `'#'` last, by name within a letter).
- **Structural view:** one test per mode asserting the middle content (grid +
  tiles vs A–Z list vs results), the rail's presence with Power at its bottom,
  the `All apps ›` toggle only in `Pinned`, and the sections only when the
  query is empty.
- **Context menus:** the app menu lists exactly the supported set and each item
  dispatches its message; the tile menu lists Unpin; dismissal closes.
- **Panel:** a pinned app appears before the windows of others, running or
  not, and once; a pin reported mid-session re-renders the bar.
- **Pixels:** the new chrome (rail, user chip, group headers, grid) in the
  repo's `widget_pixels` style, dark and light.
- **Regression:** every existing `launcher_view.rs` and `launcher/` test passes
  unchanged; the panel's existing taskbar tests pass unchanged.

## Risks

- **Icon rendering is new to the launcher.** `image(IconRef)` exists but the
  launcher has never driven it; a `.desktop` whose `Icon` is a bare name needs
  `IconTheme` lookup roots, and a missing icon must fall back to a text glyph,
  not an empty box. Bounded to the launcher's row/tile builders.
- **The panel's command surface grows `spawn_app`.** Calling it from the panel
  is a new dependency direction (panel on the compositor command contract,
  already used for window commands); reusing the existing injected `wm` keeps
  tests hermetic.
- **640×600 on small outputs.** The panel is a `Layer::Top` surface with no
  exclusive zone; on an output shorter than 600px it would clip. The VM's
  output is 1920×1080; a genuinely small output is out of scope, but the size
  constant is the one place to revisit.
- **Sections vs ranking.** `sections` and the ranked list are two orderings of
  the same apps; keeping them derived (never stored) is what stops them
  disagreeing.

## Decomposition

The work splits into independently verifiable units:

1. **Model + geometry** — `Mode`, `sections`, `alphabet`, `ContextMenu` state
   and `Msg`s, all unit tested with no compositor.
2. **View rebuild** — the 640×600 three-region layout, rail with Power at its
   bottom, pinned grid, grouped tiles, A–Z list, results re-housing, sections;
   structural and pixel tests.
3. **Icons** — `image`/`IconTheme` in rows and tiles with a text-glyph
   fallback; pixel-tested.
4. **Context menus** — the popup, both action sets, dispatch, dismissal; tests
   for presence and dispatch.
5. **Taskbar pins** — `LauncherConfig.taskbar_pinned`, the panel's pinned
   prefix and `spawn_app` seam, persistence; panel tests.
