//! From the keys of the keyboard to what they type.

use std::ffi::OsStr;
use std::time::Duration;

use xkbcommon::xkb::{self, FeedResult, Keysym, Status, compose};
use zeroize::Zeroizing;

use crate::flow::Key;

/// What wl_keyboard's codes are less than those of a keymap.
const OFFSET: u32 = 8;

pub struct Keys {
    context: xkb::Context,
    state: Option<xkb::State>,
    compose: Option<compose::State>,
    /// The Backspace that is held, and when it counts again.
    held: Option<(u32, Duration)>,
    /// Until it counts again for the first time, and then each time. None if it does not.
    repeat: Option<(Duration, Duration)>,
}

impl Keys {
    pub fn new() -> Self {
        Self {
            context: xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
            state: None,
            compose: None,
            held: None,
            repeat: Some((Duration::from_millis(600), Duration::from_millis(40))),
        }
    }

    /// Have dead keys and Compose work, as the user's language and their own file have them.
    pub fn load_compose(&mut self) {
        let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
        let locale = ["LC_ALL", "LC_CTYPE", "LANG"].into_iter().find_map(set);
        let locale = locale.unwrap_or_else(|| "C".into());
        self.compose = Self::compose_of(&self.context, &locale);
        if self.compose.is_none() {
            say!("no compose table: dead keys type nothing");
        }
    }

    fn compose_of(context: &xkb::Context, locale: &OsStr) -> Option<compose::State> {
        let flags = compose::COMPILE_NO_FLAGS;
        let table = compose::Table::new_from_locale(context, locale, flags).ok()?;
        Some(compose::State::new(&table, compose::STATE_NO_FLAGS))
    }

    /// One that cannot be read leaves the one before.
    pub fn set_keymap(&mut self, text: String) {
        let (format, flags) = (xkb::KEYMAP_FORMAT_TEXT_V1, xkb::KEYMAP_COMPILE_NO_FLAGS);
        match xkb::Keymap::new_from_string(&self.context, text, format, flags) {
            Some(keymap) => self.state = Some(xkb::State::new(&keymap)),
            None => say!("the keymap cannot be read"),
        }
        self.held = None;
        self.reset();
    }

    pub fn set_modifiers(&mut self, depressed: u32, latched: u32, locked: u32, group: u32) {
        if let Some(state) = &mut self.state {
            state.update_mask(depressed, latched, locked, 0, 0, group);
        }
    }

    /// `rate` is in keys a second.
    pub fn set_repeat(&mut self, rate: i32, delay: i32) {
        let rate = u32::try_from(rate).ok().filter(|rate| *rate > 0);
        let delay = Duration::from_millis(u64::try_from(delay).unwrap_or(0));
        self.repeat = rate.map(|rate| (delay, Duration::from_secs(1) / rate));
        self.held = None;
    }

    /// Whether Caps Lock is on.
    pub fn is_caps_lock_on(&self) -> bool {
        let is_on = |state: &xkb::State| state.led_name_is_active(xkb::LED_NAME_CAPS);
        self.state.as_ref().is_some_and(is_on)
    }

    /// The name of the layout that is used, if there are several.
    pub fn layout(&self) -> Option<String> {
        let state = self.state.as_ref()?;
        let keymap = state.get_keymap();
        let count = keymap.num_layouts();
        let is_used =
            |layout: &u32| state.layout_index_is_active(*layout, xkb::STATE_LAYOUT_EFFECTIVE);
        let used = (0..count).find(is_used).filter(|_| count > 1)?;
        Some(keymap.layout_get_name(used).to_string())
    }

    /// What a dead key has begun is over.
    pub fn reset(&mut self) {
        if let Some(compose) = &mut self.compose {
            compose.reset();
        }
    }

    pub fn press(&mut self, code: u32, now: Duration) -> Option<Key> {
        self.held = None;
        let key = self.key(code)?;
        if key == Key::Backspace {
            self.held = self.repeat.map(|(delay, _)| (code, now + delay));
        }
        Some(key)
    }

    pub fn release(&mut self, code: u32) {
        if self.held.is_some_and(|(held, _)| held == code) {
            self.held = None;
        }
    }

    /// The keyboard has other keys now, or none.
    pub fn release_all(&mut self) {
        self.held = None;
    }

    /// When a key that is held counts again.
    pub fn due(&self) -> Option<Duration> {
        self.held.map(|(_, at)| at)
    }

    pub fn repeat(&mut self, now: Duration) -> Option<Key> {
        let (code, at) = self.held?;
        let (_, each) = self.repeat?;
        if now < at {
            return None;
        }
        self.held = Some((code, now + each));
        Some(Key::Backspace)
    }

