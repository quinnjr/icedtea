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

- `IconTheme::from_env()`: the chain of the theme chosen in Settings (9) or
  else of that in `settings.ini`, then Adwaita, then hicolor.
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
windows their icon.

An entry may be in a directory below, up to four deep, and its id has a `-` for each
`/` (`kde/foo.desktop` is `kde-foo`). Within one of the directories the file nearest
to it counts. A link to a directory is not followed, so there are no loops, and
nothing is trusted by way of one.

The directories are XDG's, for all of these the same
(`icedtea_desktop_entry::app_dirs`): `applications` in `$XDG_DATA_HOME`, then in
each of `$XDG_DATA_DIRS`, with the spec's defaults, so `/usr/local/share` and
Flatpak's `exports/share` count. All of them are trusted to name programs that
run as the user: they are the user's own, or named by the environment the
session was started with, and who sets that has `PATH` as well. In each, a link
is followed by the rule below.

Not read are:

- a file over 1 MiB. It is skipped rather than cut short, as what is cut off
  might be what hides the app;
- anything but a regular file, or a link to one;
- a link to a file that somebody else could have written. A link is followed
  when its target belongs to whoever made the link or to root, and nobody
  else may write it. A group may, if it is root's, or if `/etc/passwd` and
  `/etc/group` say that it is the primary group of the link's owner and has
  nobody else in it. A group they do not know does not count as such. That
  keeps the links of dotfile managers and Flatpak working, while no link hands
  the session to another user.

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
- An SVG is told by what is in the file, not by its name.
- "Can be drawn" means it was: the file is decoded once and the answer kept. An
  icon with one broken size is drawn from another.

Resolving therefore reads directories and waits for drawings, and is done on a
worker thread: one in the compositor (section 5) and one in the shell, which the
panel and the Start menu share. Each keeps the last question of everyone who
asked, answers it again whenever the answer changes, and never has to be asked
twice. Whoever asked shows the last answer there was, or the generic icon, until
the first one arrives.

#### Who draws

An app's icon is a file from anywhere: an SVG that nests or refers to itself
until the stack or the memory is gone, a PNG of a few bytes that is gigabytes
decoded, a path on a mount that never answers. No check made beforehand is
complete, so no program of the desktop opens an icon file. `icedtea_icons` has
it drawn in another process, whichever file it is: the system's own themes too,
since a third-party theme in `/usr/share/icons` is as much of an unknown as an
app's icon, and one way for all is less to get wrong than two.

- **Paint never waits.** A thread that paints starts no helper, waits for none,
  and touches no file for an icon. It draws what is ready. If that is not there
  at the size it needs, it draws the size there is, scaled; if there is none,
  nothing, or the word or glyph the caller has for that; and it is painted again
  when better pixels arrive. To ask is to look into a table in memory and, for
  what is not in it, to leave a note.
- **One table for each process** (`icons/src/drawn.rs`), by icon (a name or a
  path) and size. Threads of its own, up to eight and none while there is
  nothing to do, take the notes and have helpers draw them.
- **A symbolic icon is drawn once for each size**, as a mask: how much of each of
  the palette's four colours a pixel has, and what it has of its own. Colouring
  it is arithmetic on the spot, so a new colour, or a transition from one to
  the next, costs no helper.
- **A change of scale** makes sizes be asked for that are not in the table. The
  ones there stand in, scaled, until they are drawn.
