# icedtea Files: Design

**Date:** 2026-12-30
**Status:** proposed; the open questions are at the end
**Replaces:** `2026-08-05-icedtea-fm-design.md` (GTK 4)
**Builds on:** the toolkit (`ui/`), the icon helper process (`icons/src/helper.rs`),
`2026-09-12-m6-toolkit-dnd-design.md`, `2026-08-20-icedtea-xdg-portal-design.md`

## Goal

A file manager of our own, so that the desktop no longer needs Thunar. It looks and behaves like
the rest of icedtea, opens a folder of 100 000 files at once, and never loses a file.

Decided by Joseph:

- A program of its own, in Rust, on our toolkit.
- Mockup B, Explorer style: a command bar with labels, and a details panel that a button hides.
- Right-click menus like those of Windows, as on the design's second page.
- No switch for light and dark in it. Mode, theme and accent come from icedtea Settings.
- GNOME's services underneath (GIO, GVfs, thumbnailers), and not its file manager.
- Later: our own open and save windows for other programs. Designed for here, built last.

From the August spec these still hold: a core that is tested without a display, no blocking call on
the UI thread, a path field on Ctrl+L, an undo list, a view remembered per folder, search that
streams, and a folder that disappears leads to its nearest parent that is still there. GTK, a
settings file of its own, a theme of its own, and GIO for every write do not.

## The window

| Part | What is in it |
|---|---|
| Command bar | New folder, Cut, Copy, Paste, Rename, Delete; at the right Icons and Details, two toggles |
| Second row | Back, Forward, Up, breadcrumbs, search |
| Sidebar | Places: Home, Documents, Downloads, Music, Pictures, Videos, Trash, and what the user adds. Devices: This computer, drives, Network |
| Middle | Tiles, or a table of Name, Changed, Type, Size |
| Details panel | Picture, name, type, size, date, Open |
| Status row | How many items, how many selected and their size, free space |

"Icons" picks tiles or the table. "Details" shows or hides the panel. Both words mean something else
in Explorer, so each gets a tooltip that says what it does.

The design's menus are followed as drawn. A command that a step has not built yet is left out of the
bar and the menus, not shown disabled.

## Parts

| Part | Where | What |
|---|---|---|
| `icedtea-file-ops` | new crate `file-ops/` | The engine that writes: copy, move, trash, delete, undo, journal. `rustix` only. No GLib, no UI |
| `icedtea-files` | new crate `files/` | The program: core, GIO thread, workers, views, D-Bus |
| Item views | `ui/` | A virtual list and grid, with cells, selection and keys |
| Drag, clipboard | `ui/` | Files to and from other programs |
| Mounting | `icedtea-system` | Mounts what is plugged in |

```text
 UI thread, one per window       messages       GIO thread (one)      workers (4)
 state ─ update ─ view   ◀──── Inbox ────   volumes, mounts,      list, stat, sort,
        │                                   monitors, GVfs        GVfs calls
        └────────────── requests ─────────▶        │                   │
                                            operation thread: file-ops, one at a time per drive
```

- One process, however many windows. A second start hands its folders to the first over the bus,
  as Settings does. Each window has a thread and an `App` of its own, as the Start menu has.
- It starts when needed and ends with its last window. A running copy keeps it alive.
- The core is `update(state, message) -> effects`, without a display, a clock or a disk.

## GIO: the crate, not D-Bus by hand

**Recommended: the `gio` crate**, 0.22.11 of 2026-11-14.

| | `gio` crate | D-Bus by hand |
|---|---|---|
| Local files | not needed for either | not needed for either |
| GVfs (network, phones, trash) | public, stable API | GVfs's own protocol between its library and its daemons, over private connections. It is internal and can change with any release |
| Drives | `VolumeMonitor` joins UDisks2 and GVfs | UDisks2 is public, phones and network are missing |
| Licence | the crate is MIT. `libgio` is LGPL and linked dynamically, so our code stays MIT OR Apache-2.0 | none |
| Cost | 68 lines more in `cargo tree`, 26 s more to build, about 8 MB more memory once volumes are watched | thousands of lines of ours |

The crate wants Rust 1.92, the workspace has 1.100. Arch has GLib in every install.

**Its loop beside ours.** GLib's loop runs on one thread of its own with its own `MainContext`.
Objects with signals (volumes, monitors, mounts) live and die there. Results go to a window as plain
data through `Inbox`, which wakes our loop as it does for every other worker. No GLib type reaches
the UI thread, and neither loop runs inside the other.

