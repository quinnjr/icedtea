# DE session + VM fidelity — Design

**Date:** 2026-09-19
**Status:** approved in brainstorming; awaiting implementation plan.
**Parent:** `2026-08-20-icedtea-de-roadmap.md`.
**Decisions of record:** DE startup moves into the repo as systemd `--user`
units (approach A); readiness by a repo-owned wait helper, not `Type=notify`;
the session target `Requires` the compositor and the other six units are
`Wants` (best-effort); the wallpaper falls back to an installed default asset
rather than seeding the VM's redb config; the panel clock ticks from a
shell-side timer thread, not a new toolkit wake API; one time crate is added
for local-time formatting; every change is proven by screenshot assertions
against the running VM.

## Goal

Make the VirtualBox VM boot into a **usable icedtea desktop that is a faithful
reflection of the DE, and provably so**: the same session-entry artifacts that
would start icedtea on bare metal start it in the VM; the desktop shows a
compositor, a panel, and a wallpaper; an app window (a terminal) can be opened
and used; and each change can be checked by a script that screenshots the VM
and asserts the desktop is actually there.

Two outcomes define success:

1. **Fidelity** — the VM runs the repo's own session definition, not a
   VM-only script. A change to how the DE starts is a change on both.
2. **Trust** — a component that dies is visible (journal, bounded restart)
   and a regression that produces a black or empty desktop fails the
   verification script loudly, instead of looking "fine" from a shell.

## Non-goals

- No new display manager, greeter, or login UI. The DE ships **one
  display-manager-agnostic session entry** (a freedesktop `.desktop`, offered
  as a Wayland session) that runs the session target; the VM's
  existing display manager (`wdm`, a Wayland DM) lists it and runs the same
  target bare metal would. Which DM runs, and how this particular container
  logs into it, is harness detail, not DE architecture.
- No changes to the session daemon's behaviour (lock/idle/logind semantics).
  It is started and supervised; its features are not redesigned here.
- No GPU acceleration work. The VM keeps wlroots' `pixman` renderer, which is
  what renders correctly under VirtualBox's `vmwgfx`.
- No distro packaging. Provisioning installs into the VM's own paths.

## Background: what the VM does today (observed)

The findings below are from booting the existing `icedtea-wm` VM and inspecting
it, and they are the whole reason this work is architectural rather than a
one-line fix.

- **The DE has no startup artifact in the repo.** How the compositor, shell,
  clipboard, notifications and session come up together is defined only by
  `/usr/local/bin/icedtea`, a script written *by* `vagrant/provision-system.sh`
  *into* the guest. Nothing in the repo says how an icedtea session starts, so
  the VM cannot reflect the DE — there is no DE startup to reflect.
- **The pieces exist and work individually.** With the VM resumed, the
  compositor (DRM/`vmwgfx`, `pixman`), clipboard, and shell all run; the
  compositor's DRM output is what the VirtualBox console shows. A `foot`
  terminal launches, renders a prompt, receives a server-side decorated
  window, and its taskbar tile appears — so window management, decorations,
  and the taskbar all function.
- **The panel renders but reads as a floating cluster.** `#bar` paints a
  full-width dark bar (`background-color: rgba(20,20,24,0.92)`; measured
  `(22,22,26)` at both left and right edges), but its content is one centred
  row (`panel::view` returns a single box of `start, workspaces, windows, …
  clip`), so only the buttons are visible, clustered mid-bar. There is no
  clock and no right-hand group.
- **There is no wallpaper.** `Appearance.wallpaper` defaults to `None`, and
  the desktop is therefore the compositor's flat navy `(30,30,46)`. The
  compositor already has a wallpaper decode worker and scene node; nothing
  sets a wallpaper in a fresh install.
- **The VM runs stale code and cannot say which.** The guest's binaries were
  built 2026-09-11 (a week behind `develop`, pre-M9 and pre-notification
  daemon), and rsync excludes `.git/`, so `git rev-parse` fails in the guest:
  the VM cannot report what revision it is running.
- **Observability is thin.** The shell writes nothing to its log; the
  compositor logs only its socket line and libinput "system too slow" spam
  (VM timer skew). A prior "compositor died silently, cause undetermined"
  (recorded in `MEMORY.md`) is exactly the failure mode a reflection of the
  DE must make loud.
- **The preconditions for a systemd-user session are already met.** The guest
  runs a user manager (`systemctl --user is-system-running` → `running`,
  `user@1000.service` active), logind shows the tty1 session on `seat0`, and
  the DE processes already carry `XDG_SESSION_ID=1` and run on the real user
  bus at `/run/user/1000/bus` (so the current script's `dbus-run-session`
  fallback is not taken).
- **A Wayland display manager is present and configured.** The box has `wdm`
  0.10.2 (`wdm-wayland`, `wdm-greeter`, `wdm-webkit-greeter`) on VT 7, a
  `/etc/wdm/wdm.toml` with `default_session = "icedtea.desktop"`, and a
  `/usr/share/wayland-sessions/icedtea.desktop` whose `Exec` currently points
  at a hand-written `/usr/bin/icedtea-session` wrapper (direct spawns with
  `sleep`s, bypassing the units). Provisioning previously *disabled*
  `display-manager.service` to force the tty1 path; this design instead owns
  the session entry and `wdm.toml` and enables wdm.

## Architecture

### 1. Session composition (the core)

A new in-repo session layer defines how the DE starts. It has two parts: the
systemd user unit files, and a small wait helper.

**Units** (new, under `session/launch/units/`):

| Unit | Needs | Ordering / dependency |
|---|---|---|
| `icedtea-compositor.service` | seat + DRM | keeps the lock record in its `RuntimeDirectory=`; `Requires=` by the target, which it ends when it exits for good (see lifecycle); owns `wayland-0` and `org.icedtea.Compositor` |
| `icedtea-registryd.service` | session bus, `~/.config/icedtea` | `Wants`; `Before` every unit that reads settings, so that it starts before and stops after them, and `Type=simple`, so that none waits until it is ready: one that hangs would keep the screen black. Each client asks until it is there. It gives up after 30 s without `org.icedtea.Registry` |
| `icedtea-wayland-env.service` | compositor socket | oneshot, `After` compositor, which restarts it when it recovers from a crash; waits for the socket and publishes `WAYLAND_DISPLAY` through the user manager (see readiness), then restarts the portal backends that have failed or are older than the compositor |
| `icedtea-user-dirs.service` | home folder | `Wants`; runs `xdg-user-dirs-update`, unless a folder of `user-dirs.dirs` is missing that is in its `user-dirs.defaults` too, which the tool would switch off for good though it may only not be mounted; or without that package makes the user's folders and `user-dirs.dirs` if there is no such file. `Conflicts` with the package's own unit, which `graphical-session-pre.target` pulls in and which would run the tool in any case. `Type=exec` and `Before` the shell, which waits for its start and not for its end; stopped after 30 s |
| `icedtea-notifications.service` | session bus | `Wants`; independent of Wayland, claims `org.freedesktop.Notifications` |
| `icedtea-clipboard.service` | compositor socket, bus | `After`/`Wants` `icedtea-wayland-env`; `ExecStartPre` waits for a bus name where needed |
| `icedtea-session.service` | bus, `XDG_SESSION_ID`, `org.icedtea.Compositor` | `After`/`Wants` `icedtea-wayland-env` |
| `icedtea-shell.service` | compositor socket, `org.icedtea.Clipboard` | `After`/`Wants` `icedtea-wayland-env` + clipboard |
| `icedtea-session.target` | — | `Wants=` the seven; the single entry point |
| `icedtea-session-end.service` | — | oneshot, stops the session target; what the compositor starts when it is given up on |

