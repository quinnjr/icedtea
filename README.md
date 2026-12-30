# icedtea

A **Wayland desktop environment** for Linux, written in Rust.

icedtea is a wlroots-based compositor together with the system services a
desktop needs — clipboard, notifications, and a settings & multi-monitor
display app — built on [`wlr`](https://crates.io/crates/wlr), a safe Rust
wrapper over wlroots 0.20.

## Components

| Crate | What it is |
|-------|------------|
| `icedtea-compositor` | The Wayland compositor: window management, decorations, workspaces, XWayland, and the standard client-compat protocols. Serves `org.icedtea.Compositor` for control and window enumeration. |
| `icedtea-clipboard` | Headless clipboard-history daemon (`org.icedtea.Clipboard`). |
| `icedtea-notifications` | Notification daemon serving `org.freedesktop.Notifications` + an `org.icedtea.Notifications` query/DND surface. |
| `icedtea-session` | logind/seat daemon serving `org.icedtea.Session`: lock/suspend/hibernate/poweroff/reboot, idle→lock, and sleep + power-key inhibitors. |
| `icedtea-locker` | The lock screen: an `ext-session-lock-v1` client that checks the password with PAM. The session starts it, unless `locker_command` names another. Each distribution's `/etc/pam.d/icedtea-locker` is in `locker/pam`. |
| `icedtea-system` | Sound, network, Bluetooth, power and brightness for the taskbar and the settings app, over `org.icedtea.System`. |
| `icedtea-settings` | Settings & multi-monitor display-manager app. |
| `icedtea-files` | File manager: icons or a table, a panel with details and a picture, for looking around so far. |
| `icedtea-shell` | Shell surfaces (taskbar) driving the compositor over D-Bus. |
| `icedtea-ui` | Pure-Rust, GTK4-theme-compatible widget toolkit shared by settings and shell: CSS engine, layout, widgets, reactive view layer (no GTK). |
| `icedtea-contract` | Shared IPC vocabulary (D-Bus names, wire types) every component depends on. |
| `icedtea-bus` | D-Bus for threads that wait: blocking calls over zbus, and a thread for each connection. |
| `icedtea-registry` | The hierarchical, typed, live-notifying registry: value model, redb store, `org.icedtea.Registry` client and daemon interface. |
| `icedtea-registry-schema` | The first-party schema union, typed domain structs, and the one-shot `config.redb` importer. |
| `icedtea-registryd` | The registry broker daemon — sole opener of `registry.redb`. |
| `icedtea-registry-cli` | The generic `registry` CLI (`get/set/list/watch/dump/load/spec`). Belongs on `PATH`: notices tell the user which `registry` command to run. |
| `icedtea-harness` | Test harness that boots a headless compositor and drives it as a real Wayland/D-Bus client. |

## Status

Under active development. The window-management core is solid; the current
work builds out the desktop-environment layer — XWayland (X11 app support),
client-compatibility protocols, notifications, and system integration. See
`docs/superpowers/specs/2026-08-20-icedtea-de-roadmap.md` for the roadmap.

## Building

```sh
cargo build --workspace
cargo test -p icedtea-compositor
```

The compositor requires system wlroots 0.20, at least 0.20.3 (with XWayland
headers for X11 support). Older ones can crash when an output is switched on.
The lock screen requires libpam's headers (`libpam0g-dev`, `pam-devel`; Arch
has them in `pam`). GTK is not needed: the settings and shell apps draw with
`icedtea-ui`.

An installed session should have `xdg-user-dirs` (its name on Arch, Debian and
Fedora), which makes Documents, Music and the user's other folders at the login,
in the user's language. Without it the session makes them with English names.
If it is installed later, `xdg-user-dirs-update --force` makes those of the
language, and leaves the English ones and what is in them where they are.

### Services it works with

`icedtea-system` talks to these. None is required: without one, its part of the
desktop says that it is not available, and it is there as soon as the service is.

| For | Service | Arch | Debian | Fedora |
|-----|---------|------|--------|--------|
| Sound | PipeWire with its PulseAudio server and WirePlumber | `pipewire-pulse`, `wireplumber` | `pipewire-pulse`, `wireplumber` | `pipewire-pulseaudio`, `wireplumber` |
| Network, VPN | NetworkManager 1.42 or later | `networkmanager` | `network-manager` | `NetworkManager` |
| Bluetooth | BlueZ 5.66 or later | `bluez` | `bluez` | `bluez` |
| Batteries | UPower | `upower` | `upower` | `upower` |
| Power profiles | power-profiles-daemon, or tuned in its place | `power-profiles-daemon` | `power-profiles-daemon` | `tuned-ppd` |

Bluetooth headsets need `libspa-0.2-bluetooth` besides on Debian. On Arch,
`NetworkManager.service` and `bluetooth.service` have to be enabled. The old
PulseAudio daemon may work, but is not supported.

### Running in a window

For development the compositor runs in a window on another desktop, Wayland or
X11, on a session bus of its own:

```sh
dbus-run-session -- cargo run -p icedtea-compositor
```

wlroots picks the backend from `WAYLAND_DISPLAY` or `DISPLAY`; `WLR_BACKENDS=x11`
or `wayland` insists on one. The installed session is a Wayland session only:
display managers do not offer it under X11.

## Installing on Arch Linux

`packaging/arch` builds three packages from the `develop` branch:

| Package | What it is |
|---------|------------|
| `icedtea-git` | The desktop itself. |
| `icedtea-theming-git` | One look for GTK 3 and 4, Qt and terminals, in icedtea sessions only. |
| `icedtea-desktop-git` | Programs and services for a full desktop. Needs the other two. |

The full desktop uses [wdm](https://github.com/quinnjr/wdm) as the login manager.
It is in the AUR, where `makepkg` does not look, so it comes first, with its
greeter from the same build:

```sh
git clone https://aur.archlinux.org/wdm-wayland.git ../wdm-wayland
(cd ../wdm-wayland && makepkg -si)
cd packaging/arch
makepkg -si
```

For the desktop alone, without wdm and the programs:

```sh
cd packaging/arch
makepkg -s
sudo pacman -U icedtea-git-*.pkg.tar.zst
```

No service is enabled. For networks, Bluetooth, power modes and printing, and to
log in with wdm, which needs seatd, from the next start on:

```sh
sudo systemctl enable --now NetworkManager bluetooth power-profiles-daemon cups.socket
sudo systemctl enable seatd wdm
```

If another login manager is enabled, disable that one first.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

The Adwaita style sheets in `ui/themes/` come from GTK and stay under the
LGPL-2.1-or-later ([COPYING](ui/themes/COPYING)). They are built into the
programs that draw with `icedtea-ui`; see
[ui/themes/README.md](ui/themes/README.md) for where they come from.

Some test data comes from GTK, under that same licence, and from
xkeyboard-config, under its own. No program contains it; see
[ui/tests/fixtures/README.md](ui/tests/fixtures/README.md).

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.
