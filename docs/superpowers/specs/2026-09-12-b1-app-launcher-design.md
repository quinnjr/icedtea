# B1 App Launcher — Design

**Date:** 2026-09-12
**Status:** approved in brainstorming; awaiting implementation plan.
**Parent:** `2026-08-20-icedtea-de-roadmap.md` (Track B, item B1 — "the highest
everyday-leverage surface and a signature piece of the DE's identity").
**Decisions of record:** full Win7/10 shape in one milestone; bottom-anchored
by default with a top option; launch via the compositor spawn action;
power row routes through the A3 `icedtea-session` CLI (logind backend);
dedicated layer-shell
surface (approach A — not a panel popup or in-bar expander).

## Goal

Give icedtea its first way to start apps besides a terminal: a Windows
7/10 Start-menu-inspired launcher — a bottom-left-anchored layer-shell
panel opened from a Start button on the bar, with search-as-you-type,
pinned + alphabetical All-apps, groupable tiles, recent/frequent apps,
and a power/session row. Keyboard-first, mouse-friendly, themeable via
the toolkit's GTK-CSS.

## Architecture

One new surface in the existing shell process (the panel's own pattern:
`wayland-client` + `wlr-layer-shell` + toolkit `App`):

- **Anchor:** bottom-left when `Appearance.bar_position` is `bottom`
  (the default), top-left when `top`. `Layer::Top`, no exclusive zone
  (overlay — never pushes windows around).
- **Focus:** takes keyboard focus on open; closes on Escape, on
  successful launch, on Start-button toggle, and on a press anywhere
  else. As an exclusive-keyboard layer-shell surface the launcher
  receives no focus-loss event a client can observe, so the compositor
  tells of the press: it emits `PressedOutside` for a pointer button that
  goes down on a window or the empty desktop, on any output, and the
  panel closes the menu. The press does what it does besides. The bar is
  the shell's own, and closes the menu itself for a press anywhere on it
  but the Start button, whose click toggles. A press on a notification
  card, on a panel of another program above the windows (a dock, an
  on-screen keyboard: `wlr` does not say whose a layer surface is) or on
  the words of an input method leaves the menu open, and so do the wheel
  and a drag that begins in the menu. A touch outside does not
  close it yet: `wlr` does not say where a touch was. A
  compositor-driven unmap or kill is covered by the supervisor's
  done-channel reap, which frees the menu slot exactly as a
  self-dismissal would.
- **Start button:** joins the bar's left end and toggles the launcher.
  The bar keeps its existing rest-state gates; the launcher gets its own
  open/closed/rest gates.
- **Super key:** toggles the launcher as the Start button does. The
  compositor has the binding (`start_menu`, by default `Super_L` alone)
  and emits `StartMenuRequested`; the shell opens or closes the menu. A
  lone modifier acts on release, and only if no other key, button, wheel
  or touch came in between, so that Super+arrow and the like do not open
  the menu. Like any shortcut it can be changed or removed, and it does
  nothing on a locked screen or while a client inhibits shortcuts.
- **Typing ahead:** the menu takes a moment to come. What is typed after
  the shortcut goes to its search all the same, in order, and none of it to
  the window that still has the keyboard (`compositor/src/start_menu.rs`).
  - The compositor holds the keys back (`wlr`'s `Runtime::hold_keys`) from
    the shortcut on, whatever that is set to, and hands them over once the
    menu's surface has the keyboard and the shell says it is there. Enter and Escape are among them and do
    what they do in an open menu. If anything else has the keyboard by then,
    such as an open menu that keeps it, the keys are dropped.
  - Only the shell's own menu gets them: a layer surface with the namespace
    `icedtea-launcher`, of the process that has the name `org.icedtea.Shell`
    on the session bus, without a security context. A namespace alone is
    what anyone can say. The bus gives the name to one connection and tells
    the process that connected, and a sandbox may not own it. A
    program outside of any sandbox could take the name before the shell
    does; it could also read the keyboard in other ways. While nobody has
    the name, no key is held.
  - The shell says what came of each shortcut (`StartMenuIs`, with the number
    of the event): `true` once the menu that it opened is on screen, `false`
    when it closes the one that was open. The compositor does not guess: a
    menu may be on its way in or out, and the shell also closes it for a
    popover or a press on the bar. Until the answer the keys are held. After
    `false` they go to the window that was typed into, once the menu's
    surface is gone, or nowhere if something else has the keyboard by then.
    Only an answer of the process with the shell's name to the last shortcut
    counts.
  - The shortcut again drops what was held, and holds anew. A press of a
    button outside of the shell's surfaces or on its bar drops it too, as
    that closes the menu. One on a notification does not.
  - Nothing is held on a locked screen or while a client inhibits shortcuts,
    and a lock drops what is held.
  - The keys are held for 1.5 seconds at most, and dropped after that. In a build
    without optimisation, on software rendering, the menu took 0.25 seconds to
    have the keyboard, 0.6 with each core busy already, and 1.3 at worst with four
    programs to each core. The rest of what is being typed is lost as well, or a
    window would have the end of a word and Enter after it. That ends with a pause
    of half a second, and 5 seconds after the shortcut at the latest: from then on
    it is for the window again. Shortcuts work meanwhile, and a menu that does
    come has what is typed from then on. That the menu has closed after all
    does not end it, unless the window got what was held.
  - The same goes for a menu whose surface goes in the middle of a word, as when
    the shell crashes, or closes it for a press outside while its first letters
    are already typed. What follows Enter, Escape or a press on the menu is for
    whatever has the keyboard next, and after the shortcut the shell says so.
    Space may start a program too, so only a letter after it counts.
  - Whoever presses Escape and types on has all of that in the window. Escape in
    the menu always closes it, unless a popup of the menu with a grab is open.
    So what follows is held until the surface is gone. Right after Enter, Space
    or a press on the menu such a popup may be on its way, and with an active
    input method Escape may be for that: nothing is held then. Nor is what is
    typed after Enter. Before the menu is there the compositor keeps Escape to
    itself, with an input method as well, and signals `StartMenuDismissed`, which
    the shell answers with `StartMenuIs` as it does the shortcut. A second Escape
    right after the first goes nowhere, and a later one is for the window.
  - A click on Start holds nothing. The compositor does not know what a click
    on the bar is for, and a hand on the mouse has yet to get to the keys. The
    shortcut right after such a click, before the menu is there, closes it.
  - An input method that was active for the window lets go of the keyboard as
    the menu gets it. What was held goes to the menu itself then.
- **Pure core** (`shell/src/launcher/`, no Wayland): the `.desktop`
  index, the fuzzy matcher, and the pin/tile/recency stores. The view
  renders what the core returns; every behavior is unit-testable
  without a compositor.

## Position config

`Appearance.bar_position` already exists in the contract schema. This
spec wires it (verifying first whether anything honors it yet):
`bottom` → bar bottom-anchored + launcher bottom-left; `top` → bar top
+ launcher top-left. The launcher anchor derives from the same value —
never its own setting. One knob, two surfaces follow.

## Index + stores

- **Index:** XDG `.desktop` scan (system + user dirs), honoring
  `NoDisplay`, `OnlyShowIn`/`NotShowIn`, `Hidden`, `Type`, localized `Name`, `Exec`
  (field codes stripped for display via the shell's `display_exec`;
  verified against the compositor lookup path — `lookup_app_exec`
  strips field codes via `strip_exec_field_codes` before spawn,
  mirroring the display rule with `%%` unescaped),
  `Icon`, `Categories`. Rescanned on open with a cache (by `icedtea_desktop_entry::fingerprint`) so
  steady-state opens do no I/O.
- **Matcher:** fuzzy match over name + generic name + keywords + exec
  basename; Lucene-style scoring is overkill. In this order: all of the
  name or of the command (without arguments; its version does not count),
  the start of the name, the start of a word in it, all of a keyword or
  the generic name, some of one or of the command, the middle of a word;
  ranked with recent/frequent as tiebreak signal. Files go by their name
  in the same way, and come after the apps of the same rank.
- **Stores** (config schema additions beside `bar_position`):
  pinned app-id list (ordered), tile groups (ordered ids + sizes),
  recency/frequency counts (capped, pruned).

## Layout + keyboard model

Win7 left rail + Win10 right pane:

- **Search box** on top (toolkit `SearchEntry`, IME-capable from M6.1
  Spec 2) with the top hit styled `.suggested-action`.
- **Left rail:** pinned apps, then scrollable alphabetical All-apps
  with single-letter jump.
- **Right pane:** resizable, groupable tiles (pin-to-Start from any
  row) doubling as quick links (home folder, settings).
- **Bottom row:** lock / log out / suspend / restart / shut down.
- **Keyboard:** open focuses search; typing filters all lists; arrows
  move within and across panes; Enter launches; Escape closes.
- **Mouse:** click launches; right-click pins/unpins.
- **Theming:** existing GTK-CSS node vocabulary (`window`, `button`,
  `entry`, `.suggested-action`) — no new theme machinery.

## Spawn + power backends

- **Launch** is a D-Bus call to the compositor's `SpawnApp` method
  which takes an app id; the compositor resolves it against its own
  index copy and execs the result directly (per the M6.0
  `parse_spawn_argv` + `Command::spawn` path) — no argv crosses the bus
  (see the `apply_action` hardening ban on wiring `spawn` to D-Bus).
  Recency is recorded on success.
- **Power row** invokes the A3 `icedtea-session` CLI (`lock`, `suspend`,
  `reboot`, `poweroff`); log out takes the compositor quit path. The
  program is resolved once per process to an absolute path rather than
  trusting a click-time `PATH` lookup (the session crate installs it at
  `%h/.cargo/bin/icedtea-session`). Every failure surfaces as a status
  line in the launcher (never silent); lock policy (configured locker +
  session-lock path) lives in the session daemon, not here.

## Testing

- **Pure-core unit tests:** `.desktop` parse (all key types, locales,
  `NoDisplay` filtering), match ranking order, pin/tile/recency ops.
- **Offscreen render tests** (the M1/M5 pattern): rest state per theme;
  open → search → launch dismissal states.
- **Harness e2e** (both sides, real relay): open from Start, type a
  query, launch — assert the spawn request carries the app id (never
  argv — no argv crosses the bus) and recency recorded; power row dry-run asserts the exact argv that
  would run. Deletion-tested: gutting the spawn call fails the e2e.
- **Gates:** `cargo test --workspace -- --test-threads=1`,
  `cargo clippy --all-targets -- -D warnings`, `cargo fmt --all --check`.

## Out of scope (explicit)

- Files/settings search providers (search box is apps-only in v1;
  the matcher interface admits more providers later).
- Tile drag-reorder (pin/unpin + group assignment suffice; reorder is
  a follow-up, possibly riding the M6 DnD work).
- Usage-based adaptive ordering beyond recency/frequency tiebreaks.
- The logind backend implementation itself (owned by the A3 `session`
  crate; this launcher only invokes its `icedtea-session` CLI).
- Session restore / "reopen last apps".
- A separate launcher process (same-process surface keeps one
  event loop, one config handle, one D-Bus connection).

## Deferred work (B1 follow-up)

The three launcher items v1 left out. All live in the pure core
(`shell/src/launcher/`) or the view (`shell/src/launcher_view.rs`); none adds
a D-Bus method, a config table, or a dependency, and pin/unpin is untouched.

### Non-app search providers

A minimal seam: `launcher::provider::SearchProvider` (`kind` + `search`) over
`SearchResult { kind, id, title, subtitle, score, weight }`, with
`ProviderKind = App | Settings | File` and a pure `rank_results` that sorts by
score desc, files last, weight desc, kind tie-rank (App, Settings, File), then
case-insensitive title, then id — so every provider merges into one
deterministic ranked list. A non-empty search query renders that list in the
All pane; the pinned rail and tiles stay app-only.

- **Files** (`FilesProvider`): a bounded, read-only index of
  the user's Desktop, Documents and Downloads folders (from `user-dirs.dirs`,
  see the start-menu spec) plus
  `$XDG_DATA_HOME/recently-used.xbel`, parsed by `parse_recent`
  (`href="file://…"` → `%XX`-decoded path, capped). Entries cap at
  `MAX_FILE_RESULTS`, newest-mtime first, which is also the ranking weight.
  Selecting a file opens it with the desktop's registered handler through a
  local `xdg-open` helper — the power row's own local-helper pattern. The
  compositor `SpawnApp` path is app-id-only and is deliberately **not**
  extended to carry a path (no raw argv over D-Bus).
- **Settings** (`SettingsProvider`): the settings pages as results whose id is
  the page name; both programs have the list from `icedtea-contract`. Selecting
  one calls the compositor's `OpenSettings(page)`, which starts
  `org.icedtea.Settings` as `SpawnApp` would, with `--page <name>` after its own
  arguments: the name is looked up in that list, so still no argv crosses the
  bus. The settings app has one window. One that is started later has the first
  show the page (`ShowPage` on `org.icedtea.Settings`), where unsaved edits
  stay, has the compositor focus it, and ends. A page comes before the settings
  app itself when both match a query as well.

Tests: each provider's parse/query (recent-xbel parse, page/name match,
`scan` bounding), and a merge/rank test that pins the cross-provider order.