Every service is `Type=simple` (the two oneshots and the user's folders
excepted, which run once), `Restart=on-failure` (the session daemon
`Restart=always`), and logs to the journal. Only the compositor
has a `StartLimitBurst`. All others are started again after 2 s, for as long as the
session is there: a bus that is away for a minute would otherwise end them for good. A desktop without a
compositor is not a degraded session, it is no session, so the target
`Requires=` it and its exit for good ends the target. The other units are
`Wants` so that a crashing shell cannot take the compositor (and with it the
session) down.

**Lifecycle.** What each event does to the session:

| Event | Outcome | By |
|---|---|---|
| Logout (the compositor exits by itself), apps running or not | the session ends and the greeter is back at once; apps get 10 s to leave, and a login in that time waits for them | `ExecStop=`, which systemd runs after a clean exit and not after a crash |
| Compositor crash, nothing left running | it is back about a second later in the same session, and so are its clients | `Restart=on-failure` |
| Compositor crash, apps or Xwayland still running | the same, once they are gone: a second or two, and 10 s at most for an app that ignores SIGTERM | `Requires=`; `BindsTo=` ended the session here, as a unit whose leftovers are being killed counts as stopping |
| Another service crashes | that service alone is restarted | `Wants=` |
| Another service fails each time | it is tried again every 2 s; the session goes on without it | `StartLimitIntervalSec=0`, `Wants=`. Not `RestartSteps=`: systemd counts all restarts of a session for that, however well the program ran in between |
| The compositor fails more than five times in three minutes: it exits with an error, crashes, or cannot start its backend | the session ends and the greeter is back | `OnFailure=icedtea-session-end.service`, whatever the result (systemd 262 says `start-limit-hit` in all three cases); `RestartMode=direct` keeps it from running before a restart. The three minutes are for slow crashes, with a core to dump and an app to kill |
| An app had to be killed at a logout, or when the compositor was restarted by hand | nothing more: a login made meanwhile goes on | the one result that `icedtea-session-end.service` ignores, `timeout` |
| Login from an X11 display manager | not offered | no entry in `xsessions/` |
| The session bus goes, and comes back or not | the desktop goes on, and the login session with it: the compositor needs no bus | `icedtea-session-start` asks the user manager on its own socket, once a second, when `--wait` has lost the bus |
| The user manager goes | its units are gone; the greeter is back after 10 s without an answer. One that is replaced (`daemon-reexec`) answers again after a second or two | `icedtea-session-start` |
| The login session goes, and the user manager stays (lingering, or another login) | the desktop ends, as nothing can lock it any more | logind, as below: the session daemon exits with 78, and `ExecStopPost=` of its unit stops the target |
| The next login after that | starts with a clean count | `reset-failed` in `icedtea-session-start` |
| Two waiters at once, or one while the compositor starts | neither sees the other | `icedtea-wait` looks for a listening socket and takes no lock |

That the login session is gone is only what logind says of one that there was. When the
daemon starts, and each time that it is subscribed to logind's signals anew, as one may have
been missed, it looks its session up by the `XDG_SESSION_ID` that `icedtea-session-start` gave
to the user manager, and by its own pid:

| The id | logind says of it | and of the pid | Then |
|---|---|---|---|
| given | it is there | any, or an error | the daemon goes on with it, or with the one of the pid if that is another |
| given | any error | a session | goes on with that one |
| given | `NoSuchSession` | none, or an error | gone: the desktop ends |
| given | another error, or no answer | none, or an error | not known: the daemon starts anew and asks again, or goes on if it ran already. The desktop stays |
| none, or empty | – | a session | goes on with it |
| none, or empty | – | none, or an error | there never was one: the same as not known. The desktop stays, without a lock |
| any | `SessionRemoved`, for this session | – | gone: the desktop ends |
| any | `SessionRemoved`, for another | – | nothing |

An id of an earlier login must not be taken for one that was given, so
`icedtea-session-start` removes it from the user manager if its own login has none.

The apps the compositor starts live in its cgroup, so its crash still takes them
along; a scope of their own would let native clients at least outlive it.

**Locking.** Once the session is locked, no crash, restart or replacement of any
process shows the desktop, or leaves the user without a way on.

*States.* Whether the session is locked, and what its lock screen is doing, are
two questions with one owner each. The compositor alone knows both, and answers
with `LockScreen()`; everyone else asks it, each time, and remembers nothing.
`SessionLockChanged(true)` says that it is time to ask: when the session is locked,
when its lock screen is declared broken, when it has been gone for a second, and when
none works 4 s later. It also says that the desktop is off every display, so none is sent
before that. Until then (`IsLocked`) the daemon asks about a lock screen that is up every
5 s, and from then on once a minute, in case a signal was lost.

| State | Is it when | Decided by | What happens |
|---|---|---|---|
| unlocked | no lock was asked for, or a lock screen unlocked | the compositor, from the locker's own request | a lock that was asked for is started; a locker that has not asked for the lock yet may take 60 s, for one that dims the screen first |
| locked, *absent* | the locker is gone, or none asked for this lock | the compositor: no lock surface | black; the session daemon starts one, or gives the one that is starting its 60 s |
| locked, *blank* | a locker asked for the lock, and shows nothing yet | the compositor: asked, no lock surface | black; the daemon replaces its locker after 5 s, longer each time |
| locked, *shown* | there is a lock surface, or no output for one | the compositor: a mapped lock surface | left alone |
| locked, *broken* | there is one, but it cannot be used | the user | the daemon replaces its locker at once, then with a backoff |

That a lock screen is there does not show that it works, and nothing can judge
that but the person in front of it. So what the user can do does not depend on it:

- Ctrl+Alt+Delete, while locked, always brings up a notice over whatever is
  there. In it, Ctrl+Alt+Delete again declares the lock screen broken, which has
  it replaced and loses nothing. Ctrl+Alt+Backspace logs out, which loses unsaved
  work, and so takes two different key combinations. Esc, any other key, or 30 s
  go back to the lock screen.
- The same notice comes up by itself when no lock screen works after 4 s. It
  does not log out on the first key press either.
- Keys that are bound to something that is safe while locked still work. That is
  a property of the action and not of the key: `icedtea-session
  lock|suspend|hibernate`, the volume, mute and playback commands of `wpctl`,
  `pactl` and `playerctl`, and `pamixer`, `amixer`, `brightnessctl` and `light`. None of them opens a window, shows content or takes a picture.
  Whatever else is bound does not run, `poweroff` and `reboot` included: they
  throw work away at one key press.

*Who does what.*