    fn key(&mut self, code: u32) -> Option<Key> {
        let state = self.state.as_ref()?;
        let code = xkb::Keycode::new(code.checked_add(OFFSET)?);
        let sym = state.key_get_one_sym(code);
        let is_held = |name: &str| {
            let index = state.get_keymap().mod_get_index(name);
            index != xkb::MOD_INVALID
                && state.mod_index_is_active(index, xkb::STATE_MODS_EFFECTIVE)
                && !state.mod_index_is_consumed(code, index)
        };
        let is_control = is_held(xkb::MOD_NAME_CTRL);
        if is_control || is_held(xkb::MOD_NAME_ALT) || is_held(xkb::MOD_NAME_LOGO) {
            let erases = is_control && matches!(sym, Keysym::BackSpace | Keysym::u | Keysym::U);
            return Some(if erases { Key::EraseAll } else { Key::Other });
        }
        if let Some(compose) = &mut self.compose
            && compose.feed(sym) == FeedResult::Accepted
        {
            match compose.status() {
                Status::Nothing => {}
                Status::Composing => return Some(Key::Other),
                Status::Cancelled => {
                    compose.reset();
                    return Some(Key::Other);
                }
                Status::Composed => {
                    let sym = compose.keysym();
                    let text = compose.utf8().map(Zeroizing::new);
                    compose.reset();
                    let one = sym.and_then(character).map(Key::Character);
                    return Some(one.or(text.map(Key::Text)).unwrap_or(Key::Other));
                }
            }
        }
        Some(match sym {
            Keysym::Return | Keysym::KP_Enter | Keysym::ISO_Enter => Key::Enter,
            Keysym::Escape => Key::Escape,
            Keysym::BackSpace => Key::Backspace,
            sym if self.compose.is_none() && begins_a_sequence(sym) => Key::Unknown,
            sym => character(sym).map_or(Key::Other, Key::Character),
        })
    }
}

/// Whether what this one types depends on the next, by the compose table.
fn begins_a_sequence(sym: Keysym) -> bool {
    let dead = Keysym::dead_grave.raw()..=Keysym::dead_longsolidusoverlay.raw();
    sym == Keysym::Multi_key || dead.contains(&sym.raw())
}

/// What this one types, if that can be in a password.
fn character(sym: Keysym) -> Option<char> {
    char::from_u32(xkb::keysym_to_utf32(sym)).filter(|typed| !typed.is_control())
}

#[cfg(test)]
pub mod tests {
    use super::*;

    const SHIFT: u32 = 1;
    const CAPS: u32 = 2;
    const CTRL: u32 = 4;
    const ALT: u32 = 8;
    const LOGO: u32 = 64;
    const LEVEL_THREE: u32 = 128;

    // Codes of `linux/input-event-codes.h`.
    const ESC: u32 = 1;
    const ONE: u32 = 2;
    const EQUAL: u32 = 13;
    pub const BACKSPACE: u32 = 14;
    const TAB: u32 = 15;
    pub const Q: u32 = 16;
    const E: u32 = 18;
    const Y: u32 = 21;
    const U: u32 = 22;
    pub const ENTER: u32 = 28;
    const SEMICOLON: u32 = 39;
    const APOSTROPHE: u32 = 40;
    const SPACE: u32 = 57;
    const CAPS_KEY: u32 = 58;
    const KP_1: u32 = 79;
    const KP_ENTER: u32 = 96;
    const NUM: u32 = 16;

