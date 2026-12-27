# icedtea lock screen — Design

**Date:** 2026-12-26
**Status:** revised after two security reviews of the design; the code gets its own.
**Builds on:** `2026-09-19-de-session-vm-design.md` ("Locking"), which this leaves as it is.
**Mock-up:** canvas "Files + Lock screen", page "Lock screen".

## Goal

A lock screen of our own, `icedtea-locker`, in place of `swaylock`: it looks like the
desktop, and works without being set up. Everything around it exists. The compositor
keeps the session locked whatever happens to a locker, tells of the lock only when each
display shows it, and hides the desktop, input methods and layers. The session daemon
starts a locker, replaces one that dies or hangs, and locks before sleep. So the locker
only has to draw, take a password, ask PAM, and unlock.

## What it protects against

| Who | |
|---|---|
| Someone at the keyboard of a locked computer | **Must not get in**, whatever they press, plug in, crash or wait for |
| Someone who reads the disk, a log or a crash report later | must not find the password: swap, core dumps, journal |
| A sandboxed app | must neither unlock nor see keys. It can type and take pictures today, see [Compositor](#what-the-compositor-has-to-change) |
| Another program of the same user, not in a sandbox | **Not kept out**: it can change `locker_command` or put its own locker there. What is below makes it harder to read the password, and is no boundary |
| root, or someone who opens the computer while it is on | no |

Two rules decide in doubt. *Locked*: only an explicit yes from PAM unlocks. No error,
end of a process, timeout, signal, option or environment variable does. *Not locked
out*: what is not needed for the password (picture, theme, font, name) may fail without
the password field failing.

## Processes

One program, three roles, each a fresh `exec` of itself (as `/proc/self/exe`, which is the
file that it was started from even if that is gone or replaced, so that an upgrade while
locked does no harm):

```text
icedtea-locker            Wayland, keys, password, drawing. No D-Bus, no image decoder.
 ├─ --look   (one)        settings, wallpaper, user's name. Never sees a key.
 └─ --ask    (one a try)  PAM, and nothing else. Ends with its answer.
```

**Locker.** One thread, one `poll` loop. It is the only client of the lock.

**`--ask`** is started for each try, and not once as in swaylock (which forks one child
at its start and keeps it). A module that crashes or leaks takes only that try with it,
a hang ends with a kill, and all copies of the password that libpam and its modules
made go with the process. It costs a few ms on top of PAM's own.

- Rights: those of the user, and no more *can be taken away*. `pam_unix` runs the
  setuid (Arch, Fedora) or setgid (Debian) `unix_chkpwd`, which `no_new_privs`,
  and so also seccomp and Landlock without privileges, would break. For the same
  reason `icedtea-session.service` has no sandbox. What it does get: an environment of
  `PATH`, `LANG`, `LC_*`, `HOME`, `USER`, `XDG_RUNTIME_DIR` and `KRB5CCNAME` only;
  no core dump; no Wayland and no terminal.
- It has the user from `getuid()`, not from an argument.
- Talk: a `SOCK_SEQPACKET` pair, a tag byte and at most 512 bytes of text a message, as
  wdm's `pamwire.rs` does it. To the locker: `Ready`, `Prompt{echo}`, `Info`, `Error`, `Yes`,
  `No(kind)`. To PAM: `Answer`. A message that is not one of these, out of turn or too
  long ends the try as an error.
- `Yes` is sent once, after `pam_authenticate` returned `PAM_SUCCESS`. The locker takes
  it only from the try that is running, and drops the socket of one that it gave up.
- **A try does not outlive a sleep.** The locker notes `CLOCK_BOOTTIME − CLOCK_MONOTONIC`
  as a try starts, and compares before it uses a `Yes`: if that has grown by more than
  100 ms, the machine slept, the `Yes` is worth nothing, and the field says "Type your
  password again". Else someone who types it, and closes the lid before the 2 s are over,
  would find the machine open after waking up. A `Yes` that is read more than 120 s after
  the try began is worth nothing either: how far the two clocks drift apart in
  suspend-to-idle is up to the kernel and the machine. The compositor sees to the other half: from
  the announcement of sleep to its end no unlock opens the session (session spec, *Sleep*).
- `Ready` is the first message, before anything of PAM. If two in a row end without it, the
  program cannot start (a library that an upgrade took away): the locker exits with 1, and
  the daemon starts the one that is installed. An `exec` that fails counts as such an end,
  but not for want of files, processes or memory, which may be there again. A crash after
  `Ready` is a module's.

**`--look`** reads the registry (session bus), opens and scales the wallpaper, and asks
for the user's full name. It sends what it has as it has it, what cannot hang first:
colours, then the picture, and last the name (`getpwuid` can go to a directory service).
Pixels come per size asked for, in a `memfd` which is used as the `wl_shm` pool as it is,
once its size is checked and sealed (not its content: wlroots maps a pool for writing). It
stays to tell of a change between light and dark, and ends with that; the locker starts a
new one, at most one a second. If it hangs or dies, it is started once more after 10 s, and
then what is missing stays away. That second one is asked for no picture, as the first may
have failed of it, so that light and dark and the name are there all the same. The locker
keeps a picture only for a size that an output has now, hears eight packets at a time at most,
and ends one that sends more than it was asked for, for good.

Its limits are its own and not those of the icon helper, whose `RLIMIT_FSIZE 0` would not
let it fill a `memfd`: 20 s of processor time, 1 GiB of memory, files up to what the pixels
of the largest output take, 64 descriptors, `no_new_privs`.

**Both children** get `/dev/null` for 0 and 1, the journal for 2, their socket, and nothing
else (`close_range`); an empty signal mask and default handlers; `PR_SET_PDEATHSIG`
(`SIGKILL`), and then look whether the parent is still the one that started them, as it may
have died before.

## With our toolkit?

| | swaylock kept | widgets of `icedtea-ui` | own loop, `icedtea-ui` for drawing | everything of its own |
|---|---|---|---|---|
| Between key and password | small, C | view tree, reconciler, `Rc<str>` copies in properties, controllers, timers, a11y | **one function of ours** | the same |
| Text, fonts, icons | few | yes | **yes** | to be written again |
| Looks like the desktop | no | yes | **yes** | with effort |
| New code (estimate) | 0 | ~0.8k lines | **~2.5k lines** | ~4k lines |

**Decision: the third.** `PasswordEntry` holds its text as an ordinary string, which is
cloned with every redraw. That is right for an app and wrong here, and to change it
would touch the whole toolkit of 100k lines. Used are `text`, `paint` and `shm` alone,
with `default-features = false, features = ["fontconfig"]`: no a11y, no bus, no GPU.

*Budgets*, and what was measured on one 4K output (2026-12-26, a build for tests):

| | Budget | Measured |
|---|---|---|
| Lock screen on the output (plain colour, clock follows) after its start | 100 ms | 78 ms; the picture after 520 ms |
| Resident beyond the wallpaper's pixels (33 MB for each 4K size) | 40 MB | 20 MB, and `--look` 18 MB; 6 and 3 MB are theirs alone |
| Wake-ups while locked | the clock's, once a minute | that and the frame for it; `--look` none |

## Locking, step by step

0. Before anything else: `PR_SET_DUMPABLE 0`, no core dumps, `SIGALRM` unblocked and with
   its default action (both are inherited, and the alarm below relies on them), and an
   environment of nothing
   but `WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR`, `DBUS_SESSION_BUS_ADDRESS` (for `--look`),
   `HOME`, `USER`, `PATH`, `LANG`, `LC_*`, `TZ`, `XCOMPOSEFILE`, `KRB5CCNAME` and
   `ICEDTEA_LOCKED`. With `WAYLAND_DEBUG=1`, which a developer has in a session easily,
   each key would be in the journal. The process has one thread then, and no connection.
1. **Can it unlock at all?** If the session is not locked yet, it starts `--ask --check`,
   which reads the service and all that it includes, and calls `pam_start` and `pam_end`.
   libpam itself does not say what is wrong: it starts with a line that has an error or an
   `include` that is not there, and then says no to everyone, as it does without the file
   (by `other`). A *module* that is missing does not show before the first try.
   If any of it fails, it exits with 3 (`power::CANNOT_UNLOCK`) and does not lock. The daemon
   goes by that: it does not try again, tells the user at once that this computer is not locked,
   and names the file. If only `--ask` cannot be started, it is 1, and tried again. It waits for the check for 1 s at most, and then locks: a disk that is slow is no
   reason to stay open. If the session *is* locked already, which the daemon says in
   `ICEDTEA_LOCKED=1`, it checks nothing, locks, and shows what is wrong at the first try.
2. `ext_session_lock_manager_v1.lock`, a surface for each output, one plain frame each.
   Nothing before that reads a file that can hang: no font, no picture.
3. `locked` comes, once every output has shown a frame. What is typed between the first
   surface and that is **kept**: the lock screen has the keyboard then, and whoever locks
   and types on would else find the first letters missing. But no try begins before `locked`,
   on no path, and Enter before it is dropped and not remembered. Backspace, Esc and Ctrl+U
   work. The compose table is a file that can hang, and is read only now: a dead key or
   Compose before that clears the field, and nothing is typed until `locked`: of a password
   with a dead key in its middle only what is typed afterwards is left. Keys that are
   held as the lock screen gets the keyboard were pressed for a window and do not count. If
   `finished` comes instead, it exits with 1.
4. Font, clock, `--look`.
5. On `Yes`: `unlock_and_destroy`, a round trip, exit 0, and nothing else. A `Yes` cannot
   come before `locked`, as no try begins before. What `--ask` has left to do
   ([PAM](#pam)) it does alone: the daemon ends the group of a locker that is still there
   about 60 ms after the unlock.
6. `finished` after `locked`, or a connection that is lost (a compositor that crashed, or a
   protocol error of ours: the two look the same): the lock is not ours any more. It clears
   the buffer and exits with 1, without an unlock.

**If it dies**, at any step: the session stays locked, black, and the daemon starts
another, which takes over through the socket for lockers. That one begins with an empty
field; a try that was running dies with it. Panics abort.

**If it hangs**, as in a font on a dead mount: `alarm(10)` is set before each turn of the
loop and taken back before it waits. A turn that takes longer ends the program (`SIGALRM`
as it is by default, so no handler that could hang as well). The daemon cannot tell a
lock screen that is drawn and hangs from one that works.

**The plain version.** A locker that dies of a font, a theme or a picture would do so each
time, perhaps only at the first key, a minute after it started. So each start adds one to a
count in `$XDG_RUNTIME_DIR/icedtea-locker`, before the lock, and only an unlock takes the
file away. A lost connection does not: a protocol error at each start would never get to the
plain version. A start without `ICEDTEA_LOCKED` locks
an open session, so it begins at one, whatever the file says. `--check` does not count. How
long ago the last start was does not matter. The third
start is *plain*: no `--look`, no font, no icon, no Compose table of the user's own (it keeps
`LANG` and `LC_*` alone of its environment), only field, dots and colours, as swaylock
has them. A count that cannot be read or written counts as none, and is no reason not to
lock. The plain version has no text, so it cannot show the prompt of a second factor or what
PAM says: such a prompt is an empty field in another colour. It is enough where a password
is all that is asked for; elsewhere there is the way out.

**How the compositor knows that it is ours:** as today, by the socket for lockers, whose
address the daemon gives it as `WAYLAND_DISPLAY`. Nothing is added: a name, path or
hash of the program would prove nothing, as the user's own programs could be started
the same way.

## PAM

**Library.** Looked up on 2026-12-26:

| Crate | | |
|---|---|---|
| `pam-client2` 0.5.6 | 2026-11, MPL-2.0, used by wdm | maintained, by one person; ~4k lines. The answer is a `CString` that nobody clears |
| `nonstick` 0.1.2 | 2026-03, MIT | young |
| `pam` 0.8.0, `pam-client` 0.5.0 | 2023, 2022 | not maintained |

**Decision: own declarations of five functions** (`pam_start`, `pam_authenticate`,
`pam_acct_mgmt`, `pam_setcred`, `pam_end`) and the conversation callback, in one file. That
interface has been fixed for decades, and it lets the answer be written straight into the
`calloc`ed reply that libpam clears and frees. No bindgen. `libpam` is the one new C library
(`libpam0g`, `pam`). Otherwise new: `zeroize` 1.9.2. `rustix` 1.1.7, `xkbcommon` 0.9.0 and
`wayland-client` 0.31.15 are there.

**Service `icedtea-locker`**, a file per distribution (in `locker/pam`), only `auth` and
`account`:

| | `auth` | Why |
|---|---|---|
| Arch | `include system-auth` | not `login`, as swaylock has: with it `pam_nologin` keeps the user out of an open session shortly before a shutdown, and `pam_shells` once their shell is gone |
| Debian | `@include common-auth` | if `libpam-fprintd` is set up, it waits for a finger before it takes the password, as `sudo` does there |
| Fedora | `include password-auth` | not `system-auth`: with a fingerprint reader set up, that waits for a finger *before* it takes the password. GDM does the same |

*Where nobody has a password* the administrator has to write another one: with authselect's
`with-smartcard-required`, Fedora's `password-auth` has a `pam_deny` near its top and says no to
everyone. `--check` does not see that, as it does not know what the modules do. The file says so.

`account` is the same file each time (Debian: `common-account`). It goes to `/etc/pam.d` as
a configuration file (Arch `backup=`, `conffiles`,
`%config(noreplace)`).

**The conversation.** A try starts with Enter, not before: some stacks say yes without
any question.

- First hidden prompt: answered with the password that was typed. Each further prompt
  (a code, a second factor, a new try of `pam_systemd_home`) is shown with its own text
  and an empty field. A prompt with echo shows what is typed. An answer is given once,
  and what was typed ahead is cleared when a further prompt comes: it was meant for another.
- `Info` and `Error` are shown as they come ("Place your finger…", "The account is
  locked due to 3 failed logins."), as one line of plain text each, at most four. A line has
  200 characters at most, and none that turns the direction of what follows (U+202A–202E,
  U+2066–2069).
- *Enter in an empty field* starts a try as well. That is how a fingerprint or an
  account without a password works, and with those PAM asks for nothing. If it asks for a
  password, the try is killed and the field says "Type your password". `pam_faillock`
  counts only after an answer, so Enter alone never locks the account. Whether an account
  without a password opens is up to PAM (`nullok`), as at the login.
- **Fingerprint and smartcard at the same time as the password** need a second try next to
  the first, with a service of their own (`icedtea-locker-fingerprint`, as GDM and KDE
  have). Left out at first; the processes allow for it.

**Delays and `pam_faillock`.** PAM's own delay stays (2 s after a wrong one) and is waited
for in `--ask`. The locker adds a floor of its own: after a try that was given an answer,
the next begins 2 s later at the earliest, by `CLOCK_BOOTTIME`, *however that one ended*.
Otherwise Esc, which kills `--ask`, would be a way around PAM's delay. `pam_faillock` works
without root, as the file with the count belongs to the user and is there since a login with
a password. (Without one, after an automatic login, it does not count here. The delays are
what is left then.) Arch: three wrong ones lock for 10 minutes, and PAM says so. Fedora says
nothing (`silent`), so from the third wrong try on the locker adds "After several wrong
tries the account may be locked for some minutes."

**Expired account or password: no reason to stay locked.** `pam_acct_mgmt` decides who may
*log in*; this session is open. To refuse would keep the user from unsaved work and not end
the session, and a new password belongs in a login. swaylock does not ask either. It is
called all the same, together with `pam_setcred(PAM_REFRESH_CRED)` (Kerberos), and its
answer goes to the journal only: on Fedora it is the account part that sets the count of
`pam_faillock` back. Without it, wrong tries of different unlocks would add up, and lock the
account.

`pam_unix(icedtea-locker:account): setuid failed: Operation not permitted` in the journal at each
unlock is harmless: `pam_unix` becomes root before it starts `unix_chkpwd`, for programs that are
setuid, and goes on without if it is not, as here (Linux-PAM 1.7 notes it as a debug message).
`unix_chkpwd` is setuid itself. swaylock has no such line, as it never asks for the account.

It comes *after* the `Yes`, so that a directory service that does not answer keeps nobody
out. The locker is gone by then. So before it sends `Yes`, `--ask` takes itself out of the
locker's process group (`setpgid`) and its `PR_SET_PDEATHSIG` back, and sets `alarm(2)`: it
has 2 s for both calls. The alarm ends `--ask` alone: a program that a module has started,
and that does not end with it, goes on, as it would after a login. The daemon becomes its
parent then, as it is a subreaper, and lets it
finish: after an unlock it ends the group of the locker alone.

**Answers shown:**

| PAM | Shown |
|---|---|
| `AUTH_ERR`, `USER_UNKNOWN`, `PERM_DENIED`, `MAXTRIES` | "That password is not right. Try again." and what PAM said |
| the same, once `pam_faillock` has said that the account is locked | that alone. The field looks as for one that was not checked, also in the plain version. It asks for the password all the same and says no with `AUTH_ERR`, to the right one too, and only its text tells it apart. It is in English, as `--ask` sets no locale |
| any other, a no before PAM has asked for the password that was typed, or `--ask` ended without an answer | "The password could not be checked." It is not called wrong. The journal has PAM's code, never its text, and after a no without a question what is wrong with the service's file: without it PAM goes by `other`, which says no to everyone |
| nothing for 10 s after an answer | "Still checking. Press Esc to cancel." Esc cancels from then on, and before that clears what is typed for the next |
| a prompt is open, or no answer was given yet (a finger is waited for) | Esc cancels at once |
| no end 120 s after the try began, whatever it waits for, the user too | killed, as an error |

A try that cannot be killed (stuck in the kernel) is left alone, and the next one starts.
With three of those no more are started, and the user is told of the way out, which is
the compositor's: Ctrl+Alt+Delete.

## The password in memory

- *Two buffers* of 512 bytes (`PAM_MAX_RESP_SIZE`), made once, each on a page of its own:
  what is being typed, and what waits for PAM to ask for it. `mlock`, `MADV_DONTDUMP`,
  `MADV_WIPEONFORK`. They never grow, so nothing is copied to grow them. If
  `mlock` fails, a warning, and it goes on. When one is full, further characters are
  refused, and the field says so.
- A key goes from the Wayland event through xkbcommon into the buffer in the same call:
  no queue, no message type, no `String` (but for the few Compose sequences that make several
  characters, whose text is cleared as well). It is sent from the buffer by `sendmsg`.
- *Cleared* (`zeroize`) when sent, on Esc and Ctrl+U, 30 s after the last key, before
  exit, and if the computer slept (`CLOCK_BOOTTIME` ran ahead of `CLOCK_MONOTONIC`). The
  state of a dead key or Compose sequence, which has a part of it, is reset with it.
- The type has neither `Clone`, `Debug`, `Display` nor `AsRef<str>`. Drawing gets the
  *number* of characters. No log line has a key, a keysym, or that number.
- Both processes: `PR_SET_DUMPABLE 0` as the first thing (no core dump, no `ptrace`, no
  `/proc/…/mem` for others of the user) and `RLIMIT_CORE 0`.
- *Not used at all:* clipboard and primary selection (no data device is bound), IME
  (`text-input` is not bound, and the compositor gives an input method no key while
  locked), AT-SPI.

*An answer that PAM lets be seen* (a user name, a code with echo) is on the screen, so it is
not protected as the password is: it is text for the fonts and lies in ordinary memory. What
they keep of it is dropped once its question is over, and not cleared.

*What remains:* `mlock` is for our buffer alone. What libpam and its modules copy lies in
ordinary memory of `--ask`, and can get into the swap within the seconds that it lives.
(`mlockall` there would be refused by the usual limit of 8 MiB as soon as a module loads its
libraries.) Then there are the kernel's buffers of the socket, the key events in the
compositor's and libwayland's buffers until they are written over, and libpam's copies until
`--ask` ends. `mlock` does not keep a page out of a hibernation image; whoever hibernates
with half a password typed relies on an encrypted swap. `memfd_secret` would help, but makes
hibernation impossible while it is open.

## Keys

- *The first key* on the clock shows the field. If it makes a character, that counts, so
  that one can start typing at once; Enter, Esc, Space and modifiers only wake.
  The same if the screen was off: the compositor turns it on and passes the key on.
- While a try runs, keys go into the (empty) buffer for the next: whoever notices a typo
  types on during the 2 s. An Enter then is kept, and counts if the answer is no. Enter in
  an empty field while a password is checked is one that was pressed twice, and does
  nothing: a try without a password would hide what comes of the first.
- *Repeat*: only Backspace. A letter that is held, by a cat or a release that got lost,
  comes once.
- Backspace removes a character, Ctrl+Backspace, Ctrl+U and Esc all; Esc with an empty
  field goes back to the clock. Other combinations with Ctrl, Alt or Super type nothing.
- Dead keys and Compose work (xkbcommon's compose table), as passwords have them.
- *Layout*: with more than one in the keymap its name is shown at the field. The user's
  own shortcut switches it, as the keymap does that. It is only shown: a click that
  switches it for the locker alone would leave the keyboard saying one thing and the field
  another. A keymap may come anew at any time.
- *Caps Lock* on: "Caps Lock is on." below the field.
- Pointer and touch: the field and its button. The cursor shows when it moves,
  and is hidden after 5 s.

## What is shown

As the mock-up: the wallpaper, large clock and date at the lower left; after a key or
click dimmed, with a silhouette, the user's full name, field, button and one place for
messages. Back to the clock 30 s after the last key. The clock and date follow the
locale and a change of the time zone.

- Wallpaper and colours come from `appearance`, and follow light and dark while locked.
  The text is white on the dimmed picture in both, and the field has the theme's colours.
  What lies on the picture (the field's edge, the disc behind the silhouette) has those of the
  dark mode in both. All is black and grey but the accent, the plain version's marks included.
- **The clock on a bright picture:** `--look` darkens the lower part of the picture as much as
  white, large text needs (a contrast of 3 to 1), and fades that out upwards. A picture that is
  dark enough stays as it is.
- The time is written as the taskbar does, with 24 hours. The date is that of the locale.
- Below the field: what came of the last try, "Checking…", Caps Lock, what PAM says (four lines
  each at most), and the keyboard's layout if there are several.
- A click wakes it, and one on the button is Enter. The pointer shows for 5 s after it moved.
- On an output that is too small (a scale of 2 on 1280 by 720) all of it is made smaller.
- *Never:* notifications or their number, media, windows, clipboard, host name, account
  name, how many tries there were. A picture of the user (`~/.face`) is not read.
- *Not from the mock-up* (see [Decided](#decided)): network and
  battery, the power menu, the button that shows the password.

**Outputs.** Each has the same: which one the user looks at is not known, and one may be
off or in another room. The wallpaper is a buffer per size, shared by outputs of that size;
clock and field are small subsurfaces, so that a key redraws only those. A new output gets
its surface with a plain frame at once. One that goes takes its surface with it; with
none the lock is held, and keys still count. Scale by `fractional-scale` and
`viewporter`, also when it changes.

**Screen off.** The locker does not turn it off, and nothing else of ours does yet. It
draws on frame callbacks and the clock's minute, so an output that is off costs nothing.

**User switching** is left out: wdm runs one session a seat, and there is nothing to
switch to. Two people at one computer log out, or use another VT.

## Settings and moving from swaylock

- No new key. `locker_command` gets the default `icedtea-locker` in place of null. Who set
  one keeps it, and any other locker still works, as the daemon treats ours like any.
  Null still means none.
- For who had none, this means that the session is locked before sleep from then on
  (`lock_before_sleep` is true by default), and that Lock in the menu works. The idle
  timeout stays off by default. That is so for everyone ([Decided](#decided)): older versions
  wrote a null for each user who had chosen nothing, which `icedtea-registryd` takes away,
  once. A null that is set after that is a choice, and stays.
  Release notes and the daemon's texts, which name
  swaylock, say so.
- Packages: the program and the PAM file belong to the desktop's package; `swaylock` is no
  optional dependency any more. Settings offers nothing else.
- **Without the PAM file** (a build tree, a package put together by hand) step 1 is not
  enough: before sleep, and after a crash, the *compositor* locks, whether a locker could
  unlock or not. Then only logging out would be left. So "there is a locker" is decided in
  one place, a function in `icedtea-registry-schema::power` that the daemon and the
  compositor (`sleep.rs`, `is_wanted`) both ask: a `locker_command` whose program is
  `icedtea-locker` and that has no PAM file is no locker. Any other command counts as one,
  as nothing is known of it. The compositor looks when it is about to lock.
- **It is asked only before an open session is locked.** One that was locked comes up locked
  after a crash of the compositor, whatever the answer is, and for a locked session the
  daemon always starts `locker_command`. Else taking the file away would be a way in, and
  one that is put back would not bring the lock screen back.
- The daemon looks as the session starts and as the setting changes, with
  `icedtea-locker --check` (step 1), and tells the user *then* that this session cannot be
  locked and why, and not when they close the lid. If the file is there and has an error,
  the compositor still locks before sleep, so the notice says what follows and what helps:
  to repair the lock screen or its file, or to turn off locking before sleep to get in after one.
  A check has three results: yes (0), no, and no answer. That is if PAM has not answered within
  the 1 s of step 1, for which it exits with 4 (`power::NO_ANSWER`), or if the check itself takes
  more than 10 s. No answer neither begins a notice nor ends one.
  Who is locked neither before sleep nor when idle is not told at the start, but when they ask for
  a lock. While one of these notices stands, the daemon looks again every 30 s, so that it goes
  once that is repaired. Otherwise it does not wake up for this.

## What the compositor has to change

`bugfix/locked-input` has the tests, the decision for each protocol, and what the compositor
can do alone (session spec, "What programs can do while it is locked" and *Sleep*). The rest
needs `wlr`:

1. While locked, a virtual keyboard or pointer is not the seat's, and has no effect: not by
   its creation, keymap, modifiers, group, keys or clicks, and it is not the user being
   there. It was all of that before, for swaylock as well.
2. Sandboxed apps are not offered what is for the desktop: pictures of the screen, the
   clipboard without focus, input, layers, outputs, gamma.
3. An input method is not told of a lock surface's text field.

They are there, since `wlr` 0.20.43. The key that turns a screen on
is passed on, once something turns screens off.

The session daemon sets `ICEDTEA_LOCKED=1` if the session is locked as it starts a locker,
and makes the check above.

## Tests

*Without a switch in the program*: no option or variable of the shipped locker names
another PAM directory or says yes. Tests link the crate as a library and give
`pam_start_confdir` a directory of their own, in a program that is built for tests only.

- **PAM** (`--ask` alone; stacks of `pam_permit`, `pam_deny`, `pam_exec` and a small module
  of ours): yes; no; two prompts; echo; info; empty with and without a prompt; 512 and 513
  bytes; bytes that are not UTF-8; each return value. Only `PAM_SUCCESS` gives `Yes`. Esc in
  the middle of a wrong try does not make the next one come sooner.
- **Faults:** `--ask` hangs (Esc before and after 10 s, 120 s), ignores SIGTERM, crashes
  before and after the answer, closes its socket, sends rubbish, sends `Yes` twice or in a
  try that was given up, or more than 120 s after the try began, exits with 0 and no word.
  Esc at an open prompt and before any answer ends the try at once; a prompt that nobody
  answers ends after 120 s. None may unlock but the first `Yes` of
  the try that is running. An account part that says no or hangs after `Yes` does not keep
  it locked. `--look` hangs, crashes, sends pixels of the wrong size; the registry is gone;
  the picture is damaged; there is no font.
- **Sleep:** a `Yes` that comes after the two clocks have moved apart (the clocks are given
  to the test), in the same try and in the next; an unlock between the announcement and the
  end of sleep.
- **Upgrade:** a program that ends before `Ready`, twice; once and then not.
- **Environment:** with `WAYLAND_DEBUG=1` and `RUST_LOG=trace`, type a marker: neither it
  nor a key code is in what the program and its children print.
- **After the unlock:** the count of `pam_faillock` is back to none on a stack like
  Fedora's, with the real daemon, though the locker has exited; an account part that hangs
  is ended.
- **Killed at each state** against a real compositor and daemon (harness): before `lock`,
  before the first frame, before `locked`, clock, typing, checking, after `Yes` but before
  the unlock. Each time: locked, no desktop in a screenshot, a new locker, and the right
  password unlocks. The third start gives the plain one, also with a crash at the first key
  and a minute in between; an unlock starts the count anew; a count that is a directory, or
  rubbish, is none. A protocol error at each start leads to the plain one; a start in an open
  session begins at one, and `--check` leaves the count alone. A font directory that never
  answers (FUSE) ends the program after 10 s, also if it was started with `SIGALRM` blocked
  or ignored, and the plain one works.
- **No PAM file:** nobody locks, not by the menu, idle, or sleep, and the user is told at
  the start. With one that has an error the user is told as well and the locker does not
  lock, though the compositor does before sleep. Locked, then the file taken away and the
  compositor killed: still locked; the file back: the password unlocks. With a check that
  hangs, it is locked after 1 s.
- **Outputs:** gone and come back while clock, typing, checking; all gone; scale changed;
  one that never shows a frame.
- **Keys:** a table of keymap, keys and expected bytes, with dead keys, Compose, two
  layouts, Caps Lock, held keys, a keymap that changes in the middle; keys before `locked`.
- **Password:** after a try, and after each way of clearing, the test reads the process's
  own memory and looks for a marker. Its journal at `trace` neither. A core dump by signal
  leaves no file. Fuzzing of both decoders of the socket.
- Each test with the mutation that it catches, as elsewhere.

**In the VM**, by `vagrant/verify.sh` where it can, else by hand: Arch, Debian and Fedora
each with their own PAM file; right and wrong password; three wrong ones and the wait (Arch,
Fedora `with-faillock`), and that an unlock sets the count back; suspend and resume locked;
lid; restart of the compositor and `pkill -9 icedtea-locker` while locked; a second display
plugged in and out; an account without a password; German and US layout; upgrade of the
package while locked; `/run/nologin` there; a fingerprint reader (Fedora, by hand); swaylock
as `locker_command`.

## Order of work

1. Compositor and `wlr`: input, pictures and sleep while locked. Useful for swaylock at once.
2. `--ask` with its protocol and tests.
3. The locker: lock, keys, field, plain look, and `ICEDTEA_LOCKED` from the daemon. From here
   on it can be used, by whoever writes the PAM file and sets `locker_command`.
4. Text, clock, `--look`, wallpaper, outputs and scale.
5. PAM files, whether there is a locker, the check at the start and its notice, default,
   texts, packages, VM.

A security review of the code after step 3, and of the whole before step 5 is merged.

## Decided

By the user, on 2026-12-26:

| | |
|---|---|
| **No button that shows the password** | The text would go through the font's shaping and its caches, and into frames that other programs can take. The layout's name and Caps Lock answer most of what it is for |
| **No network, battery or power menu in the first version** | The first two need `icedtea-system` over the bus; `--look` could bring them later without the locker changing. Restart and Shut down end the user's unsaved work at a stranger's hand, and the compositor refuses the same by key. The computer's own keys and lid still put it to sleep |
| **`icedtea-locker`, before sleep, for everyone who chose nothing** | A desktop that does not lock before sleep unless told to is the worse surprise |

## Open questions

| | Recommendation |
|---|---|
| **Screen reader** | Not in the first version, and to be said in the release notes: AT-SPI is a bus connection in the process with the password. Next step: `--look`'s place in it, with names and messages and never a key |
| **Computers with touch alone** | They cannot type at the lock screen, as today. An on-screen keyboard of the locker's own is a piece of its own; until then such a user is better off without a lock |
| **Fingerprint next to the password** | After the first version, by a second try with a service of its own |
| **Who turns the screen off while locked** | The session daemon, for every locker, as a piece of its own |
