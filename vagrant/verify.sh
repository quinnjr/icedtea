#!/usr/bin/env bash
# Prove the VM is showing a usable icedtea desktop, or fail loudly.
#
# wdm is the login path (the VM has no autologin), so this logs in by typing
# the credentials at the greeter with injected scancodes, then asserts the
# desktop by pixels and unit state. A black screen, a missing panel, or a
# missing wallpaper fails here instead of looking "fine" from a shell — the
# failure mode the design exists to remove.
#
# Hosts need: vagrant, ImageMagick (`magick`), and the provider's own tool:
# VBoxManage (VirtualBox) or virsh (libvirt). Usage:
#   vagrant/verify.sh            # resume/boot, log in, wait, assert
# The provider is the one the machine was brought up with (Vagrant's own
# record under .vagrant/); VAGRANT_DEFAULT_PROVIDER overrides it.
set -euo pipefail

cd "$(dirname "$0")/.."
OUT="${VERIFY_OUT:-/tmp/icedtea-verify}"
mkdir -p "$OUT"

# Typed at the greeter. Override for a non-default box.
GREETER_USER="${GREETER_USER:-vagrant}"
GREETER_PASS="${GREETER_PASS:-vagrant}"

fail() { echo "FAIL: $*" >&2; exit 1; }

command -v magick >/dev/null || fail "ImageMagick (magick) not found"

# --- the provider: the VM's state, its console screenshot, its keyboard ---
provider="${VAGRANT_DEFAULT_PROVIDER:-}"
if [ -z "$provider" ]; then
  for candidate in virtualbox libvirt; do
    if [ -s ".vagrant/machines/default/$candidate/id" ]; then
      provider="$candidate"
      break
    fi
  done
fi
case "$provider" in
  virtualbox)
    command -v VBoxManage >/dev/null || fail "VBoxManage not found"
    VM="icedtea-wm"
    # running | saved | anything else (not up)
    vm_state() {
      VBoxManage showvminfo "$VM" --machinereadable | sed -n 's/^VMState="\(.*\)"$/\1/p'
    }
    vm_resume() { VBoxManage startvm "$VM" --type headless >/dev/null; }
    screenshot() { VBoxManage controlvm "$VM" screenshotpng "$1" >/dev/null; }
    # Raw PS/2 set 1 codes, makes and breaks, in order.
    send_codes() { VBoxManage controlvm "$VM" keyboardputscancode "$@" >/dev/null; }
    # VBoxManage has no way to move the pointer from outside the VM.
    can_click=false
    ;;
  libvirt)
    command -v virsh >/dev/null || fail "virsh not found"
    VM="icedtea-wm-default"
    LIBVIRT_URI="${LIBVIRT_DEFAULT_URI:-qemu:///system}"
    vm() { virsh --connect "$LIBVIRT_URI" "$@"; }
    vm_state() {
      case "$(vm domstate "$VM" 2>/dev/null | head -1)" in
        running) echo running ;;
        paused|"shut off") echo saved ;;
        *) echo "not created" ;;
      esac
    }
    vm_resume() {
      if [ "$(vm domstate "$VM" | head -1)" = paused ]; then
        vm resume "$VM" >/dev/null
      else
        vm start "$VM" >/dev/null
        sleep 30 # boot to the greeter
      fi
    }
    # QEMU writes PNG or PPM, by version; a name with no extension lets
    # ImageMagick read whichever it is from the bytes.
    screenshot() {
      local raw
      raw=$(mktemp)
      vm screenshot "$VM" "$raw" >/dev/null
      magick "$raw" "$1"
      rm -f "$raw"
    }
    # The same PS/2 set 1 stream as VirtualBox's: libvirt's `xt` codeset is
    # set 1, but send-key presses its keys together and releases them, so a
    # make code opens a chord that its break code (or the end) closes.
    send_codes() {
      local chord=() c
      for c in "$@"; do
        if (( 0x$c & 0x80 )); then
          if [ "${#chord[@]}" -gt 0 ]; then
            vm send-key "$VM" --codeset xt "${chord[@]}" >/dev/null
            chord=()
          fi
        else
          chord+=("0x$c")
        fi
      done
      if [ "${#chord[@]}" -gt 0 ]; then
        vm send-key "$VM" --codeset xt "${chord[@]}" >/dev/null
      fi
    }
    # QEMU's own input, straight to the VM's tablet: libvirt has none for the
    # pointer. The answer to a command is an error or `{"return":{}}`.
    can_click=true
    send_input() { # $1 = the events, as JSON
      local reply
      reply=$(vm qemu-monitor-command "$VM" \
        "{\"execute\":\"input-send-event\",\"arguments\":{\"events\":[$1]}}") \
        && [[ "$reply" != *'"error"'* ]] || fail "QEMU took no input: $reply"
    }
    point_at() { # $1 $2 = the place on the screen, $3 $4 = the screen's size
      # The tablet's axes run to 32767 whatever the screen's size.
      local x=$(( $1 * 32767 / $3 )) y=$(( $2 * 32767 / $4 ))
      send_input "{\"type\":\"abs\",\"data\":{\"axis\":\"x\",\"value\":$x}},{\"type\":\"abs\",\"data\":{\"axis\":\"y\",\"value\":$y}}"
    }
    click() { # as point_at, then the button: ${5:-left}
      local down
      point_at "$@"
      sleep 0.2
      for down in true false; do
        send_input "{\"type\":\"btn\",\"data\":{\"button\":\"${5:-left}\",\"down\":$down}}"
        sleep 0.1
      done
    }
    ;;
  *) fail "no provisioned machine found (vagrant up first), or set VAGRANT_DEFAULT_PROVIDER" ;;
