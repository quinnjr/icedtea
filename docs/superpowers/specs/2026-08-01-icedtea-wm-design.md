# icedtea-wm Design

Date: 2026-08-01

## Overview

icedtea-wm is a floating Wayland window manager built on Smithay (pure-Rust
compositor library) with a GTK4 shell that provides a Cinnamon/Windows 10
desktop feel: taskbar with grouped app buttons, start menu, system tray,
notifications, Alt+Tab switcher, workspace pager, and wallpaper. Configuration
is GUI-driven and stored in a redb embedded database. Control flows over a
single DBus control plane (`org.icedtea.WM`), and the whole session is composed
as systemd user units. Edge snapping (halves/quadrants) is the only "tiling"
behavior; there is no auto-tiling.

The name and original brief reference a "DWM" — the keyboard-driven ethos
carries over (shortcuts for common operations), but the interaction model is
floating-first with Win10-style snapping.

## Version constraints

- MSRV: Rust 1.94 (`rust-version = "1.94"` on every crate). All dependencies
  support it.
- Pinned majors: `smithay = "0.7"`, `zbus = "5"`, `redb = "3"`,
  `gtk4-layer-shell = "0.8"`, `calloop` via smithay.
- GTK3 layer-shell bindings (`gtk-layer-shell`) are unmaintained; GTK4 is the
  only path. No GTK3 fallback.

## Goals

- A usable floating WM with a polished Cinnamon/Win10-style shell.
- Config entirely managed through a GTK settings GUI, persisted in redb,
  applied live without restarting.
- Clean separation: compositor owns window state; shell is a pure view plus
  input source; they agree over a well-defined DBus contract.
- Robustness: shell crash never takes down the compositor; config corruption
  never prevents startup.
- First-class systemd integration: session lifecycle, crash recovery, and the
  session DBus bus are all managed by the user manager.

## Non-goals (out of scope for v1)

- Automatic tiling layouts (master/stack, splits).
- Snap-assist tile picker (the "fill the other half" overlay).
- Live window thumbnails in the Alt+Tab switcher.
- Manual (hand-edited) configuration files; the GUI is the only config writer.
- A CLI for configuration.
- Multi-session compositor or remote desktop.

## Architecture

Three runtime processes plus two support crates, all in one Cargo workspace.
The compositor, shell, and settings all attach to the session DBus bus, which
is managed by the systemd user manager. systemd also owns process lifecycle
(see Systemd integration).

```
┌──────────────────────────────────────────────────────────┐
│ compositor (Smithay)                                     │
│  ├─ window tree / workspaces / focus                     │
│  ├─ renderer: wallpaper, windows, SSD title bars,        │
│  │             edge-snap preview overlay                 │
│  ├─ input: keybindings, pointer drag/move, alt-tab hold  │
│  ├─ config: reads + hot-reloads redb                     │
│  ├─ hosts org.icedtea.WM DBus service ◄────┐             │
│  └─ systemd: graphical-session.target unit │             │
└────────────────────────────────────────────│─────────────┘
                                              │ session bus
┌────────────────────────────────────────────│─────────────┐
│ shell (GTK4, gtk4-layer-shell)             ▼             │
│  ├─ layer-surfaces: taskbar(+tray, pager), notifications,│
│  │                  alt-tab switcher                     │
│  ├─ start menu (popover) + settings launcher             │
│  └─ DBus client (gio) ── window/workspace commands       │
└──────────────────────────────────────────────────────────┘
┌──────────────────────────────────────────────────────────┐
│ settings (GTK4)                                          │
│  ├─ writes config.redb, sends ReloadConfig over DBus     │
│  └─ launched from the start menu                         │
└──────────────────────────────────────────────────────────┘
```

Invariant: the compositor is the sole owner of window state. Every state
change flows compositor → DBus signal → shell, so the taskbar, pager, and
Alt+Tab can never disagree with reality.

### Threading model

- The Wayland dispatch, input, layout, and render core runs on a single
  calloop loop. This is a hard constraint of smithay/Wayland (protocol
  ordering, per-output GL contexts, seat state) — the loop is latency-bound,
  not throughput-bound, so parallelism lives outside it.
