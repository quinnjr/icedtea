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

`icedtea_icons::desktop::AppIcons` is the one place that turns an app id or an
`Icon=` value into something to draw. The taskbar, the Start menu and the title
bars all ask it, so an app looks the same in each; one table of cases
(`icons/tests/support/app_icon_cases.rs`) is drawn through all three.

For an app id:

1. A `.desktop` entry whose id matches `app_id` (case-insensitive, with
   `.desktop` stripped), or whose `StartupWMClass` matches: its `Icon=`.
2. Otherwise, or when that `Icon=` cannot be drawn, the desktop id (`app_id`
   without an entry) if the theme has an icon by that name, as written or in
   lower case (`foot`, `Gimp` for `gimp`).
3. Otherwise `application-x-executable` (the theme's generic app icon).

`icedtea-desktop-entry` is the one reader of `.desktop` files, for the icons
(as `icedtea_icons::entry`), the Start menu, the taskbar's pins, the
compositor's launch path and the registry's scan. It is a crate of its own
because the registry has no use for the image decoders of `icedtea-icons`. The
crate's own docs say what each of them does with an entry; `launcher_parity`
runs one table of entries through the menu, the compositor and the registry.

It has the one rule for an app that has entries in several directories: the
first counts, whatever it says. With `NoDisplay=true`, or an `OnlyShowIn` or
`NotShowIn` that leaves this desktop out, the app is not in the menu, not
launched and not registered, though its windows still have that entry's icon.
`Hidden=true`, or a `Type` other than `Application`, means there is no app.
With a `TryExec` that is not installed the app is listed but not launched. In
none of these is a later copy used instead. Only a copy that says nothing is
passed over: one without a name or program (unless it hides the app), and one
that cannot be read. If all are like that, the first that can be read gives the
windows their icon. The Start menu's directories come first, the user's before
the system's, then the rest of XDG's.

Not read are:

- a file over 1 MiB. It is skipped rather than cut short, as what is cut off
  might be what hides the app;
- anything but a regular file, or a link to one;
- a link to a file that somebody else could have written. A link is followed
  when its target belongs to whoever made the link or to root, and nobody
  outside them and their own groups may write it. That keeps the links of
  dotfile managers and Flatpak working, while no link hands the session to
  another user.

The name is the `Name[xx]` of the user's locale, else the plain `Name`, and
only without one the first translation there is. The registry stores
untranslated names, as it outlives a change of locale.

For an `Icon=` value:

- An absolute path is that file, if it can be drawn. It keeps its own colours
  unless its name ends in `-symbolic`.
- Anything else is a theme icon name. A trailing `.png`, `.svg` or `.xpm` is
  not part of the name.
- XPM is not decoded, so an `.xpm` counts as no icon.
- An image that is not square is fitted by its longer side and centred.
- An SVG is scaled by its `viewBox`, or without one by its `width` and
  `height` if both are there in absolute units. Any other (one missing, in
  percent or in `em`) is as large as the box it is drawn in.
- What is done with an SVG's text before it is parsed takes one pass over it,
  whatever is in it: its depth is counted tag by tag, and a colour written in
  percentages is only looked for in the 64 bytes after `rgb(`.
- "Can be drawn" means it was: the file is decoded once and the answer kept. An
  icon with one broken size is drawn from another.

Resolving therefore reads and decodes files, and is done on a worker thread:
one in the compositor (section 5) and one in the shell, which the panel and the
Start menu share. Both show the last answer there was, or the generic icon,
until the new one arrives as a message. The panel has one question out at a
time.

`AppIcons::refresh` notices apps and icons installed, updated or removed, from
the times of their files and directories. Each user asks for it when it has a
reason to, never on a timer: the panel and the title bars when a window opens,
the panel also when a pin is added, the Start menu when it opens. A change also
makes every `IconTheme` of the process, the toolkit's own included, read the
themes again. An `IconTheme` remembers that a name has no icon for one second
only, and never records the `image-missing` fallback under another name, so an
app that is painted in the middle of its update gets its icon afterwards.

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
  `system-reboot-`, `system-shutdown-symbolic`). Log out needs a second press, and
  its row asks for it: the first turns it into a red "Confirm log out", until
  something else is done. (A status line would lie under the flyout with the
  bar at the top.) An action that fails closes the flyout and says so in the
  status line. The old power row is removed.
- **Search.** A 38 px field, `#24242c`, with `edit-find-symbolic` leading and
  a 2 px accent underline (`#6b9bd8`) while focused.