- *The compositor* writes `locked` to its `RuntimeDirectory=` before the lock is
  announced, and `unlocked` only for a real unlock. systemd keeps that directory
  over a restart and removes it with the session. A record that cannot be read
  counts as locked. A compositor that cannot write one does not start, and one
  that finds the session locked takes the lock itself, through a private socket,
  before it opens the one for clients.
- While locked no part of the desktop is drawn, on any output, rather than covered:
  `wlr` sees to that.
- `IsLocked` and `SessionLockChanged` tell of the lock once every output that is
  on has presented a frame without the desktop, which is also when the locker is
  told. An output in front of which another console is does not count: wlroots
  takes it away.
- *The session daemon* has a locker started whenever the session is locked and
  its lock screen is absent, on the socket of the compositor that runs now. One
  that somebody else started gets a second to show. It takes the compositor's word
  for whether a locker unlocked, not the exit code: an unlocked session after a
  locker ended means that it unlocked only if the compositor locked in the meantime,
  which it counts (`LockCount()`). If it was started again since, or did not tell, its count
  says nothing, and the locker has unlocked only if it was seen to lock. A locker that ended in good order without that may
  have left a process in the background that is yet to lock, and has the same 60 s
  for it. Lockers that put themselves in
  the background stay its children, so that it can end them too. One that it did
  not start it cannot end: there the ways out are that program and logging out,
  which the notice says.
- *One daemon per session.* A daemon locks nothing, adopts nothing and holds no
  inhibitor before it knows who has the bus name. If the owner runs the very same
  executable, it is another session daemon and does all this, so this one exits
  cleanly, and systemd starts it again to look. Any other owner is a program that
  took the name. That must not switch locking off, so the daemon goes on without the
  name, tells the user, and takes the name once it is free. A bus that is slow to say
  who has it is asked again for 20 s, and what is asked of the daemon meanwhile is kept.
  If it has not said by then, which with the last question takes a minute at most, the
  daemon goes on as well: two lockers are not as bad as none. If the bus drops the
  connection that has the name, nobody can ask the daemon for a lock any more, and without
  the one to logind it cannot hold up sleep. It ends then, once a lock that is on its way
  has come or 10 s are over, and systemd starts it again. A locked session stays locked
  meanwhile, but its locker ends with the daemon, and the next daemon starts another. The
  connection for calls to the compositor is opened anew with the next call.
- *A bus that drops a program.* No program of the desktop goes on without it. The
  registry, notification and clipboard daemons end with an error, as does the shell, and
  systemd starts them again. The compositor, with which every window would go, and Settings,
  which nobody would start again, connect anew, for which they try every second.
- *Waiting for others.* Nothing that locks waits for ever for a bus, or for anything on
  one: not to connect, and not for an answer. The limit is 10 s, or 750 ms where a lock
  or sleep would be held up. No answer in time is not a no: what locking needs is asked
  for again, with a growing delay. The session daemon does each thing that it is asked for
  on a thread of its own: a suspend that logind sits on keeps nobody from locking. Of the
  power actions there is one at a time, if whoever asked is still there by then, and whether
  it is locked is one question to the compositor for all who ask. The compositor does not wait for logind at all, but
  hears its answer along with the news of sleep, however late. How long logind waits is
  what it said last. To the session daemon, a registry daemon that hangs is one that
  cannot be read. A caller that the bus does not name in time is refused.

  Everything else asks the registry without a limit, as to give up on an answer that comes
  late means defaults where there are settings. But nothing that draws, nor the main thread
  of the compositor, waits for it, or for the session daemon, for longer than this:

  | Who | Waits | Then |
  |---|---|---|
  | compositor, at the start | 3 s | starts on defaults, and reads the settings once the registry answers |
  | panel, at the start | 5 s | shows on defaults. When the settings come it has the pins, and starts again, once, if it is at the wrong edge |
  | Start menu, opening | not at all | shows what is known: a thread of the shell reads it at the start and when it changes. Before that it shows without pins, and has them when they come, along with what was pinned meanwhile |
  | Start menu, closing | not at all | the next menu has what was changed at once. That thread writes it, tries until it works, and has the menu say so as long as it does not. What the registry refuses for good, or cannot replace as it is damaged, is dropped. The menu says why, and it and the panel show what is stored |
  | Settings, at the start | 3 s | says that it could not read them, and has them when they come, unless something else was asked for since |
  | Settings, reverting | not at all | says that it reads. What it reads is not taken after a later Revert or Apply |
  | the menu's power actions | not at all | says that it waits, and after 25 s that it was given up. One for a lock waits without limit |

  Who has yet to read a value never writes one.
- *Settings that change.* The compositor reads them again whenever anybody has changed one that
  it goes by, and applies only what differs from those in use. So a drag, a resize or an
  Alt-Tab goes on, but for the first two when those of snapping change, and for Alt-Tab when
  the keybindings or the workspaces do. A window keeps the size that a resize has reached by
  then. The outputs stay as they are. What was changed of one here
  counts more than what is stored of it until it is saved. What else is stored of one, as
  by `registry set`, is read with the next change of another setting, and applies when that
  output is switched on again.
- *Nothing goes off late.* A request to suspend, hibernate, shut down, restart or log out
  says until when it holds, 25 s from when it was made, on the clock that all processes share
  and that goes on in sleep (`CLOCK_BOOTTIME`). Whoever carries it out looks at that last of
  all: the daemon just before it asks logind, the compositor just before it ends. So it does
  not matter who hangs on the way. One that names a later time is refused, and so is one that
  names none. Who asked is told that it was given up once it cannot happen any more. What is
  left is a call that logind has and does not answer: that one may still happen, and they
  are told that. `icedtea-session logout` asks the compositor itself, not the daemon. If the
  compositor crashes with that, whoever asked tells the user, daemon or not, with a notice that
  stays. But it may go along with the panel, or have its answer already. So it leaves word in its
  lock file in `$XDG_RUNTIME_DIR`: when it asked, on the clock above, and the unique bus name of
  the compositor. It holds the lock for as long as it sees to it itself. Once that is free, the
  daemon looks at the word, whenever there may be another compositor. If there is, the logout did
  not happen, and the daemon tells the user. A word counts for two minutes: a crash later than
  that is another matter. `icedtea-session-start` drops that of an earlier desktop. A word that
  cannot be written keeps nobody from logging out.
- *Older programs, newer registry.* After an upgrade a program may meet a value of a type
  that it does not know. That costs it this value only: it goes by the default, the value is
  named as damaged where damage is shown, and no save replaces or removes it. The daemon
  does the same for what it cannot read itself, but not for what only others cannot, so
  the client looks before it saves. `registry unset` clears such a value.