- Every blocking or CPU-heavy operation leaves the critical path and runs on
  a dedicated worker thread that communicates with the main loop only by
  message passing (crossbeam channels registered as calloop sources). No
  shared mutable state across threads; results are applied on the main loop
  when received.
- Workers: DBus service + signal emitter (session bus on its own thread),
  config load/reload (redb I/O + JSON parse), wallpaper image decode.
- The shell (Plan 3) uses the same model: GTK main thread plus gio worker
  threads for IPC reads and parsing.

## Crate layout

| Crate | Responsibility |
| --- | --- |
| `contract` | Shared types and DBus interface name/string constants. No runtime deps beyond zbus and serde. |
| `config` | Shared schema for configuration values, serialized into redb tables. |
| `compositor` | The Smithay binary; hosts `org.icedtea.WM`. |
| `shell` | The GTK4 shell binary; DBus client via gio. |
| `settings` | The GTK4 settings GUI binary. |

## DBus control plane

The session bus is the single control plane. Transport is the standard DBus
session bus (per-user, started by systemd); the interface is
`org.icedtea.WM`, owned by the compositor. There is no other IPC channel.

### Client connection model

- Clients (shell, settings, external tools) call `GetState()` to receive a
  full `Snapshot`, then subscribe to signals for deltas. The snapshot
  envelope carries a monotonically increasing sequence number so a client can
  detect missed events and re-sync.
- A client whose connection drops keeps its UI alive and re-watches the
  service name with backoff, then re-syncs via `GetState()`.

### Methods (clients → compositor)

- `FocusWindow(id)`, `CloseWindow(id)`
- `MinimizeWindow(id, toggle)`, `MaximizeWindow(id, toggle)`,
  `FullscreenWindow(id, toggle)`
- `SetWorkspace(id)`, `MoveWindowToWorkspace(id, workspace)`
- `GetState() → Snapshot`
- `ReloadConfig()` (sent by `settings` after a commit), `Quit()`

### Signals (compositor → clients)

- `WindowOpened(id, app_id, title, pid)`
- `WindowClosed(id)`
- `WindowUpdated(id, {title?, geometry?, state?, workspace?, focused?,
  minimized?})` — partial fields.
- `WorkspaceSet(id, active)` — a workspace became current.
- `WorkspaceList(workspaces)` — rename/add/remove.
- `AltTabState(active, entries, index)` — shell renders the switcher while the
  compositor holds the Alt+Tab key.
- `StartMenuRequested` — the shortcut for the start menu was used. What is typed
  after it is held for the menu of whoever has the name `org.icedtea.Shell`,
  which answers with `StartMenuIs(seq, is_open)`.
- `StartMenuDismissed` — Escape was pressed after that, before the menu was
  there. It is answered in the same way.
- `ConfigReloaded(appearance)` — theme colors, bar geometry, fonts.

### Compositor-side bridge

The compositor runs Smithay's calloop event loop; zbus runs its own async
runtime. The bridge is a small channel pair: an incoming channel (DBus method
calls → compositor commands, drained by a calloop source) and an outgoing
channel (compositor events → DBus signals, driven by the zbus runtime). No
runtime fusion is attempted; the two loops communicate only through channels.

### Deliberate carve-outs

- A window that is dragged goes along with the pointer; its client and the shell hear of its new place when it is let go of. Drag-to-edge snap preview is compositor-drawn (translucent GL rectangles);
  it tracks the pointer at frame rate and never round-trips over DBus.
- Alt+Tab is compositor-driven (it owns the keyboard); the shell is a pure
  renderer of the switcher UI.
- The shell spawns apps it launches (start menu, taskbar pins) directly; app
  launching is not a control-plane concern.

## Compositor design

### Module layout

- `main.rs` — display and event-loop setup.
- `state.rs` — event-loop state.
- `backend.rs` — DRM + libinput seat; nested Wayland backend for tests.
- `window.rs` — window and workspace model.
- `layout.rs` — floating placement and snap-geometry computation; pure
  functions, heavily unit-tested.
- `decoration.rs` — SSD rendering and button hit-testing.
- `input.rs` — keybindings, pointer drag/move, Alt+Tab hold.
- `render.rs` — wallpaper, scene assembly, snap preview.
- `config.rs` — redb reads and live reload.
- `dbus.rs` — `org.icedtea.WM` service and the channel bridge into calloop.
- `logind.rs` — suspend inhibition for fullscreen.

