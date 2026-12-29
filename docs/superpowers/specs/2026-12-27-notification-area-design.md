# Notification area — Design

**Date:** 2026-12-27
**Status:** design A of the mock-up, chosen by Joseph. Placing first, then a pop-up per icon.
**Builds on:** `org.icedtea.System` (`contract/src/system.rs`), the bar and its popups (`shell/src/panel.rs`).

## Goal

The bar has an icon each for the network, the sound and the battery. Bluetooth and all others
are behind an up-arrow. Where an icon is and in which order is the user's: any of them can be
dragged between the bar and the arrow. Each has a pop-up for what it stands for.

## Icons and places

- The own icons are `network`, `sound`, `battery` and `bluetooth`. One of another program is
  `app:` and its id. An icon is its name everywhere: in the settings, a drag and a message.
- Settings: `/org/icedtea/tray/bar` and `/org/icedtea/tray/behind`, two lists of names, from the
  start of the bar's tray to its end. They are written together, in one batch.
- What is read is brought in order first, and written only when the user moves something: a name
  counts once (the bar's list first), more than 64 names or one of more than 128 bytes are
  dropped, an own icon that is in neither list goes to its usual list, and any other one that
  nobody has placed is behind the arrow, at the end.
- An icon with nothing behind it (no battery, no adapter, no such program running) is not shown.
  Its name stays where it is. To drop one *before* another is by name, so what is hidden in
  between keeps its neighbours.
- The arrow is there if an icon that is shown is behind it, and while one is dragged.

## Moving

| | |
|---|---|
| Drag to an icon | before it, or after it on its further half |
| Drag to the arrow, or into its pop-up | behind the arrow, at the end if on none |
| Drag to the rest of the bar's tray | in the bar, at the end |
| Right click on one in the bar | a menu: "Put behind the arrow" |
| Right click on one behind the arrow | it is chosen, and "Keep in the bar" is below the icons |
| Drop elsewhere, `Escape` | nothing changes |

The pop-up of the arrow stays open for a drag to the bar, and for one from the bar if it was
open. The arrow does not open by itself while something is held over it: dropping on it does.

**Keyboard.** `Super+B` opens a surface of its own above the end of the bar, with all icons in two
rows, "In the bar" and "Behind the arrow". The first has the focus. Arrow keys go between icons,
`Enter` opens one, `Ctrl` and an arrow key moves it (left and right in its row, up and down to
the other row), and the Menu key does what the right click does. `Escape` or the shortcut again
closes it.

It gets the keyboard the way the start menu does: a layer surface with exclusive keyboard on a
thread of its own, for which the compositor holds what is typed until it is there
(`compositor/src/start_menu.rs`). So all that is settled for that holds here too: the screen
lock, a shell that dies, one that is late, the shortcut pressed twice, and the window that had
the keyboard. The bar itself never has it, and the toolkit needs no new command. The popups of
the bar have no shortcut to copy: their keyboard comes with the click that opens them.

## Pop-ups

Only one is open, and what it shows exists only while it is. All are 348 px wide, with the
title, a switch where there is one, and the rows of the mock-up.

| | |
|---|---|
| Network | the switch for Wi-Fi, networks by strength, the password below the one chosen, connect and disconnect, forget, one that hides its name, the wired state |
| Sound | output, volume, mute, each program, microphone |
| Battery | charge, time, power profile if there is one, brightness, batteries of devices |
| Bluetooth | the switch, devices, connect and disconnect, remove, the question when pairing |

- A wheel step on the sound icon is 5 %, the middle button mutes. The wheel does not go above
  100 %, and does not lower what is above.
- An icon tells the state in its picture, tooltip and accessible name: "Network: Home",
  "Sound: 45 %", "Sound: muted", "Battery: 82 %, charging", "No network".
- A search for networks or devices is started when the pop-up opens. That for devices is stopped
  when it closes.
- While something is under way its row says so and cannot be pressed again. An error is a
  sentence in its place until the next try: "The password is wrong.", not the name of an error.
- What was chosen while the last choice is under way (another output, another profile) is done
  next, the newest alone.
- Nothing to show has a sentence too: "Wi-Fi is off.", "Networking is off.", "No networks found.".
  If the service is not there, so are none of its icons. One that does not say how things are
  within 5 seconds takes its icon with it, until it does.
- The right button, or the Menu key, on a saved network has "Forget" below it, and on a paired
  device "Remove". One that is in use is asked about first, in its place, and "Keep" has the
  keyboard then, and is where the first button was, so that a double click forgets nothing. A click on a network that is connected has "Disconnect" alone.
- "Other network…" is the last row, for one that hides its name: that, and a password if it has one.
- A saved network whose password is wrong asks for another one. What is saved is replaced once
  the new one has worked.
- A password is in the field, in a type of its own that is wiped and never printed
  (`system_client::Secret`), and in the call. Neither the view nor a log or an error has it. The
  field is empty after each try and when the pop-up closes. It has no undo, what it leaves behind
  in memory is wiped, and what is hidden in it can't be copied or cut.
- What the user sets (a volume, a switch) is shown at once, and stays until the daemon has done
  it: a slider does not jump back to where it was on the way. Only the newest value of each is
  sent, and what failed goes back to what is.
- Pairing ends with its pop-up, and a question that comes when there is none is answered with no.
  While the surface for the keyboard is there, or on its way, a question is for that. An answer is
  for the question that was on screen when it was given.
- A device that asks and is not in the list, or shares its name with another one, is named with its
  address.
- Brightness and power profiles are in the pop-up of the battery. A computer without a battery
  has no icon for them here.

## How it works

- `shell/src/tray.rs` has places and moves, without a surface; `tray_store.rs` reads, follows and
  writes the settings, on a thread that sleeps until there is news; `tray_view.rs` has the icons
  and the arrow's pop-up. The services are followed as in the contract: subscribe, read once,
  follow. No timers.
- A drag from the pop-up to the bar goes over two surfaces, which the toolkit could not do. A
  press is now for the surface it was on until it is released, and a target is searched on the
  surface that the pointer is on (`ui/src/view/app/held.rs`). A press in a popup needs `wlr`
  after 0.20.44 for that: before, its release was lost once the pointer had left the popup.
- The toolkit offered each drag to the compositor too. That takes the pointer from the program
  that offers, and no program of ours takes a drop from outside. It does not do so any more by
  itself.

## Icons of other programs

A later set of commits: the shell is the watcher and host of `StatusNotifierItem`, with
`com.canonical.dbusmenu` for menus. All that comes is from strangers, so there are limits:

| | |
|---|---|
| Icons | 64 in all, 8 for one connection |
| A picture | up to 256 × 256, its length has to be right; the best size is kept, the others not |
| Texts | 256 characters, in one line, without control characters |
| A menu | 200 entries, 4 levels; read when it is opened, forgotten when it closes |
| An answer | 8 MiB for an icon and 1 MiB for a menu, or it is not looked into |
| A call | 2 seconds. An icon that does not answer is shown with what is known of it. If that is nothing it is asked again, 7 times after pauses from 1 to 64 seconds, and at its next signal |
| News | read once for all that came meanwhile, at most every 100 ms for one icon |

- Another program may be the watcher already. It stays that, and the shell waits in the bus's queue
  for its name. Nobody can take the name from the shell.
- Some programs have nothing but a menu, and don't say so: they refuse a click. Their menu opens
  then. One that does not answer at all may be doing something, so nothing opens.
- A menu in a menu is announced to its program when it is unfolded, and read again.
- An icon keeps its place by its id. Chromium, and what is made with it, numbers these anew each
  time, so there the name of the program's file is what counts.
- A click lets the program come to the front. The shell tells the compositor its process
  (`TrayActivated`, heard from the shell alone) and gives it a token of `xdg-activation`. A window of
  that process gets the keyboard if it asks with a token that names no window: once, within 5
  seconds, before the next key or press, never while locked. A program in a sandbox, or one whose
  window is of another process than its icon, only gets marked as wanting attention, as before. So
  does a window of X11, whose way to ask has no such token: it never comes to the front for a click.
  One that shows a hidden window again needs none of this: that has the keyboard as any new window.
- What is pressed after the click, but before the compositor has heard of it, does not count: the
  shell does not have the time of the click at hand. That is a few milliseconds.

Icon names are looked up in the theme; a path or a theme directory that a program names is not
read. The same rules of placing apply.

## Other than in the mock-up

| Mock-up | Here | Why |
|---|---|---|
| Bar of 44 px, icons 40 px | the bar's own height (28 px at first), icons as wide as its other buttons | the height is a setting |
| Pop-ups 8 px above the bar | right on it | the other popups of the bar are |
| "Network settings" and such | left out | there is no such page yet |
| A picture of the icon follows the pointer | the pointer is a closed hand, and a line shows where it goes | a surface for it would be one more for each motion, and says less |
| "Keep in the bar" in a menu | a button below the icons | a menu of the pop-up would be a third surface over it |
| A surface for the keyboard, with two rows | new | the bar has no keyboard |
| "Play on" is a drop-down | rows that unfold | its list would not fit into the pop-up |