- *Who says so.* The system bus has other users. It passes on a reply only from who was
  asked, but a signal from anyone, whatever that claims to be. So the daemon and the
  compositor listen to signals from whoever has logind's name only, and take none for a
  reply. The bus tells who that is in the same stream as the signals, so nobody can hold
  them up by forging some. The daemon, the panel and Settings hear the compositor, and all
  who follow the registry hear that, in the same way, each on a connection of its own, so that signals
  that wait hold up no answer. Nobody is
  subscribed before the bus has said who the owner is, or that there is none. What comes
  until then is held, and judged afterwards by who had the name when it was sent:

  | Signal | From the owner | From anyone else |
  |---|---|---|
  | logind: `Lock` | locks | nothing |
  | logind: `Unlock` | ends the locker, but only if the compositor is not locked | nothing |
  | logind: sleep is near | locks, waits, lets go of the inhibitor | nothing |
  | logind: sleep is over | takes a new inhibitor, tells the user if need be | nothing |
  | compositor: locked or not | is what the daemon goes by | nothing |
  | compositor: windows, workspaces | are what the panel shows | nothing |
  | compositor: has reloaded | is said in Settings | nothing |
  | registry: changed | read again | nothing |

  The panel subscribes before it asks for the state, and then leaves out the signals that
  are in it by their number. From another compositor it asks for the state anew.

  If the owner changes, what the old one sent before that still counts. If the bus does
  not answer in 10 s, also if other messages keep coming, the connection is dropped and
  another one tried, with a growing delay. The daemon exits after the fifth failure in a
  row to hear logind, and is started again without end. When it starts, it waits for that
  before it takes its name, and so before anyone can ask it for a lock, which comes back as
  a signal. The compositor holds up sleep meanwhile. After that nothing waits for it, least
  of all the inhibitors.

  Each time that somebody is subscribed, the first time included, news may have been missed:
  while there was no connection, or as more than 4096 signals came in before the bus had
  answered, which are dropped then. The same goes for a new owner. So once it was heard what
  came in until then, the owner is asked for the state, on the same connection, and again,
  with a growing delay, if the answer does not tell, or 10 s after a question that nobody
  answers. A signal that tells the state makes the
  question superfluous, and an answer that comes after it is not taken: signals come in
  their order, but the compositor does not send its answers in one order with them.

  | Missed | What is asked for | What follows |
  |---|---|---|
  | logind: sleep is near | `PreparingForSleep` | as if it was announced now. A lock counts only if it was there already, as it is not known since when logind waits. Of a sleep that is known, only the lock is asked for again |
  | logind: sleep is over | `PreparingForSleep` | the same as with the signal, if a sleep was known or there is no inhibitor |
  | compositor: locked or not | `LockScreen()` | the same as with the signal, but a locker that has yet to lock is left alone. Whether it has, though nobody heard, `LockCount()` tells |
  | registry: changed | all that is followed | read again |
  | logind: `Lock`, `Unlock` | nothing tells | a lock that was asked for has to be asked for again, unless it was before sleep; one that was to be called off comes |

  A locker that was started for a session that was locked already does not know the count of
  before. If the session is then unlocked from outside, a lock asked for while that locker
  has yet to lock, and the news of its lock missed, the lock comes once more after the unlock.
  The same goes for a lock that is over before the daemon has heard of it, if one was asked
  for meanwhile or the compositor crashed. And a locker that locks in the very moment in which
  it is ended, for an `Unlock` or as it seemed to hang, leaves a locked session, which gets
  another.

  An unlock that is heard is about the locker that was the last one then. What is done about
  it, and what a look saw, never touches one that was started since, unless that is another
  attempt at a lock that was called off.

  Only an answer of the compositor counts. If there is none, a locker is neither ended nor
  taken to have unlocked. After news of an unlock it is asked again each second. An `Unlock`
  of logind that comes meanwhile does nothing, and a lock that was asked for meanwhile may
  come once more after the unlock. A lock that is heard of meanwhile is taken for the one
  that the last locker was started for, and for no later one. It may be an earlier one, if
  it was heard late; should the last locker then die without having locked, its lock does
  not come.
- *Sleep.* To sleep unlocked is worse than to sleep late. Both the daemon and the
  compositor hold a delay inhibitor, so that neither has to be running for the
  other. The daemon asks for the lock and waits up to 3 s from the announcement, or
  until half a second before logind sleeps all the same (`InhibitDelayMaxSec`, 5 s if
  logind does not say) if that is sooner. An inhibitor that logind refuses is asked for
  again, with a growing delay, but not during a suspend. One that it still has when the sleep
  is over it keeps for the next. If nothing has locked
  1.5 s after sleep was announced, because the daemon is down or the locker is
  slow, the compositor takes the lock itself, and the locker takes over from it
  after the resume. If logind waits for less than usual, so does the compositor: for a
  third of what is left after that half second, so that its lock is on the screen in
  time. The daemon always asks for the lock, looks for it, and only then
  lets go of its inhibitor, also if it has no thread to wait on. That bounds a
  pre-sleep lock. An idle lock is bounded by the 60 s above, five times over, after
  which the user is told.
- *Whether the machine slept unlocked* is not known, and nothing tries to find out: no
  clock tells it on every machine. What is known is whether the session was locked
  before the daemon let go of its inhibitor or, if it had none, when it heard of the
  suspend. Its first look tells that as well, if it is over well before the compositor would
  lock by itself (in 1 s, or less if logind waits for less than usual), no locker was started
  in between, and none was running that had yet to lock. If that look sees no lock, what was
  heard before does not count. Without that the user is told once the suspend is over, and not before, that
  the computer may have gone to sleep before it was locked. That is told as well of a
  suspend that was called off before the lock came, and of one that the compositor
  locked for in time after the daemon had let go, as it does not say when it did. A lock
  that comes later than half a second before logind sleeps all the same does not count, as
  it may have come after the resume. That is reckoned from when the daemon handles the
  announcement. If it handles it more than half a second late, as when it was busy with
  another signal, a lock that came after the resume may count, and the user is not told.