esac

# `systemctl --user` over ssh needs the user manager's runtime dir and bus;
# a bare `vagrant ssh -c` has neither, so route every user-manager call here.
ssh_user() {
  vagrant ssh -c "XDG_RUNTIME_DIR=/run/user/\$(id -u) DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/\$(id -u)/bus $*"
}

# --- console keyboard injection (PS/2 set 1 scancodes) -------------------
declare -A SC=(
  [a]=1e [b]=30 [c]=2e [d]=20 [e]=12 [f]=21 [g]=22 [h]=23 [i]=17 [j]=24
  [k]=25 [l]=26 [m]=32 [n]=31 [o]=18 [p]=19 [q]=10 [r]=13 [s]=1f [t]=14
  [u]=16 [v]=2f [w]=11 [x]=2d [y]=15 [z]=2c
  [0]=0b [1]=02 [2]=03 [3]=04 [4]=05 [5]=06 [6]=07 [7]=08 [8]=09 [9]=0a
  [-]=0c [.]=34
)
# Keys that require Shift on a US layout: the base make code to send under a
# held Shift. Without this the table cannot type `@`, `_`, or any uppercase
# letter -- it would either send the wrong glyph or fail.
declare -A SC_SHIFT=(
  [A]=1e [B]=30 [C]=2e [D]=20 [E]=12 [F]=21 [G]=22 [H]=23 [I]=17 [J]=24
  [K]=25 [L]=26 [M]=32 [N]=31 [O]=18 [P]=19 [Q]=10 [R]=13 [S]=1f [T]=14
  [U]=16 [V]=2f [W]=11 [X]=2d [Y]=15 [Z]=2c
  [_]=0c [@]=03 [!]=02 [#]=04 [$]=05 [%]=06 [^]=07 [&]=08 [*]=09 [(]=0a [)]=0b
  [+]=0d [{]=1a [}]=1b [|]=2b [:]=27 [\"]=28 [<]=33 [>]=34 [?]=35 [~]=29
)
SHIFT_MAKE=2a
SHIFT_BREAK=aa
type_scancode() {  # each arg: a hex make code
  local codes=() c
  for c in "$@"; do codes+=("$c" "$(printf '%02x' $(( 0x$c | 0x80 )))"); done
  send_codes "${codes[@]}"
}
type_text() {  # $1 = printable ASCII
  local s="$1" i ch
  for (( i=0; i<${#s}; i++ )); do
    ch="${s:i:1}"
    if [ -n "${SC[$ch]:-}" ]; then
      type_scancode "${SC[$ch]}"
    elif [ -n "${SC_SHIFT[$ch]:-}" ]; then
      # Hold Shift across the key: make shift, make+break key, break shift.
      send_codes "$SHIFT_MAKE" "${SC_SHIFT[$ch]}" \
        "$(printf '%02x' $(( 0x${SC_SHIFT[$ch]} | 0x80 )))" "$SHIFT_BREAK"
    else
      fail "no scancode for '$ch'"
    fi
    sleep 0.05
  done
}

# 1. Boot if needed.
state=$(vm_state)
case "$state" in
  running) ;;
  saved) vm_resume ;;
  *) fail "VM '$VM' is $state; provision it first (vagrant up)" ;;
esac

echo "== BUILD_INFO =="
build_info=$(vagrant ssh -c 'cat /etc/icedtea/BUILD_INFO' | tr -d '\r') || fail "cannot read BUILD_INFO"
printf '%s\n' "$build_info"
rev=$(printf '%s\n' "$build_info" | sed -n 's/^rev=//p')
[ -n "$rev" ] && [ "$rev" != "unknown" ] \
  || fail "BUILD_INFO carries no revision — the VM cannot say what it runs"

# 2. Log in at the wdm greeter (there is no autologin). Skip if a session is
# already up from a previous login.
session_active() {
  [ "$(ssh_user systemctl --user is-active icedtea-session.target 2>/dev/null | tr -d '\r')" = "active" ]
}
if ! session_active; then
  echo "== logging in at the wdm greeter as $GREETER_USER =="
  screenshot "$OUT/greeter.png"
  # The webkit greeter preselects the last user (its User dropdown already
  # reads `vagrant`) and focuses the password field, so there is no username
  # to type: type the password and submit. A greeter that focused the user
  # field instead would need `type_text "$GREETER_USER"; type_scancode 0f`
  # first — verified against $OUT/greeter.png, not assumed.
  type_text "$GREETER_PASS"
  type_scancode 1c   # Enter
  # The registry's first sync to a busy disk alone can take several seconds,
  # and the session starts after it.
  i=0
  until sleep 1; session_active; do
    i=$((i + 1)); [ "$i" -lt 45 ] || {
      screenshot "$OUT/greeter-after.png"
      fail "login did not start the session — inspect $OUT/greeter.png and $OUT/greeter-after.png"
    }
  done
fi

# 3. The session is actually up. Poll, because systemd start is async.
active() { ssh_user "systemctl --user is-active $1" 2>/dev/null | tr -d '\r'; }
i=0
until [ "$(active icedtea-session.target)" = "active" ] \
   && [ "$(active icedtea-shell.service)" = "active" ] \
   && [ "$(active icedtea-compositor.service)" = "active" ]; do
  i=$((i + 1)); [ "$i" -lt 60 ] || {
    ssh_user 'systemctl --user list-units "icedtea-*" --no-pager; journalctl --user -u icedtea-compositor -n 20 --no-pager' || true
    fail "session units did not become active within 60s"
  }
  sleep 1
done
# The desktop comes up without the registry too, on default settings and
# forgetting every change, so nothing below would notice.
# Its unit is active before it serves anything.
i=0
until ssh_user 'busctl --user status org.icedtea.Registry >/dev/null 2>&1'; do
  i=$((i + 1)); [ "$i" -lt 30 ] || break
  sleep 1
done
[ "$i" -lt 30 ] || {
  ssh_user 'journalctl --user -u icedtea-registryd -n 20 --no-pager' || true
  fail "the registry daemon is not running: settings and pins are not kept"
}

# Settings and Files are programs of their own: the session starts without them,
# and what starts one only fails once it is clicked.
for name in Settings Files; do
  program=icedtea-$(tr '[:upper:]' '[:lower:]' <<<"$name")
  ssh_user "command -v $program >/dev/null \
    && test -f /usr/local/share/applications/org.icedtea.$name.desktop \
    && test -f /usr/local/share/icons/hicolor/scalable/apps/org.icedtea.$name.svg" \
    || fail "$program, its desktop file or its icon is not installed"
done

# Notices about settings that are on no page of it say which `registry` command to run.
ssh_user 'registry get-stored /org/icedtea/power/locker_command >/dev/null' \
  || fail "the registry command is not installed, or does not work"

# The lock screen could unlock: it is there, and so is its service of PAM.
ssh_user 'icedtea-locker --check' \
  || fail "the lock screen does not say that it could check a password: this session may not be unlocked again"

# What other programs hear of light and dark: the real portal answers with what our shell says,
# which it only finds by XDG_CURRENT_DESKTOP and the files of session/launch/portal.
mode=$(ssh_user 'registry get /org/icedtea/appearance/color_scheme' | tr -d '\r')
case "$mode" in *light*) wanted='v u 2' ;; *) wanted='v u 1' ;; esac
said=$(ssh_user 'busctl --user call org.freedesktop.portal.Desktop \
  /org/freedesktop/portal/desktop org.freedesktop.portal.Settings \
  ReadOne ss org.freedesktop.appearance color-scheme' | tr -d '\r')
