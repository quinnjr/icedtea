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

- **Surface:** `Layer::Top`, top-right anchor, 8 px in, no exclusive zone
  (overlay — never pushes windows), no keyboard (pointer-only
  dismissal; actions are buttons). Own `App` with stack/center states
  and its own rest gates; the bar is untouched.
- **Data flow:** cold start reads `GetState`; live updates come from
  the daemon's `NotificationAdded`/`NotificationRemoved`/
  `DoNotDisturbChanged` signals.
  The daemon stays the single source of truth (expiry is
  server-side); the shell caches nothing beyond the current frame's
  model, except which popups were already seen and put away, with their
  content (so neither a re-read of the active cards nor the daemon's
  re-announcing what DND hid pops them up again; the app notifying again
  does, unchanged content included). Each live card has one record holding
  its content and its popup's state: *up*, *away* (timed out, clicked away,
  or pushed off by the per-app cap), *hidden* by DND, which remembers
  whether it was away before, or *dismissed*: closed by the user, and shown
  nowhere, until the daemon says it is closed too. A snapshot or a card read
  before the daemon heard of the dismissal does not bring it back, and each
  snapshot that still lists it has the daemon told again. The stack and the center are both read off
  those records. Each `Added` fetches its one card (`GetNotification`) and
  makes its icon off the stack's thread; the stack itself never waits on the
  bus or a file. The stack's commands and those reads share one connection, so
  a read never overtakes a dismiss; every call on it gives up after 10 s. A read that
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
  without waiting for a signal. A daemon that does not have our interface
  (another program's, on the same name) is asked once, and then left alone
  until the name changes hands. Until its first seed a surface lets go of no
  hold and forgets no card. With each seed the holds it wants are compared with
  those the daemon has, so a lost hold is asked for again and a lost release
  repeated.
- **Which notification:** `NotificationKey`, one type in the daemon, on the
  wire and in the shell: the daemon process (a random number), a number that
  rises with every `Notify`, and the id. Every signal and seed carries keys and
  every command names one, so a click that comes in after the daemon restarted,
  or after the app notified again, cannot reach another notification. A
  notification is one already seen only if its key is the same, which it stays
  when DND hides it and lets it go; an app notifying again makes a new key, so
  that pops up, unchanged content included. The number is also the stack's
  order. An id alone means a card's place on the surface (its node, the pointer
  over it), of which there is one per id: word that a notification ended also
  takes down the one it had replaced, should its own card never have been read.
  `created_at_ms` is wall-clock time, to be read and not compared.
- **A press belongs to the notification it began on.** The card's node is keyed
  by id and so outlives a replacement; its rows (close button, content with its
  links, actions) are keyed by `NotificationKey` and are made anew. A button
  held down while the notification is replaced is gone at the release, which
  then does nothing. The toolkit needs no rule of its own for this: a press
  ends with its node, and a key says when a node is another one.
- **Which icon:** the daemon passes on every picture the app gave, in the
  spec's order (`image-data`, `image-path`, `app_icon`, `icon_data`, with 1.1's
  `image_data` and `image_path`). The shell takes the first that turns out to be
  an image: a path or `file://` URI, a name in the icon theme (with its
  `-symbolic` variant, never a "missing" stand-in), raw pixels, and last the
  app's initial. It is scaled there and then to the 20 px box at the output's
  scale, so drawing it is a copy; when the output's scale changes the cards are
  read again. A symbolic file is drawn in the card's text colour, whether it
  came by name or by path.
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
  work. A symbolic file is recoloured before that, as its new colours fill
  shapes that had no fill. Only the measuring makes the type that can be drawn
  (`Tamed`), and nothing changes one. One without a `viewBox` is scaled from the size it says it is. A card
  whose image is refused shows its glyph. An image larger than its box is
  averaged down to it, so thin strokes stay.
- **Budget:** everything an app controls has a limit, enforced where it comes in
  (see "Resource budget").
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
- A card that expires as the pointer arrives, before the hold does, stays on
  screen until the pointer leaves, with its action buttons insensitive, and a click only puts it away: the
  notification is closed, and an action would reach no one.
- The per-app cap passes over a card under the pointer, and puts it away
  shortly after the pointer leaves.