- *The policy* (`locker_command` and the rest) is read by both, again whenever it
  changes, and until it could be read. Not to know it is not to know of no
  locker: a locked session goes on waiting for it, and before sleep the compositor
  locks. A user with neither a locker nor readable settings has to log out then, by
  the notice, and may lose unsaved work. The other choice is to leave the desktop of
  everyone whose registry is down open to whoever opens the lid. Known to have no
  locker, the session is not locked, as nothing could unlock it. The default is the
  desktop's own, `icedtea-locker`. Without its service of PAM, a file, that one counts as none
  as long as the session is not locked
  ([its spec](2026-12-26-icedtea-locker-design.md#settings-and-moving-from-swaylock)).
- *A damaged lock setting* (one that does not decode, or is of another type) says
  nothing, least of all not to lock. So whoever locks does not read the policy as
  Settings does, where such a key counts as its default. A damaged `locker_command`
  is a policy that is not known, unless a locker was known before, which is kept.
  A damaged `lock_idle_timeout_ms` counts as the one known before, or else 10
  minutes, and a damaged `lock_before_sleep` as yes: with a locker that is known,
  the rest must not keep it from locking. Only a key the registry daemon does not
  know, as it is older, has its default. An old power section that cannot be read is
  imported as a damaged locker and a damaged idle timeout.
- *If locking is not available*, the user gets a notification that stays: when a
  lock was asked for and there is no locker, when the desktop's own one could not unlock (which
  is found out as the session starts), when the policy cannot be read or a
  part of it is damaged, when a locker does not lock, when another program has the daemon's name, and when the
  machine may have slept unlocked. Of several it is the most serious, and the next once that is
  over. One that no notification daemon took is tried again until one does. A text says
  no more than the settings in force do, and is shown again when they change what it says.
  It is on the screen once the shell draws notifications (B3); until then only
  the notification daemon has it.
- If logind does not take `Session.Lock`, the daemon locks without it.
- A lock that is asked for while the settings are read for the first time waits for them,
  and comes as soon as they are there. Whoever asked `org.icedtea.Session` hears after 2 s
  that it has not locked, and a suspend waits as long as for any lock.
- A lock that is asked for while the daemon starts is kept until the daemon is ready:
  it listens to logind, or has at least asked the bus for that, before it has its name. One that comes by `loginctl` while no
  daemon runs is lost, as logind keeps none.
- The session daemon is restarted however it ended and however often, up to 30 s
  apart.

| Event | Outcome |
|---|---|
| The locker crashes, exits 1, exits 0 without unlocking, or is killed | black, then a new locker |
| It exits 0 and never locked | a failure to lock, after the 60 s that one in the background has |
| It asked for the lock and shows nothing for 5 s, longer each time | ended, then a new one |
| It hangs with its lock screen up | Ctrl+Alt+Delete twice: a new one |
| It cannot be started, or none is configured | black, then the notice; attempts go on if there is one to start |
| It fails before it has locked | tried again, five times in all, then the user is told; the desktop is still open |
| The user comes back before an idle lock has locked, which ends a locker that dims the screen first | nothing, until the next idle timeout. If the locker failed within a second, or had to be ended, the user is told. A lock that anything else asked for as well, like the user or sleep, is tried again as above |
| `loginctl unlock-session` before it has locked | the locker is ended, and that lock is off, whoever asked for it |
| The compositor crashes while locked or while locking | it comes back locked, black, and gets a locker |
| It crashes while unlocking | unlocked if the unlock got as far as the record, else locked |
| It keeps crashing | the session ends |
| The session daemon crashes while locked | its locker goes with it; the new daemon starts one |
| A second session daemon is started | it exits, and the first goes on |
| It hangs as someone asks it for a lock | whoever asked tells the user after 5 s that the computer is not locked, and waits: the daemon refuses a caller that is gone. Once it goes on it locks. Another request of the same kind ends at once, so that one lock comes of them all |
| It ends with that request, refuses it, cannot lock, or is not running | whoever asked tells the user the same. If there is nothing to lock with, only the daemon does, and says what to do about it |
| Another program has its bus name | it locks all the same, and the user is told |
| The registry is down when it starts | it waits for it, and has a locked session's locker started then |
| Suspend before the settings could be read | locked, with the notice if no locker comes |
| Suspend while the desktop is still on a screen | waits for it to be gone |
| Suspend that nothing could hold up | locked as soon as it can be, and the user is told afterwards, unless it was locked already |
| Suspend that is called off, or is heard of only after the resume | the lock goes on; the user is told if it had not come by then |
| Suspend whose resume was missed | it is over when the next one is announced, which takes its inhibitor |
| Another locker is set while the old one is tried | that one has all five attempts, once it is the one that is started, and is not said to have failed for the old one |
| Suspend during any of these | the same after the resume, which does not wait for the backoff |
| `loginctl unlock-session` while locked | nothing: only the lock screen can unlock |
| An output is plugged in, switched on, resized, rescaled or moved, with a locker that covers it, is slow to, or is gone | black, or the lock screen, or the notice |
| The output whose lock screen has the keyboard is unplugged or powered off | the lock screen on another output has it |
| An output was off when the session was locked, or cannot be lit | it stays so, and the locker does not wait for it |
| No frame gets to an output that is on | not told of as locked; after 4 s a notice with its name, over the lock screen, until it works, is off or is unplugged |
| An output is powered off or on while locked | as when unlocked; one that was powered off stays off |
| A window opens while locked | it is there after the unlock, below the one that had the keyboard before the lock and has it again |

*What the settings do.* "Damaged" is as above, "before" is what was known until then, and
an empty cell is any. The user is told at once, if not otherwise said, and whenever they
ask for a lock that does not come.

| Locker | Idle timeout | Before sleep | When idle | Before sleep | When asked for | The user is told |
|---|---|---|---|---|---|---|
| set | set | yes | locks | locks | locks | nothing |
| set | set | no | locks | – | locks | nothing |
| set | none | yes | – | locks | locks | nothing |
| set | none | no | – | – | locks | nothing |
| set | damaged | yes or damaged | locks, after 10 min or as before | locks | locks | what to reset; until then it locks when idle and before sleep |
| set | damaged | no | the same | – | locks | the same, but only when idle |
| set | set | damaged | locks | locks | locks | what to reset; until then it locks when idle and before sleep |
| set | none | damaged | – | locks | locks | the same, but only before sleep |
| damaged, known before | | | as with that one | as with that one | locks | what to unset; the old one works until logout |
| none | set or damaged | | – | – | – | to set a locker, there is none |
| none | none | yes | – | – | – | the same, before sleep and when they ask |
| none | none | no | – | – | – | the same, when they ask |
| none | none | damaged | – | – | – | what to reset; until then it does not lock by itself. The one above before sleep and when they ask |
| damaged, not known | | | once it is known, by the timeout from before, if any | the compositor locks | once it is known | what to unset, and that it is damaged |
| not read yet | | | – | the compositor locks | once it is known, if there is one | nothing while they are read, and that the settings cannot be read once that has taken 10 s, or once it has failed and they ask |

A lock that is wanted ends in one of three ways, also if the settings change at that
moment: it locks, it is tried again, or the user is told. It is dropped only if the user
is back or unlocks from outside.

| What the user is told | Is over |
|---|---|
| Of a damaged setting, no locker, or settings that cannot be read | with other settings |
| The locker does not lock | when the session is locked, or there is another locker or none |
| It may have slept unlocked | when it was locked before the next sleep, there is another locker or none, or it is not to be locked before sleep |
| Another program has the name | when that lets go of it |
| Of a request for a lock that did not lock, which is one notice for all of them | when no screen shows the desktop any more, whoever locked |

*Outputs.* An output is off for one of three reasons, which are recorded with it:
the user disabled it in the settings, it was powered off, or it could not be
switched on. A power request lights the last two only. There is one way to switch
one on: the preferred mode, or else any other that it has; then the saved mode,
scale, transform and position, each of which may fail by itself. Whatever switches
one on or off is told to the clients that arrange outputs.

- One that is disabled in the settings is not lit at login either. A client that
  enables it then has to name a mode, as the settings app does, for it never had
  one: `wlr-randr --on` fails without `--preferred`, inside `wlr`.
- Disabling one that is powered off is saved like any other. A client that changes
  one output has to repeat the state of all of them, so an output that is only
  repeated as off, along with a change to another, stays powered off.
- When no output is on, as after the last one that was is unplugged, one that is off
  is switched on: one that was powered off, or else one that could not be switched on
  before, or else one that is disabled. The last kind only stands in: it goes off again
  once there is another, and that is not saved. If none can be lit, it is tried again
  for as long as none is on, after 1 s at first and every 30 s in the end. The last output that is on cannot be
  disabled or powered off. The compositor does not know of a laptop's lid, so it may
  light the panel of a closed one.
- What is saved is read once at the start, or once the registry is there. Until then
  nothing is saved. What the user or a tool changes about an output in the meantime
  stays as it is and is saved afterwards; all others then become what was saved for
  them, but for one that is off, which only gets it once it is switched on. To save
  never removes a display that is not connected.
- The settings app does not apply over settings that it could not read, and the
  Start menu saves nothing before it has read its own.

*What is left to `wlr`.* It has no way to start out locked, hence the private
client. Nothing is painted before that has the lock.

*Who may lock.* Whoever holds the lock can end it without a password, so the
compositor refuses a lock that it does not want. The rule:

- An app in a sandbox, which is a client with a security context, may never lock.
- A session that is not locked may be locked by any other client. So `swaylock`
  from a key binding or a terminal works as before, and can unlock what it locked.
- A session that is locked already is only given to the compositor itself, which
  locks before sleep and after a crash, and to a client that comes through the socket
  for lockers. A locker that was started by hand and crashed is replaced by the
  configured one, and not by another that is started by hand.

The socket for lockers is a second one, `icedtea-locker-wayland-0` for `wayland-0`,
which the compositor opens as it starts, and whose path `LockerDisplay()` tells. It
has a security context of its own by which the compositor knows who came through it,
with a random number in it, as anyone can give theirs any name. `locker_command` finds
it as its `WAYLAND_DISPLAY`. So it may be a script, or `chayang -d 10 && swaylock`:
each program in it comes through that socket. Only a command that has something else
start the locker, like `systemd-run` or the bus, does not get there. That one can lock
an open session, but not take over after a crash or the compositor's own lock.
A sandboxed app that is started from there, as in `swaylock; flatpak run …`, gets no
Wayland, as there is no context within another. It needs the ordinary socket:
`WAYLAND_DISPLAY=${WAYLAND_DISPLAY##*icedtea-locker-}` in front of the command.

**This does not keep out a program that runs as the user outside of any sandbox.** Such
a one can connect to the socket as well, and so take over a lock whose
locker has died and unlock. It could also change `locker_command`. The same goes for
whatever the locker itself starts, and for an app in a sandbox that gets to see the
runtime directory itself, and not only a socket of its own in it. A sandbox that sets no
security context counts as no sandbox at all.

A sandboxed app is refused the lock, and is not offered what is meant for the desktop, see
the table.

*What programs can do while it is locked.* "Any" is each program of the user's outside of
a sandbox. `compositor/tests/locked_input.rs` has a test for each row of a protocol. "Not
offered" is by the security context of whoever connects, locked or not. The socket for
lockers has one as well, and is offered all that any program is.

| | Any program | Sandboxed app |
|---|---|---|
| Virtual keyboard and pointer | nothing: not the seat's keyboard, and no key, button, keymap or modifier counts. The locker's own socket is exempt, for an on-screen keyboard of a locker's | not offered |
| Input method | gets no key, and is not told of a text field of the lock screen, nor writes in it: it could type passwords there | not offered |
| `zwlr_screencopy` | the lock screen as it is seen, for remote desktops and screen recorders, and never the desktop | not offered |
| `ext_image_copy_capture`, `zwlr_export_dmabuf`, `zwlr`/`ext_foreign_toplevel`, `ext_transient_seat` | not offered at all, locked or not. A test names every global, so that whoever adds one decides on it here |  |
| `zwlr_data_control` (clipboard) | goes on: a clipboard manager had it before | not offered |
| `zwlr_output_power`, `zwlr_output_manager`, `zwlr_gamma_control`, `zwlr_layer_shell` | go on, for whoever turns off the screen or colours it by the time of the day. A layer is not shown and gets no key | not offered |
| Touch | there is no protocol to inject it |  |
| `ext_idle_notifier` | goes on: it is how the session daemon and others learn that nobody is there. It tells of somebody once in 5 s at most while locked, so that one with a timeout of a few ms cannot count the keys of the password; the first key wakes a dark screen all the same. A chat program needs it for "away", so it is not taken from a sandboxed app | goes on, in the same way |
| `zwp_idle_inhibit` | ignored, but for one on a surface of the lock screen itself: a film behind it would keep the screen on. It counts again after the unlock | ignored |
| Bus, `org.icedtea.Compositor`: windows, workspaces, `SpawnApp`, `OpenSettings`, `GetState` | go on: they are for the user's own programs, which could end each other just as well. Nothing shows or takes the keys. Titles are told to who could read them before | as the sandbox filters the bus |
| Bus, `org.icedtea.Compositor`: `Quit`, `LockerDisplay` | go on. `Quit` ends the session, and what was not saved with it, and opens nothing. `LockerDisplay` is the way in described above | as the sandbox filters the bus |
| Bus, `org.icedtea.Session`: `Suspend`, `Hibernate`, `PowerOff`, `Reboot` | go on: a program can ask logind itself. The lock screen has no button for them | as the sandbox filters the bus |
| Bus, `org.icedtea.Clipboard`: `GetHistory`, `Activate` and the rest | go on, as `zwlr_data_control` does. **The history may have passwords in it**, for whoever could read it before | as the sandbox filters the bus |
| Bus, `org.icedtea.Notifications`: `GetActive`, `GetHistory` and the rest | go on: what comes meanwhile is kept, and nothing of it shows | as the sandbox filters the bus |
| Bus, `org.icedtea.Registry` | goes on, writing as well, and so `locker_command`, which is what is started next for a session that is locked | as the sandbox filters the bus |
| Focus by `xdg_activation` or X11, pointer constraints, drags | ignored | ignored |

No call on the bus unlocks by itself. But whoever may change `locker_command`, or connect to
the socket for lockers, can put a locker of their own in the place of one that has died, and
that one can unlock: this is no boundary for programs outside of a sandbox, as said above.

*Typing at the lock screen from another computer* is off with that, and `loginctl
unlock-session` over SSH is no way around it. Who wants it says so, by starting the program
for it with the socket for lockers:

```sh
WAYLAND_DISPLAY=$(busctl --user --json=short call org.icedtea.Compositor \
  /org/icedtea/Compositor org.icedtea.Compositor LockerDisplay | jq -r '.data[0]') wayvnc
```

What has that connection types at the lock screen, and can take over a lock as a locker can.
So whoever gets into the remote access is as good as at the keyboard.

*Sleep.* From when logind announces sleep until it says that it is over, nobody unlocks: the
session was reported locked, the machine may be off at any moment, and would wake up open.
The compositor refuses the unlock, and the session goes on as after a locker that died: a
locker started after that, or after waking up, takes over as ever. This is so only if the
compositor would lock before sleep itself: who has no `locker_command`, and has locked by
hand, could not get in again. It ends when logind or the system bus is gone, and after a
minute awake, or half a minute more than logind waits for whoever delays the sleep
(`InhibitDelayMaxSec`), if that is longer.

One limit: that time is taken by a clock that stands still in a sleep, which on some
machines it does not in suspend-to-idle. An unlock may then count that was asked for before
the sleep. `icedtea-locker` has a limit of its own for that, as it does not use an answer of
PAM's that is older than two minutes.

*A display that does not show the lock.* As long as one that is on has not shown a
frame without the desktop, the session does not count as locked for anyone who asks,
and no locker is told that it is, and one that is not may not unlock. After 4 s a
notice says so and names the display, or all that it may be. To switch it off or to unplug it helps.

**Readiness (the one real wrinkle).** `Type=simple` orders *exec*, not socket
readiness; the compositor's Wayland socket appears asynchronously, which is why
the current script polls for it and then sleeps. Rather than make the compositor
`Type=notify` (which would add a libsystemd dependency and change compositor
code), a repo-owned `icedtea-wait` helper runs as the publisher's `ExecStart`,
and as `ExecStartPre` for consumers that need a bus name. It takes a mode and an
argument — `wayland-env` (wait for a socket, then publish its basename to the
user manager with `systemctl --user set-environment WAYLAND_DISPLAY=…`), `name
<bus-name>` (poll `busctl --user` for the name), and a plain `wayland` check —
with a timeout and a non-zero exit on expiry, so a missing socket or name fails
the unit rather than racing it.

The publisher exists because client components are separate processes that must
*connect* to the compositor, and the `wlr` crate exposes only
`Display::add_socket_auto` (no named-socket call): the socket name is chosen at
runtime, and the compositor sets `WAYLAND_DISPLAY` only in its own environment.
Publishing the discovered name to the user manager is how the rest of the
session learns it, with no cross-repo crate change and no assumption that the
compositor won `wayland-0`.

**Trigger.** The DE ships a single **display-manager-agnostic session entry**
(`session/launch/icedtea.desktop`) — a freedesktop `.desktop` with
`Exec=icedtea-session-start` and `Type=Application` — installed to
`/usr/share/wayland-sessions/`, where any display manager that starts Wayland
sessions finds it. It is not offered as an X11 session: the X server has the
seat then, and the compositor's unit drops `DISPLAY`, which after a crash names
its own dead Xwayland. In a window on an X11 desktop the compositor is run by
hand, for development (see the README). The VM's DM is
`wdm` (a Wayland DM on VT 7; `wdm-wayland`, `wdm-greeter` and
`wdm-webkit-greeter`, which provisioning builds from AUR when the box lacks
them — the public generic/arch box does); provisioning enables `wdm.service`
and provides wdm's own config (`session/launch/wdm.toml`,
`default_session = "icedtea.desktop"`) — the DM choice and its config are
**container harness**, not DE architecture, and live under `session/launch/`
alongside the entry only because the VM installs from the repo.
`icedtea-session-start` imports the
graphical/session variables the user manager needs (`systemctl --user
import-environment XDG_SESSION_TYPE XDG_SESSION_ID`, and `LANG`, `LANGUAGE` and
`LC_*` as this login has them: those of an earlier one are unset first) and runs
`systemctl --user start --wait icedtea-session.target`. `--wait` is
load-bearing: wdm hands the display to the session command and returns to the
greeter when it exits, so the command must block for the session's lifetime,
which it does without the bus as well, by asking for the target's state.
The target already stops when the compositor exits for good (D3), so the
command returns on logout or on the compositor's bounded restart giving up.
This is the same command a display manager runs on bare metal: the VM's boot
path and the DE's real boot path are one artifact.

