# B3 Notification Popups + Center — Design

**Date:** 2026-09-15
**Status:** approved in brainstorming; awaiting implementation plan.
**Parent:** `2026-08-20-icedtea-de-roadmap.md` (Track B, item B3 — notification
popups; the daemon is Track A item A4, already shipped).
**Decisions of record:** popups + center in one milestone (daemon's
`GetActive`/`GetHistory`/DND already exist); standard auto-dismiss with
urgency-scaled timeouts; dedicated top-right overlay surface (approach A —
not per-notification popups, not in-panel).

## Goal

Make notifications visible: the A4 daemon accepts and stores them today,
but nothing renders them. A top-right popup stack plus a notification
center closes one of the roadmap's four hardest daily-driver blockers.

## Architecture

One new surface in the existing shell process (the launcher-surface
pattern: `wayland-client` + `wlr-layer-shell` + toolkit `App`):

- **Surface:** `Layer::Top`, top-right anchor, no exclusive zone
  (overlay — never pushes windows), no keyboard (pointer-only
  dismissal; actions are buttons). Own `App` with stack/center states
  and its own rest gates; the bar is untouched.
- **Data flow:** cold start reads `GetState`; live updates come from
  the daemon's `Added`/`Closed`/`ActionInvoked`/`DndChanged` signals.
  The daemon stays the single source of truth (expiry/min-heap
  server-side); the shell caches nothing beyond the current frame's
  model, except which popups were already seen and put away, with their
  content (so neither a re-read of the active cards nor the daemon's
  re-announcing what DND hid pops them up again; the app notifying again
  does, unchanged content included). Each live card has one record holding
  its content and its popup's state: *up*, *away* (timed out, clicked away,
  or pushed off by the per-app cap) or *hidden* by DND, which remembers
  whether it was away before. The stack and the center are both read off
  those records. The shell keeps no raw image pixels (a digest stands in for
  them when contents are compared) and bounds every string it keeps. Each `Added` fetches its one
  card (`GetNotification`) and decodes its image (PNG, JPEG, GIF, WebP,
  SVG, or raw `image-data`; a large one scaled to a thumbnail) off the
  stack's thread; the stack itself never waits on the bus or a file. The
  stack's commands and those reads share one connection, so a read never
  overtakes a dismiss; every call on it gives up after 10 s. A read that
  fails is not taken for a card that is gone.
- **Staying true to the daemon:** one connection carries the daemon's signals,
  the reads and the commands (`shell/src/bus_link.rs`, which knows nothing of
  notifications, so the shell's other clients can move onto it). It is made
  again when it is lost, after pauses of 250 ms growing to 5 s; while the name
  has no owner it waits for the bus to say it has one, however long. One thread
  (`notif_view::Forwarder`) knows whether the daemon can be reached and whether
  the surface is up to date. Whenever it may not be (a new connection or owner,
  a new surface, a card that could not be read, a command that got no answer),
  the daemon's whole state is read (`GetState`: the active cards, DND, what DND
  hides, and the holds it has from us, all as of one moment) and handed to the
  surface as one message. A failed read is tried again after the same pauses,
  without waiting for a signal. Until its first seed a surface lets go of no
  hold and forgets no card. With each seed the holds it wants are compared with
  those the daemon has, so a lost hold is asked for again and a lost release
  repeated. From a daemon without `GetState` the parts are read one by one, DND
  before and after: if it changed, the read counts as failed.
- **Which popup was seen:** a card in `GetActive` is one already seen only
  with the same id, content *and* `created_at_ms`; a restarted daemon hands
  out its ids again from 1. The same rule holds for a card announced on its
  own, so what an app sends again while DND is on pops up when it lifts.
  `created_at_ms` is also the stack's order, however a card got there:
  `GetActive` lists a card updated in place where it first stood, but it is as
  new as its update. A daemon from before `GetState` moved that time as DND lifted, too;
  with one of those, a popup seen before DND shows once more after it, rather
  than one sent again being missed. The active cards leave out what DND hides,
  which a seed lists by id, so that a hidden card closed in the meantime goes.
- **Images are untrusted input.** Every file goes through one entry point
  (`ui/src/decode.rs`): an allowlist of formats, and every size a decoder
  allocates from (nested images included) checked before it runs, at most
  8192 px a side and 16 megapixels. An SVG goes through
  `ui/src/untrusted_svg.rs`, which lists what each kind of drawing costs in
  the renderer. One with an embedded image or a reference outside itself is
  refused. Circles and lines, which the renderer draws without regard for the
  picture's edges, are redrawn as paths; dashes are drawn solid. What is left
  is added up at the size it will be drawn (`<use>`, transforms, strokes,
  gradients, clips and layers included), and refused past a fixed amount of
  work. One without a `viewBox` is scaled from the size it says it is. A card
  whose image is refused shows its glyph. An image larger than its box is
  averaged down to it, so thin strokes stay.
