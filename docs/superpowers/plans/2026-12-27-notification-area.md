# Notification area — Implementation plan

Spec: `docs/superpowers/specs/2026-12-27-notification-area-design.md`. One commit per task, or
more. Each has its tests, and each test is checked with a mutation. The whole gate is run at the
end of each part.

## Part 1 — placing

1. `ui`: a press that is held goes over surfaces, and a drag has targets on all of them. Offscreen
   and in a real compositor, at scales 1, 1.25 and 1.5.
2. `ui`: a drag is not offered to the compositor by itself. The test drags a tile of the start
   menu in the installed shell.
3. `registry-schema`: `tray`, two lists of names.
4. `shell/src/tray.rs`: places, what is shown, moves. No surface.
5. `shell/src/tray_store.rs`: read, follow, write. A write that fails is tried again.
6. `shell`: own icons, the arrow and its pop-up, drag and right click. The device states are
   followed only as far as whether an icon is shown.
7. The shortcut `Super+B`: action, event, and the keys that are held, for the start menu and this
   alike. Then the surface that it opens, supervised as the start menu is.
8. Pictures, light and dark.

## Part 2 — what the icons are for

1. The client of `org.icedtea.System` in the shell; icons, tooltips and names by the state.
2. Sound, with the wheel (`EventKind::Wheel` for a button) and the middle button.
3. Network.
4. Battery and brightness.
5. Bluetooth.

## Part 3 — other programs

1. The watcher and host, with its limits.
2. Pictures and names.
3. Menus.
