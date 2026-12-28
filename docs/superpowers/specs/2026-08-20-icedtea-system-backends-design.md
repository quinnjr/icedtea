# icedtea System Backends — Design

**Date:** 2026-08-20, revised 2026-12-24
**Status:** S0–S5 built (`system/`, `contract/src/system.rs`)
**Roadmap slot:** the **cross-cutting hardware/system backends** section of
`docs/superpowers/specs/2026-08-20-icedtea-de-roadmap.md` — the block that feeds
Track-B **B5** indicators and **B7** settings breadth.

## Goal

A backend for sound, network, Bluetooth, power and brightness that the
taskbar's indicators and the settings pages share. One daemon, `icedtea-system`,
owns the talk with the services of the system and re-exposes each domain on the
session bus. It has no UI, and the UIs have no upstream.

It has to hold on Arch, Debian and Fedora: only interfaces that their upstreams
call stable are used, at the age that Debian stable has or older. No service
behind it is required.

## Decisions

1. **One crate, one daemon, a module per domain.** A domain is one future; what
   hangs is that future and nothing else. No Cargo features per domain: every
   dependency is pure Rust, so there is no native library to leave out.
2. **D-Bus is the boundary.** `org.icedtea.System` on the session bus. The
   vocabulary — names, states, errors and every limit — is in
   `contract/src/system.rs`, with locked signatures. `system/src/client.rs` has
   zbus proxies for programs with a connection of their own; the shell's `BusLink`
   goes by the names in the contract.
3. **One object, `/org/icedtea/System`, with an interface per domain**, not an
   object per domain: a client has one path to know, and nothing was gained by more.
4. **`GetState()` and `Changed(State)`, always the whole state**, the same names in
   each interface. A client subscribes, reads once, and takes each signal for what
   is. `GetState` answers from the last published state and waits for nobody.
5. **One thread for all that the domains do.** Their futures run on it with
   `async-io`. The two connections have a thread each (`icedtea-bus`), which only
   reads, writes, and hands a call to its domain's queue.
6. **It runs as the user.** Polkit lets the active local session do the common
   things. There is no polkit agent here (roadmap A8): what needs one is `Refused`.
7. **Nothing is polled, and nothing is sent while nothing has changed.** A first
   change is told at once, those right after it together, at most ten times a
   second. A timer runs only while something is under way. An idle desktop costs no
   wake-up, on any thread; `system/tests/daemon.rs` counts them.
8. **What comes from outside is not trusted.** Names, lists, numbers and messages
   have limits, in what is kept and in what is passed on. Signals count only from
   the owner of the service's name.
9. **Commands are for the user of the session**, as with the other daemons: the caller
   is looked up on the bus, and one that is another's or not known is `Refused`. That
   keeps none of the user's own programs out, so **a sandboxed app must not be given
   `org.icedtea.System`** (for a Flatpak, neither `--talk-name=org.icedtea.System` nor
   `--socket=session-bus`): it could join networks, pair devices, and see the names of
   those around.

## Following a system service (`upstream.rs`)

NetworkManager, BlueZ, UPower and power-profiles-daemon are followed by the same
code. A `Spec` says which interfaces and properties are of interest, and nothing
else is subscribed to. It subscribes first, then asks for everything once, then
applies the signals in the order of the bus. A pump takes messages off the
connection at all times, so that no reply is held up; if its queue runs over,
everything is asked for again. So it is, at most every 10 s, when there were more
objects than are followed (2048) and some have gone.

- Not there: the domain is not `available`. UPower, BlueZ and the profiles are asked
  of the bus once (they can be bus-activated); NetworkManager is not, since who has
  another network manager has it off on purpose. After that, `NameOwnerChanged`
  tells when one appears.
- Not answering: 10 s, then again after a pause that doubles up to 5 min.
- No system bus, or it ended: the domains but sound are not available, and it is tried
  again with the same kind of pause. Without the *session* bus the daemon ends as a
  failure, and its unit starts it again.

A command is answered when it is done, or with one of the contract's errors. Every
one has a time limit, and a domain carries out at most 32 at once.

## Domain: Audio