### State model

```
Window { id, surface, app_id, title, pid, workspace,
         geometry, maximized, minimized, fullscreen }
Workspace { id, name, focused_window }
State { windows, workspaces, outputs, seat }
```

### Rendering

In order: wallpaper (image that fills the output, cropped at its edges to keep its shape, or solid color from config) →
client surfaces with SSD title bars → transient overlays (snap preview).
HiDPI handled via output scale; per-output scene graphs.

### Decorations (hybrid)

Every window has exactly one title bar. A program that asks for ours, or leaves
the choice to us, gets the compositor's, with minimize/maximize/close buttons
and drag-to-move. One that draws its own keeps its own and gets none of ours.
Button hit-testing lives in `decoration.rs`; theme colors come from config
appearance so title bars match the shell. The close button has the accent where
its window has the focus or it has the pointer, and looks like the other two
otherwise.

A Wayland client that says nothing about its title bar sees to it itself. That is
what xdg-shell has as its default and what sway, labwc and KWin do, and it is the
only way to tell a GTK window with a header bar. How each kind of program decides:

| Program | How it says so | Title bar |
| --- | --- | --- |
| Qt, foot, SDL, GLFW, winit | asks for ours by `xdg-decoration` | ours |
| the same, frameless or borderless | no decoration object, or client side | none |
| our own toolkit | asks for ours by `xdg-decoration` | ours |
| Chromium, Electron | `xdg-decoration`: client side, or server side for a native frame | its own, or ours |
| GTK 3 and 4, with a header bar | KDE protocol: client side | its own |
| GTK 3 and 4, plain window | KDE protocol: server side | ours |
| GTK 3, a window that is to have none | KDE protocol: server side, as a plain one | ours |
| libadwaita | nothing | its own |
| Firefox | as GTK 3: a header bar with the tabs in it, or a plain window | its own |
| X11 | Motif hints | ours, or none if it wants no title |

A client may change its mind while it runs, and the frame stays as it is then.
Destroying the decoration object is saying nothing again: Qt does it for a window
that becomes frameless.

A header bar gets no bar of ours above it. Users of Windows 10 know one row at the
top of a window from the programs that put their tabs or tools there, and two
close buttons on top of each other are what this section is against. The price is
that these windows look like their toolkit and not like ours.

For a window without our title bar:

- Its edges are ours as for any other window, below all that the client draws. GTK
  draws a shadow outside its frame with its own edges in it, and those win; a
  client that has none is resized by ours.
- Who is pressed or hovered goes by what is seen there, not by the frame: a press on
  a shadow is for the window that casts it, and nothing below it reacts.
- Snapped, it is told by the `tiled` states which edges lie against the screen's, and
  leaves out its shadow and round corners there. The frame is the window geometry,
  without the shadow, for snapping and maximizing alike.
- It is told that we can maximize, minimize and fill the screen, and nothing else
  (`wm_capabilities`), so that it has no menu that does nothing.
- GTK shows no more than a button to close by itself. The shell sets
  `org.gnome.desktop.wm.preferences button-layout` to minimize, maximize and close, on the
  right as in ours, unless the user has chosen something else. It does so once, and keeps
  what was there with the other values of the user's; one who goes back to the usual
  buttons keeps those. A `gsettings` that is given up is tried again as for the theme, and
  it is not done before one is through; what the user chooses until then stays.
  Who still has `:maximize,close`, which ours were before, gets the new ones. As the theme does, it
  holds in a GNOME session of the same user too.
- A client that says nothing and draws nothing has no title bar. It is still
  resized by its edges, snapped by the keyboard and listed in the taskbar, but the pointer
  cannot move it: there is nothing to take it by, and no key that makes all of a window a
  handle.
- A press is good for one move or resize, and only if the client was told of it: not one on
  our title bar or our edges, and not a second one while the window is held.

A client that speaks both protocols goes by `xdg-decoration`, for as long as it has the
object: there it does as it is told. In the KDE protocol, `org_kde_kwin_server_decoration`,
the client has the last word. Its default mode is server side, by which GTK does without its
own title bar.

### Input and focus