- **Header.** "Pinned" left-aligned (14 px, 600 weight); "All apps ›" a small
  flat button right-aligned in the same row. All apps shows "‹ Back" in the
  same place.
- **Pinned tiles.** A 4-column grid, 8 px gap; each tile 96 px tall, `#24242c`
  with a 4 px radius, the 32 px app icon top-left and the label bottom-left
  (at most two lines, broken at a space where there is one, then ellipsised).
  Hover lightens; keyboard selection uses the
  accent outline instead of today's bold blue fill. Tile groups render the
  same grid under their group header.
- **Cut names.** Any name, group title or subtitle that is not shown whole has
  all of it as tooltip and accessible name.
- **Lists** (Most used, Recent, All apps, search results): 40 px rows,
  a 24 px app icon, the name; result rows keep their subtitle in secondary
  text (`#a0a0aa`). A–Z letter headers are 12 px secondary text.
- **Flat controls.** Every launcher control is styled by the shell
  stylesheet (no Adwaita button bevel/gradient inside `#launcher`): a
  transparent background, `#26262e` on hover, and the accent focus ring.

### 4. Panel and taskbar

- **Start button:** the icedtea logo (`icedtea-start`, a symbolic SVG shipped
  in `shell/data/icons/hicolor/scalable/apps/` and installed into hicolor)
  in place of the word `start`; the accessible name stays "Start". Where the
  logo is not installed the button says "Start", from the first answer of the
  icon worker on, which is asked for as soon as the panel starts.
- **Window buttons:** a 16 px app icon (section 2) before the title.
  Collapsed buttons (when the taskbar is crowded) show the icon alone, with
  the title as tooltip and accessible name; so does a title that is cut. Room
  is counted in text cells, of which a CJK character takes two.
- **Clipboard:** `edit-paste-symbolic` in place of `clip`.
- **Tooltips** are drawn by `icedtea-ui`: any widget's `.tooltip()` shows
  after the pointer has been on it for 500 ms, in a popup that takes neither
  input nor a grab, below the widget or above it at the edge of the output.
  Leaving, a press, a key or a scroll hides it. The one timer is the wait for
  a tooltip to show.

### 5. Title bars (compositor)

- Minimise, maximise/restore and close use `window-minimize-symbolic`,
  `window-maximize-symbolic`/`window-restore-symbolic` and
  `window-close-symbolic`, rendered through `icedtea-icons` at 16 px and
  recoloured to the title text colour (focused and unfocused).
- A 16 px app icon (section 2) sits 8 px from the left of the title bar, the
  title text shifted to follow it.
- Icons are found and drawn on a worker thread: the compositor's own never
  reads an icon or a directory. Until the answer is in, a title bar shows the
  generic icon, or the last colour's pixels, and font glyphs for buttons.
  Each window has at most one question out, so a client that keeps changing
  its app id cannot queue up work.
- An answer redraws the title bars that show something else, and only those.
  It configures no client, moves no focus and restacks nothing: an X11 window's
  title bar, whose nodes lie among the windows, keeps its place there. While
  the session is locked nothing is drawn; unlocking redraws every window.
- An unfocused window's symbols are as dim as its title, drawn from the icon
  theme or from the font.
- Rasters are memoised like `title_rasters`, keyed additionally by the icon
  shown and the text colour; a theme change (palette reload) invalidates them.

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
- `AppIcons`: the table above; a desktop id match, a WM class match, an `app_id` that is
  itself an icon name, and the generic fallback (fixture XDG dirs).
- Launcher: view tests assert the rail has four icon buttons with accessible
  names, the power flyout lists five actions and dispatches each, tiles carry
  icons, and the shadow inset is excluded from the input region. The gallery
  and visual gate gain a Start-menu capture compared against a reference.
- Panel: the start logo and clipboard icon render; a window button carries
  its app's icon; a crowded taskbar collapses to icons with tooltips.
- Compositor: title-bar icon and glyph rasters are memoised and invalidated
  by a palette change; the title text shifts right by the icon's width. An
  icon that arrives for a covered X11 window stays covered, with
  `raise_on_focus` off.
- Manual check in the VM through `vagrant/verify.sh`, which gains a Start
  menu screenshot.

## Order of work

1. Extract `icedtea-icons` (no behaviour change; the whole suite stays green).
2. `AppIcons` and `StartupWMClass`.
3. Start menu restyle and power flyout.
4. Panel and taskbar icons.
5. Compositor title-bar icons.
6. B3 notification alignment (on the B3 branch).
