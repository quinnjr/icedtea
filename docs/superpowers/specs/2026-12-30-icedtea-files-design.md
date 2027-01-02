# icedtea Files: Design

**Date:** 2026-12-30, revised the same day after two reviews (toolkit, data safety), read twice
**Status:** decided by Joseph on 2026-12-30, see *Decided* at the end; no open questions
**Replaces:** `2026-08-05-icedtea-fm-design.md` (GTK 4)
**Builds on:** the toolkit (`ui/`), the icon helper process (`icons/src/helper.rs`),
`2026-09-12-m6-toolkit-dnd-design.md`

## Goal

A file manager of our own, so that the desktop no longer needs Thunar. It looks and behaves like
the rest of icedtea, copes with a folder of 100 000 files, and is built so that no file is lost.

Decided by Joseph:

- A program of its own, in Rust, on our toolkit.
- Mockup B, Explorer style: a command bar with labels, and a details panel that a button hides.
- Right-click menus like those of Windows, as on the design's second page.
- No switch for light and dark in it. Mode, theme and accent come from icedtea Settings.
- GNOME's services underneath (GIO, GVfs), and not its file manager.
- Later: our own open and save windows for other programs. They get a spec of their own.

From the August spec these still hold: a core that is tested without a display, no blocking call on
the UI thread, a path field on Ctrl+L, an undo list, a view remembered per folder, and a folder that
disappears leads to its nearest parent that is still there. GTK, a settings file of its own, a theme
of its own, and GIO for every write do not.

## The window

| Part | What is in it |
|---|---|
| Command bar | New folder, Cut, Copy, Paste, Rename, Delete. At the right end: Icons and Details, of which one is on, and then **Details panel**, on or off |
| Second row | Back, Forward, Up, breadcrumbs, search |
| Sidebar | Places: Home, Documents, Downloads, Music, Pictures, Videos, Trash, and what the user adds. Devices: This computer, drives, Network |
| Middle | Icons: tiles. Details: a table of Name, Changed, Type, Size |
| Details panel | Picture, name, type, size, date, Open |
| Status row | How many items, how many selected and their size, free space |

- Icons and Details are as in the mockup. It has no button for the panel, so the third is new.
- "This computer" opens `/`. Trash, drives and Network are in the sidebar only from the step on that
  makes them work.
- The search field filters the open folder, which is all the mockup does. Filter and sorting always
  take in the whole folder, also where step 1 shows only a part of it.
- Dates read "Today 14:05", "Yesterday 14:05", then the date in the user's format. A window that
  shows one of the first two wakes once at midnight.
- The design's menus are followed as drawn, with names like "Undo move to trash". A command that a
  step has not built yet is left out of the bar and the menus, not shown disabled.

**Empty space in a full table.** Rows are as wide as the view, so a long table has no space beside
them. As in Explorer, the part of a row beside its icon and name counts as empty for a rubber band
and for a right click. A plain click there still selects the row. By keyboard, Escape clears the
selection, and then the Menu key opens the menu of the folder.

## Parts

| Part | Where | What |
|---|---|---|
| `icedtea-file-ops` | new crate `file-ops/` | The engine that writes: copy, move, trash, delete, undo, journal. `rustix` only. No GLib, no UI |
| `icedtea-files` | new crate `files/` | The program: core, GIO thread, workers, views, D-Bus |
| Item core | `ui/` | A virtual list and grid, with columns, selection and keys |
| Drag, clipboard | `ui/` | Files to and from other programs |
| Mounting | `icedtea-system` | Mounts what is plugged in |

```text
 UI thread, one per window       messages       GIO thread (one)      workers (4)
 state ─ update ─ view   ◀──── Inbox ────   volumes, mounts,      list, stat, sort,
        │                                   GVfs                  GVfs calls
        └────────────── requests ─────────▶        │                   │
                                            operation thread: file-ops, one at a time per drive
```

- One process, however many windows. A second start hands its folders to the first over the bus,
  as Settings does. Each window has a thread and an `App` of its own, as the Start menu has.
- **That call comes from outside**, so it has the rules of `FileManager1` from the start: only from
  the same user, only a plain path or `file://` without a host, a limit on windows, and it never
  mounts anything. `smb://` and the like are opened by Ctrl+L alone.
- It starts when needed and ends with its last window. A running copy keeps it alive.
- The core is `update(state, message) -> effects`, without a display, a clock or a disk.
- **So that step 3 throws little away**, from the first line on: a selection is ids in the program's
  state and never row numbers; the middle of the window is one function of a length, an id at a row
  and the cells at a row; what is at the top of the view is remembered by id.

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

GIO comes in with the first step that needs it: the trash's view (5a). Nothing of 1b does.

**Its loop beside ours.** One thread of its own runs GLib's **global default context**, and pushes
none of its own. No other thread may run that context. GLib asks for this: its volume monitor speaks
only through the global one. A probe with a mount that came and went:

| The GIO thread runs | Mount seen |
|---|---|
| the global default context | added and removed |
| a context of its own | **nothing** |
| a context of its own, while another thread runs the global one | added and removed |

The probe used GLib's own monitor. The one of GVfs, for UDisks2, was not at hand here, and is tried
first thing in step 7. Results go to a window as plain data through `Inbox`. No GLib type reaches the
UI thread, and neither loop runs inside the other.

**Blocking calls** go to four workers, each with a `Cancellable`. A drive that is gone can hold a
call in the kernel, where nothing can cancel it. After 10 s the window says that the place does not
answer, that worker is given up, and a new one takes its place. After eight of those, new requests
to that same place are refused until one returns. A thread held like that must not keep the process:
when the last window closes, or at logout, it ends all the same.

**What GIO is not used for: writing to local disks.** This is from GLib's source, `main` of today,
and a test:

| Call | What it does |
|---|---|
| Rename and local move | Looks whether the name is taken, then calls plain `rename()`. A file that another program creates in between is overwritten |
| Copy | Writes under the final name. When the disk is full, a part of the file stays there: 1 MiB of 4 MB in the test |
| Move to another disk | Copy, then delete the source. Nothing is flushed in between, so a power cut can take both |
| Trash | Reserves the info file, but then calls plain `rename()`, which overwrites a file left there without one. And it does not say under which name, so undo would have to guess |