- **An answer is final or provisional.** Final is a picture, and "there is
  none": a helper that ran to its end said so. A helper that was late, was ended
  by a limit or by anything else (the kernel's OOM killer), said less than it was
  asked, or could not be started said nothing about the icon. That is provisional, and tried again: at
  most four times in all, with 1, 5 and 25 seconds in between and more time at
  each (0.5, 2, 4 and 8 seconds). Nobody has to ask for that, and all who asked
  hear of what comes of it. After the fourth time it is final, so one that runs
  into its limits whenever it is drawn costs at most that.
- **Final is not for ever.** `AppIcons::refresh` (below) has every icon looked at
  again that may be another by now. One that was given up gets one more try
  then, if the last is a minute ago.
- **Each size counts for itself.** What a helper drew before it was ended is
  kept, and only the rest is tried again.
- **One dead mount blocks no other icon.** A first try waits for half a second,
  goes before every second one, and at most half of the threads are busy with
  icons that failed before.

The helper (`icons/src/helper.rs`):

- **Which program.** The running one, started again with `--decode-icon`.
  `icons::helper::enter()` is the first line of `main`: in the helper it draws
  and exits, before anything opens a display, a seat, a GPU or D-Bus. The
  helper has no descriptors but its three, an empty environment but for where
  icons are, no way to gain privileges, and it goes when its parent does.
- **A program with images of its own** calls `enter_with` with what draws them:
  the shell has the images on its notification cards drawn like this, and leaves
  every other job to `helper::draw`.
- **A program that does not call `enter`** has no icons from
  `IconTheme::from_env()`, and says so in its log. It does not draw them itself.
  A theme made from given directories (`IconTheme::with_name_and_roots` and
  the like) draws on the spot: that is what the helper itself does, and tests.
- **One icon for each process.** It is given one name or path and the sizes that
  are wanted, so nothing of one app's file can be in another's result. It finds
  the file as well: a lookup touches as many places as a read. Starting one takes
  about 2 ms.
- **What it answers**, for each size: a picture and the version of the file it is
  from (below), that there is none, or, if it was told the version that is in the
  table, that this is still the one. The last costs no drawing.
- **Limits**, set before it is told what to read: one second of CPU for each
  size, 512 MiB of address space, 16 descriptors (it sets that one itself, once
  it has closed what it inherited, which may be more), no file may be written and
  no core dumped. It cannot say more than the pixels asked for.
- **Time.** One that is not done by its deadline is killed and waited for. If
  even that does not end it (a disk that is gone), it is left alone, its icon
  is given up, and at 64 of those no more are started until one has ended.

What is kept: up to 32 MiB of pixels. Beyond that the pictures go that nobody
has used for ten seconds; that they can be drawn stays known, so making room is
no reason to ask for them again. Only painting them is.

The service units have neither a sandbox nor a seccomp filter or limits of
their own that a second process would run into. The helpers are in the unit's
cgroup and count towards what it uses.

**What it costs** (release build, 120 apps with real SVG icons in the user's
theme; `shell/tests/icon_cost.rs`):

| | plain theme | and 120 directories of 300 icons |
|---|---|---|
| Start menu, first time: first answer | 0.30 s | 0.30 s |
| all icons | 0.51 s | 0.52 s |
| Start menu, again | 0.2 to 0.4 ms | 0.3 to 0.6 ms |
| painting all of them | 0.3 ms or less | 0.3 ms or less |

One of those icons takes 0.43 s by itself, the usual one 2 ms. A window with 20
symbolic icons of the large theme, like Settings, has them all 7 ms after its
first frame; no frame takes longer for them than 1.3 ms, and another colour for
all costs 0.03 ms.

**What makes a picture stale.** `AppIcons::refresh` notices apps and icons
installed, updated or removed, and another theme chosen. A file or directory is
taken for what it was as long as its path, device, inode, size, and the times of
its last write and last change are the same (`icedtea_desktop_entry::stamp`).
The time of the last write would not do: Flatpak and Nix set the same for every
file. An icon that is gone is news too, also if its picture was dropped to make
room.

It compares the desktop entries, the directories of themes, and the
`settings.ini` that names the theme unless one is chosen in Settings (9), whether that is there or not; the worker
does that itself, as these are the session's own directories, without which
there is no menu either. An icon file is only ever looked at by a helper: if a
theme's directory or the choice of theme changed, every icon is, when it is next
used; otherwise the ones an `Icon=` names by path. A theme's file that is
written over in place, and not replaced as every package manager does, is
therefore noticed with the next change to its directory, as in GTK. Each user
asks for it when it has a reason to, never on a timer: the panel and the title
bars when a window opens, the panel also when a pin is added, the Start menu
when it opens. A program without `AppIcons` (Settings) has the theme as it was
when it first showed an icon.

### 3. Start menu (Option A)

Layout and behaviour follow the Win10 spec; the look changes:

- **Surface.** `LAUNCHER_SIZE` grows by a 24 px shadow inset on the right and
  top (the layer surface draws its own shadow). The input region is the
  640×600 panel only, so clicks in the shadow reach the windows beneath.
  Panel: `window_bg` (the colours are section 7's tokens), a 1 px `line`
  border, and a box-shadow of `0 4px 20px`, which fades out within the inset (the
  mockup's `0 16px 48px` would be cut off there).
- **Rail** (48 px, `sidebar_bg`), bottom-aligned, icon-only with tooltips and
  accessible names: user avatar (initial disc, `accent_bg`), the user's
  folders (`folder-documents-`, `folder-download-`, `folder-music-`,
  `folder-pictures-`, `folder-videos-symbolic`), Files (`folder-symbolic`), Settings (`preferences-system-symbolic`), Power
  (`system-shutdown-symbolic`).
- **Power flyout.** Power opens a popup (the context menu's `Cmd::OpenPopup`
  path) listing Lock, Log out, Suspend, Restart and Shut down, each with its
  symbolic icon (`system-lock-screen-`, `system-log-out-`, `weather-clear-night-`,
  `system-reboot-`, `system-shutdown-symbolic`). Log out needs a second press, and
  its row asks for it: the first turns it into a red "Confirm log out", until
  something else is done. (A status line would lie under the flyout with the
  bar at the top.) An action that fails closes the flyout and says so in the
  status line. The old power row is removed.
- **Search.** A 38 px field, `field_bg`, with `edit-find-symbolic` leading and
  a 2 px accent underline while focused.
- **Header.** "Pinned" left-aligned (14 px, 600 weight); "All apps ›" a small
  flat button right-aligned in the same row. All apps shows "‹ Back" in the
  same place.
- **Pinned tiles.** A 4-column grid, 8 px gap; each tile 96 px tall, `raised_bg`
  with a 4 px radius, the 32 px app icon top-left and the label bottom-left
  (at most two lines, broken at a space where there is one, then ellipsised).
  Hover lightens; keyboard selection uses the
  accent outline instead of today's bold blue fill. Tile groups render the
  same grid under their group header.
- **Cut names.** Any name, group title or subtitle that is not shown whole has
  all of it as tooltip and accessible name.
- **Lists** (Most used, Recent, All apps, search results): 40 px rows,
  a 24 px app icon, the name; result rows keep their subtitle in secondary
  text (`text_dim`). A–Z letter headers are 12 px secondary text.
- **Flat controls.** Every launcher control is styled by the shell
  stylesheet (no Adwaita button bevel/gradient inside `#launcher`): a
  transparent background, `control_bg` on hover, and the accent focus ring.

### 4. Panel and taskbar

- **Start button:** the icedtea logo (`icedtea-start`, a symbolic SVG shipped
  in `shell/data/icons/hicolor/scalable/apps/` and installed into hicolor)
  in place of the word `start`; the accessible name stays "Start". Where the
  logo is not installed, or is late, the button says "Start", from the first
  answer of the icon worker on, which is asked for as soon as the panel starts.
- **Window buttons:** a 16 px app icon (section 2) before the title.
  Collapsed buttons (when the taskbar is crowded) show the icon alone, with
  the title as tooltip and accessible name; so does a title that is cut. Room
  is counted in text cells, of which a CJK character takes two.
- **Workspaces:** one button after Start, with four panes
  (`icedtea-workspaces`, shipped like the logo) and the name of the workspace
  that is shown, cut at 14 cells; whole in the tooltip and in the accessible
  name "Workspaces, <name> is active". It opens a popup with a tile for each
  workspace, in order: a miniature of the screens with the windows where they
  are, as stacked, each with its app's icon; the minimised ones are small
  icons beside the name. A click, Enter or the digits 1 to 9 go to a
  workspace and close it; the arrows move among the tiles. One workspace spans
  all outputs, so each miniature has all of them. The windows' places are part
  of the state that the shell has; only the outputs and the stacking order are
  asked for (`ScreenLayout`, contract version 15), as it opens and, while it is open, at
  most every 50 ms after a change, of the outputs too (`ScreensChanged`). The tiles follow
  what changed in that time at once. It opens after 100 ms without an answer, with icons
  alone. Its size follows the number of workspaces. Clicked before the shell knows of any,
  it opens once it does; the button has its icon alone until then. A digit typed within
  about 50 ms of the click still goes to the window that has the keyboard, as the popup has
  yet to get it.
- **Focus ring:** only a surface that has the keyboard shows one. An arrow with nowhere to
  go leaves it.
- **What is open:** its button is lit (`#bar button.active`): Start, the
  workspaces or the clipboard, one at a time. Both popups close
  when the bar gets another size or scale, or goes to another screen, as their button is
  somewhere else then; that of the workspaces also when the screens change. The menu goes once a popup that
  was clicked is there, or has failed to open. The indicators that are on are lit
  too.
- **Clipboard:** `edit-paste-symbolic` in place of `clip`, which it says where
  the theme has no such icon.
- **Tooltips** are drawn by `icedtea-ui`: any widget's `.tooltip()` shows
  after the pointer has been on it for 500 ms, in a popup that takes neither
  input nor a grab, below the widget or above it at the edge of the output.
  Leaving, a press, a key or a scroll hides it, and one that is still to come does not
  come then until the pointer has been elsewhere. Nor does it when a popup of the app
  closes and the pointer is where it was. The one timer is the wait for
  a tooltip to show.

### 5. Title bars (compositor)

- Minimise, maximise/restore and close use `window-minimize-symbolic`,
  `window-maximize-symbolic`/`window-restore-symbolic` and
  `window-close-symbolic`, rendered through `icedtea-icons` at 16 px and
  recoloured to the title text colour (focused and unfocused).
- A 16 px app icon (section 2) sits 8 px from the left of the title bar, the
  title text shifted to follow it.
- The close button's symbol has at least 3:1 contrast with the button
  (WCAG 2.2, 1.4.11), whatever the palette is, while the window has the focus or
  the button is hovered or pressed. Otherwise the button and its symbol look like
  the other two, so that the active window can be told from the rest. The symbol
  is in the text's colour where that is enough, or else in the text's of a focused
  window, or else black or white.
- Icons are found and drawn on a worker thread: the compositor's own never
  reads an icon or a directory. The worker answers with pictures, and the title
  bar colours a symbolic one itself. Until the answer is in it shows the last
  picture there was, or else the generic icon, and font glyphs for buttons.
  Each window has at most one question out, so a client that keeps changing
  its app id cannot queue up work.
- An answer redraws the title bars that show something else, and only those.
  It configures no client, moves no focus and restacks nothing: an X11 window's
  title bar, whose nodes lie among the windows, keeps its place there. While
  the session is locked nothing is drawn; unlocking redraws every window.
- An unfocused window's symbols are as dim as its title, but for the close
  button's where that would not show, drawn from the icon theme or from the
  font.
- Rasters are memoised like `title_rasters`, keyed additionally by the icon
  shown and the text colour; a theme change (palette reload) invalidates them.

### 6. Notifications (B3 branch)

The card's icon already resolves from `app_icon`/`image-data`. It switches
its theme lookup to `icedtea-icons` and its app fallback to section 2's
`app_icon`, so a notification with no `app_icon` still shows the sending
app's icon instead of the letter glyph. This lands on
`feature/b3-notification-popups` after this crate exists, or with B3's merge
order reversed. The B3 review loop is not interrupted for it.

### 7. Light and dark mode

- **The setting.** `/org/icedtea/appearance/color_scheme`, `light` or `dark`,
  "Mode" on the Appearance page. The default is `dark`: it is what the bar, the
  menu, the notifications and the title bars were before there was a choice.
- **The tokens.** `registry-schema/theme/{light,dark}.css` hold nothing but
  `@define-color` lines, named by what a colour is for. Every sheet of ours
  names tokens only, so another theme is another pair of such files; a colour
  may be translucent. A sheet has these layers, each over the one before: the
  bundled Adwaita (the metrics), the tokens with `ui/themes/controls.css` (the
  flat look of the controls), the user's own `gtk.css` (Settings only), and the
  program's own sheet. High contrast leaves the controls to Adwaita.
- **The look.** Both modes are flat and grey: no gradient, no tint, and a hue
  only in the accent and in errors and warnings. Text has a contrast of at
  least 4.5:1 and icons 3:1, in every state but the
  disabled one, whose colour has 3:1 on every surface. A border can be told
  from what is at one side of it at least.
- **The title bars' own colours.** `background`, `foreground` and `accent` are
  `auto`, the mode's own, until the user picks one, and a picked one stays in
  either mode. If only one of background and foreground is picked and the
  mode's other one cannot be read with it, the other mode's is used. The first
  three of the picker are the mode's own, and picking one of those is `auto`
  again. A store from before the modes has `#1e1e2e`, `#cdd6f4` and `#89b4fa`
  written out whether or not anybody chose them, so these count as `auto`. So
  does anything that is neither `#rrggbb` nor `#rgb`.
- **The accent** is also that of the bar, the menu and Settings, lighter or
  darker where it could not be seen there.
- **At once.** The shell and the compositor hear of a change from the registry
  and Settings from its own Apply; every open window takes the new sheet
  (`App::with_sheet_from`), popups and an open tooltip included. The compositor gets colours and
  reads no CSS.
- **Other programs** are told by the shell (`shell/src/apps.rs`): it is the
  Settings backend of the portal (`color-scheme`, `accent-color`), and it sets
  GNOME's `color-scheme`, and `gtk-theme` where that is Adwaita or was chosen
  in Settings (9). GTK 3 has a dark Adwaita only with `gnome-themes-extra`. Not
  told: Qt 5, and GTK 3 with a theme that was chosen elsewhere. They are told when
  the look is another one, and whenever the shell gets to the bus, on threads of their own: nothing of ours
  waits for them, and a `gsettings` that does not end is ended, as the
  service behind it may be long at writing to the disk. That may still be served
  later. The shell tries again, after 1 s and then twice as long each time up to
  5 min, at once if there is news, and not at all once it is done. What is refused,
  as without `gsettings`, is left there until there is news. The portal
  finds the backend by `XDG_CURRENT_DESKTOP`, which `icedtea-session-start`
  gives to the user manager for as long as the session is there, and it starts
  only within `graphical-session.target`, which `icedtea-session.target` binds.

### 8. Wallpapers

- **The sets.** Waves (the default), ice cubes and ripples, each with a picture
  for light and one for dark: 3840x2160, grey, PNG, some 8.5 MB in all. They are
  our own work; `session/assets/wallpapers/make.py` draws them again.
- **The settings.** `/org/icedtea/appearance/wallpaper_set` has the name,
  `waves`, `ice-cubes` or `ripples`. `/org/icedtea/appearance/wallpaper` is the
  path of a picture of the user's own, as before, and wins while it is there.
  They are two keys so that a program from before the sets, which takes
  `wallpaper` for a path, finds none there. A set that only a newer program has
  counts as the default and stays stored. The path of the one picture that was
  the default before counts as none.
- **Where they are.** `icedtea/wallpapers/<name>-<mode>.png` in the folders for
  data: `XDG_DATA_HOME`, `XDG_DATA_DIRS`, then `/usr/local/share` and
  `/usr/share`. A package installs them in `/usr/share/icedtea/wallpapers/`, as
  `vagrant/provision-system.sh` does. Without the picture the desktop has its
  plain colour.
- **At once.** The compositor changes to the other picture with the mode, on all
  outputs. The one before stays until the new one is decoded, so that nothing
  flashes.
- **Memory.** A wallpaper is decoded on a thread of its own and kept as large as
  the largest output needs it, in its own pixels: 8 MB for 1920x1080 and 32 MB
  for 3840x2160, and the same again for each output. It is decoded again only
  for an output that needs more, once at a time; if its file is gone by then,
  the one there is stays.
- **The page.** Three pictures to click under "Wallpaper", in the mode that is
  chosen on the page and with that one marked, then the user's own with its path
  and "Choose a picture…". "Remove" is back to waves.

### 9. Themes

The page Themes in Settings, stored under `/org/icedtea/themes`
(`registry-schema/src/themes.rs`): `gtk`, `icons`, `cursor`, `cursor_size`,
`font` and `font_size`. Null, the default of all but the last, is no choice:
then nothing of it is touched, and all is as in 7.

- **What is a theme** (`icons/src/installed.rs`) in `$XDG_DATA_HOME`,
  `~/.themes` or `~/.icons`, and `$XDG_DATA_DIRS`: for GTK 3 or 4 a
  `gtk-3.N/gtk.css` or `gtk-4.N/gtk.css`, for icons an `index.theme` with dirs
  that is not hidden, for the pointer `cursors/left_ptr` or `cursors/default`.
  These dirs are not trusted. A name has no slash, no dot in front and no
  control characters; of names, themes and bytes so many are read and no more;
  what is no file is not opened, so a pipe holds up nothing. Settings looks on a
  thread of its own, one look at a time, whenever the page is opened. Until it
  is first known what there is the lists are off and the page says that it is
  looking: rows that change under the pointer lost the first click. That is for
  4 s at most, or until the look fails, as a disk may never answer: then they
  are on with "Default" and what is chosen, and the page says that the rest is
  not known. The pictures come after the lists and have their room before.
- **Adwaita** is in each list as well, as whoever has another one in GNOME's
  settings could not have it otherwise: "Default" gives back what is set there.
  For icons and the pointer it has to be installed, and counts though its
  `index.theme` hides it. GTK has its own without a file. It goes with the mode
  and is not to be had in light only, which GTK 4 would not follow.
- **The picture** of a GTK theme is painted from the colours that its sheet and
  what that imports define, 16 sheets and 2 MiB at most. Many a sheet, as Arc's,
  is nothing but an import from `gtk.gresource`, which `icons/src/resource.rs`
  reads: no more than a table of offsets, each of them checked, in safe code,
  and zlib with an end to what it may give. Paths of more than 1 KiB and tables
  of more than 4096 entries are refused, as both are the theme's and the search
  takes a step for each letter and entry. That needs no helper. Where there
  are no such colours it says "No preview".
- **Where the pointers are.** libXcursor, libwayland-cursor and wlroots each
  have a list of their own, without `$XDG_DATA_DIRS`. So the compositor sets
  `XCURSOR_PATH` at its start, for itself and what it starts: the dirs of the
  icons, then those of all three (`IconEnv::pointer_path`). `icedtea-wait
  wayland-env` says the same to the user manager, for the services and what the
  bus starts through it, until the session ends. One that the session has set
  stays. Settings lists what is in that path.
- **Light and dark.** `Arc-Dark` belongs to `Arc`, and to `Arc-Light`: the name
  with `dark` in it, wherever between the hyphens, that is otherwise the same.
  Who chooses the light one has the other in the dark mode, if it is for the
  same versions of GTK. Who chooses the dark one has it in both.
- **Reach.** The shell sets `gtk-theme`, `icon-theme`, `cursor-theme`,
  `cursor-size` and `font-name` of `org.gnome.desktop.interface`, which GTK 3
  and 4 follow at once under Wayland. libadwaita ignores `gtk-theme`. Only
  `~/.config/gtk-4.0/gtk.css` changes it, which is the user's and is left
  alone. What the user had set there by themselves is kept in
  `$XDG_STATE_HOME/icedtea/gsettings` before the first change, with what we set,
  and is put back when the choice is taken back, also if the shell was not there
  then. Where there was nothing, the key is reset. X11 programs would need an XSETTINGS manager, which there is none of.
  Flatpak programs hear of the names from the portal, by GTK's backend, but see
  only themes that are Flatpaks as well (`org.gtk.Gtk3theme.*`); the page says
  so if there are such programs and the theme is not among those, and names the
  one that is wanted, which in the dark mode is the dark one.
- **Icons.** The shell, Settings and the title bars take the chosen theme
  (`choose_theme`), before that of `settings.ini`, and tell their helpers by a
  variable. What a chosen theme lacks comes from Adwaita, as many have no
  symbolic icons.
- **The pointer.** X11 programs read it from `RESOURCE_MANAGER` when they are
  started, and those that the compositor starts have `XCURSOR_THEME` as well.
  With a size chosen they have `XCURSOR_SIZE` too, which is all that GLFW, SDL 2
  and Qt 5 know under Wayland, if the scale is 1. At a larger one they do not,
  as X11 programs need it times the scale and would take it before the resource:
  those three then have 24, and the page says that some do.
  The compositor's own pointer, also that of programs that name a shape
  (`wp_cursor_shape_v1`), changes at once (`Runtime::set_cursor_theme`). wlroots
  opens every file of a theme on the main thread, so one with a pipe in it is
  not given to it. Without a choice it is the theme `default` at 24.
- **Uninstalled.** A chosen theme that is not there is as good as none, and
  stays chosen. GTK programs have it again soon after it is installed: the shell
  watches the dirs (`shell/src/watch.rs`, inotify, so nothing wakes it
  otherwise) and looks a few times more within the minute after, as the files of
  a theme come after its dir. For our own pointer and that of X11 programs it is
  the next change or login. In GNOME's settings only a value that is ours is taken back.

## Testing

- `icedtea-icons`: the existing icon tests move with the code. New tests
  cover the mask (a colour is not drawn again) and the
  `StartupWMClass` match.
- `AppIcons`: the table above; a desktop id match, a WM class match, an `app_id` that is
  itself an icon name, and the generic fallback (fixture XDG dirs).
- The helper: files that take all the time, stack or memory there is, and
  helpers that hang, crash, take too much memory or write something else, in
  the shell and in a running compositor, which has to go on drawing frames. A
  bad file costs its own icon, and nothing is left behind.
- Helpers that are slow, hang, are killed or cannot be started at first, while
  the panel, the Start menu and the title bars paint: no frame waits, and the
  right icon is there afterwards without anyone asking again.
- Launcher: view tests assert the rail has four icon buttons, and one for each
  of the user's folders, with accessible names, the power flyout lists five actions and dispatches each, tiles carry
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