> **Addendum, 2026-09-19 (wdm pivot).** This section originally specified a
> tty1 autologin and had provisioning disable `display-manager.service`. That
> bypassed the box's `wdm` display manager and was rejected: wdm stays and is
> the login path. The session entry and `wdm.toml` are repo-owned so the VM's
> session is the checked-in one, and `icedtea-session-start` gained `--wait`
> so wdm regains control when the session ends. The old hand-written
> `/usr/bin/icedtea-session` wrapper (direct compositor/clipboard/shell spawns
> with `sleep`s) is retired: wdm now starts the systemd user target.

**Environment.** The environment the current script sets per-component moves
into the units as far as it is universal (`GDK_BACKEND=wayland`, `RUST_LOG`),
and the VM-specific renderer choice (`WLR_RENDERER=pixman`,
`GSK_RENDERER=cairo`) moves into a guest-only environment drop-in at
`~/.config/environment.d/99-icedtea-vm.conf` (read by the user manager's
environment generator, so it reaches every user unit) rather than being baked
into the shipped units — a bare-metal session must not be forced onto software
rendering by a unit written for VirtualBox.

### 2. Wallpaper default

Replaced by the sets of `2026-12-21-shell-icons-design.md`, section 8: there is
no such override and no such path any more. What follows is as it was.