GIO copies single files. Trees, conflicts, trash names, undo and flushing would be ours either way.
So `file-ops` does local files itself. Listing them also goes through `rustix`. GIO does places that
have no local path, file types, drives, and the trash's contents.

## What the toolkit lacks

`list_view`, `grid_view` and `column_view` exist, and only the gallery and tests use them. They
recycle rows. But a row is one label with no icon, and a column view has no cells. A dragged column
edge changes a number that nothing reads (`column_view.rs`, `state.width`). A selection is a set of
row numbers that breaks when the list is sorted, Shift and Ctrl do nothing, and assistive programs
see no items. Mending three widgets costs more than **one new core with three faces**. The three
names then stand on that core, so there is only one implementation.

**What a row is decides the cost.** Today's rows are bare CSS nodes. The screen reader's tree, drag
sources, drop targets and `editable_label` all work on `Instance`s, which only a `View` has. So the
core should own position, selection, keys and rubber band, and **each visible row should be an
ordinary `View`**, about 40 of them, or 150 tiles. The price is a reconcile while scrolling, which
nobody has measured.

**Step 3 therefore starts with a trial of two days at most**: 100 000 names, table and tiles, both
kinds of row. It counts nodes touched and time per frame, scrolling by wheel, by page and by dragging
the bar. Ordinary Views are taken if the slowest frame in twenty needs less than 8 ms of our own
time in a release build. If not, rows stay bare, and rename, drops and the screen reader are built
into the core. That adds about 2 500 lines, and the plan is changed here before going on.

Sizes are estimates in lines with tests, for rows that are Views.

| Missing | What is built | Lines | Step |
|---|---|---|---|
| Breadcrumbs | A row of buttons. Those that do not fit go into a menu at the left. Ctrl+L turns it into a field | 400 | 1a, 1b |
| **List and grid for 100 000** | A model trait: length, id at a row, row of an id, cells at a row. The widget holds the model by pointer and a revision, so a rebuild compares two numbers. Position is a row and a rest in pixels | 2 500 | 3 |
| Columns | Cells with icon and text, a header that sorts, widths that hold, also by keyboard | 1 200 | 3 |
| Selection | By id. Ctrl, Shift, a caret apart from the selection, Ctrl+A, typing jumps to a name. Reports the whole selection | 700 | 3 |
| Rubber band | Starts on empty space only, shows while dragged, scrolls at the edge, keeps what has scrolled away | 400 | 3 |
| Screen reader | See *Keyboard and screen reader*. Node ids are kept in a map and dropped with their node: today the list only grows and is searched from the start (`a11y.rs`, `id_for`) | 900 | 3 |
| Context menus | Icons, shortcut texts, separators, submenus. The core tells where the item is, so that a menu from the keyboard opens at it at once. The Start menu's own then moves onto it | 1 800 | 4 |
| Rename in place | `editable_label` in a row, with the name selected and not its extension | 300 | 5a |
| Files on the clipboard | More than one type per copy, read by type | 600 | 5b |
| **Drag to and from other programs** | §7 of the September spec: `wl_data_device` in and out, the drag's picture, copy or move, targets per row. The last attempt broke drops within a program and was taken out again, so those tests come first | 2 800 | 6 |

In all about 11 600 lines. The toolkit has 116 000. The splitter is there (`paned`).

## Listing, sorting, watching

Listing has two passes. The first reads names and kinds, the second sizes and dates.