**Blocking calls** go to four workers, each with a `Cancellable`. A drive that is gone can hold a
call in the kernel, where nothing can cancel it. After 10 s the window says that the place does not
answer, that worker is given up, and a new one takes its place. After eight of those, new requests
to that same place are refused until one returns.

**What GIO is not used for: writing to local disks.** This is from GLib's source, `main` of today,
and a test:

| Call | What it does |
|---|---|
| Rename and local move | Looks whether the name is taken, then calls plain `rename()`. A file that another program creates in between is overwritten |
| Copy | Writes under the final name. When the disk is full, a part of the file stays there: 1 MiB of 4 MB in the test |
| Move to another disk | Copy, then delete the source. Nothing is flushed in between, so a power cut can take both |
| Trash | Correct, but does not say under which name. Undo would have to guess |

So `file-ops` does local files itself. Listing them also goes through `rustix`. GIO does places that
have no local path, file types, programs, drives and the trash's contents.

## What the toolkit lacks

`list_view`, `grid_view` and `column_view` exist, and only the gallery and tests use them. They
recycle rows, and the column header already sorts and resizes. But a row is one label with no icon,
a column view has no cells per column, a selection is a set of row numbers that breaks when the list
is sorted, Shift and Ctrl do nothing, and assistive programs see no items. Mending three widgets
costs more than **one new core with three faces**. The three names then stand on that core, so there
is only one implementation.

Sizes are estimates in lines with tests, to compare them and not to promise.

| Missing | What is built | Lines | Risk |
|---|---|---|---|
| **List and grid for 100 000** | A model trait: length, id at a row, row of an id, cells at a row. A widget holds the model by pointer and a revision, so a rebuild compares two numbers. Position is a row and a rest in pixels, not one `f32` | 2 500 | high: all else stands on it |
| Cells and columns | Icon, text and small text per cell. Sorting and widths from `column_view`. Least widths, and double click fits the text | 900 | middle |
| Selection | By id. Ctrl, Shift, Ctrl+Shift, a caret apart from the selection, Ctrl+A, typing jumps to a name. Reports the whole selection | 700 | middle |
| Rubber band | Starts on empty space only, shows while dragged, scrolls at the edge, and keeps what has scrolled away. Computed from the layout, not from the rows on screen | 400 | middle |
| Rename in place | `editable_label` inside a cell, with the name selected and not its extension | 300 | low |
| Breadcrumbs | A row of buttons. Those that do not fit go into a menu at the left. Ctrl+L turns it into a field | 400 | low |
| Context menus | `popover_menu` gets icons, shortcut texts, separators and submenus. The Start menu's own then moves onto it | 900 | middle: submenus at a screen's edge |
| Splitter | `paned` is there. It needs a double click to reset, and to save its position | 100 | low |
| Files on the clipboard | More than one type per copy, read by type | 500 | low |
| **Drag to and from other programs** | The rest of the September spec's §7: `wl_data_device` in and out, the drag's picture, copy or move, targets per row, a folder that opens when held over | 1 800 | high: other programs' behaviour |
| Screen reader | Roles for table, row, cell and grid, position and count, the active item, actions | 700 | middle |

In all about 9 000 lines. The toolkit has 116 000.

**Measured**, on this machine with 100 000 names: our present `ListItem` model takes 33 ms to build
and 14 MB, and is compared in 2.7 ms at every rebuild (debug build). The comparison is what the
pointer and revision do away with.

## Listing, sorting, watching

Listing has two passes. The first reads names and kinds, the second sizes and dates.

| 100 000 files, tmpfs, release build | |
|---|---|
| Names through `readdir` | 34 ms |
| `stat` of all | 94 ms |
| Sorting by name, bytes only | 4 ms |
| The list in memory | about 10 MB |
| The same through GIO, first 200 / all | 0.9 ms / 202 ms |

- What arrives within 100 ms is shown sorted at once, which covers most folders. In a larger one
  the first 200 are shown meanwhile, the rest is added below, and all is sorted once at the end.
  What the user has selected by then stays where it is on screen.
- Sorting runs on a worker. Names sort as GLib does it for file names, in the user's language with
  numbers by value; folders come first. The new order arrives as a whole.
- A type is guessed from the name. The content is read only for the selected file and before opening.
- A name that is not valid UTF-8 is shown with replacement characters, and used with its real bytes.

**Watching.** A `GFileMonitor` watches each folder that a window shows, and nothing below it.

