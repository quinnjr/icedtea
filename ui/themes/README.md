# Vendored theme files

## `adwaita-light.css`

Verbatim extract of GTK 4's default light theme:

    gresource extract /usr/lib/libgtk-4.so.1 \
        /org/gtk/libgtk/theme/Default/Default-light.css

Extracted 2026-08-25 from GTK 4 as packaged on Arch Linux (1,941 lines,
37 `@define-color` declarations).

## `adwaita-dark.css`

Verbatim extract of GTK 4's default dark theme:

    gresource extract /usr/lib/libgtk-4.so.1 \
        /org/gtk/libgtk/theme/Default/Default-dark.css

Extracted 2026-08-26 from GTK 4.22.4 as packaged on Arch Linux (1,929 lines,
37 `@define-color` declarations).

## `adwaita-hc.css`

Verbatim extract of GTK 4's default high-contrast theme:

    gresource extract /usr/lib/libgtk-4.so.1 \
        /org/gtk/libgtk/theme/Default/Default-hc.css

Extracted 2026-08-26 from GTK 4.22.4 as packaged on Arch Linux (1,944 lines,
37 `@define-color` declarations).

## `controls.css`

Not from GTK: the flat look of our own programs, a layer over the dark or the
light sheet. Its colours are the tokens of `registry-schema/theme`.

## Why the others are vendored

All three are built into `icedtea-ui`, and so into every program that draws with
it. They are what it draws with when `$GTK_THEME` names no theme that is
installed: high contrast, dark or light, as that variable asks
(`bundled_sheet_for` in `src/app.rs`). A theme that is found comes from
`gtk-4.0/gtk.css` in its own directory instead, and the user's
`$XDG_CONFIG_HOME/gtk-4.0/gtk.css` is layered over either.

They also keep the tests hermetic: `tests/adwaita_coverage.rs` walks every
declaration of all three through the property registry, and has to do that with a
fixed, known theme, not with whichever GTK is installed.

## License

`controls.css` is licensed like the rest of icedtea.

GTK is licensed under the GNU Lesser General Public License, version 2.1 or
later. The three `adwaita-*.css` files are part of GTK and are redistributed here under the
LGPL-2.1-or-later, unmodified. The licence text is in [COPYING](COPYING); see also
<https://gitlab.gnome.org/GNOME/gtk/-/blob/main/COPYING>.
