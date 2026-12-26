# icedtea-wm — Configuration app (`icedtea-settings`) design

Date: 2026-08-19

## Overview

A GTK4 desktop application that lets a user view and edit the compositor's
configuration and apply it live. Today the config lives in a binary `redb`
database (`~/.config/icedtea/config.redb`) with no user-facing editor — the
only way to change settings is to write Rust against `icedtea-config`. This
milestone adds `icedtea-settings`: a windowed app that loads the config,
presents every editable setting (appearance, behavior, workspaces,
keybindings), writes changes via `Config::save`, and asks the running
compositor to re-read and re-apply them over D-Bus — no restart required.

The compositor **only reads** `config.redb` in production (boot + on-demand
reload; the only `Config::save` calls in the tree are in tests), so the
settings app can safely own writes with no clobber risk.

## Decisions of record

1. **Form factor: GTK4 GUI** (user decision). A new workspace crate
   `icedtea-settings` mirroring the existing `icedtea-shell` (gtk4 0.11 +
   `gtk4`-idioms + zbus + an async-channel→glib bridge). Not a CLI/TUI.
2. **Scope: all four config sections in v1** (user decision) — Appearance,
   Behavior, Workspaces, AND Keybindings (with a key-capture widget).
3. **Apply model: save-then-apply.** Edits mutate an in-memory working-copy
   `Config`; an **Apply** button writes it via `Config::save(&db)` and then
   calls `ReloadConfig` on `org.icedtea.WM`; a **Revert** button reloads from
   disk. A "changes pending" indicator tracks working-copy ≠ saved. Not
   live-write-on-every-keystroke (that would thrash the compositor). If the
   compositor is not running, Apply still writes the redb (it applies on next
   boot) and the reload is best-effort (surfaced as a non-fatal notice).
4. **Single source of truth for the key format.** The keybinding
   key-name↔keysym translation (`key_name_to_keysym`, `keysym_to_key_name`)
   and `MODIFIER_TOKENS` move from `compositor/src/input.rs` into the shared
   `icedtea-config` crate. The compositor and the settings app both use them,
   so a captured combo is **provably** in the exact `{modifiers, key}` string
   form the compositor's matcher expects — no drift. (This is the one change
   this milestone makes to existing crates; it is a pure move + re-import,
   behavior-preserving, covered by the compositor's existing input tests.)
5. **Separate a pure core from the GTK view** (the M4.6 lesson). Load →
   edit → save → reload, the KeyCombo translation, and duplicate-binding
   detection live in plain testable functions/types; the GTK widgets are a
   thin view over them. The core gets real unit tests; the apply path gets a
   live `ReloadConfig` round-trip test against the harness compositor.
6. **Execution: SDD**, per-task review, final whole-branch review, merge
   window — never auto-merged. No crate publish (this is icedtea-only; no
   `wlr` change).

## Architecture

New crate `settings/` (`icedtea-settings`), a GTK4 binary. Depends on
`icedtea-config` (schema + load/save + the moved keysym helpers),
`icedtea-contract` (`Appearance`/`Palette` types), `gtk4`, `zbus`,
`async-channel`, `redb`. Reuses `icedtea-shell`'s patterns:

- **Startup:** `Application` with an app id (e.g. `org.icedtea.Settings`);
  on activate, `load_or_default(default_db_path())` into a working-copy
  `Config`, build the window, populate widgets from the working copy.
- **Window:** a `StackSwitcher`/`Stack` (or `Notebook`) with four pages, plus
  a header/footer bar carrying **Revert**, **Apply**, and a pending-changes
  indicator.
- **D-Bus worker + bridge:** a worker thread owns the zbus connection and the
  `ReloadConfig` call on `org.icedtea.WM`; results cross to the GTK main thread
  via an `async-channel`→`glib` bridge (mirroring `shell/src/bridge.rs`,
  `wm_client.rs`). zbus `#[interface]` methods are PascalCase on the wire —
  the call is `ReloadConfig` (the M4.6 gotcha).

