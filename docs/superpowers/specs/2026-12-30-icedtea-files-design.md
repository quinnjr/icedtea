# icedtea Files: Design

**Date:** 2026-12-30, revised the same day after two reviews (toolkit, data safety)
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
- "This computer" opens `/`. "Network" comes later; until then Ctrl+L takes an address.
- The search field filters the open folder, which is all the mockup does.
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
| Breadcrumbs | A row of buttons. Those that do not fit go into a menu at the left. Ctrl+L turns it into a field | 400 | 1 |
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
- A type is guessed from the name. The content is read only for the selected file and before opening.
- A name that is not valid UTF-8 is shown with replacement characters, and used with its real bytes.
- **Names are shown so that they cannot lie.** Line breaks, control characters and direction marks
  (U+202E makes `exe.pdf` of `fdp.exe`) appear as visible signs, in the list, in questions, in
  notifications and to the screen reader. One function does it, and views take only its result.

**Watching.** A `GFileMonitor` watches each folder that a window shows, and nothing below it.

- Changes are gathered for 100 ms and applied by name. More than 1 000 at once means listing anew.
- The kernel can drop events when its queue is full, and gives out a limited number of watches. In
  both cases the window lists anew when it gets the focus, and F5 always does.
- On network places events may not come at all. The same two rules cover them.
- The selection and what is at the top of the view survive, as both go by id. While the pointer moves
  or a button is down, a change waits until the pointer has been still for 300 ms.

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

**The journal is a hint where to look, and nothing is deleted on its word alone.** It is in
`$XDG_STATE_HOME/icedtea/files`, one file per running process.

- Its lines name `.part` files and `kept` folders before they are made.
- Only lines about `kept` folders are flushed. That is one flush per folder and operation, not one
  per file.
- The process holds a lock on its journal and writes the machine's id into it. A start cleans up only
  after journals of the same machine whose lock is free. So neither a second session nor another
  computer with the same home loses its running copy.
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
file and then its folder are flushed.

**Move.** `renameat2(RENAME_NOREPLACE)` is always tried first. Whether two folders are on one file
system is not looked up, as bind mounts share a device number and still refuse. Only when the kernel
says `EXDEV` is it a move to another disk:

1. The whole item is copied and flushed.
2. Each file that was copied is taken aside into a `kept` folder next to it. To look first and then
   remove would hit a file that a program saves in between.
3. A **lease** is taken on it, see below. It is refused if any program can still write to the file.
4. It is compared with what was noted: inode, size and content date. Not `ctime`, which our own
   rename changes. FAT keeps dates to 2 s.
5. It is removed. If 3 or 4 fails, it gets its name back and the report says "in use" or "changed".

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
writing while we hold it is made to wait, and `F_GETLEASE` shows it, so that is asked once more right
before the removal. The kernel tells us by `SIGIO`, **which ends a program that does not expect it**
(also tried), so it is ignored from the start. A lease needs a file of the user's own.

**Replace.** The user has seen both files.

1. Find the trash for the old file, reserve its name there, and try it with an empty file of ours.
   A trash that only looks as if it were on the same file system is found out here.
2. Write the new file into a `kept` folder, under the final name, and flush it.
3. Swap the two in one step (`RENAME_EXCHANGE`), and flush the parent folder.
4. Compare what was swapped out with what the user saw. If it is another file, swap back, **and
   compare again**, as the second swap can meet a new file too. Whatever is then in the `kept` folder
   and is not our copy is never removed. The question comes again.
5. Move the old file to its place in the trash.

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
| A program still writes to the source | The lease | An open writer, a mapping, a reader |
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
- If the answer to a `link` over NFS is lost, the second try says "exists" about our own. So its
  identity is compared before it counts as a conflict.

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
- **To there**, a file is written under a `.part` name and then renamed, or created under its own name
  where the place cannot rename. It is created only if the name is free. A partial one of ours is
  deleted.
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