The compositor gains a **default-wallpaper fallback**: when
`Appearance.wallpaper` is `None`, it resolves, in order, an env override
(`ICEDTEA_DEFAULT_WALLPAPER`) and then an installed path
(`/usr/share/icedtea/default-wallpaper.png`); a configured path always wins,
the env override wins unconditionally when config is unset, and the installed
path is used only when it exists. A `None` config with no installed default
keeps today's flat background.

This is chosen over seeding the guest's redb config because it fixes the
first-run desktop for *every* install (VM and bare metal) instead of making
the VM's appearance depend on VM-only setup — which is the same smell this
whole design removes. Provisioning installs the asset; the asset itself is a
generated, redistributable image kept in the repo.

### 3. Panel: layout and clock

- **Layout.** `panel::view` splits into a left group (`start`, workspaces,
  window tiles) and a right group (the existing indicators, a new clock, and
  `clip`), laid out with `justify-content: space-between` — already supported
  by the toolkit's layout (`ui/src/layout.rs:692` maps it to
  `JustifyContent::SPACE_BETWEEN`) — plus the matching `#bar`/group rules in
  `shell/style.css`. The single centred row disappears.
- **Clock.** A right-aligned HH:MM label. The toolkit deliberately does not
  repaint when idle, so the clock needs a wake: a shell-side timer thread
  sends a `Tick` into the shell's existing inbox on the minute boundary (and
  once at startup), which the panel handles by reformatting and requesting a
  redraw. This mirrors the shell's existing worker-thread + inbox/wake
  pattern rather than adding a toolkit scheduling API. The formatter is a
  pure function (wall-clock instant → string) and is unit-tested directly.
- **Wall-clock formatting** needs local time, and the workspace has no time
  crate. Add one (`jiff`, modern and safe; `chrono` is the fallback) for
  local-time formatting. This is the only new dependency in this design; it
  is confined to the shell's clock.

> **Addendum, 2026-09-19 (fix round 2).** `View::halign`/`valign`/`hexpand`/
> `vexpand` are now honored on a plain child. They were declared contract
> props and publicly settable but **inert**: `Halign`/`Valign`/`Hexpand`/
> `Vexpand` were absent from `CENTRAL_UNIVERSAL` (`ui/src/widgets/state.rs`)
> and no controller wrote them into a child's `ChildLayout`, and a plain
> `Box`'s `homogeneous == false` reset every child's expansion. The right
> group's leading `Hexpand` spacer therefore did nothing. `icedtea-ui` now
> writes these four props into the child's `ChildLayout` (mutating only their
> own field), `flush_layout` applies controller-derived placements after the
> prop-derived ones, and `homogeneous == false` restores the child's own
> request instead of clearing it. Only nodes that set these props change
> behaviour, and they move toward the props' declared meaning.

### 4. Provisioning, freshness, verification

