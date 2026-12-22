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
  snapshot that still lists it has the daemon told again. One closed by an
  action it was given is never told of as dismissed (see "Clicks and the
  daemon"). The stack and the center are both read off
  those records. Each `Added` fetches its one card (`GetNotification`) off
  the stack's thread; the stack itself never waits on the bus or a file. The stack's commands and those reads share one connection, so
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
- **A press is on a part of a card, and counts at the release if that part is
  still there and still says the same.** The click then goes to the notification
  as it is by then. So × works however often the app updates its card meanwhile;
  an action counts if one with the same key and label is there, wherever in the
  row; and the body counts if its default action is the same, or still absent.
  A part that is gone or changed does nothing, and so does a card that ended. It
  is the same card while the id, the daemon and the app name are: any app may
  name any id in `replaces_id`, and nobody has pressed what another one puts
  there. The parts' node keys are made of just that, and a press ends with its
  node. An updated card moves to the top of the stack; the toolkit's button takes
  a release at the point where it was pressed for one on it, wherever it is now.
  A click dealt with in one go with an update, before there is a view of that,
  is held to the same rule (`counts` in `notif_view.rs`), and so is one the
  daemon gets after an update it had not told of yet.
- **A card and its versions:** see the section of that name.
- **Which icon:** the daemon passes on every picture the app gave, in the
  spec's order (`image-data`, `image-path`, `app_icon`, `icon_data`, with 1.1's
  `image_data` and `image_path`). The shell takes the first that turns out to be
  an image: a path or `file://` URI, a name in the icon theme (with its
  `-symbolic` variant, never a "missing" stand-in, nor an `.xpm`, which nothing
  here can draw), raw pixels, and last the app's initial. A card does not wait
  for its icon: it is up at once with the initial. An update keeps the last
  picture only if it names the same icon (for a file, which can have been written
  anew, only if the summary is the same too), and only until its own is settled:
  a picture never stays beside a text it may not belong to. Only cards on screen ask for one, made for the
  20 px box at the scale of the output they are on, and again when that changes.
  A symbolic file is drawn in the card's text colour, whether it came by name or
  by path. An image larger than its box is averaged down to it, so thin strokes
  stay. A photo is turned the way up its EXIF data says.
- **Images are untrusted input**, and a decoder given one can run on, take all
  the memory or crash. A thread that does so cannot be stopped; a process can.
  So every file is found, opened, read and decoded in a process of its own
  (`shell/src/notif_icons.rs`), which draws that one image and ends: the shell's
  own binary, run again through `/proc/self/exe` with one argument, so there is
  nothing more to install and it is always the same build. Before it is told
  what to read it has a second of processor time, 512 MiB of address space, 16
  descriptors, no core file and no file it could write; it can gain no
  privileges, and has none of the shell's environment but what finds the icon
  theme. All it can answer is the box's pixels, exactly as many bytes as that
  takes. It has two seconds, and is killed and reaped then or when it is done.
  That is twice its processor time, so a file that only costs work ends on that
  limit and is known to be no good; one that is out of time may have met a disk
  that does not answer, or a busy machine, and the card asks for it again, twice
  and no more, 2 and then 8 s later. Until then it keeps the picture it had.
  Two run at once at most, one for any one app, and the app that waited longest
  is next. One that even a kill does not end gives up its place, but its app
  gets no other until it is gone. Only cheap checks remain in the decoders
  themselves: a regular file, its size, and the size an image declares, along
  with those of the images that an ICO, a WebP or an SVG has in it, which are
  what its decoder goes by. (This replaced, after four review
  rounds had each found another way past it, a meter of what drawing an SVG
  costs.) Raw pixels stay in the shell: they are 128 a side at most, checked and
  scaled by the daemon as the call was read.
- **What is an SVG:** a file named `.svg`, or one that is XML with an `<svg>` in
  it, whatever its name. The helper process looks, not the shell.
- **What an SVG is scaled from** (`settle_view_box` in `ui/src/icons/mod.rs`,
  for every icon): its `viewBox`; without a valid one its own size, if the root
  has both a `width` and a `height` that are lengths; else nothing. A missing
  one, a percentage or `auto` means that it is as large as its box, a unit to a
  pixel.