- A word too long for a line goes on over the lines there are (`WordChar`), in
  the summary as in the body.
- A body is cut by the text it shows (400 characters), not by its markup, so
  a long link address never uses up the text behind it.
- A body looks as its markup says: `<b>`, `<i>`, `<u>`, `<a>` (underlined) and
  `<span foreground|weight|size>`, which can make text smaller but not larger
  (a card's height is bounded by its lines), and whose weight counts to the
  hundred: a font is matched by family, weight and slope alone, so no body asks
  for more than twenty matches, whatever sizes it names. `<br>` and a paragraph's end are
  line breaks, and `<img>` is its `alt` text. Anything else between angle
  brackets is text (`<ann@example.org>`, `x < 5 and y > 3`), and shown. A closing
  tag ends the innermost open one of its name, so tags may overlap. An entity
  for a control character other than a line break is a space, like the character
  itself. A body with nothing to see in it (`<b></b>`) takes no line. The body is
  read once, from markup to the text and its runs (`read_body`, on the toolkit's
  `MarkupRuns`), and the label is given those (`LabelExt::spans`). The layout
  (`ui/src/text.rs`, `Styled`) measures, wraps and cuts text in the font it is
  drawn in; where the font has no bold or italic of its own, the regular one is
  drawn heavier or slanted.
- Click body = the `default` action when the card has one (the spec's
  "notification clicked"), else dismiss (a resident card is not
  dismissed: its popup is only put away); × = dismiss via the daemon's
  `Dismiss(key)` (reason 2, user-dismissed — `CloseNotification` reports 3,
  "closed by a call"); action click = `InvokeAction(key, action)`, after which
  the daemon itself closes a non-resident card. `default` gets no button.
- Styling reuses the GTK-CSS vocabulary (`notification`, `.critical`,
  buttons) — no new theme machinery.

## Resource budget

What an app controls, and the most of it there can be. The limits on a
notification are constants in `contract/src/notifications.rs`, applied by
`Notification::bound`: by the daemon to what an app sends, and by the shell to
what the owner of the daemon's name sends.

| What | Each | In all | Enforced in |
|---|---|---|---|
| App name, summary, category, action label | 1 KiB | | `bound` (cut) |
| Body | 16 KiB; a card lays out 400 characters, the first 64 styled runs of them as such | | `bound` (cut, never inside a tag); `read_body` |
| Actions | 16 and `default`; key 1 KiB; a card shows 3 | | `bound` (dropped) |
| Icon names | 3 of 4 KiB | | `bound` (dropped) |
| Other hints | nothing kept, nor built while reading | | `hints.rs` |
| Pixels in the daemon | 128 x 128 (64 KiB) | | `hints.rs`, as the call is read |
| Pixels in the shell | the icon's 20 px times the scale (at most 80 x 80, 25 KiB); raw ones not kept | | `Resolver::ready` |
| Pixels decoded | 8 MiB file, 8192 px a side, 16 megapixels | one image at a time, but for those past their deadline | `picture.rs`, `decode.rs` |
| One notification | 130 KiB | | the rows above |
| Live notifications | | 200; the oldest that is not critical makes room | `Store::notify` |
| Closed notifications | | 200 | `Store::close` |
| `GetState`, `GetHistory` | | under 64 MiB (D-Bus carries 128), checked as the crate compiles | `contract` |
| Deadlines | one per live notification | one thread, no queue: it asks the store for the next | `expiry.rs` |
| Holds | 8 clients | | `Store::hold` (refused) |
| Signals waiting to be sent | a key, and an action's (1 KiB) | no limit: one call makes few, and waiting for room could stall the thread that sends them | |
| Updates waiting for the forwarder | a key each | past 32, all are skipped for one read of the state | `catch_up` |
| Commands waiting for the daemon | | 512; one more is dropped, and the state read again | `bus_link.rs` |
| Time on icons | 0.5 s a name | 1 s a card or seed | `IconDecoder` |
| Icon reads left behind | | 4 younger than a minute, 64 in all | `IconDecoder::admit` |

One `Notify` call can be as large as the bus lets it be (128 MiB); its
image is scaled as it is read, its other hints are skipped in place, and its
strings are cut before they are stored.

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