**Pictures only at first, by our own helper process**, as icons are: limits on time, memory and files,
one picture each. The cache is written by other programs too, so it is **read only through that helper**.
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
  notification offers "Open". It runs in
  each session anyway, and Files need not. Thunar has to run all day for this. A setting turns it off.
  - Only FAT, exFAT, NTFS, ISO 9660, UDF, ext4 and btrfs, as the kernel parses what a stranger
    plugged in. Others mount on a click.
  - Only what UDisks marks with `HintAuto`, and never `HintIgnore` or `HintSystem`.
  - Always `nosuid,nodev`. If the mount then lacks one of them, it is undone.
  - Only in the active session, and never while the screen is locked. What was plugged in then is
    mounted at unlock, if it is still there, with the same notification.
  - Nothing on the drive is started.
- **Passphrases for encrypted drives and passwords for servers** share one window, with the password
  field that is wiped. It comes in step 8, just before Thunar leaves, so that nobody is cut off from
  an encrypted stick. Until then Files says that the drive is encrypted and opens in Thunar.
- **Network**: Ctrl+L takes `smb://`, `sftp://` and `dav://`. Before step 8 it reaches places that ask
  nothing. A list of what is near comes after the first version, and the sidebar has no "Network"
  until then.
- **Trash** is `trash:///`, which joins the trashes of all drives. "Put back" is the engine's. "Empty
  the trash" asks, with the number of items.

## Opening, and default programs

- Enter or a double click opens. The registry has the programs per type (`registry-schema`), with
  the user's default first. "Open with" lists them. "Another program…" shows all, with "Always use
  this one", which writes the same default as Settings. More than ten files at once ask first.
- **The compositor gets `OpenWith(id, addresses)`.** Today `SpawnApp` takes an id only, and no
  argument crosses the bus. This widens that rule, so it has its own limits:
  - Only from the user's own programs, as `SpawnApp`.
  - At most 100 addresses and 64 KiB in all. More is refused, not cut short.
  - Only absolute `file://` addresses without a host, or those of GVfs schemes on a list. No control
    characters.
  - The compositor finds the entry itself. An entry without `%f`, `%F`, `%u` or `%U` is refused.
  - Each address is one argument, put in place after the line was split, and no shell reads it. As
    each starts with `/` or a scheme, none can pass for an option.
  - An entry with `%f` or `%u` is started once for each file.
- **A file that could run is not run.** Scripts and programs open as text or say that nothing opens
  them. A `.desktop` file outside the program folders is shown as text, under its real name.
- **A default program can itself run the file.** For these it asks first, and names the program:
  `.exe`, `.msi`, `.bat`, `.com`, `.lnk` (Wine), `.jar` (Java), AppImages, `.flatpakref`, `.run`, and
  anything with the executable bit that its program does not open as text. The kind is taken from the
  content, not only from the name. The list is one table in the code.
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

Until step 8 Thunar runs and owns the name, so it is tested on a private bus. Our own name is
`org.icedtea.Files`.

## Settings

In our registry, under `/org/icedtea/files`: places, view and sorting per folder (the last 500),
column widths, panel, hidden files, window size, mounting by itself. No page in Settings at first:
all but the last are set by using them, and that one is on Settings' Behavior page.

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

These are goals, not measurements. Steps 1 and 3 measure them, and one that proves wrong is changed
here with the reason.

## Open and save windows for other programs

They get a spec of their own after step 8. What this one does for it: the core, the GIO thread and
the item views know nothing of a main window. For then: the portal's `FileChooser` needs a bus name and
a `.portal` file apart from the shell's; and the asking window is named by `xdg-foreign`, which our
`wlr` 0.20.45 has already, so only the compositor's side is missing. Until then GTK's stays.

## Replacing Thunar in the packages

Only when step 7 has been used for a while. Until then both are installed, and Thunar is the default.