- **Stuck reads:** a file read past its deadline is left behind on its
  thread. Four of those at once stop further file icons, but each counts for
  a minute only, so a few dead files never cost every app its icons until the
  shell restarts. The same file is not read twice at once, and 64 threads is
  the most that are ever left behind.
- **Center + DND:** a bell icon joins the bar's right end (badge =
  active count). Clicking toggles the same surface into center mode: a
  scrollable `GetHistory` list with clear-all, and a DND toggle bound
  to `get_do_not_disturb`/the DND signal. DND suppresses popups; the
  center still lists.

## Interaction, timeouts, theming

- Popup: icon + app name + summary + body + action buttons + close ×.
- Popup timeout per urgency (low ~5s, normal ~8s), paused on hover; a
  critical card (accent border) has none and stays until dismissed. A
  timeout retires the *popup* only: the notification stays live in the
  daemon and the center until the daemon expires it (its own deadline, from
  `expire_timeout`) or the user dismisses it. (Amended in implementation:
  closing it on popup timeout would delete persistent notifications, and
  report reason 3 to the app.) The daemon's default expiry is the normal
  popup time, 8 s. Whenever a popup's own clock is stopped, the shell has the
  daemon hold its own too (`HoldExpiry`): while the pointer is on the card,
  and while it waits off screen behind the four shown. Both clocks start
  afresh together, so no card is closed before it was seen or while it is
  being read. The pointer counts as gone once it has been off the card for
  150 ms: crossing from one part of a card to another is a leave and an enter.
  The holds of waiting cards carry over from one surface to the next (one held
  for the pointer is let go as its surface ends).
- A daemon too old for `HoldExpiry` expires cards by its own clock. A card it
  expires under the pointer stays on screen until the pointer leaves, with
  its action buttons insensitive, and a click only puts it away: the
  notification is closed, and an action would reach no one.
- The per-app cap passes over a card under the pointer, and puts it away
  shortly after the pointer leaves.
- A body is cut by the text it shows (400 characters), not by its markup, so
  a long link address never uses up the text behind it.
- A body looks as its markup says: `<b>`, `<i>`, `<u>`, `<a>` (underlined) and
  `<span foreground|weight|size>`, which can make text smaller but not larger
  (a card's height is bounded by its lines). Any other tag is dropped, its text kept. The layout
  (`ui/src/text.rs`, `Styled`) measures, wraps and cuts text in the font it is
  drawn in; where the font has no bold or italic of its own, the regular one is
  drawn heavier or slanted.
- Click body = the `default` action when the card has one (the spec's
  "notification clicked"), else dismiss (a resident card is not
  dismissed: its popup is only put away); × = dismiss via the daemon's
  `Dismiss(id)` (reason 2, user-dismissed — `CloseNotification` reports 3,
  "closed by a call"); action click = `InvokeAction(id, key)`, after which
  the daemon itself closes a non-resident card. `default` gets no button.
- Styling reuses the GTK-CSS vocabulary (`notification`, `.critical`,
  buttons) — no new theme machinery.

## Testing

- Shell unit tests: stack ordering, timeout mapping, DND gating.
- Offscreen render tests per theme (popup + center states).
- Harness e2e: `notify-send` → popup with body/actions → click action
  → assert `ActionInvoked`; DND on → no popup, center lists.
  Deletion-tested: gutting the signal subscription fails the e2e.
- Gates: `cargo test --workspace -- --test-threads=1`,
  `cargo clippy --all-targets -- -D warnings`, `cargo fmt --all --check`.

## Out of scope (explicit)

- Per-app notification policy settings (that's B7 settings breadth).
- Notification sounds.
- Inline replies (needs a text entry + a new protocol round-trip).
- Persistence beyond the daemon's existing history.

## Risks

- **Signal/disconnect races** — daemon restarts or missed signals
  leaving a stale stack; mitigated by re-reading the daemon's state
  whenever something may have been missed (see "Staying true to the
  daemon"), and tested with every kind of loss at random.
- **Popup storms** — a chatty app flooding the stack; mitigated by
  per-app rate limiting (cap visible popups, overflow goes to center
  only, and does not come back when a slot frees) — simple count cap in
  v1. Critical cards are outside the cap: an app's chatter must not take
  its alert down.
- **Focus theft** — popups take no keyboard and never raise; pointer
  only, by construction.