One focused window per workspace; clicks focus and (per `raise_on_focus`)
raise. A click on the title bar, a drag by it and the taskbar entry raise in
any case. Pointer drag on an SSD title bar moves a window. Alt+Tab held cycles
focus compositor-side; the shell renders the switcher; on release focus
commits, and the chosen window is raised in any case.

A window is resized by its edges and corners, whoever draws its title bar. The grips are
6 px wide and lie outside of the frame, so that they take nothing from the
client; a corner reaches 16 px along either side. The cursor shows which way an
edge goes, before it is pressed and until it is let go of. A press on one
focuses and raises the window, no client hears of it, and Escape has the window
as it was. What is above an edge wins over it: another window, the bar, a menu,
and what the window's client draws there itself.

- A maximized or fullscreen window has no edges to take, and a snapped one only
  those that are not at the side of the screen. It floats once it is resized.
- A window gets no smaller or larger than its client allows
  (`xdg_toplevel.set_min_size` and `set_max_size`), nor smaller than
  `MIN_WINDOW_SIZE`. A width or a height that is fixed has no edge to take. What
  X11 clients say of their size is not known: `wlr` does not expose it.
- A client may take another size than it is asked to. The frame goes by what it
  draws, and the edges that were not taken stay where they are, until the client
  has answered the resize or something else has placed the window. The title bar
  does not leave the screen for that.
- A client may say which part of its surface is the window before it has drawn that. wlroots
  then cuts it off at the old picture and does not look again, so a window that ended with its
  surface goes by the surface, less the shadow that it had. Until it draws it has not answered,
  and is told the same size still, and its old picture is no choice of a size. The edges of a
  resize are forgotten two seconds after it first heard of that.
  A window that is maximized, snapped or fullscreen before it drew comes back with what it was
  told; after those two seconds that was refused, and it comes back as it is.
- A touch on an edge does nothing yet: `wlr` does not say where a touch was.
- As its screen gets smaller, by another mode or scale, or by a panel, or as it goes to another
  screen because its own is lost, a window that no longer fits gets as small as what is left, or
  as its client allows, but not below 160 by 80, and is moved in. One that opens larger than the
  screen does so too. What fits keeps its size.
- Such a window has the size that it had before again as far as there is room. One that was moved
  in, made smaller or not, is back at its place if it was not moved since and that is free and in
  reach. That happens as the screen changes. A window that the user puts down on a screen with
  more room gets its size back there as well.
- That size is its own until the user or the client gives it another one: by an edge, or by
  drawing or asking for another size than it was told. A larger one than that, and than the
  client's smallest, is always a choice, but for its own size from before, which may have been on
  the way still. A smaller one that a client draws or asks for within two
  seconds of being told a size is its answer, as a terminal takes only whole lines. So is one that
  it draws for another scale, whenever it does. A move is no choice of a size, nor is to be
  snapped, maximized, fullscreen or minimized.
- A client is told the size that its window has, and the desktop does not argue with it about one
  that it chose. It is not told of one that it has just drawn itself. A Wayland client that has
  drawn for another scale is told again the size that is the window's own, or what there is room
  for, with all that it is told until it has answered: with cells that change with the scale a
  terminal would get smaller each time. Known: a client that chooses a size at the very moment of
  a change of the scale, as mpv may with its next film, can be told the size from before once more.
- A window that the user has larger than the screen stays so wherever there is as much room as
  there was then.

Shortcuts act on the press of their key. A modifier that has an action of its
own (Super opens the start menu) acts on its release, and only if nothing else
happened since its press: no other key or button, no wheel, no touch.

### Edge snapping

Halves and quadrants with a configurable snap gap. Dragging a window to a screen
edge or corner shows a translucent preview and, on release, snaps. Keyboard
snapping (Super+arrows / Super+keypad). Snap remembers pre-snap geometry so
drag-back-to-restore works. `layout.rs` computes zones and restored geometry —
all pure and unit-tested. Edge snapping can be disabled in behavior config.

### Workspaces

N workspaces (count configurable, default 4), each with a name and its own
focused window. By default Super+1..N switches and Super+Ctrl+1..N moves the
focused window; both are rebindable in the settings GUI. Windows cannot exist
outside a workspace.

### Fullscreen