### Tile drag-reorder

Tiles ride the M6 toolkit DnD (`ui/src/dnd.rs`) directly: each tile carries
`DragSource` = app id, and the grid of each group, which is as wide as the pane,
`DropAccept = "text/plain"`. The half of the tile under the pointer decides where
the dragged one will be: before that tile, or after it. The room after the last
tile is the end of the group. `LauncherMsg::TileDraggedTo` has that place, a line
in the accent at the tile's edge shows it, and there is none where a drop would
change nothing. A drop (`LauncherMsg::TileDropped`) has `TileStore::place` move the
tile there, from another group too; a group left empty is pruned. The
order round-trips through the existing `LauncherConfig.tile_groups`, exactly like
pin/unpin. Dragging arms M6's drag latch, so that release is a drop, never a
click. The tile that is dragged is dimmed. Escape ends the drag, and the next one
closes the menu. The drag stays within the menu: it is not offered to other
programs.

Tests: `TileStore::place` unit tests (within-group, cross-group, no-op) plus
an integration test that reorders, closes, reloads the saved config, and
asserts the re-seeded view renders the new order.

### Adaptive ordering

The recency/frequency tiebreak becomes a pure `RecencyStore::adaptive_score`:
`weight = count * (DECAY_WINDOW + 1) / (DECAY_WINDOW + age)`, `DECAY_WINDOW = 32`,
`age = seq - last_seen` (saturating). Integer-only and deterministic: frequency
lifts the weight, staleness decays it, a never-launched app scores 0. `Matcher`
uses it as the score-tie tiebreak in place of the raw count.

Tests: formula unit tests (frequency doubles at equal age; recent beats stale
at equal count; a stale single-use decays to 0) and the matcher ordering.

## Risks

- **Fuzzy quality on huge app sets** — hundreds of `.desktop` files
  with similar names (games, Wine prefixes). Mitigation: prefix +
  word-boundary bonuses, recency tiebreak, and a ranking unit-test
  corpus drawn from the real system set.
- **Stale index** — apps installed while the shell runs. Mitigation:
  fingerprint-gated rescan on every open (cheap when nothing changed).
- **Power-row failure modes** — `icedtea-session` absent, or the
  session daemon unreachable / logind refusing.
  Mitigation: failure as status line, never silent.
- **`bar_position` may be live already** — if something honors it,
  this spec's wiring must merge with, not fork, that path. Flagged as
  the implementer's first verification step.