| 100 000 files, tmpfs, release build | |
|---|---|
| Names through `readdir` | 34 ms |
| `stat` of all | 94 ms |
| Keys for sorting names as GLib does | 307 ms and 20 MB in `en_US.UTF-8`, 200 ms and 5 MB in `C.UTF-8` (the reviewer's figures) |
| Sorting finished keys | about 4 ms, measured with plain bytes |
| The list in memory, without keys | about 10 MB |
| Our present list model, compared at every rebuild | 2.7 ms (debug build), and 14 MB |

A real disk with a cold cache is slower and has not been measured. Step 3 does.

- **A folder shows a count until its names are sorted**: "12 400 items…". Then it shows all of them in
  order. Nothing moves under the pointer. For most folders the count is never seen.
- Sorting by date or size needs the second pass. Until it is done, the order stays as it was.
- Names sort in the user's language, with numbers by value; folders come first.
- **The keys are not kept.** A name that comes later gets a key, and finds its place by making keys
  for the about 17 names it is compared with. Sorting anew makes them again, on a worker.
- A type is guessed from the name. The content is read only for the selected file and before opening,
  **and only of a regular file**: it is opened without waiting and looked at before it is read, as a
  pipe would hold the worker for good.
- A name that is not valid UTF-8 is shown with replacement characters, and used with its real bytes.
- **Names are shown so that they cannot lie.** Line breaks, control characters and direction marks
  (U+202E makes `exe.pdf` of `fdp.exe`) appear as visible signs, in the list, in questions, in
  notifications and to the screen reader. One function does it, and views take only its result.

**Watching.** An inotify of its own, through `rustix`, watches each folder that a window shows, and
nothing below it. It was to be a `GFileMonitor`, until GLib's source was read (2.88.0): all monitors
of a process share one inotify, and `_ih_sub_add` (`gio/inotify/inotify-helper.c`) holds its lock,
`inotify_lock`, while `_ik_watch` calls `inotify_add_watch`. That call looks the path up, and on a
network disk that is gone it never returns. Every other monitor would be waiting for that lock then,
in every window. So one folder that hangs would end watching for all.

- **The thread that reads a folder asks for the watch first**, so that nothing is missed in between,
  and waits for changes once it is done. If the watch hangs, so would the reading: that is the same
  thread, with the same rules. No window waits for it, and no second one is started for the same.
- Changes are gathered for 100 ms and applied by name. If they do not end, the time doubles each
  time, up to a second. More than 1 000 at once means listing anew, and that rests for ten times as
  long as the last listing took, from one second to sixty.
- **The next change is asked for only once the last one was seen**, by the compositor's frame
  callback. So a window that is minimised, covered, on another workspace or behind the lock does
  nothing, whatever happens in its folder. The kernel keeps the events until then, and if it drops
  some, the folder is listed anew. A callback can be lost, so input and a new size count as well.
- The folder itself moved, deleted, unmounted or replaced by another: it is listed anew, which leads
  to the nearest one above that is there.
- Nothing tells of a disk that is mounted over the folder, or of another folder at its path since
  one above was renamed. So when the window gets the focus, or is seen again, the thread that
  watches compares the device and the number of the folder with what is at the path now.
- The kernel gives out a limited number of watches. Without one the window lists anew when it gets
  the focus, and F5 always does.
- **inotify knows nothing of what another computer changes on a network folder.** The same two rules
  cover it: the focus, and F5. This goes for NFS, SMB, AFS, Ceph, 9P and all of FUSE.
- The selection and what is at the top of the view survive, as both go by id, and a new name is
  followed, unless there is something by the old one again: programs that save put the old version
  aside that way. While the pointer moves or a button is down, a change waits until the pointer has been
  still for 300 ms.

## File operations

Losing data is the worst that can happen, so these rules come before speed.

1. **No name is ever overwritten without the user having chosen that file.** The kernel refuses it
   in the same step that creates the name. Looking first is not enough.
2. **A file has its name only once it is complete.**
3. **A source is removed only after its copy is complete and flushed to the disk.**
4. **Whatever is replaced goes to the trash.** Data is removed only by "Delete for good", or by a
   replace where there can be no trash and the question said so.
5. **When in doubt, stop that item, keep both, and say so.** The rest goes on.

### Names that say what a file is

A crash can leave something behind. Its name alone says whether it may be removed.

| Name in the folder | What it is | After a crash |
|---|---|---|
| none (`O_TMPFILE`, then `linkat`) | An unfinished copy of ours. Has no name until it is complete, and `linkat` refuses a taken one | Nothing is left |
| `.icedtea-<random>.part` | The same, where the file system has no such files, as FAT | Removed, if the journal names it |
| `.icedtea-kept-<random>/<its own name>` | **A file of the user's**, taken aside for a moment | **Never removed.** Gets its name back, or goes to the trash if that is taken, or stays and the user is told |

The user's file is taken aside into a folder and not under a longer name, so that its own name stays
whole and never gets too long. Whether `O_TMPFILE` and `linkat` work is tried with an empty file, once
per target file system.

- **What is in a `kept` folder is always complete.** A copy of ours comes there only after it was
  written without a name, or as `.part`, and flushed. Otherwise half a file could get the final name
  after a crash.
- **Files shows `.icedtea-kept-…` folders even when hidden files are off**, with a line that says what
  they are. On another computer there is no journal, and nobody would find the file.

**The journal is a hint where to look, and nothing is deleted on its word alone.** It is in
`$XDG_STATE_HOME/icedtea/files`, one file per running process.

- Its lines name `.part` files and `kept` folders before they are made.
- Only lines about `kept` folders are flushed. That is one flush per folder and operation, not one
  per file.
- The process holds a lock on its journal and writes the machine's id into it. A start cleans up only
  after journals of the same machine whose lock is free. So neither a second session nor another
  computer with the same home loses its running copy.
- **A journal stays until all it names has been looked at.** If the stick with a `kept` folder is not
  plugged in at the next start, its lines wait until it is.
- **If the journal cannot be written**, with a full home for example, no replace and no move to
  another disk starts, and the user is told why. Everything else works.

### Step by step

**Copy a file.** Open the source without following a link and note its identity, size and dates.
Write to a file without a name, readable by the user alone. Share blocks if the file system can
(`FICLONE`), else `copy_file_range`, else read and write. Holes stay holes. Compare the source with
what was noted: if it differs, it changed meanwhile and the item fails. Set dates, permissions (never
setuid) and attributes. Then give it its name, which fails if that is taken.

**When it is flushed.** Before its name on network file systems, as a full disk or a quota may show
only then. On local ones once per item, with `syncfs`, before "done" is said and before a source is
removed. That covers the names in the parent folder too. Where `syncfs` is not known to work, each
file and then its folder are flushed. The folder for `syncfs` is opened **before the first write**: it
reports only errors that nobody has seen yet, or that came after it was opened.

**Move.** `renameat2(RENAME_NOREPLACE)` is always tried first. Whether two folders are on one file
system is not looked up, as bind mounts share a device number and still refuse. Only when the kernel
says `EXDEV` is it a move to another disk:

1. For each file a **lease** is taken, see below, and only then its date and size are noted. It is held
   while the file is copied, and looked at every 8 MiB and at the end. If any program can write to the
   file, or wants to, the item fails as "in use" before anything was copied for nothing.
2. The whole item is flushed.
3. Each file that was copied is taken aside into a `kept` folder next to it. To look first and then
   remove would hit a file that a program saves in between.
4. The lease is taken again. It is refused if any program can still write to the file.
5. The file is compared with what was noted: inode, size and content date. Not `ctime`, which our own
   rename changes. FAT keeps dates to 2 s. On tmpfs, where writing through a mapping may not change
   the date, the content is compared with the copy.
6. It is removed. If 4 or 5 fails, it gets its name back and the report says "in use" or "changed".

Why the lease comes first: a program that writes through a mapping, is copied, and writes again to the
same page does not change the date a second time. The reviewer showed this on ext4 and tmpfs. A lease
and a comparison only at the end would let the source go, with content that the copy lacks.

What came into the source meanwhile stays, with its folders. If anything failed to copy, all of that
item's source stays.

**The lease** (`F_SETLEASE`) was tried on ext4 and tmpfs, on a file opened for reading:

| Who has the file open | `F_WRLCK` | `F_RDLCK` |
|---|---|---|
| nobody else | granted | granted |
| a reader | refused | granted |
| a writer | refused | refused |
| a writable mapping, its descriptor closed | refused | refused |

`F_RDLCK` is the right one: a player or an indexer that reads does no harm. Who opens the file for
writing while we hold it is made to wait, for 45 s at most, and `F_GETLEASE` shows it. So we let go
as soon as we give up, and ask once more right before the removal. The kernel tells us by `SIGIO`,
**which ends a program that does not expect it** (also tried), so it is ignored from the start. A
lease needs a file of the user's own.

**Replace.** The user has seen both files.

1. Find the trash for the old file, reserve its name there, and try it with an empty file of ours.
   A trash that only looks as if it were on the same file system is found out here.
2. Write the new file without a name, or as `.part`, and flush it. Only then does it go into a `kept`
   folder, under the final name.
3. Swap the two in one step (`RENAME_EXCHANGE`), and flush the parent folder.
4. Compare what was swapped out with what the user saw. If it is another file, swap back, **and
   compare again**, as the second swap can meet a new file too. Whatever is then in the `kept` folder
   and is not our copy is never removed. The question comes again.
5. Move the old file to its place in the trash. The empty file from 1 goes first, by its identity.

**Replace where there is no trash**, and the user agreed to lose the old file: take the old one aside
into a `kept` folder, give the new one its name, flush, and only then remove the old one. If the name
was taken in between, the old file goes back or stays in `kept`, and the user is told.

**What this operation made itself is never offered for Replace.** A folder with `A` and `a` copied to
FAT, exFAT or SMB makes the second conflict with the first. "Do the same for the next: Replace" would
then destroy our own copy, and in a move the source would go too. For those there is only Keep both,
and "the next" does not cover them.

**Folder onto folder** merges, and asks about each file that is in both. What is only in the target
is never touched. A folder never replaces a file, nor a file a folder: only Skip and Keep both.

**Trash.** We write it ourselves by the freedesktop rules: the info file first, so that the name is
reserved, then the rename without overwriting. The home trash is tried first; on `EXDEV` the drive's
own. Never by copying to another drive. Where there can be no trash, the question is "Delete for
good?", with Cancel as the default.

**Put back.** For a drive's own trash the old path comes from a file on that drive, which a stranger
may have written. Only a relative path without `..` is accepted, and it is opened beneath the drive
(`openat2`, `RESOLVE_BENEATH`, no links). If the name is taken, the user is asked.

**Delete for good** always asks. It walks by open folders and never by path, does not follow links,
and does not cross into another mounted drive.

### Hazards

| Hazard | What makes it safe | Test |
|---|---|---|
| Another program creates the same name | Rule 1 | A thread that keeps creating the name; its content must survive every time |
| Full disk | A warning before the start, and no refusal, as shared blocks and holes need less. If it runs out, what is unfinished goes and the source stays. The user can make room and try again | tmpfs of 1 MB in a user namespace |
| Full home, no journal | No replace, no move to another disk | The same |
| Killed or crashed | The names above | `SIGKILL` at every system call for the small fixed cases, then a start; the random test for the rest |
| Power cut | Flushed before a source is removed or a file replaced. Until a plain copy says "done", it can be empty after a power cut, and its source is untouched | The order of calls, recorded. A real cut is tried in a VM by hand |
| Stick pulled out | The same as a full disk, with its own text | Error injected at each call; a real stick by hand |
| Two running copies, one home | The lock and the machine's id | Two processes, and a journal of another machine |
| Cancel | Checked every 8 MiB and between files. What is complete stays and can be undone; the rest is removed | Cancel at every step |
| A program still writes to the source | The lease, before the date is noted and until the copy is done, and again before the removal | An open writer, a mapping, a reader |
| A program writes twice to the same page of a mapping, with our copy in between | The same. Date and size do not show it | That very order, on ext4 and tmpfs |
| Removing the old name fails after a `link` | Both names stay, and the user is told. The new one is never removed to tidy up | Error injected there |
| Names that differ only in case | Never Replace for our own | The layer below can ignore case; VM with FAT |
| Symbolic links | Copied as links, never followed inside a tree. Delete does not touch their target | Links to a file, a folder, themselves, nothing, and outside the tree |
| A folder swapped for a link while we work | Everything goes through open folders (`openat`, `O_NOFOLLOW`) | A thread that swaps them; nothing outside may change |
| Copy into itself | The target's parents are compared by identity, not by path | Direct, by a link, and by a bind mount |
| No permission | That item fails and is listed. Never a prompt for the administrator | Folders of mode 000 and 555 |
| Attributes that do not fit (FAT) | Noted and told once at the end. A size over 4 GiB is refused before copying to FAT | VM, FAT and exFAT |
| Names that do not fit (FAT: `:`, `?`, a dot at the end) | Asked once for all, with a name that fits as the proposal. If that is taken, the usual question | The layer can refuse them; VM |
| Pipes, sockets, devices | Skipped and listed. Never opened for reading | One of each |
| Two hard links to one file | Become two files, and the end report says so | One pair |
| Changing only the case of a name on FAT | By way of a `kept` folder | VM |

**File systems that cannot do all of it.** Decided by the file system's type, because the flag does
not always fail where it does not hold (kernel source, `master` of today).

| | Name without overwriting | Swap |
|---|---|---|
| ext4, btrfs, XFS, tmpfs, FAT | by the kernel | yes |
| exFAT, NTFS | by the kernel | no |
| NFS, 9p | the flag is refused. Files by `link`, which refuses a taken name. Folders are renamed onto an empty folder just made, which fails once there is something in it | no |
| SMB, by the kernel | **the flag is taken, and the server is asked to overwrite all the same.** Files by `link`, which asks the server to refuse. Folders: look, then rename | no |
| FUSE and unknown ones | tried as for NFS; else look, then rename | no |

- Without the swap: the old file goes to the trash first, then the new one takes its name.
- **Only the trial with an empty file says that a place has no `link`.** One `link` that fails later
  does not: over SMB the kernel says "not supported" for other errors too. That item then fails, and
  is not renamed the unsafe way.
- If the answer to a `link` over NFS or SMB is lost, the second try says "exists" about our own. So
  its identity is compared before it counts as a conflict.

**Gaps that stay.** All of these look first and then rename, and another program can create the name in
between. Over a network that is a round trip, and not microseconds. One place in the code does it, and
logs it.

1. Folders on SMB, and files on servers without hard links.
2. FUSE drives that have neither the flag nor `link`.
3. Renaming on GVfs places. For SMB, `libsmbclient` even deletes the target and tries again when the
   server says that the name is taken.
4. A program that goes on writing to a file while it is moved to another disk, where a lease is not to
   be had: network file systems, FUSE, and files of another user.

### Places without a path

SMB, SFTP and phones through GVfs. **Only copying, renaming, new folders and delete for good; no move
to or from them in the first version.** Cut and drag offer a copy, and say so.

- **From there to a local disk** the engine does all, with GIO's stream as its reader. So every rule
  holds for the target, and Replace goes to the trash.
- If that stream ends early without an error, the file does not get its name: its length is compared
  with the one announced.
- **To there**, a file is written under a `.part` name and then renamed, or created under its own name
  where the place cannot rename. It is created only if the name is free. A partial one of ours is
  deleted. For SMB the renaming is gap 3, so there it is created under its own name, which the server
  can refuse, and a part of it is seen for a while. Step 7 tries that before it is settled.
- **Replace there destroys the old file**, and the question says so. The new one is there completely
  before the old one goes.
- GIO cannot flush there, so "done" is only as true as the server.

### Undo

Ctrl+Z, for what was done since the program started, the last 50.

| Done | Undone by |
|---|---|
| New folder, new file | To the trash |
| Rename, move | Renamed or moved back, without overwriting |
| Copy | The copies go to the trash, not away |
| Replace, where the old file went to a trash of the same file system | The new one to the trash, the old one back from it |
| Replace elsewhere, and merges across drives | Not offered. The report says that the old files are in the trash |
| Move to trash | Put back |
| Delete for good, empty the trash | Cannot be undone, and the question says so |

Each step notes identity, size and date of what it made. If a file has changed since, undo leaves it
and says so. The list is shared by all windows, so the menu and the status row name the step and its
folder: "Undo: move 3 files to trash, in Downloads". Redo is not in the first version. For places
without a path only renaming can be undone.

### Progress and questions

One small window for all operations: what, where to, which file, how much, how long. It appears after
500 ms. Two operations on the same drive run one after the other. The conflict window is as in the
design: both files with size and date, "Do the same for the next …", Skip, Keep both, Replace. For
folders it says Merge. The other files go on while it waits. Closing the main window stops nothing.
A copy holds off sleep. At logout it is cancelled. On a drive that does not answer that cannot be
clean: what is left there is found at the next start.

### How it is tested

`file-ops` does every system call through one thin layer. In tests that layer can fail, stop or kill
at call *n*, ignore case, refuse names, and claim that a flag is not supported. A test makes a random
tree, runs a random operation with a fault at a random place, starts again, and then checks one thing:
**every content that was there before is still somewhere: in the source, the target, or the trash.**
Replayable by its seed. The rest runs on two tmpfs in a user namespace, without root. FAT, exFAT, NTFS,
btrfs, NFS and SMB run in a VM from one script. Each part of the engine is reviewed before anything
in the program calls it, by someone who did not write it, with one question: how does this lose a file?

## Thumbnails

By the freedesktop rules, so they are shared with other programs: `~/.cache/thumbnails`, sizes 128,
256, 512 and 1024, named by the MD5 of the address, valid only if address and date match, failures
remembered.

**Pictures only at first, by our own helper process**, as icons are: limits on time, memory and
files, one picture each. The details panel has the picture of the selected file from step 1 on, and
it comes from that helper too. The helper draws icons today and gets a second job for pictures.
(Settings decodes wallpapers on a thread of its own process, which is not enough for any file from
anywhere.) The cache is written by other programs too, so it is **read only through that helper**.
Videos and PDFs show the icon of their type, or a thumbnail that is in the cache already.

Not through tumbler. It is Xfce's service. Its source has no sandbox, and no limit on memory or time,
for what it runs. When video and PDF come, they run in `bwrap` as GNOME does it, which also means
`--unshare-all`, `--die-with-parent` and a seccomp filter, and what comes out is decoded and written
anew by our helper.

Limits: pictures up to 128 megapixels; two at a time; only what is on screen, and what scrolls away
is dropped from the queue; 32 MB of them in memory per process; none on network places or phones.
Those of files on an encrypted drive are kept in memory only, never in the home folder. A file is
tried again only once it has changed, and not before it has been still for 2 s.

## Drives, network, trash

- **Drives** come from `VolumeMonitor`. A click mounts and opens. "Safely remove" unmounts, ejects,
  and says when it may be pulled out. If a program still uses it, its name is shown.
- **What is plugged in is mounted by `icedtea-system`**, over UDisks2's public bus API, and a
  notification offers "Open". It runs in each session anyway, and Files need not. Thunar has to run
  all day for this. A setting turns it off.
  - Only FAT, exFAT, NTFS, ISO 9660, UDF, ext4 and btrfs, as the kernel parses what a stranger
    plugged in. Others mount on a click.
  - Only what UDisks marks with `HintAuto`, and never `HintIgnore` or `HintSystem`.
  - Always `nosuid,nodev`. If the mount then lacks one of them, it is undone.
  - Only in the active session, and never while the screen is locked. What was plugged in then is
    mounted at unlock, if it is still there, with the same notification.
  - Nothing on the drive is started.
- **Passphrases for encrypted drives and passwords for servers** share one window, with the password
  field that is wiped. It comes at the end of step 7, before the network list, which needs it, and
  before Thunar leaves, so that nobody is cut off from an encrypted stick. Until then Files says
  that the drive is encrypted and opens in Thunar.
- **Servers**: Ctrl+L takes `smb://`, `sftp://` and `dav://`.
- **Trash** is `trash:///`, which joins the trashes of all drives. Its view, "Put back" and "Empty
  the trash" come in one step, 5a, and Trash in the sidebar with them. "Put back" is the engine's.
  "Empty the trash" asks, with the number of items.

### The network list

"Network" in the sidebar shows the computers near, and a computer shows its shared folders. A folder
opens with the password window when the server asks. GVfs finds them, as `network:///`:

| Found by | Finds | Package | On the network |
|---|---|---|---|
| DNS-SD (`dns-sd:///`) | Macs, many network drives, Linux with SFTP, WebDAV or SMB announced | `gvfs-dnssd`, with `avahi` | The Avahi service: UDP 5353, multicast. **While it runs it tells the local network this computer's name and addresses**, whether the list is shown or not |
| WS-Discovery (`wsdd:///`) | Windows 10 and later, Samba beside `wsdd` | `gvfs-wsdd`, with `wsdd` | GVfs starts `wsdd --no-host --discovery` as the user: questions to UDP 3702, multicast, and their answers. It does not announce this computer |
| SMB's own (`smb-network`) | Computers with SMB 1 | `gvfs-smb` | **Stays off**, as GVfs has it. SMB 1 is old and unsafe, and Windows has dropped it |
| A computer's shares (`smb://name/`) | | `gvfs-smb` | TCP 445 to that computer, only once it is opened |

- **The packages bring `gvfs-dnssd` and `gvfs-wsdd`; `gvfs-smb` is there. No service is switched on**,
  as with all others we depend on. `wsdd` needs none: `wsdd.service` would announce this computer, and
  is not for this. So Windows computers are found at once.
- **Avahi is the user's choice**, as it speaks all the time. The README gives the line,
  `systemctl enable --now avahi-daemon`, with what it tells the network. Without it the list says at
  its end: "Macs and many network drives are found only with Avahi, which is not running." It never
  asks for a password to start it. `nss-mdns` is not needed: GVfs then uses addresses for names.
- **Nothing is searched for while the list isn't shown.** GVfs alone does not do that. Its
  `network` part ends 10 minutes after its last use, but those for DNS-SD and WS-Discovery stay until
  logout, and `wsdd` with them (source of today). So when the last window leaves the list, Files
  unmounts the three, unless another program has the list open. Whether GVfs allows that, and whether
  `wsdd` then ends, is **tried first**. If not, Files asks Avahi over the bus and runs `wsdd` itself,
  both only while the list is shown. That adds about 800 lines.
- The list appears at once and grows as answers come, sorted by name. As with files, nothing moves
  under the pointer. "Looking for computers…" is shown for the first 5 s, and F5 asks again.
- Names come from strangers. They are shown like names of files, and nothing is connected to, no
  icon fetched and no password sent before the user opens it. A computer found in two ways is shown
  once, as GVfs joins them.
- On an unknown network the list works as anywhere, since only a click starts it.

**Tests.** The core gets made-up answers: none, late, twice, 500 of them, hostile names. In the VM a
network namespace, joined by a cable of its own, is the other computer, with Samba, `wsdd` and Avahi:
found, opened with and without a password, wrong password, gone while shown. `ss` and `tcpdump` there
show which ports are open and that all is quiet within 30 s after the list is left. A real Windows and
a Mac are tried by hand.

## Opening, and default programs

- Enter or a double click opens. The registry has the programs per type (`registry-schema`), with
  the user's default first. "Open with" lists them. "Another program…" shows all, with "Always use
  this one", which writes the same default as Settings. More than ten files at once ask first.
- **Which program is the default**, for the nearest type of the file that has one: what the registry
  has, then `[Default Applications]` of the `mimeapps.list` files, then what these add, and then what
  is installed and claims the type. The files count in the usual order: `icedtea-mimeapps.list`
  before `mimeapps.list` in each folder, those of the user first, then `/etc/xdg`, then beside the
  programs. What the registry or a file takes away does not come back from what counts less.
- **The compositor gets `OpenWith(id, addresses)`.** Today `SpawnApp` takes an id only, and no
  argument crosses the bus. This widens that rule, so it has its own limits:
  - Only from the user's own programs, as `SpawnApp`.
  - At most 100 addresses and 64 KiB in all. More is refused, not cut short.
  - Only absolute `file://` addresses without a host, or those of GVfs schemes on a list. No control
    characters.
  - No password in an address, as every user can read what a program is started with. No `.` or
    `..`, no zero and no `/` that is written with a percent sign. The address is written anew from
    what was read of it.
  - It goes by the text alone. The compositor never looks at a file: a dead mount would stop the
    desktop. A program that wants paths does not get a file that has none.
  - The compositor finds the entry itself. The line is split first, and the files are put into its
    words after that, so nothing in a name is read as a quote, a code or another word.
  - An entry is refused if it has no place for files, or more than one, or if that is in quotes, is
    the program itself, also after one that only runs another (`env %f`), or, for `%F` and `%U`, is
    not a word of its own. Nor may it come after an option that has a script (`-c`, `-e`, `--eval`,
    and for interpreters `-r` and `-p` too), with only options in between.
    `sh -c '… "$1"' _ %f` is safe, and is not refused.
  - `env -S`, `ssh`, `tmux`, `watch`, `su` and their like are refused whatever comes with them: they
    make new words of what they are given. Where it is unclear, an entry is refused.
  - An entry with `%f` or `%u` is started once for each file, at most ten times for one call. Files
    makes more calls for more.
  - It is started in the home folder, never in that of the file: some programs run what lies there.
  - All is checked before the first start. The answer says what happened, and how many were started:
    started, no such program, takes no files, refused, could not start, too late.
  - A call is good for five seconds, as one to log out is for its time. A desktop that hangs does not
    open the file later, when the user has clicked again.
  - Every launch, also of `SpawnApp` and of a key, has a thread of its own: the program or its entry
    may be on a disk that does not answer, and neither the windows nor other launches wait for that.
    The time is looked at before each start and after it. A program that starts too late is ended
    again. Nothing is started once the session ends.
- **A file that could run is not run.** Scripts and programs open as text or say that nothing opens
  them. A `.desktop` file outside the program folders is shown as text, under its real name.
- **The question can be answered with yes after one second.** It comes up where the items were, and
  a third click must not answer it. Each click on it that comes too early begins that time anew.
  "Cancel" has the keyboard, and works at once.
- **A default program can itself run the file.** For these it asks first, and names the program:
  `.exe`, `.msi`, `.bat`, `.com`, `.lnk` (Wine), `.jar` (Java), AppImages, `.flatpakref`, `.run`, and
  programs and scripts whose default program is not an editor. The kind is taken from the content
  and that table, which is one place in the code, and of a link it is that of what it leads to. No
  table has every ending, so it also asks whenever the program is Wine, Java, a shell, another
  interpreter, a terminal, one that installs packages, or one that hands the file on
  (`xdg-open`). A link is named with what it leads to. The compositor cannot know whether the user was asked:
  that is for whoever calls it. **The executable bit alone never asks**: drives with
  NTFS and exFAT can show it on every file, and who is asked for each photo learns to click it away.
- "Open a terminal here" uses the chosen terminal. "Set as wallpaper" writes what Settings writes.
  "Compress…" starts engrampa.

## Keyboard and screen reader

Everything works without a pointer, and each step is done only when that holds for it.

| Keys | |
|---|---|
| Arrows, Home, End, Page, with Shift and Ctrl | Move, extend, move without selecting |
| Space, Ctrl+Space | Select the active item, add or take away |
| Letters | Jump to a name |
| Enter, Ctrl+Enter, Alt+Enter | Open, in a new window, Properties |
| Escape | Ends a drag, a rename, the search, a menu; else clears the selection |
| Alt+Left, Right, Up, Backspace | Back, Forward, Up, Back |
| F2, Del, Shift+Del, F5 | Rename, trash, delete for good, list anew |
| Ctrl+C, X, V, Z, A, H, L, F, N | Copy, Cut, Paste, Undo, all, hidden files, path, search, new window |
| Ctrl+Shift+N, Ctrl+1, Ctrl+2, Ctrl+3 | New folder, Icons, Details, Details panel |
| Tab, F6, with Shift | Next control, next part of the window. The list is one stop |
| On a column's header: Enter, Alt+Left, Alt+Right | Sort, narrower, wider |
| Menu, Shift+F10 | Context menu at the active item, or of the folder if nothing is selected |
| Super+E | Files, from anywhere |

In a text field the keys are those of its text. What the field has no use for does nothing there:
Backspace with nothing left to delete leads to no other folder, and Menu opens no menu of the items.
Only Escape, F5, Down in the search, Alt with an arrow and what has Ctrl and is not for text go on
to the window. Escape in an empty search leads back to the list, which stays where it was scrolled
to.

**What the screen reader gets is a list with position and count**: "report.pdf, PDF document, 2 MB,
yesterday, 3 of 412". Our library (`accesskit_atspi_common`) has no AT-SPI table interface, so Orca's
table commands do not work, and the columns are in each item's name. Only the rows on screen and the
active one are in the tree. The number of selected items, the end of an operation and errors are
announced. Tests check the tree and drive it over the bus, as `a11y_bus` does. Orca is tried by hand.

## Clipboard and drag

- Copy and Cut offer `text/uri-list`, `x-special/gnome-copied-files` (which says cut or copy, and
  GTK programs read it) and the paths as text. Pasting a cut moves, once.
- **A name with a line break or control character is left out of the text**, as pasting it into a
  terminal could run a command. If all are, no text is offered.
- **Inside Files, any number.** All windows are one process, so a paste or drop there takes the list
  itself, 100 000 files too. Other programs are offered at most 10 000 addresses. Above that they are
  offered none, and the status row says "too many for other programs". Never a part of them.
- Our clipboard history takes text before addresses today. It must take addresses first, or files
  copied would come back as text. From the history they are always a copy, never a move.
- Dragging moves on the same drive and copies to another. Ctrl copies, Shift moves, and the pointer
  shows which. Another program is offered both, and we never delete a source for it: programs say
  "move" and then fail.
- Only `file://` and mounted GVfs addresses are taken, and only after a drop or a paste by the user.

## Other programs: `org.freedesktop.FileManager1`

"Show in folder" in a browser calls this, and so can sandboxed programs. `ShowFolders` opens windows,
and `ShowItems` opens the parent and selects. `ShowItemProperties` answers that it is not supported at
first.

- **Only `file://` without a host.** `smb://…` could open a connection and a password window. A call
  never mounts anything, starts nothing and changes nothing.
- At most ten windows for a call, and ten in 10 s for all callers. A folder that is open is shown
  again and not opened twice.
- The startup id becomes the activation token, so the window comes to the front only if the user was
  in that program.

Until step 9 Thunar runs and owns the name, so it is tested on a private bus. Our own name is
`org.icedtea.Files`.

## Typing a path

Ctrl+L takes `~`, `..`, what is relative to the folder that is open, and `file://` addresses. Every
sign counts, also a space at the end. A folder whose name is no text, or would show as something
else, is in the field as its address. A file leads to its folder, with the file selected. If only
the filter hides it, that is cleared, and if it is a hidden one, the window says so, and Ctrl+H shows and selects it. What is
not there says so, and the field stays. A disk is asked on a thread of its own, and after the usual
patience the window says that it does not answer.

## Settings

In our registry, under `/org/icedtea/files`: places, view and sorting per folder (the last 500),
column widths, panel, hidden files, window size, mounting by itself. No page in Settings at first:
all but the last are set by using them, and that one is on Settings' Behavior page.

- A folder that has no view of its own is shown as the nearest one above it that has, or else with
  icons, by name. So "details" set for `~/Documents` is for all that is in it, until one of those
  gets another. Only what the user sets is recorded, not each folder that is opened.
- What is set for a folder that is found to be gone stays: it may be on a disk that is not mounted
  now, wherever that was. Newer ones push it out, as there are at most 500, and at most 512 KiB of
  them together. The registry takes 1 MiB as one value.
- No window waits for the registry. What is set holds in all windows at once, a thread stores it,
  and if there is no registry yet it is stored when there is one.
- The user's own places are added and removed by the right-click menu, of a folder, of the one that
  is open, or of the place. Delete removes the one that has the focus. Reordering them by dragging
  comes with dragging (step 4b).

## Memory and time

| | At most | Checked by |
|---|---|---|
| Start to a window with content, warm | 300 ms | VM |
| 100 000 files, sorted by name and shown | 1 s, warm | test |
| A frame while scrolling | 16 ms, no matter how many files | test on counted work, not on a clock |
| Memory of its own, one window, small folder | 60 MB | `tests/memory.rs`, as Settings has |
| 100 000 files on top | 25 MB once sorted. While sorting 20 MB more for the keys, given back | same |
| At rest without a window | no process | |
| Idle with a window | no wakeups, but one at midnight if it shows "Today" or "Yesterday" | test |

These are goals, not measurements. Steps 1a and 3 measure them, and one that proves wrong is changed
here with the reason.

## Open and save windows for other programs

They get a spec of their own after step 9. What this one does for it: the core, the GIO thread and
the item views know nothing of a main window. For then: the portal's `FileChooser` needs a bus name and
a `.portal` file apart from the shell's; and the asking window is named by `xdg-foreign`, which our
`wlr` 0.20.45 has already, so only the compositor's side is missing. Until then GTK's stays.

## Replacing Thunar in the packages

Only when steps 7 and 8 have been used for a while. Until then both are installed, and Thunar is the
default.

| Today | Then |
|---|---|
| depends `thunar`, `thunar-archive-plugin`, `thunar-volman`, `tumbler` | gone; `udisks2`, `gvfs-dnssd` and `gvfs-wsdd` come in. `glib2` is there |
| `gvfs` and its parts, `engrampa` | stay |
| `thunar.service` in three session files | gone, with the unit that clears up after it |
| `xdg/Thunar/uca.xml`, `thunar.xml`, `thunar-volman.xml` | gone |
| `inode/directory=thunar.desktop` | `org.icedtea.Files.desktop` |
| our `.desktop` entry has no `MimeType` | `MimeType=inode/directory;`. It sorts before Thunar's, so with that it would be the default wherever our `mimeapps.list` is not |
| Thunar's `FileManager1` service file | ours |

What the user loses with it is said in the release notes: thumbnails of videos and PDFs, and
renaming many at once. Who has Thunar keeps it; pacman removes nothing. Both then ship a service
file for the same bus name. Which one wins is tried in the VM, and ours must in a session of ours. A
default that the user chose is not changed. The VM test: fresh install, upgrade with Thunar, a stick,
an encrypted stick, a phone, "Show in folder" in Firefox.

## Order of work

Each step is merged and shown by itself, in as many pull requests as it needs. Lines are estimates and
include tests, the toolkit's part from above, and the packages' files.

| | What | What can be shown | Lines |
|---|---|---|---|
| **1a** | **The window of mockup B, on today's widgets.** Listing with `rustix`, sorting, Icons and Details, folders and back, plain breadcrumbs, the standard places, the panel with the picture, status row. One selected item. A small right-click menu | The real program, for looking around | 3 500 |
| **2** | **Opening files.** `OpenWith` in the compositor, the user's default, the list of kinds that ask first | **Joseph's first look** | 1 500 |
| **1b** | Watching, the filter, hidden files, the user's own places, settings per folder, breadcrumbs that do not fit, Ctrl+L for folders | | 2 800 |
| **3** | **The item core.** The trial first, then 100 000 files, many selected, keys, rubber band, columns, screen reader. The limit goes | Large folders | 6 500 |
| **4** | **Menus** with icons and submenus, Open with, Properties to read. Then picture thumbnails, and `FileManager1` on a private bus | The design's second page | 5 000 |
| **5a** | **The engine, first part:** the layer and its faults, names, journal, new folder, rename, trash, put back, undo of these. **Review.** Then these commands in the program, and the trash's view | Writing, with no copy yet | 5 200 |
| **5b** | **The engine, second part:** copy, move, replace, merge, delete for good, undo. **Review.** Then clipboard, progress, conflicts | Daily local work without Thunar | 7 800 |
| **6** | **Drag and drop**, inside and with other programs. Tried with Firefox, a GTK 4, a Qt and an Xwayland program | | 2 800 |
| **7** | **Drives.** Mounting in `icedtea-system`, the sidebar's devices, safely remove, Ctrl+L for servers, copying to and from places without a path. Then the window for passphrases and passwords | A stick, an encrypted one, a phone | 4 200 |
| **8** | **The network list** | Computers near, and their folders | 2 200 |
| **9** | **The packages.** Thunar goes | A fresh install without Thunar | 900 |

**In all about 42 000 lines**, of which 11 600 are in the toolkit. An honest range is 33 000 to 53 000:
the trial, drag with other programs, and what the reviews of the engine find can each add thousands.
For scale, with tests: the shell has 54 000 lines, Settings 26 000, `icedtea-system` 9 000.

**Step 1a in detail.**

- What the toolkit needs for it: `flow_box` puts as many beside each other as its width holds (its
  `columns_for` is called by a test hook only), and `list_box` and `flow_box` activate on a double
  click.
- The right-click menu stands on today's `popover_menu`: Open, and Sort by Name, Date changed, Type,
  Size. "Show hidden files" joins it in 1b. At most about 150 lines, as step 4 replaces it.
- **At most 200 items are shown**, the first in order, and a line says "Showing 200 of 3 214". The
  number was measured (`files/tests/cost.rs`), against 8 ms of our own time per frame in a release
  build for a click, scrolling and a new window size. **No number meets that on today's widgets**:
  painting a whole window of 1280 × 720 takes about 10 ms by itself, and every click paints it all.
  A click takes about 15 ms per frame with 40 items, 22 to 26 ms with 200, and 40 to 75 ms with 500,
  on a busy machine. From 100 items on, half of it and more is styles and layout, which grow with
  the number. Step 3 has to deal with both, and its trial measures painting apart.
- **Painting only what has changed is the first part of step 3**, on a toolkit branch of its own.
  Today `Tree::lay_out` (`ui/src/view/app/frame.rs`) marks the whole window as damaged whenever a
  node came, went or was laid out again, or a style changed that isn't about paint alone, though most
  nodes stay where they were. So a click that fills the details panel paints all the items again.
  Where each node was before is known there (`Shown::geometry`), so only those that moved or look
  different need to be marked. It serves every program, and changes no picture.
- Only items in view, and half a window around them, have anything in them. The others are empty
  boxes of the same size. Without that a click with 500 rows took 440 ms.

- In 5a and 5b the engine is a pull request of its own without a caller. It is shown by its tests and
  its review, and the program's part follows.
- Files is in the packages and the Start menu from step 1a, beside Thunar. Until 5a it is described
  there as one for looking.

The first version is steps 1a to 9.

## Not in the first version

- Tabs and two panes; redo.
- Renaming many at once, which comes first after step 9.
- Moving to and from places without a path: copying only.
- Thumbnails of videos, PDFs and others.
- Search below the folder, in contents, an index, tags, ratings.
- Changing permissions and owners: Properties shows them.
- Working as administrator (`admin://`).
- Making and unpacking archives by ourselves: engrampa does it.
- Files on the desktop's background.
- Resuming a copy after a crash: it says what is missing.
- Files handed to sandboxed programs by drag (`FileTransfer` portal).
- `ShowItemProperties`; a double click that fits a column or resets the splitter.
- Checking a copy by reading it back from the disk.
- The open and save windows: a spec of their own.

## Decided

By Joseph, on 2026-12-30:

| | |
|---|---|
| **A replaced file goes to the trash** | Windows and Thunar destroy it, which is the most common way to lose a file by one wrong click. It takes up space until the trash is emptied |
| **A stick is mounted, and a notification offers "Open"** | Never while the screen is locked. A window that opens by itself would take the keyboard away from what is being typed |
| **No tabs in the first version** | The mockup has none. Windows side by side do the same work, and the core allows tabs later |
| **Renaming many files at once comes later** | It is the first thing after step 9. Who needs it can keep Thunar installed |
| **The network list is built before Thunar leaves the packages** | Else its users would lose it. It is step 8 |

He was also told of these, and did not object: the order of the steps; the third button, "Details
panel"; thumbnails of pictures only; copying only, to and from places without a path; passphrases for
encrypted drives before Thunar leaves the packages.