**PipeWire is the sound server that we support, recommend and test with**, by the
PulseAudio protocol of `pipewire-pulse`. That protocol is what the usual tools use
on all three distributions, it is small, and it does not change; the native
PipeWire one would need its C library and a session manager's metadata for the same
result. The old PulseAudio daemon speaks it too and *may work, but is not
supported*: there is no code, workaround or test for it, and where the two differ,
PipeWire counts.

**The library** is the `protocol` module of the pure-Rust `pulseaudio` crate: types
and codec. Its client is not used, as it drops the events of a subscription and has
no limit on a message. `libpulse-binding` was the other candidate: it needs
`libpulse` at build and run time, a mainloop with a thread and `unsafe`, and is
less looked after. Our own part is the connection (`audio.rs`) and the
conversation (`audio/session.rs`), which has no socket in it. It speaks version 14
of the protocol: from 15 on, one device that failed can make a list unreadable to the
codec, and nothing that came later is needed.

- The server's events only say that something changed. Then the lists that changed
  are asked for, in one round at a time with a pause after each.
- It never starts a server. Where systemd holds the socket, to connect wakes it, as
  for every program that plays a sound. If PipeWire runs without `pipewire-pulse`, the
  log names the package, once.
- Lost, it is tried again after 1 s, and at once when there is a new socket (inotify,
  also where a link leads). The next pauses go by how it ended. A server that had told
  all: 3 s at most, as it may crash or be started again. One that turns us away: they
  grow fourfold, up to 5 min. A socket at which nobody listens: 4 s, then 5 min, as
  whoever comes to listen makes a new one. Where the server says nothing, because
  systemd holds the socket of one that is stopped, we stay in the queue until it does, and
  only look every 5 min whether the socket is another one by now. So whatever the watch
  misses is found within 5 min, everywhere.
- Between those tries and looks nothing wakes us, with two exceptions: while there is no directory
  `pulse/`, or no socket of PipeWire itself, the runtime directory is watched for it, and
  each file that anybody makes there wakes us for a moment.
- Volume is in percent of the protocol's 100 %, by the loudest channel, as
  `pavucontrol`, GNOME and KDE show it. The balance stays. The cap is **150 %**, as
  in GNOME and KDE. Mute is apart from it, so nothing jumps.
- A dragged slider: one volume per device is on its way at a time, and then only the
  latest is sent.
- Monitors of outputs are no inputs; PipeWire's `auto_null` is no output.

## Domain: Network (NetworkManager ≥ 1.42)

- Access points with the same name *and security* are one network, with the
  strength of the best or of the one in use, in steps of 5 that don't waver. A
  name is bytes, which need not be UTF-8; a readable one comes with it. The one in
  use first, then known ones, then by strength.
- Saved connections of all kinds, VPN too, by uuid: `Activate`, `Deactivate`,
  `Forget`.
- `ConnectWifi(ssid, security, passphrase)`: with an empty passphrase, a known
  network is just joined, by the connection that the state names for it. A new one is saved by NetworkManager; for this user alone
  if saving it for all would take an administrator. One that does not come up is
  deleted again. A wrong passphrase is `BadPassphrase`, from `Activate` as well: for
  Wi-Fi, NetworkManager gives that reason to the device and not to the connection.
- **A new passphrase for a known network** is tried before it is saved, with a copy of
  the connection that is `volatile` and bound to our place on the bus
  (`AddAndActivateConnection2`). Only when that is up is the saved one updated, and
  brought up in its place, which costs a second of being offline. `UpdateUnsaved` and
  `Save` would be shorter, but NetworkManager doesn't tell the old passphrase to
  everybody, and nobody would put it back if we ended in between.
- Saved with it is that NetworkManager keeps the passphrase (`psk-flags` 0). Another
  desktop may have left it to its own agent, and there is none here.
- Networks with a login (802.1X) are shown, and so is WEP; to set one up is
  `NotSupported`. If it was saved elsewhere, it can be joined.
- **A passphrase** is in no state, log, `Debug` output or error. NetworkManager's
  words are left out of an error where the call had one. zbus can log whole
  messages, so a filter of its own, which no `RUST_LOG` undoes, holds everything but
  our own crates to warnings.