- **Budget:** everything an app controls has a limit, enforced where it comes in
  (see "Resource budget").
- **Clicks and the daemon:** a click is never sent to a daemon other than the
  one that is running (calls go to its own bus address, so none starts another),
  and an action the user chose is carried out or its card is there again. If the
  call fails, gets no answer, or finds the queue full, the card comes back
  (`ActionLost`); it is never dismissed instead, which would tell the app the
  opposite. While the daemon is known to be gone its cards can be read, and only
  their × does anything. After 5 s without it, or at once when the name is
  another program's, they leave the screen, critical ones too. The module doc of
  `notif_view.rs` has the table.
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
  and while it waits off screen behind those shown. Both clocks start
  afresh together, so no card is closed before it was seen or while it is
  being read. The pointer counts as gone once it has been off the card for
  150 ms: crossing from one part of a card to another is a leave and an enter.
  The holds of waiting cards carry over from one surface to the next (one held
  for the pointer is let go as its surface ends).
- The newest cards that fit whole are on screen, four at most: as many as the
  surface has room for, whose height the compositor sets (640 px, or what the
  output and its bars leave), going by how tall each card came out in the last
  frame. So the count follows a change of output, scale or bar, and a card that
  grows as it is updated. One not drawn before gets a frame to be measured in.
  The newest is there whatever its height, with its × at the top.
- The cards of a daemon that is gone, kept for the pointer, are older than all
  that the one there now has sent.
- A card that expires as the pointer arrives, before the hold does, or that a
  snapshot lacks while the pointer is on it, stays on screen until the pointer
  leaves, with its action buttons insensitive, and a click only puts it away: the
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
  for more than twenty matches, whatever sizes it names. `<br>` is a
  line break, a paragraph has lines of its own, and `<img>` is its `alt` text. Anything else between angle
  brackets is text (`<ann@example.org>`, `x < 5 and y > 3`), and shown. A closing
  tag ends the innermost open one of its name, so tags may overlap, and one that
  is empty (`<a href="x"/>`) has nothing in it. An entity
  for a control character other than a line break is a space, like the character
  itself. A body with nothing to see in it (`<b></b>`) takes no line. The body is
  read once, from markup to the text and its runs (`read_body`, on the toolkit's
  `read_tag` and `MarkupRuns`, as a label's markup is: a `>` in a quoted value
  does not end the tag, and an address has its entities decoded), and the label is given those (`LabelExt::spans`). The layout
  (`ui/src/text.rs`, `Styled`) measures, wraps and cuts text in the font it is
  drawn in; where the font has no bold or italic of its own, the regular one is
  drawn heavier or slanted.
- Click body = the `default` action when the card has one (the spec's
  "notification clicked"), else dismiss (a resident card is not
  dismissed: its popup is only put away); × = dismiss via the daemon's
  `Dismiss(key)` (reason 2, user-dismissed — `CloseNotification` reports 3,
  "closed by a call"); action click = `InvokeAction(key, action)`, after which
  the daemon itself closes a non-resident card. What each does to a card that was
  updated since `key`, and what it answers, is under "A card and its versions".
  `default` gets no button.
- Styling reuses the GTK-CSS vocabulary (`notification`, `.critical`,
  buttons) — no new theme machinery.

## A card and its versions

A `NotificationKey` names one **version**: what one `Notify` sent. The user
deals with a **card**, which is an unbroken run of versions: the same daemon and
id, one app, and never closed in between. Only the daemon sees every version, so
it alone knows where a run begins and ends (`Live::since`). The shell takes a
version by the same app for the next of its card until the daemon says
otherwise.

Two functions in the contract crate compare versions, and nothing else does, in
the daemon or the shell:

- `key.is_version_of(since, now)`: `key` is one of the card that is at `now` and
  began at `since`;
- `last.covers(key)`: word of `last` is also word of `key`: the same id of the
  same daemon, sent no later.