### The pure core (`settings/src/model.rs`, GTK-free)

- A working-copy `Config` plus a `dirty` flag and the last-saved snapshot for
  Revert.
- `apply(&Config, db_path) -> Result<(), Error>` — `Config::save` into the
  redb at `db_path` (create if missing).
- Keybinding capture translation: `combo_from_gtk(keyval: u32, mods:
  gdk::ModifierType) -> KeyCombo` — maps GTK modifier bits to the
  `MODIFIER_TOKENS` names and `keyval` (an xkb keysym) to `"KEY_<name>"` via
  the shared `icedtea_config::keysym_to_key_name`. (The `gdk` type is the only
  GTK touch in the core; it can be reduced to `(u32, mod-bitflags)` to keep the
  translation itself GTK-free and unit-testable.)
- `duplicate_bindings(&Config) -> Vec<(combo, Vec<action>)>` — finds combos
  bound to more than one action, for conflict highlighting.
- Hex-color validation and `bar_position` domain (`"top"`/`"bottom"`).

### The GTK view (`settings/src/pages/*.rs`, `main.rs`)

- **Appearance page:** `bar_position` `DropDown` (top/bottom);
  `bar_height`/`corner_radius`/`snap_gap` `SpinButton`s;
  `palette.{background,foreground,accent}` via `ColorDialogButton` (or a
  validated hex `Entry`); `wallpaper` `Button` opening a `FileDialog`, with a
  Clear that sets `None`.
- **Behavior page:** three `Switch`es bound to the three bools.
- **Workspaces page:** a list of name `Entry` rows with Add/Remove/reorder;
  Remove is disabled at one row (`load_or_default` rejects an empty list).
- **Keybindings page:** a scrolled list, one row per action (the fixed set
  `close`, `fullscreen`, `reload`, `quit`, `cycle:alt_tab`, `spawn:terminal`,
  `snap:{left,right,up,down,restore}`, plus generated `workspace:N` /
  `move_to_workspace:N` up to the workspace count). Each row shows the current
  combo and a **Set** button that enters capture mode (an
  `EventControllerKey` grabs the next non-modifier keypress + the active
  modifier mask, builds a `KeyCombo` via `combo_from_gtk`, and displays it).
  Rows whose combo collides with another action are highlighted
  (`duplicate_bindings`); an **Esc** cancels capture.

Every widget writes back into the working-copy `Config` and sets `dirty`.
**Apply** calls `core::apply(&working, db_path)` then dispatches `ReloadConfig`
through the worker; on success clears `dirty` and snapshots. **Revert**
reloads `load_or_default` and repopulates.

### Look and arrangement

Chosen by the user from mock-ups (2026-12-24): flat, as the settings of Windows 10
are. This section replaces what the ones above say of the window and of the
pages' order; what a page changes, and how that is saved, is as it was.

- **Window:** 960x700, or what the output has room for. The list of the pages is
  at the left (212 px: icon, name, and a stripe in the accent colour at the
  current one), the page beside it, at the top, and scrolls. Below 940 px of
  width the list has only its icons, and the names of the settings a column of
  160 px. It gets no smaller than 630x360, where nothing scrolls sideways.
- **Pages:** Appearance, Windows (`behavior`), Workspaces, Shortcuts
  (`keybindings`), Displays. The names in brackets stay for
  `$ICEDTEA_SETTINGS_PAGE`. Name, title, icon and the words that the start menu
  finds a page by are one table, `icedtea_contract::SETTINGS_PAGES`.
- **A page** is its title, then groups of rows: the name of the setting in a
  column of 260 px, with a note under it if one is needed, and the control
  beside it. No boxes, but on Displays, which has the arrangement and the
  settings of the selected display in cards. Corners are square: 2 px at most,
  on the cards as well.