[ "$said" = "$wanted" ] || fail "the portal says '$said' for the mode $mode, not '$wanted'"

# 4. Capture and assert the desktop is there.
screenshot "$OUT/desktop.png"
mean() { magick "$1" -colorspace Gray -format '%[fx:mean]' info:; }

desktop_mean=$(mean "$OUT/desktop.png")
awk "BEGIN { exit !($desktop_mean > 0.005) }" || fail "screen is (near) black (mean $desktop_mean)"

# The panel is a dark full-width band on the configured edge
# (`Appearance.bar_position`; this VM has no config, so the default is
# bottom). A fixed top strip would just read the wallpaper, so the bar edge
# is whichever of the two edge strips is darker.
w=$(magick identify -format '%w' "$OUT/desktop.png")
h=$(magick identify -format '%h' "$OUT/desktop.png")
top_strip=$(magick "$OUT/desktop.png" -crop "x4+0+0" +repage -format '%[fx:mean]' info:)
bottom_strip=$(magick "$OUT/desktop.png" -crop "x4+0+$((h - 4))" +repage -format '%[fx:mean]' info:)
bar_mean=$(awk "BEGIN { print ($top_strip < $bottom_strip) ? $top_strip : $bottom_strip }")
# The panel's own height (`shell/src/panel.rs`'s `BAR_HEIGHT`); a taller strip
# than the bar would sample wallpaper below it, a shorter one might miss the
# glyphs. Checked against the shipped 28px bar, and the one place this script
# and the toolkit have to agree on a number.
BAR_HEIGHT=28
# The strip starts at whichever edge was darker above -- the same edge the
# `bar_mean` assertion used -- so a top-positioned bar's glyphs are sampled
# from the top, not from the wallpaper at the bottom.
if awk "BEGIN { exit !($top_strip < $bottom_strip) }"; then
  bar_y=0