- **Provisioning** (`vagrant/provision-system.sh`, `Vagrantfile`): install the
  wait helper, the units to the systemd user unit path, and the wallpaper
  asset; install the DM-agnostic session entry under
  `/usr/share/wayland-sessions/`; install wdm's
  container config (`wdm.toml`) under `/etc/wdm/` and **enable**
  `wdm.service` (never disable `display-manager.service`); drop the
  guest-only renderer environment drop-in; remove the old
  `/usr/local/bin/icedtea` script, the hand-written `/usr/bin/icedtea-session`
  wrapper, and their hints. The build phase builds the current tree; rsync
  stays the source of truth for what is built.
- **Freshness.** Because `.git/` is excluded, provisioning writes a
  `BUILD_INFO` file into the guest (revision + build time) at build time, and
  the verification script prints it, so "the VM runs stale code" is visible
  rather than guessed.
- **Verification** (`vagrant/verify.sh`, runnable against a booted VM):
  1. log in at the `wdm` greeter by typing the credentials with
     `VBoxManage controlvm … keyboardputscancode` (wdm has no autologin, so a
     login step is required), then wait for `icedtea-session.target` to be
     active and for the units to be `active` (via `systemctl --user
     is-active`), failing loudly otherwise;
  2. `VBoxManage controlvm … screenshotpng` the console;
  3. assert on pixels: the desktop is **not** the flat default (a wallpaper is
     present), the panel bar colour is present along the bar's edge (the
     default position is the bottom, so the script checks whichever edge is
     darker), and the
     frame is not uniform (not a black/blank screen);
  4. launch `foot` as a client, screenshot again, and assert a window
     appeared (a large region of the frame changed and the taskbar gained a
     tile);
  5. print PASS/FAIL with the screenshot paths and the `BUILD_INFO` revision.
  The script exits non-zero on any assertion, so it is usable as a gate.

## Decisions of record

| # | Decision | Rationale |
|---|---|---|
| D1 | systemd `--user` units, not a shell script | Matches how real DEs start; gives ordering, bounded restart, and journal logs — the "trust" half — and is the same artifact on bare metal |
| D2 | Readiness by `icedtea-wait` helper + an env-publisher unit, not `Type=notify` | No libsystemd dependency, no compositor change; the helper also covers bus-name waits the current script fakes with `sleep`, and publishing `WAYLAND_DISPLAY` is the only way separate client units can learn a runtime-chosen socket name |
| D3 | target `Requires` the compositor, which ends it when it exits for good; others `Wants` | No compositor means no session, but one that is about to be restarted is not gone (`BindsTo=` took it to be); a broken shell must not kill the compositor |
| D4 | Wallpaper: installed default + fallback, not redb seeding | Fixes every fresh install, keeps appearance out of VM-only setup |
| D5 | Clock: shell timer thread, not toolkit `next_wake()` | Smallest change; reuses existing worker/wake patterns; no toolkit surface change |
| D6 | Add one time crate for local-time formatting | The workspace has none; local time (not UTC) is required for a desktop clock |
| D7 | Screenshot assertions as the acceptance gate | Turns "silent death"/black desktop into a loud, automated failure — the fidelity claim is proven, not assumed |
| D8 | The VM's display manager is the login path, not a tty1 autologin; the DE ships one DM-agnostic session entry installed to `wayland-sessions/`, and provisioning enables the DM | A real display manager makes the VM's login path the one bare metal has, instead of a VM-only bypass that also disabled the DM; keeping the entry a standard `.desktop` (not a wdm-specific file) keeps the DE's session definition display-manager-agnostic |
| D9 | Automated verification logs in by typing at the greeter with `VBoxManage keyboardputscancode` | The container's DM has no autologin (no config key, no PAM module), so a fully automated gate must drive the greeter; the alternative was a manual login step that is not a one-command gate |
| D10 | The DM binary/config and the login sequence are **container harness**, not DE architecture | Which display manager the VM runs (wdm), its `wdm.toml`, and the scancode login are properties of this container; they live in `vagrant/`/`session/launch/` for installation only, and nothing in the DE's session layer (the units, the entry, `icedtea-session-start`) names a specific DM |

## Failure handling

- A unit that exits non-zero is restarted (`Restart=on-failure`) after 2 s, the
  compositor after 1 s. Only the compositor is given up on (`StartLimitBurst`/`StartLimitIntervalSec`).
- Giving up on the compositor stops `icedtea-session.target` (D3); the verification
  script reports the inactive unit and its journal tail.
- `icedtea-wait` failing exits the dependent unit non-zero, so a missing
  Wayland socket or bus name surfaces as a failed unit with a timeout message
  rather than a component that started against nothing.
- The verification script's pixel assertions fail closed: a uniform frame, a
  missing bar, or an unchanged frame after launching `foot` are all failures.

## Testing

- **Hermetic (runs in CI, no VM):** `systemd-analyze verify` on every unit
  file (catches ordering/dependency typos); unit tests for `icedtea-wait`'s
  argument handling and timeout; unit tests for the panel clock formatter and
  the new left/right `panel::view` structure (existing shell test patterns);
  a unit test for the wallpaper fallback resolution order (env → installed →
  flat default) on the compositor side.
- **VM (the real proof):** `vagrant/verify.sh` as above — log in at the
  container's display-manager greeter, session active, wallpaper present, bar
  present, `foot` window appears — with its screenshots and `BUILD_INFO`
  revision in the output. A change that breaks the desktop fails this.

## Risks

- **systemd user units + seatd.** The user manager and session id are present
  today (evidence above), but a future box change (a different `generic/arch`
  snapshot, or dropping autologin) could remove them; `icedtea-wait` plus the
  verification script's unit-active checks make that a clear failure.
- **Wallpaper asset licensing.** The shipped default must be generated or
  otherwise redistributable; the spec assumes a generated image committed to
  the repo.
- **Time crate choice.** Adds a dependency to a workspace that has none for
  time; `jiff` is proposed for its safe API, `chrono` as the familiar
  fallback. Confining it to the shell's clock keeps the blast radius small.
- **Clock wake cost.** A per-minute wake is negligible, but the timer thread
  must not fire on a compositor-less shell (no inbox) and must stop when the
  shell exits; it follows the shell's existing worker lifetime rules.
- **Pixel assertions are coarse.** They prove "a desktop is present", not
  "the desktop is correct"; they are a floor, paired with the hermetic unit
  tests for the specifics.

## Decomposition

The work splits into independent units, each with its own verification:

1. **Session units + wait helper** — the repo-owned session definition, unit
   files, `icedtea-wait`, `icedtea-session-start`, `systemd-analyze verify`
   coverage. (No VM needed to write; verified in-VM at step 4.)
2. **Wallpaper default** — fallback resolution in the compositor + asset +
   provisioning install + fallback unit test.
3. **Panel layout + clock** — left/right `panel::view`, `style.css`, the time
   crate, the timer thread, the formatter and view tests.
4. **Provisioning + freshness + verification** — `Vagrantfile`/provision
   rewrite to install the units, asset, session entry and `wdm.toml`, and
   enable wdm; `icedtea-session-start --wait`; `BUILD_INFO` stamp;
   `vagrant/verify.sh` with the greeter login and pixel assertions; the first
   end-to-end VM run that proves the whole thing.
