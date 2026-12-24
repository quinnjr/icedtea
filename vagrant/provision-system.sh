#!/usr/bin/env bash
# Root-phase provisioning: packages, seat management, the DE's session units,
# and this box's login harness (wdm and its config — harness, not the DE's
# session definition).
set -euo pipefail

# The box snapshot predates current package signatures; refresh the keyring
# first or the full upgrade fails on signature checks.
pacman -Sy --noconfirm archlinux-keyring
pacman -Su --noconfirm

# wlroots0.20 matches the `wlr = "0.20"` crate's pkg-config requirement
# (wlroots-0.20.pc), and compositor/build.rs wants 0.20.3. clang is for
# wlr-sys's bindgen; foot is a Wayland terminal to open test windows inside the
# compositor.
#
# wdm (the box's display manager) is not in this list: it is not in
# `core`/`extra`, so a `pacman -S wdm-wayland` would abort this whole phase.
# It comes from AUR below.
pacman -S --noconfirm --needed \
  base-devel git rustup clang pkgconf \
  "wlroots0.20>=0.20.3" wayland wayland-protocols \
  libinput libxkbcommon pixman libdrm mesa \
  seatd xorg-xwayland polkit \
  gtk4 gtk4-layer-shell dbus xdg-user-dirs xdg-utils \
  xdg-desktop-portal xdg-desktop-portal-gtk \
  gsettings-desktop-schemas dconf gnome-themes-extra \
  foot

# The display manager: wdm and its webkit greeter, from AUR (wdm's own
# packages), unless the box already has them. makepkg refuses root, so they
# build as the vagrant user, whose sudo installs them. The greeter first: it
# provides `wdm-greeter-implementation`, which wdm-wayland depends on.
if ! command -v wdm >/dev/null 2>&1 || [ ! -x /usr/lib/wdm/wdm-webkit-greeter ]; then
  pacman -S --noconfirm --needed webkitgtk-6.0
  for pkg in wdm-webkit-greeter wdm-wayland; do
    sudo -u vagrant bash -euo pipefail -c '
      build=$(mktemp -d)
      trap "rm -rf \"$build\"" EXIT
      git clone --depth 1 "https://aur.archlinux.org/$1.git" "$build/$1"
      cd "$build/$1"
      makepkg --syncdeps --install --needed --noconfirm
    ' _ "$pkg"
  done
fi

# The login path must exist before anything is enabled against it.
if ! command -v wdm >/dev/null 2>&1; then
  echo "provision-system: wdm did not install; the VM would have no login path." >&2
  exit 1
fi

# wlroots takes the session through libseat -> seatd; the vagrant user needs
# the seat group for that, plus video/input for the DRM and evdev nodes.
#
# Arch's hardened seatd.service sets ProtectSystem=strict, which leaves /run
# read-only to it, without granting the one path it must write: its socket,
# /run/seatd.sock. seatd then exits ("Could not bind socket: Read-only file
# system"), libseat has no backend, and wdm cannot open its seat (ENOSYS).
install -d -m 0755 /etc/systemd/system/seatd.service.d
cat > /etc/systemd/system/seatd.service.d/10-socket.conf <<'EOF'
[Service]
ReadWritePaths=/run
EOF
# The compositor needs its seat until the session has ended. At a shutdown nothing else
# has seatd outlive it, and wlroots aborts when the seat is gone.
install -d -m 0755 /etc/systemd/system/user@.service.d
cat > /etc/systemd/system/user@.service.d/10-seatd.conf <<'EOF'
[Unit]
After=seatd.service
EOF
systemctl daemon-reload
systemctl enable seatd.service
systemctl restart seatd.service
usermod -aG seat,video,input vagrant