| Today | Then |
|---|---|
| depends `thunar`, `thunar-archive-plugin`, `thunar-volman`, `tumbler` | gone; `udisks2` comes in. `glib2` is there |
| `gvfs` and its parts, `engrampa` | stay |
| `thunar.service` in three session files | gone, with the unit that clears up after it |
| `xdg/Thunar/uca.xml`, `thunar.xml`, `thunar-volman.xml` | gone |
| `inode/directory=thunar.desktop` | `org.icedtea.Files.desktop` |
| Thunar's `FileManager1` service file | ours |

What the user loses with it is said in the release notes: thumbnails of videos and PDFs, the network
list, renaming many at once. Who has Thunar keeps it; pacman removes nothing. Both then ship a service
file for the same bus name. Which one wins is tried in the VM, and ours must in a session of ours. A
default that the user chose is not changed. The VM test: fresh install, upgrade with Thunar, a stick,
an encrypted stick, a phone, "Show in folder" in Firefox.

## Order of work

Each step is merged and shown by itself, in as many pull requests as it needs. Lines are estimates and
include tests, the toolkit's part from above, and the packages' files.

| | What | What can be shown | Lines |
|---|---|---|---|
| **1** | **The window of mockup B, on today's widgets.** Sidebar, breadcrumbs, Icons, Details, the panel, status row, filter, hidden files, settings; the GIO thread, listing, sorting and watching. Up to 500 items as ordinary views; above that the first 500 in order, and a line that says "Showing 500 of 3 214". One selected item | The real program, for looking around | 5 000 |
| **2** | **Opening files.** `OpenWith` in the compositor, the user's default, the list of kinds that ask first | It is useful for looking | 1 500 |
| **3** | **The item core.** The trial first, then 100 000 files, many selected, keys, rubber band, columns, screen reader. The line at 500 goes | Large folders | 6 500 |
| **4** | **Menus** with icons and submenus, Open with, Properties to read. Then picture thumbnails, and `FileManager1` on a private bus | The design's second page | 5 000 |
| **5a** | **The engine, first part:** the layer and its faults, names, journal, new folder, rename, trash, put back, undo of these. **Review.** Then these commands in the program | Writing, with no copy yet | 4 700 |
| **5b** | **The engine, second part:** copy, move, replace, merge, delete for good, undo. **Review.** Then clipboard, progress, conflicts | Daily local work without Thunar | 7 600 |
| **6** | **Drag and drop**, inside and with other programs. Tried with Firefox, a GTK 4, a Qt and an Xwayland program | | 2 800 |
| **7** | **Drives.** Mounting in `icedtea-system`, the sidebar's devices, safely remove, the trash's view, Ctrl+L for servers, copying to and from places without a path | A stick, a phone | 3 500 |
| **8** | **The packages.** First the window for passphrases and passwords, then Thunar goes | A fresh install without Thunar | 1 800 |

**In all about 38 000 lines**, of which 11 600 are in the toolkit. An honest range is 30 000 to 48 000:
the trial, drag with other programs, and what the reviews of the engine find can each add thousands.
For scale, with tests: the shell has 54 000 lines, Settings 26 000, `icedtea-system` 9 000.

- In 5a and 5b the engine is a pull request of its own without a caller. It is shown by its tests and
  its review, and the program's part follows.
- Files is in the packages and the Start menu from step 1, beside Thunar. Until 5a it is described
  there as one for looking.

The first version is steps 1 to 8.

## Not in the first version

- Tabs and two panes; redo.
- Renaming many at once, which comes first after step 8.
- Moving to and from places without a path: copying only.
- Thumbnails of videos, PDFs and others.
- The network list.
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
| **Renaming many files at once comes later** | It is the first thing after step 8. Who needs it can keep Thunar installed |

He was also told of these, and did not object: the order of the steps; the third button, "Details
panel"; thumbnails of pictures only; copying only, to and from places without a path; passphrases for
encrypted drives before Thunar leaves the packages.