- Changes are gathered for 100 ms and applied by name. More than 1 000 at once means listing anew.
- The kernel can drop events when its queue is full, and gives out a limited number of watches. In
  both cases the window lists anew when it gets the focus, and F5 always does.
- On network places events may not come at all. The same two rules cover them.
- The selection and the scroll position survive, as both go by id.

## File operations

Losing data is the worst that can happen, so these rules come before speed.

1. **No name is ever overwritten without the user having chosen that file.** The kernel refuses it
   in the same step that creates the name. Looking first is not enough.
2. **A file has its name only once it is complete.** Until then it is `.icedtea-<random>.part` in
   the target folder.
3. **A source is removed only after its copy is complete and flushed to the disk.**
4. **Whatever is replaced goes to the trash.** Data is removed only by "Delete for good", or by a
   replace where there can be no trash and the question said so.
5. **When in doubt, stop that item, keep both, and say so.** The rest goes on.

### Step by step

**Copy a file.** Open the source without following a link and note its identity, size and dates.
Create the temporary file, readable by the user alone. Copy by sharing blocks if the file system can
(`FICLONE`), else `copy_file_range`, else reading and writing. Holes stay holes. Compare size and
dates of the source with those noted: if they differ, it changed meanwhile and the item fails. Set
dates, permissions (never setuid) and attributes. Then `renameat2(RENAME_NOREPLACE)`.

**Move on the same file system.** One `renameat2(RENAME_NOREPLACE)`.

**Move to another.** The whole item is copied first, with every file and folder flushed by `fsync`.
Then exactly the files that were copied are removed. Each first gets a temporary name, is compared
with what was noted, and gets its name back if it is another or has changed. To look first and then
remove would hit a file that a program saves in between. What came into the source meanwhile stays
there, with its folders. If anything failed, all of that item's source stays.

**Replace.** The user has seen both files. The new one is written next to the old and flushed, and
the two swap names in one step (`RENAME_EXCHANGE`). If what was swapped out is not the file the user
saw, they are swapped back and the question comes again. Otherwise it goes to the trash.

**Folder onto folder** merges, and asks about each file that is in both. What is only in the target
is never touched. A folder never replaces a file, nor a file a folder: only Skip and Keep both.

**Trash.** We write it ourselves by the freedesktop rules: the info file first, so that the name is
reserved, then the rename without overwriting. Never by copying to another drive. Where there can be
no trash, the question is "Delete for good?", with Cancel as the default.

**Delete for good** always asks. It walks by open folders and never by path, does not follow links,
and does not cross into another mounted drive.

**The journal** (`$XDG_STATE_HOME/icedtea/files`) has a line for each temporary name before it is
used, and one with the file's identity right after. The next start reads it after a crash. An
unfinished copy, known by its identity, is removed. A file of the user's under a temporary name,
swapped out or about to be removed, **is never deleted**: it gets its name back, or goes to the trash
if the name is taken. A file of unknown identity (FAT gives new ones at each mount) is removed only if
it is empty, else it stays and the user is told its name, as of all that was not finished.

### Hazards

| Hazard | What makes it safe | Test |
|---|---|---|
| Another program creates the same name | Rule 1 | A thread that keeps creating the name; its content must survive every time |
| Full disk | Space is compared before the start. If it runs out anyway, the temporary file goes and the source stays. The user can make room and try again | tmpfs of 1 MB in a user namespace |
| Killed or crashed | Rules 2 and 3, and the journal | `SIGKILL` before and after every system call, one run for each, then a start. Also killed again during that start |
| Power cut | `fsync` of file and folder before a source is removed or a file replaced. A plain copy is flushed at its end, before it says "done". Until then a power cut can leave a new copy empty, and its source is untouched | The order of calls, recorded. A real cut is tried in a VM by hand |
| Stick pulled out | The same as a full disk, with its own text | Error injected at each call; a real stick by hand |
| Cancel | Checked every 8 MiB and between files. What is complete stays and can be undone; the rest is removed | Cancel at every step |
| Symbolic links | Copied as links, never followed inside a tree. The target of a link is not touched by delete | Links to a file, a folder, themselves, nothing, and outside the tree |
| A folder swapped for a link while we work | Everything goes through open folders (`openat`, `O_NOFOLLOW`) | A thread that swaps them; nothing outside may change |
| Copy into itself | The target's parents are compared by identity, not by path | Direct, by a link, and by a bind mount |
| No permission | That item fails and is listed. Never a prompt for the administrator | Folders of mode 000 and 555 |
| Attributes that do not fit (FAT) | Noted and told once at the end. A size over 4 GiB is refused before copying to FAT | VM, FAT and exFAT |
| Pipes, sockets, devices | Skipped and listed. Never opened for reading | One of each |
| Two hard links to one file | Become two files, and the end report says so | |
| Changing only the case of a name on FAT | By way of a temporary name | VM |