else
  bar_y=$(( h - BAR_HEIGHT ))
fi
# The bar is near-black; a missing bar leaves the wallpaper there (~0.15).
awk "BEGIN { exit !($bar_mean < 0.13) }" || fail "no dark panel band at either edge (top $top_strip bottom $bottom_strip)"

# The wallpaper must differ from the flat default background (the flat navy
# reads ~0.119 in grey; a wallpaper shifts it). Assert the centre region is
# not the flat colour.
centre=$(magick "$OUT/desktop.png" -crop 400x300+440+300 +repage -format '%[fx:standard_deviation]' info:)
awk "BEGIN { exit !($centre > 0.01) }" || fail "desktop is a flat colour — no wallpaper (sd $centre), bar mean $bar_mean"

# The panel's right group (clock + clip) must actually ink glyphs: a bar with
# no text is the "panel present but unreadable" failure. Only labels paint
# bright pixels (the button backgrounds read ~0.22 grey, the bar ~0.10).
right_ink=$(magick "$OUT/desktop.png" -crop "300x$BAR_HEIGHT+$((w - 300))+$bar_y" +repage -colorspace Gray -threshold 50% -format '%[fx:mean]' info:)
awk "BEGIN { exit !($right_ink > 0.005) }" || fail "panel's right group has no glyphs (clock/clip labels missing; bright fraction $right_ink)"