A fullscreen window hides the bar of its output (config toggle) and suppresses SSD;
notification and tray overlays still float above it. What counts is the window that is
painted on top there, focused or not: the bar is hidden while that one is fullscreen, or
is an X11 window whose parents (`WM_TRANSIENT_FOR`) lead to one that is fullscreen on the
same output. Any other window over it brings the bar back, also one of the same program.
Known: so does a dialog of a Wayland window, as wlr does not expose its parent yet, and
one of an X11 window that names its parent only once it is mapped, until something else
changes, as wlr does not tell of that.

## Shell design

### Stack

GTK4 + `gtk4-layer-shell`, no libadwaita — plain GTK4 widgets driven by a
custom CSS theme built from config appearance.

### Threading

The shell uses glib's native DBus integration (`gio::DBusConnection` +
`DBusProxy`) on the glib main context, so compositor signals and GTK share one
thread. No mutex in the state model. Signals reduce into a state tree, then
widgets are invalidated.

### State model

```
ShellState { windows: HashMap<Id, Window>, workspaces, active_workspace,
             alt_tab: Option<AltTab> }
```

The reducer (snapshot → apply delta) is a pure function, unit-tested with
scripted DBus signal sequences.

### Surfaces

- Taskbar (bottom, exclusive zone): grouped-by-app_id buttons — icon plus
  count badge; click focuses the app's most-recently-used window, or minimizes
  the active one, see below; middle-click closes it; right-click context menu (close / move-to-workspace). Active app
  highlighted. System tray (StatusNotifier via zbus) at the right end.
  Workspace pager widget included.
  A click on the button of the active window minimizes it, as in Windows, and the
  window that was active before it is so again. For one that draws its own title bar
  without such a button it is the only way with the mouse. A click on any other button brings
  its window up: from behind others, minimized, or on another workspace, and in full
  screen again if it was. What counts is which window was active as the button was
  pressed. While the start menu, the clipboard or the workspaces' pop-up is open none is,
  so that a click then goes back to the window. A menu of a window's own takes the click to close, as
  it does any other outside of it, and the next one counts. Clicks in quick
  succession take turns, for up to a second before the compositor's word on each comes.
  A dialog has a button of its own and stays when its window is minimized, as for
  the button on the title bar: `wlr` (0.20.43) does not say whose dialog it is.
- Start menu: GTK popover anchored to the taskbar — search box, pinned apps,
  full app list (parsed .desktop files), power menu (logout/reboot/shutdown
  via loginctl). The shell spawns launched apps directly. Includes a Settings
  entry that launches the `settings` binary.
- Notifications (top-right overlay surface): implemented over
  `org.freedesktop.Notifications` (zbus), click-to-focus the source window,
  auto-dismiss.
- Alt+Tab switcher (centered overlay surface): shown/hidden on `AltTabState`
  events. v1 shows app icons and titles, not live thumbnails (live grabs need
  a wlr-screencopy-style protocol; future work).

## Settings GUI

A regular GTK window launched from the start menu. Reads and writes
`$XDG_CONFIG_HOME/icedtea/config.redb`; after a commit it calls
`ReloadConfig()` on `org.icedtea.WM`, and the compositor re-reads the DB and
emits `ConfigReloaded` to the shell.

Widgets:

- Keybinding recorder: capture-a-key widget for each action.
- Color pickers for the palette (background, foreground, accent).
- Wallpaper file chooser with live preview (also solid-color option).
- Bar position, height, corner radius.
- Snap gap (padding around snapped windows).
- Workspace names list (add/remove/rename).
- Behavior toggles: raise-on-focus, hide-bar-on-fullscreen, edge snapping.
- "Reset to defaults" rewrites the tables to defaults, then reloads.

## Configuration (redb)

- DB file: `$XDG_CONFIG_HOME/icedtea/config.redb`.
- `config` crate owns the schema (shared serde types for values), serialized
  into redb tables:
  - `keybindings` — action → KeyCombo
  - `appearance` — bar position/height, corner radius, snap gap, palette,
    wallpaper path
  - `behavior` — raise-on-focus, hide-bar-on-fullscreen, edge-snapping toggle
  - `workspaces` — ordered workspace names
  - `meta` — schema version for future migrations