**File systems that cannot do it.** NFS and 9p refuse `RENAME_NOREPLACE`; exFAT, NTFS and SMB know
it but not the swap (kernel source, `master` of today).

- Without the first: a file gets its new name by `link`, which also refuses a taken one, and the old
  name is then removed. A folder is renamed onto an empty folder just made, which the kernel refuses
  once there is something in it.
- Without the swap: the old file goes to the trash first, then the new one takes its name. The
  journal knows of the moment in between.
- With none of these, as some FUSE drives may be: look, then rename, as GIO does. The code does it in
  one place, with a log line.

**Two gaps stay.** One is that last case, for some microseconds. The other is a program that holds a
file open and goes on writing to it after it was copied and compared: its last words go with the
source. No file manager can prevent that one on Linux.

**Places without a path** (SMB, SFTP, phones through GVfs) go through GIO, with rules 1, 3 and 5. A
new file is created only if the name is free. A partial one of ours is deleted. A move is always
copy, compare sizes, delete. GIO cannot flush there, so the end is only as safe as the server.

### Undo

Ctrl+Z, for what was done since the program started, the last 50.

| Done | Undone by |
|---|---|
| New folder, new file | To the trash |
| Rename, move | Renamed or moved back, without overwriting |
| Copy | The copies go to the trash, not away |
| Replace | The new one to the trash, the old one back from it |
| Move to trash | Put back |
| Delete for good, empty the trash | Cannot be undone, and the question says so |

Each step notes identity, size and date of what it made. If a file has changed since, undo leaves it
and says so. Redo is not in the first version. Neither is undo for places without a path, except for
renaming.

### Progress and questions

One small window for all operations: what, where to, which file, how much, how long. It appears after
500 ms. Two operations on the same drive run one after the other. The conflict window is as in the
design: both files with size and date, "Do the same for the next …", Skip, Keep both, Replace. For
folders it says Merge. The other files go on while it waits. Closing the main window stops nothing.
A copy holds off sleep. At logout it is cancelled cleanly.

### How it is tested

`file-ops` does every system call through one thin layer. In tests that layer can fail, stop or kill
at call *n*, and can claim that a flag is not supported, which covers the ways round it without such
file systems. A test makes a random tree, runs a random operation with a fault at a random place, and
then checks one thing: **every content that was there before is still somewhere: in the source, the
target, or the trash.** Replayable by its seed. The rest runs on two tmpfs in a user namespace,
without root. FAT, exFAT, NTFS, btrfs, NFS and SMB run in a VM from one script. The engine gets a
review of its own before anything in the program calls it.

## Thumbnails

By the freedesktop rules, so they are shared with other programs: `~/.cache/thumbnails`, sizes 128,
256, 512 and 1024, named by the MD5 of the address, valid only if address and date match, failures
remembered.

**Not through tumbler.** It is Xfce's service. Its source has no sandbox, and no limit on memory or
time, for what it runs. A file from the internet would be parsed with all of the user's rights.

| Kind | Made by |
|---|---|
| Pictures our decoder knows | Our helper process, as icons are: limits on time, memory and files, one picture each |
| Video, PDF and others | The installed `.thumbnailer` programs, in `bwrap` as GNOME does it: `/usr` read-only, the one file read-only, no network, no home, plus limits and an end after 30 s |

Without `bwrap` there are none of the second kind. Never unconfined. On Arch, atril, totem and
ffmpegthumbnailer bring such files along.

Limits: pictures up to 128 megapixels; two at a time; only what is on screen, and what scrolls away
is dropped from the queue; 32 MB of them in memory per process; none on network places or phones.
A file is tried again only once it has changed, and not before it has been still for 2 s.

## Drives, network, trash

- **Drives** come from `VolumeMonitor`. A click mounts and opens. "Safely remove" unmounts, ejects,
  and says when it may be pulled out. If a program still uses it, its name is shown.