    pub fn keys(layout: &str, options: &str) -> Keys {
        let mut keys = Keys::new();
        let keymap = xkb::Keymap::new_from_names(
            &keys.context,
            "",
            "",
            layout,
            "",
            Some(options.to_string()),
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        );
        let keymap = keymap.expect("a keymap");
        keys.set_keymap(keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1));
        keys.compose = Keys::compose_of(&keys.context, OsStr::new("en_US.UTF-8"));
        assert!(keys.compose.is_some(), "the compose tables of libx11");
        keys
    }

    fn typed(keys: &mut Keys, pressed: &[(u32, u32)], group: u32) -> String {
        let mut text = String::new();
        for (modifiers, code) in pressed {
            let locked = modifiers & (CAPS | NUM);
            keys.set_modifiers(modifiers & !locked, 0, locked, group);
            text.push_str(&match keys.press(*code, Duration::ZERO) {
                Some(Key::Character(typed)) => typed.to_string(),
                Some(Key::Text(typed)) => typed.to_string(),
                Some(Key::Enter) => "<enter>".to_string(),
                Some(Key::Escape) => "<escape>".to_string(),
                Some(Key::Backspace) => "<back>".to_string(),
                Some(Key::EraseAll) => "<all>".to_string(),
                Some(Key::Other) => "<>".to_string(),
                Some(Key::Unknown) => "<?>".to_string(),
                None => "<none>".to_string(),
            });
        }
        text
    }

    #[test]
    fn keys_type_what_the_keymap_says() {
        for (layout, options, group, pressed, expected) in [
            ("us", "", 0, &[(0, Q), (SHIFT, Q), (0, SPACE)][..], "qQ "),
            (
                "us",
                "",
                0,
                &[(CAPS, Q), (CAPS | SHIFT, Q), (CAPS, ONE)],
                "Qq1",
            ),
            (
                "us",
                "",
                0,
                &[(NUM, KP_1), (0, KP_ENTER), (0, ENTER)],
                "1<enter><enter>",
            ),
            (
                "us",
                "",
                0,
                &[(0, ESC), (0, BACKSPACE), (SHIFT, BACKSPACE)],
                "<escape><back><back>",
            ),
            (
                "us",
                "",
                0,
                &[(CTRL, BACKSPACE), (CTRL, U), (CTRL | SHIFT, U)],
                "<all><all><all>",
            ),
            (
                "us",
                "",
                0,
                &[(CTRL, Q), (ALT, Q), (LOGO, Q), (0, TAB)],
                "<><><><>",
            ),
            (
                "us",
                "",
                0,
                &[(ALT, BACKSPACE), (CTRL, ENTER), (0, 999)],
                "<><><>",
            ),
            (
                "de",
                "",
                0,
                &[(0, Y), (0, SEMICOLON), (LEVEL_THREE, Q)],
                "zö@",
            ),
            ("de", "", 0, &[(LEVEL_THREE, E)], "€"),
            // A dead key, twice, and before one that it does not go with.
            ("de", "", 0, &[(0, EQUAL), (0, E)], "<>é"),
            ("de", "", 0, &[(0, EQUAL), (0, EQUAL)], "<>´"),
            ("de", "", 0, &[(0, EQUAL), (0, Q), (0, Q)], "<><>q"),
            (
                "us",
                "compose:caps",
                0,
                &[(0, CAPS_KEY), (0, APOSTROPHE), (0, E)],
                "<><>é",
            ),
            ("us,de", "", 0, &[(0, Y)], "y"),
            ("us,de", "", 1, &[(0, Y)], "z"),
        ] {
            let mut keys = keys(layout, options);
            assert_eq!(
                typed(&mut keys, pressed, group),
                expected,
                "{layout} {pressed:?}"
            );
        }
    }

    #[test]
    fn what_a_dead_key_began_goes_with_what_was_typed() {
        let mut keys = keys("de", "");
        assert_eq!(typed(&mut keys, &[(0, EQUAL)], 0), "<>");
        keys.reset();
        assert_eq!(typed(&mut keys, &[(0, E)], 0), "e");
    }

    /// The table is read once the session is locked, and may not be there at all.
    #[test]
    fn a_dead_key_without_a_table_is_known_as_one() {
        for (layout, options, code) in [("de", "", EQUAL), ("us", "compose:caps", CAPS_KEY)] {
            let mut keys = keys(layout, options);
            keys.compose = None;
            assert_eq!(typed(&mut keys, &[(0, code), (0, E)], 0), "<?>e");
        }
        let mut keys = keys("us", "");
        keys.compose = None;
        assert_eq!(
            typed(&mut keys, &[(0, E), (0, TAB), (0, ESC)], 0),
            "e<><escape>"
        );
    }

    #[test]
    fn a_keymap_may_change_and_a_bad_one_is_none() {
        let mut keys = keys("us", "");
        keys.set_keymap("rubbish".to_string());
        assert_eq!(typed(&mut keys, &[(0, Y)], 0), "y");
        let german = self::keys("de", "").state.expect("a state").get_keymap();
        keys.set_keymap(german.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1));
        assert_eq!(typed(&mut keys, &[(0, Y)], 0), "z");
        assert!(
            Keys::new().press(Y, Duration::ZERO).is_none(),
            "without any"
        );
    }

    #[test]
    fn the_layout_is_named_if_there_are_several() {
        assert_eq!(keys("de", "").layout(), None);
        let mut keys = keys("us,de", "");
        assert_eq!(keys.layout().as_deref(), Some("English (US)"));
        keys.set_modifiers(0, 0, 0, 1);
        assert_eq!(keys.layout().as_deref(), Some("German"));
    }

    #[test]
    fn caps_lock_is_seen() {
        let mut keys = keys("us", "");
        assert!(!keys.is_caps_lock_on());
        keys.set_modifiers(0, 0, CAPS, 0);
        assert!(keys.is_caps_lock_on());
    }

    /// A letter that a cat sits on comes once.
    #[test]
    fn only_backspace_repeats() {
        let mut keys = keys("us", "");
        let at = Duration::from_millis;
        keys.set_repeat(10, 500);
        keys.press(Q, at(0));
        assert_eq!(keys.due(), None);
        keys.press(BACKSPACE, at(0));
        assert_eq!(keys.due(), Some(at(500)));
        assert!(keys.repeat(at(499)).is_none());
        assert!(keys.repeat(at(500)) == Some(Key::Backspace));
        assert_eq!(keys.due(), Some(at(600)));
        keys.release(Q);
        assert_eq!(keys.due(), Some(at(600)));
        keys.release(BACKSPACE);
        assert_eq!(keys.due(), None);
        keys.press(BACKSPACE, at(0));
        keys.press(Q, at(1));
        assert_eq!(keys.due(), None, "another key ends it");
        keys.set_repeat(0, 500);
        keys.press(BACKSPACE, at(0));
        assert_eq!(keys.due(), None, "the user wants none");
    }
}
