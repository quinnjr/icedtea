#!/usr/bin/env bash
# User-phase provisioning: rust toolchain, release build, and the pieces the
# session units exec (binaries on PATH + a build-revision stamp).
set -euo pipefail

rustup default stable
cd ~/icedtea-wm
# rsync keeps the host's file times. With a branch whose files are older than the
# last build cargo would keep the old binaries, so another revision counts as new.
if ! grep -qxF "rev=${ICEDTEA_BUILD_REV:-unknown}" /etc/icedtea/BUILD_INFO 2>/dev/null; then
  # Until this build is through nothing is known of what is in target/.
  sudo rm -f /etc/icedtea/BUILD_INFO
  find . -path ./target -prune -o -type f -exec touch {} +
fi
cargo build --release

# The units resolve binaries through PATH (`/usr/bin/env icedtea-…`), so link
# every session binary the same way an installed system would. This phase runs
# as vagrant; /usr/local/bin is root-owned, so create the links with sudo.
for bin in icedtea-registryd icedtea-compositor icedtea-clipboard icedtea-files icedtea-locker icedtea-notifications icedtea-session icedtea-system icedtea-shell icedtea-settings registry; do
  sudo ln -sf ~/icedtea-wm/target/release/$bin /usr/local/bin/$bin
done

# The shell's own icons (the Start logo), where XDG_DATA_DIRS' default finds
# them without touching the packaged hicolor theme.
sudo mkdir -p /usr/local/share/icons
sudo cp -r ~/icedtea-wm/shell/data/icons/hicolor ~/icedtea-wm/settings/data/icons/hicolor \
  ~/icedtea-wm/files/data/icons/hicolor /usr/local/share/icons/
# What the Start menu lists and starts Settings and Files by.
sudo install -Dm644 ~/icedtea-wm/settings/data/org.icedtea.Settings.desktop \
  /usr/local/share/applications/org.icedtea.Settings.desktop
sudo install -Dm644 ~/icedtea-wm/files/data/org.icedtea.Files.desktop \
  /usr/local/share/applications/org.icedtea.Files.desktop

# rsync excludes .git/, so the guest cannot ask git what it is running. The
# Vagrantfile computes the host revision at provision time and passes it here
# in the provisioner environment; `vagrant/verify.sh` prints this, so "the VM
# runs stale code" is visible rather than guessed.
#
# Written outside ~/icedtea-wm on purpose: that tree is an rsync mirror with
# `--delete`, and a guest-only file inside it is removed by the next sync.
sudo mkdir -p /etc/icedtea
{
  echo "rev=${ICEDTEA_BUILD_REV:-unknown}"
  echo "built=$(date -u +%FT%TZ)"
} | sudo tee /etc/icedtea/BUILD_INFO

# Re-provisioning must leave a login prompt, not a stale session: restart wdm
# so the greeter is what the console shows. It is safe to restart while a
# session is live (wdm has already handed the display over); wdm picks the
# console back up when the session command exits.
sudo systemctl restart wdm.service || true