- **The list of a drop-down** is over the page, which does not move: right below
  its button and at least as wide, or above it if there is more room there, no
  higher than the room (240 px at most; it scrolls), and always in the window.
  What is set has a stripe in the accent colour. A press or the wheel beside the
  list closes it, as do Escape, Tab and another window; that press does nothing
  else. It is a layer of the window, not a surface of its own: one tree has the
  list, its state and its focus, and there is no other to be kept in step.
- **One bar** at the bottom, for as long as there is something to say, with one
  Revert and one Apply for all pages, for as long as there is something to
  apply. Each part (the saved settings, the displays) is applied if nothing is
  in its own way. What is well is said for five seconds; what is wrong stays
  until something is done about it.
- **To close** the window over something that is not applied has the bar ask:
  Cancel (or Escape), Discard, or Apply, which closes it once all is applied.
  A second request closes it, so nothing waits for the window for good, but only
  if it was the active window since it asked. One that is not the active window
  calls for the user in the taskbar, and asks again. Apply waits until
  the compositor is known to have kept the displays, and for five seconds at most.
- **Mode:** light or dark, each a button with a small picture of the desktop in it.
  It takes effect with Apply, on this window as well: that has the mode that is
  saved.
- **Colours** that are chosen are stored, and "auto" stands for those of the mode.
  Title bars have the mode's until one is picked, and "Follow the mode" goes back
  to that. The first accent colour is the mode's own; the others of the list have
  a shade for each mode and go along when it changes. One that is picked from the
  palette stays as it is.
- **Wallpaper:** its small picture is decoded and scaled on a thread of its own,
  within the limits for any image that the user chose. One that is gone or
  damaged is said to be, in place of its folder. While none is chosen it is the
  default picture that is shown and named, as on the desktop, or the page says
  that there is one plain colour where that picture is not installed.
- **Taskbar:** its height, from 28 to 96 pixels, applies at once, and its edge at
  the next login. The bar did not go by `bar_height` before, and had 28 pixels
  while everyone's store said 42. So it has a new key, `taskbar_height`, that is
  null until a height is chosen. As long as it is, `bar_height` counts, but not
  if that is 42, which then was nobody's choice.
- **Shortcuts** are grouped, each action by what it does and its keys on caps. An
  action in the store that the program does not know has a row under "Other",
  by its name there. What a shortcut is in conflict with is beside it. While one
  is recorded, Escape alone cancels; with a modifier it is a key like any. The
  modifiers that are held are shown, and one that is let go with nothing in
  between is a shortcut by itself: Super alone opens the start menu, unless
  another is set for that.
- **Displays by keyboard:** with more than one screen, the card starts with a list
  of them (Screen), and one of the places at each side of every other that is on
  (Place). "As shown above" is for a screen that is at none of those.
- **Gone:** the Test button of Displays. A refused Apply leaves the displays as
  they were, which is all that a Test told.
- **Not shown:** the corner radius (nothing draws it; the stored value stays) and
  a display's position in numbers.
- **The look** of controls, lists and their states is the one that all programs
  have (`ui/themes/controls.css`); the sheet of this one says where things are,
  how large, and what is chosen. Colours are the tokens of the mode, by what they
  are for; only the small pictures of the modes have a backdrop of their own.

## Testing (automated-only where feasible)

- **Core unit tests (`settings/src/model.rs`):** save→reload round-trips a
  full `Config` through a temp redb (mirrors `config`'s own
  `save_then_load_round_trips`); `combo_from_gtk` produces `{modifiers, key}`
  strings that `icedtea_config::key_name_to_keysym` resolves to the SAME
  keysym the capture started from (this is the non-vacuous proof the format
  matches the compositor); `duplicate_bindings` finds a planted conflict;
  hex/`bar_position` validation accept/reject.
- **Shared-helper move:** the compositor's existing `input.rs` tests for
  `key_name_to_keysym`/`keysym_to_key_name` move/extend with the code into
  `config` and stay green (the move is behavior-preserving).