# The DE's own session definition, installed where systemd finds it. The
# units and helpers come from the repo (session/launch/), so the VM runs the
# same session artifacts bare metal would.
mkdir -p /etc/systemd/user
install -m 0644 /home/vagrant/icedtea-wm/session/launch/units/*.service /etc/systemd/user/
install -m 0644 /home/vagrant/icedtea-wm/session/launch/units/icedtea-session.target /etc/systemd/user/
install -m 0755 /home/vagrant/icedtea-wm/session/launch/icedtea-wait /usr/local/bin/icedtea-wait
install -m 0755 /home/vagrant/icedtea-wm/session/launch/icedtea-user-dirs /usr/local/bin/icedtea-user-dirs
install -m 0755 /home/vagrant/icedtea-wm/session/launch/icedtea-session-start /usr/local/bin/icedtea-session-start

# How the lock screen checks the password. Without this file the desktop does not lock.
install -m 0644 /home/vagrant/icedtea-wm/locker/pam/arch /etc/pam.d/icedtea-locker

# The wallpapers, where data is looked for (XDG_DATA_DIRS); a package puts them there as well. The
# one picture of an earlier provisioning goes.
install -d -m 0755 /usr/share/icedtea/wallpapers
install -m 0644 /home/vagrant/icedtea-wm/session/assets/wallpapers/*.png /usr/share/icedtea/wallpapers/
rm -f /usr/share/icedtea/default-wallpaper.png

# Who answers the programs that ask the portal, and the shell as the one that
# knows light from dark. GTK's backend is only there for its file chooser and
# fonts, and gnome-themes-extra has GTK 3's dark theme.
install -d -m 0755 /usr/share/xdg-desktop-portal/portals
install -m 0644 /home/vagrant/icedtea-wm/session/launch/portal/icedtea.portal /usr/share/xdg-desktop-portal/portals/icedtea.portal
install -m 0644 /home/vagrant/icedtea-wm/session/launch/portal/icedtea-portals.conf /usr/share/xdg-desktop-portal/icedtea-portals.conf

# The DE ships one session entry, a freedesktop .desktop for any display manager
# that starts Wayland sessions. The DE does not choose or configure one. Under an
# X server the session does not start (it takes the seat), so an entry left in
# xsessions by an earlier provisioning goes.
install -d -m 0755 /usr/share/wayland-sessions
rm -f /usr/share/xsessions/icedtea.desktop
install -m 0644 /home/vagrant/icedtea-wm/session/launch/icedtea.desktop /usr/share/wayland-sessions/icedtea.desktop
# The entry names the program only, as it is right for a package. Here it is in
# /usr/local, which a display manager need not search.
sed -i 's|Exec=icedtea-|Exec=/usr/local/bin/icedtea-|' /usr/share/wayland-sessions/icedtea.desktop

# Container harness, not DE architecture: this box's login path is wdm (a
# Wayland display manager) and its config is checked in so provisioning is
# reproducible. Nothing in the DE's own session layer (the units, the entry,
# `icedtea-session-start`) names or depends on wdm. Never disable
# display-manager.service — the old tty1 path did, leaving the VM with no login
# path of its own.
install -d -m 0755 /etc/wdm
install -m 0644 /home/vagrant/icedtea-wm/session/launch/wdm.toml /etc/wdm/wdm.toml
systemctl enable wdm.service

# The old launcher and its hint are gone: the session is the systemd target
# wdm starts, not a script that spawns the components itself.
rm -f /usr/local/bin/icedtea /usr/local/bin/icedtea-hint.sh /usr/bin/icedtea-session
rm -f /etc/profile.d/icedtea-session.sh

# An already-provisioned VM carries the retired tty1 trigger files on disk;
# remove them (not just stop writing them) so tty1 stays a plain recovery
# console and wdm is the only session trigger.
rm -f /etc/systemd/system/getty@tty1.service.d/autologin.conf
rmdir /etc/systemd/system/getty@tty1.service.d 2>/dev/null || true
rm -f /etc/profile.d/icedtea-hint.sh
systemctl daemon-reload

# Guest-only rendering choices: wlroots on VirtualBox's vmwgfx needs the
# software paths, and these must NOT be baked into the units (a bare-metal
# session would otherwise be forced onto software rendering).
install -d -m 0755 /home/vagrant/.config/environment.d
cat > /home/vagrant/.config/environment.d/99-icedtea-vm.conf <<'EOF'
WLR_RENDERER=pixman
GSK_RENDERER=cairo
GDK_BACKEND=wayland
EOF
chown -R vagrant:vagrant /home/vagrant/.config