| Event | Goes by | When the card has moved on to a later version |
|---|---|---|
| × (`Dismiss`) | the card | the daemon closes it as it is now |
| An action, a click on the body (`InvokeAction`) | the card, and the action's key and label | carried out if the version there now still has that action; if not, the card comes back as it is now |
| An update by the same app | the card | a new version pops up, with a new clock; one of a card the user closed, or acted on, stays away until the daemon has answered |
| Another app's under the id | a new card | what was closed, pressed or drawn before is none of its business |
| The daemon's word that a card ended (closed, expired; the answer to a click) | every version up to the one it names | an earlier one here goes too; a later one is another card, and shows even if it had been taken for an update of one the user closed |
| DND hides it | the same | an earlier one here is hidden |
| DND lifts, or a seed lists it | the version | the same version is one already seen, and stays as it was; a later one is an update |
| The popup's own time runs out | the version | nothing: the update has a clock of its own |
| `HoldExpiry` | the version | nothing: the update is announced, and held then if it has to wait |
| An icon is there, or late | the card, from the first version with the same icon (for a file, the same summary too) | it is this version's as well; a job on its way is not started again |

`Dismiss` answers with the last version of the card there was, `InvokeAction`
with that if the card is gone and with nothing if it is still there (it is
resident, or lacks the action). If the card had ended before the call came in,
the last version is the one before whatever has the id now, or the last number
given out. The shell takes the answer as it takes word that a card ended. Without
an answer it asks again after the next seed, by the version the user closed; an
action is not repeated, its card comes back.

**Where a dismissal ends.** A download closed at 40 % must not come back because
41 % was already on its way, and one that begins later must show, though it has
the same app and may have the same id. The line is the end of the run, which is
when the daemon closes the card. It then tells the app that the user dismissed
it, so whatever the app sends to that id from there on it chose to send, and is
news. Neither a time nor the contents could tell the two apart, and the shell
cannot either, if it reads a snapshot after both: until the daemon answers it
keeps the card away, and shows it if it turns out to be another. A card shown a
moment late is better than one that the user closed and that comes back.

`nothing_that_fails_on_the_way_leaves_the_stack_wrong` in `notif_view.rs` checks
this table against a model of its own, with updates, seeds, reconnects, lost
answers and icons in any order.

## Resource budget

What an app controls, and the most of it there can be. The limits on a
notification are constants in `contract/src/notifications.rs`, applied by
`Notification::bound`: by the daemon to what an app sends, and by the shell to
what the owner of the daemon's name sends.

| What | Each | In all | Enforced in |
|---|---|---|---|
| App name, summary, category, action label | 1 KiB | | `bound` (cut) |
| Body | 16 KiB; a card lays out 400 characters, the first 64 styled runs of them as such | | `bound` (cut, never inside a tag or an entity); `read_body` |
| Actions | 16 and `default`; key 1 KiB; a card shows 3 | | `bound` (dropped) |
| Icon names | 3 of 4 KiB | | `bound` (dropped) |
| Other hints | nothing kept, nor built while reading | | `hints.rs` |
| Pixels in the daemon | 128 x 128 (64 KiB) | | `hints.rs`, as the call is read |
| Pixels in the shell | an icon's 20 px times the scale, and what an app sent, each at most 80 x 80 (25 KiB), while the popup is up | | `notif_view::ready`, `NotifView::sync_icons` |
| Decoding a file | a process: 1 s of processor time, 512 MiB; a 32 MiB file | 2 at once, 1 an app; besides, 8 that a kill does not end | `notif_icons.rs` |
| One notification | 130 KiB | | the rows above |
| Live notifications | | 200; the oldest that is not critical makes room | `Store::notify` |
| Closed notifications | | 200 | `Store::close` |
| `GetState`, `GetHistory` | | under 64 MiB (D-Bus carries 128), checked as the crate compiles | `contract` |
| Deadlines | one per live notification | one thread, no queue: it asks the store for the next | `expiry.rs` |
| Holds | 8 clients | | `Store::hold` (refused) |
| Signals waiting to be sent | a key, and an action's (1 KiB) | no limit: one call makes few, and waiting for room could stall the thread that sends them | |
| Updates waiting for the forwarder | a key each | past 32, all are skipped for one read of the state | `catch_up` |
| Commands waiting for the daemon | | 512; one more is dropped, and the state read again (an action's card comes back) | `bus_link.rs` |
| Time on icons | 2 s a name | 3 s a card, which waits for none, and three times if that was too short | `notif_icons.rs` |
| Icons waiting | | those of the cards on screen, 4 at most | `IconLoader::want` |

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