- **What is plugged in is mounted by `icedtea-system`**, over UDisks2's public bus API. It runs in
  each session anyway, and Files need not. Thunar has to run all day for this. Never while the
  screen is locked, never with a program started from the drive. A setting turns it off.
- **Encrypted drives** ask for the passphrase in a window of ours, by the password field that is
  wiped. It is not saved in the first version.
- **Network** lists what GVfs finds, and Ctrl+L takes `smb://`, `sftp://` and `dav://`. The mount's
  questions (user, password, unknown host) are answered in our window. "Remember" gives it to the
  keyring through GIO.
- **Trash** is `trash:///`, which joins the trashes of all drives. "Put back" uses our own rename,
  and asks if the name is taken. "Empty the trash" asks, with the number of items.

## Opening, and default programs

- Enter or a double click opens. The registry has the programs per type (`registry-schema`), with
  the user's default first. "Open with" lists them. "Another program…" shows all, with "Always use
  this one", which writes the same default as Settings.
- The compositor starts programs today, by id only (`SpawnApp`). It gets `OpenWith(id, addresses)`,
  which finds the entry itself and fills in `%f`, `%F`, `%u`, `%U`. Files never builds a command
  line. So a program starts the same from everywhere.
- **A file that could run is not run.** Scripts and programs open as text or say that nothing opens
  them. A `.desktop` file outside the program folders is shown as a text, under its real name.
- "Open a terminal here" uses the chosen terminal. "Set as wallpaper" writes what Settings writes.
  "Compress…" starts engrampa.

## Keyboard and screen reader

Everything works without a pointer, and each step is done only when that holds for it.

| Keys | |
|---|---|
| Arrows, Home, End, Page, with Shift and Ctrl | Move, extend, move without selecting |
| Letters | Jump to a name |
| Enter, Ctrl+Enter, Alt+Enter | Open, in a new window, Properties |
| Alt+Left, Right, Up, Backspace | Back, Forward, Up, Back |
| F2, Del, Shift+Del, F5 | Rename, trash, delete for good, list anew |
| Ctrl+C, X, V, Z, A, H, L, F, N | Copy, Cut, Paste, Undo, all, hidden files, path, search, new window |
| Ctrl+Shift+N, Ctrl+1, Ctrl+2 | New folder, tiles, table |
| F6, Shift+F6 | Next part of the window |
| Menu, Shift+F10 | Context menu at the selected item |
| Super+E | Files, from anywhere |

The list is a table or grid with its full count. Only the rows on screen and the active one are in
the tree, each with its position. An item reads as name, type, size and date. The number of selected
items, the end of an operation and errors are announced. Tests check the tree and drive it over the
bus, as `a11y_bus` does. Orca is tried by hand.

## Clipboard and drag

- Copy and Cut offer `text/uri-list`, `x-special/gnome-copied-files` (which says cut or copy, and
  GTK programs read it) and the paths as text. Pasting a cut moves, once.
- Our clipboard history takes text before addresses today. It must take addresses first, or files
  copied would come back as text. From the history they are always a copy, never a move.
- Dragging moves on the same drive and copies to another. Ctrl copies, Shift moves, and the pointer
  shows which. Another program is offered both, and we never delete a source for it: programs say
  "move" and then fail.
- Only `file://` and mounted GVfs addresses are taken, at most 10 000, and only after a drop or a
  paste by the user.

## Other programs: `org.freedesktop.FileManager1`

"Show in folder" in a browser calls this. `ShowFolders` opens windows, `ShowItems` opens the parent
and selects, `ShowItemProperties` opens Properties. The bus starts Files for it. The startup id
becomes the activation token, so the window comes to the front only if the user was in that program.
A call opens at most ten windows, and starts or changes nothing. Our own name is `org.icedtea.Files`.

## Settings

In our registry, under `/org/icedtea/files`: places, view and sorting per folder (the last 500),
column widths, panel, hidden files, window size, mounting by itself. No page in Settings at first:
all but the last are set by using them, and that one is on Settings' Behavior page.

## Memory and time

| | At most | Checked by |
|---|---|---|
| Start to a window with content, warm | 300 ms | VM |
| First rows of 100 000 | 100 ms | test |
| All of them, sorted | 1 s | test |
| A frame while scrolling | 16 ms, no matter how many files | test on counted work, not on a clock |
| Memory of its own, one window, small folder | 60 MB | `tests/memory.rs`, as Settings has |
| 100 000 files on top | 25 MB, given back when left | same |
| At rest without a window | no process | |
| Idle with a window | no wakeups | test |