- `ConnectHiddenWifi(ssid, passphrase)`, for a network that doesn't tell its name:
  each device calls it by that name for up to 15 s, and when it answers, it is seen how
  it is secured, and it is joined as any other, with `hidden` set. With a passphrase it
  is never an open network that is joined, which anybody can put up by that name; without
  one, `BadPassphrase` says that one is needed.
- Not here: a secret agent. A connection whose secrets are not saved (a VPN that asks
  each time) fails until roadmap A8.

## Domain: Bluetooth (BlueZ ≥ 5.66)

- The adapter that is on, or else the first. Paired devices always; the others only
  in a search, and only with a name. Battery where BlueZ knows it.
- Off is all adapters off.
- A search belongs to the client that began it. It ends by `StopDiscovery`, when
  the client leaves the bus, or after 60 s; and when its adapter goes or goes off, as
  BlueZ forgets it then. BlueZ is told to start and to stop one after the other.
- **Pairing** asks the user. There is no agent that accepts everything: an agent is
  registered while a client pairs one device, and answers for that device alone. (It
  doesn't ask to be the default one, but BlueZ makes the first agent just that. So
  other devices are asked about too in that time, and are turned down.) BlueZ's questions go to that client only, by the signal
  `PairingRequest`; `AnswerPairing` from another client is an error. No answer within
  50 s is a no, and so is a client that leaves. Codes are in no log. After a yes the
  device is trusted and connected.
- A device with nothing to show or take a code, as a mouse, is paired without a
  question: BlueZ asks for none if the user began it, and the user has said which
  device. If the *device* begins it, BlueZ does ask, and the answer is no, whatever
  the device.

## Domain: Power (UPower; power-profiles-daemon or `tuned-ppd`)

- UPower's `DisplayDevice` for the battery (or UPS), and mice, headsets and such
  that it lists.
- Profiles by `org.freedesktop.UPower.PowerProfiles`, or by the older
  `net.hadess.PowerProfiles` where there is only that (Debian 12). They are there
  without UPower too.
- Suspend, lid and idle are the session daemon's (roadmap A3).

## Domain: Brightness (logind and sysfs)

- **One light**, the built-in screen's, in percent. Of several in
  `/sys/class/backlight` that drive the same screen it is the firmware's, else the
  platform's, else the graphics driver's, as the kernel's documentation has it.
- **Read** from sysfs, which all may. The kernel tells of each change, also by the
  computer's own keys, by a notification on `actual_brightness`, which inotify passes
  on. Nothing is polled, and the unit needs no netlink socket for `udev`.
- **Set** by `SetBrightness` of logind, on `session/auto`: the user of the session in
  front may, without a privilege or a udev rule. Another way to write is not offered.
  Never below 1 %, and never 0: many screens are black then. Of a dragged slider, the
  last one counts.
- The state has the number of `levels`, too. With seven, 5 % more can be the level that
  it is at; so a key sets `BrightnessState::step(by)`, which is at least one away.
- Not `available` without such a light, or without logind.
- Not here: keyboard lights, and external screens (DDC/CI needs `i2c` and so a
  privilege). A light that appears later is noticed when logind does, or by the next
  `SetBrightness`: sysfs doesn't tell of new directories.

## The unit

`icedtea-system.service` is wanted by `icedtea-session.target` and ends with it. It
orders itself after nothing: it waits for its services by itself. It may gain no
privileges and has Unix sockets only.

## Testing

- Every state's signature is locked, and what is pure has unit tests.
- The daemon runs as a process on two private buses, with mocks of NetworkManager,
  BlueZ, UPower and power-profiles-daemon in Rust, and a sound server that speaks
  the protocol over a socket. Never the machine's own bus, sound or network.
- One test runs against a real `pipewire-pulse` with a null sink. It is `#[ignore]`d,
  so that it counts as skipped and not as passed; `--run-ignored all` runs it, and
  then it fails without PipeWire (`ICEDTEA_PIPEWIRE_ROOT`: where to find one).
- What the mocks can't show needs hardware: joining WPA2/WPA3 networks, pairing by
  each of the methods, a battery that runs down.

## Out of scope

- **All UI**: indicators, quick settings, OSD, settings pages.
- **A polkit agent, a NetworkManager secret agent, a keyring** — roadmap A8.
- **Notifications** of a low battery and such: for a consumer of `Changed`.
- **Power policy.**