- **Live apply round-trip (`settings/tests/` or the harness):** spawn the
  harness compositor, write a changed `Config` (e.g. a new `accent`) via
  `core::apply`, call `ReloadConfig` on `org.icedtea.WM`, and assert the
  compositor emits `ConfigReloaded` carrying the new appearance — proving the
  full write→reload→apply path end to end. (Reuses the M4.6 harness that runs
  GTK/D-Bus clients against a headless compositor.)
- **GTK view logic:** where the M4.6 headless-GTK harness allows, a smoke
  test that the window builds and populates from a known config, and that a
  captured key updates the working copy. GTK-widget coverage is best-effort;
  the core + the live round-trip carry the load-bearing assertions.
- **Gates:** `cargo test --workspace` + `cargo clippy --all-targets -- -D
  warnings` green.

## Success criteria

1. `icedtea-settings` launches, loads the current config, and populates all
   four pages (Appearance, Behavior, Workspaces, Keybindings) from it.
2. Editing a setting and clicking **Apply** writes the redb and a running
   compositor re-applies it — proven automatically by a `ReloadConfig` →
   `ConfigReloaded` round-trip carrying the changed value.
3. A keybinding captured in the app serializes to a `{modifiers, key}` combo
   that the compositor's matcher resolves to the intended keysym (verified by
   the core test against `key_name_to_keysym`) — i.e. a rebind actually fires.
4. **Revert** discards unsaved edits back to the on-disk config; the
   pending-changes indicator reflects working-copy ≠ saved.
5. A missing or corrupt `config.redb` loads as defaults without panicking
   (inherited from `load_or_default`).
6. The `key_name_to_keysym`/`keysym_to_key_name`/`MODIFIER_TOKENS` move to
   `config` is behavior-preserving (compositor input tests green); no `wlr`
   change; all gates green; final review clean; merge window presented.

## Out of scope (explicit)

- Editing config that isn't in the `Config` schema (there is none beyond the
  four sections).
- A CLI/TUI front-end (a possible later addition over the same core).
- Live-preview-on-every-keystroke (save-then-apply only).
- Theming the settings app itself; packaging/installation (.desktop file,
  systemd unit) beyond building the binary — a possible follow-up.
- Multi-monitor/per-output config (the schema is global).
- Adding NEW settings to the schema (this app edits the existing schema; new
  settings are a compositor-side change first).

## Risks

- **Key-format drift (the load-bearing risk) — mitigated by design.** A
  captured combo must match what the compositor's matcher expects or a rebind
  silently won't fire. Moving `keysym_to_key_name`/`key_name_to_keysym` into
  the shared `config` crate makes the app and compositor use one translation;
  the core test asserts a captured keysym round-trips through the app's
  serialization back to the same keysym. GTK4 `keyval` is an xkb keysym, so
  the mapping is direct.
- **GTK testability.** GTK widgets resist unit testing; mitigated by the
  pure-core split (M4.6 pattern) — the load-bearing logic is GTK-free and
  tested; the live D-Bus round-trip proves the apply path without driving
  widgets.
- **Compositor not running.** Apply must still persist and degrade the reload
  gracefully (write succeeds, reload reported as "compositor not running,
  changes apply on next start") — not an error.
- **redb write vs. the compositor's read.** The compositor never writes the DB
  in production (verified), and `redb` transactions are ACID, so a save while
  the compositor holds a read is safe; the reload re-opens and reads the new
  committed state.
- **Wallpaper path / color validity.** Validate hex colors and treat an empty
  wallpaper as `None`; a bad path is the compositor's existing
  decode-failure-is-non-fatal path, not this app's concern to verify beyond
  writing what the user picked.

## Execution

Branch `settings-app` off `develop`. New crate `settings/` added to the
workspace `members`. Per-task review; final whole-branch review; merge window
presented for the user's go/no-go — never auto-merged. No crate publish.