These are goals, not measurements. Step 1 measures them, and one that proves wrong is changed here
with the reason.

## Open and save windows for other programs

Built last, but the parts above are cut for it. The core, the GIO thread and the item views know
nothing of a main window, so the dialog is a second small view over the same core.

- The portal's `FileChooser` with `OpenFile`, `SaveFile` and `SaveFiles`: filters, choices, current
  folder and name, several files, folders.
- The Settings backend's bus name belongs to the shell. This one gets a name and a `.portal` file of
  its own, started by the bus, in the same program with another argument.
- The window should belong to the asking program's. That takes the `xdg-foreign` protocol, which our
  compositor does not have. It waits for the next batch of work on `wlr`. Until then it opens as a
  window of its own.
- Save asks before a name is taken, and the program then writes the file itself.
- GTK's backend stays as the second choice in `icedtea-portals.conf`.

## Replacing Thunar in the packages

Only once step 6 is done and has been used for a while. Until then both are installed, and Thunar
stays the default.

| Today | Then |
|---|---|
| depends `thunar`, `thunar-archive-plugin`, `thunar-volman`, `tumbler` | gone; `bubblewrap` and `udisks2` come in. `glib2` is there |
| `gvfs` and its parts, `engrampa` | stay |
| `thunar.service` in three session files | gone, with the unit that clears up after it |
| `xdg/Thunar/uca.xml`, `thunar.xml`, `thunar-volman.xml` | gone |
| `inode/directory=thunar.desktop` | `org.icedtea.Files.desktop` |
| Thunar's `FileManager1` service file | ours |

Who has Thunar keeps it; pacman removes nothing. Both then ship a service file for the same bus name.
Which one wins is tried in the VM, and ours must in a session of ours. A default that the user chose
is not changed. The VM test: fresh install, upgrade with Thunar, a stick, a phone, "Show in folder"
in Firefox.

## Order of work

Each step is merged and shown by itself. The program is in the packages from step 1, but not the
default, and is hidden from the Start menu until step 4.

1. **Look and open. Nothing is written but settings.**
   a. The item views in the toolkit, with keys, selection and screen reader, in the gallery.
   b. `icedtea-files`: GIO thread, listing, sorting, watching, both views, breadcrumbs, sidebar,
      details panel, status row, hidden files, search below the folder, opening.
   c. Menus with icons and submenus, with the commands there are.
2. **Together with other programs, still reading only.** Thumbnails, Open with, Properties,
   `FileManager1`, `OpenWith` in the compositor.
3. **The engine**, `file-ops`, with its tests and no caller. Then its review, by someone who did not
   write it, with one question: how does this lose a file?
4. **Writing.** New folder, rename, trash, copy, move, delete, undo, clipboard, progress, conflicts.
   The first step that can replace Thunar for daily local work.
5. **Drag and drop**, inside and with other programs. Tried with Firefox, a GTK 4, a Qt and an
   Xwayland program.
6. **Drives, network, trash.** Mounting in `icedtea-system`, encrypted drives, server passwords.
7. **The packages**: Thunar goes.
8. **Open and save windows** for other programs, and `xdg-foreign`.

The first version is steps 1 to 7.

## Not in the first version

- Tabs and two panes; renaming many at once; redo.
- Changing permissions and owners: Properties shows them.
- Working as administrator (`admin://`).
- Search in contents, an index, tags, ratings.
- Making and unpacking archives by ourselves: engrampa does it.
- Files on the desktop's background.
- Resuming a copy after a crash: it says what is missing.
- Files handed to sandboxed programs by drag (`FileTransfer` portal).
- Checking a copy by reading it back from the disk.

## Questions for Joseph

| | Recommendation |
|---|---|
| **1. Where does a replaced file go?** Windows and Thunar destroy it. We could put it into the trash, so Undo works. It then takes up space until the trash is emptied | **Into the trash.** It is the most common way to lose a file by one wrong click |
| **2. What happens when a stick is plugged in?** Mount it and show a notification with "Open"; or open a window at once; or do nothing until it is clicked | **Mount and notify.** A window that opens by itself takes the keyboard away from what is being typed |
| **3. Tabs?** The mockup has none, Explorer and Thunar do | **Not in the first version.** Windows side by side do the same work, and the core allows tabs later |
| **4. Thunar can rename many files at once. May that be missing for a while once Thunar goes?** | **Yes**, and it is the first thing after step 8. Who needs it can keep Thunar installed |