echo "desktop mean=$desktop_mean bar mean=$bar_mean bar y=$bar_y centre sd=$centre right ink=$right_ink"

# 5. The Start button opens the Start menu.
if $can_click; then
  # Where the menu goes, off the corner the Start button is in: its size is
  # `shell/src/launcher_view.rs`'s `LAUNCHER_SIZE`, its colours `style.css`'s
  # `#launcher` and `#launcher_rail`.
  menu_w=640 menu_h=600 menu_colour='#1a1a1a' rail_w=48 rail_colour='#111111'
  if [ "$bar_y" -eq 0 ]; then menu_y=$BAR_HEIGHT; else menu_y=$(( bar_y - menu_h )); fi
  # How much of a part of a screenshot is painted in one colour.
  share_of() { # $1 = file, $2 = geometry, $3 = colour
    magick "$1" -crop "$2" +repage -fuzz 1% -fill black +opaque "$3" \
      -fuzz 1% -fill white -opaque "$3" -colorspace Gray -threshold 5% -format '%[fx:mean]' info:
  }
  # The wallpaper is dark too, so each is asked for before the click as well.
  menu_shows() { # $1 = file
    local panel rail
    panel=$(share_of "$1" "$(( menu_w - rail_w ))x$menu_h+$rail_w+$menu_y" "$menu_colour")
    rail=$(share_of "$1" "${rail_w}x$menu_h+0+$menu_y" "$rail_colour")
    echo "Start menu: panel share=$panel rail share=$rail"
    awk "BEGIN { exit !($panel > 0.25 && $rail > 0.5) }"
  }
  menu_shows "$OUT/desktop.png" && fail "the Start menu is open before it was asked for"
  start_x=16 start_y=$(( bar_y + BAR_HEIGHT / 2 ))
  click "$start_x" "$start_y" "$w" "$h"
  i=0
  until sleep 1; screenshot "$OUT/start-menu.png"; menu_shows "$OUT/start-menu.png"; do
    i=$((i + 1)); [ "$i" -lt 10 ] || fail "no Start menu after clicking Start — inspect $OUT/start-menu.png"
  done
  # And the button closes it, which leaves the desktop as it was.
  click "$start_x" "$start_y" "$w" "$h"
  point_at $(( w / 2 )) $(( h / 4 )) "$w" "$h"
  i=0
  until sleep 1; screenshot "$OUT/desktop.png"; ! menu_shows "$OUT/desktop.png"; do
    i=$((i + 1)); [ "$i" -lt 10 ] || fail "the Start menu does not close"
  done
else
  echo "SKIP: the Start menu; $provider cannot click from outside the VM"
fi

# 6. An app window opens and changes the frame. `setsid` + `</dev/null` +
#    redirected output keep the detached terminal from holding the ssh
#    channel open; `timeout` keeps a wedged client from hanging the gate.
wl=$(ssh_user '/usr/local/bin/icedtea-wait wayland' 2>/dev/null | tr -d '\r')
[ -n "$wl" ] || fail "no Wayland socket to launch a client against"
timeout 30 vagrant ssh -c "export XDG_RUNTIME_DIR=/run/user/\$(id -u) WAYLAND_DISPLAY='$wl'; setsid foot </dev/null >/tmp/foot.log 2>&1 & sleep 3; pgrep -x foot >/dev/null" \
  || { vagrant ssh -c 'cat /tmp/foot.log' 2>/dev/null || true; fail "foot did not start"; }
screenshot "$OUT/desktop-foot.png"
delta=$(magick compare -metric AE "$OUT/desktop.png" "$OUT/desktop-foot.png" null: 2>&1 || true)
awk "BEGIN { exit !($delta > 10000) }" || fail "no window appeared after launching foot (delta $delta px)"

echo "PASS: icedtea desktop verified (rev ${rev:-unknown}). Screenshots in $OUT"