- On read failure or DB corruption, compositor falls back to baked-in defaults
  rather than crashing.
- Multi-process model: single writer (settings), single reader (compositor).
  The shell never opens the DB; it receives appearance over DBus.
- redb has no change-watch API, so the writer signals the compositor via
  `ReloadConfig()` after each commit.

## Systemd integration

The session is composed of systemd user units against `graphical-session.target`
— the standard pattern used by sway/Hyprland. The user manager owns process
lifecycle, so the DBus session bus is guaranteed present
(`dbus-broker.service`) and no `dbus-run-session` wrapper is needed.

### Units

- `icedtea-compositor.service` — runs the compositor; hosts `org.icedtea.WM`.
  `WantedBy=graphical-session.target`, `After=graphical-session-pre.target`,
  `Restart=on-failure`.
- `icedtea-shell.service` — runs the shell. `WantedBy=graphical-session.target`,
  `After=icedtea-compositor.service`, `Restart=always`. The existing
  reconnect-with-backoff logic tolerates compositor restarts.
- Both units set
  `Environment=XDG_SESSION_TYPE=wayland XDG_CURRENT_DESKTOP=icedtea XDG_SESSION_DESKTOP=icedtea`.
- `settings` is not a service — it is a regular window launched on demand from
  the start menu (D-Bus activation is future work).
- `/usr/share/wayland-sessions/icedtea.desktop` registers the session so
  GDM/lightdm/sddm can list it.

### Integration points

- **Autostart:** explicitly not re-implemented. `systemd-xdg-autostart-generator`
  launches `.desktop` Autostart entries as user units; the start menu only
  lists and launches apps on demand.
- **Power menu:** `loginctl` (lock/logout/reboot/shutdown) — a logind client in
  the shell.
- **Fullscreen inhibit:** a focused fullscreen window holds a logind
  `Inhibit` (suspend) so the screen does not blank/suspend during video; a
  small `org.freedesktop.login1` client in the compositor.
- **App launching:** spawned apps inherit the user-manager scope. Optional
  follow-up: `systemd-run --user` for launch-and-manage (stop/restart from the
  taskbar) — future work.

### Crash policy

- Compositor exit tears the session down (`PartOf=graphical-session.target`).
- Shell restart is independent (`Restart=always`); a dead shell never kills the
  WM, and a dead compositor does not wedge the shell — it reconnects on restart.

## Error handling

- Shell/settings disconnect: the client keeps its UI alive and re-watches the
  service name with backoff, then re-syncs via `GetState()`. The WM keeps
  running without a shell.
- Config corruption: compositor uses defaults; settings shows an error and
  offers reset-to-defaults on open.
- App crash isolation: a crashing client window is unmapped and cleaned up; the
  compositor and shell remain unaffected.

## Testing

- `layout.rs`: unit tests for placement and snap-zone geometry, including
  HiDPI and multi-monitor scenarios.
- `contract`: zbus type round-trip tests for every method/signal signature.
- `config`: table round-trip tests and default-fallback tests.
- Shell: unit tests for the state reducer against scripted DBus signal
  sequences; `.desktop` parsing helpers.
- Integration: nested Smithay Wayland backend opens surfaces and verifies
  workspace/focus logic; the DBus bridge is exercised against a real session
  bus in CI where available.
- Manual: full session with real apps, dragging, snapping, shell behavior,
  and systemd restart/recovery paths.

## Future work

- Live window thumbnails in Alt+Tab (screencopy-style protocol).
- Snap-assist tile picker.
- CLI configuration interface (writes redb, mirrors the settings GUI).
- D-Bus activation for the settings app.
- `systemd-run --user` app launching with taskbar stop/restart.
- Multi-monitor wallpaper per-output settings.
- Session persistence / restore.

## Risks

- Smithay API churn (active project; version pin recommended).
- The zbus ↔ calloop channel bridge is the main integration risk; it is small
  and isolated, but if it fights the event loop, an alternative is running the
  DBus service on a dedicated thread with a bounded channel.
- SSD rendering is a substantial slice of work; the hybrid mode limits the
  surface area (CSD-requesting apps are skipped).
- Full scope in one plan carries mid-course redesign risk; the DBus contract
  and pure-function boundaries are the pressure-release points.
