//! The keyboard behind the virtual keyboard protocol.
//!
//! Such a keyboard brings its own keymap, and the compositor doesn't work out
//! its modifiers from the keys: Shift, AltGr and the keyboard layout in use
//! have to be sent beside them. This follows them the way the compositor does
//! for a real keyboard, with libxkbcommon.

use std::collections::HashSet;

use anyhow::{Context as _, Result};
use tracing::debug;
use xkbcommon::xkb;

use super::layout::Start;

/// XKB keycodes are evdev codes offset by 8.
const EVDEV_OFFSET: u32 = 8;
const KEY_ENTER: u32 = 28;
const KEY_SPACE: u32 = 57;

/// What is held, latched and locked, and the layout in use: the arguments of
/// the protocol's `modifiers` request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub depressed: u32,
    pub latched: u32,
    pub locked: u32,
    pub group: u32,
}

pub struct Keyboard {
    state: xkb::State,
    keymap: String,
    held: HashSet<u16>,
}

// SAFETY: libxkbcommon's objects may move between threads as long as only one
// uses them at a time. The context and the keymap `state` refers to were made
// in `new` and have no other owner, so they move with it.
unsafe impl Send for Keyboard {}

impl Keyboard {
    /// A keyboard with the `seat`'s own keymap, so keys mean what they mean
    /// on this computer's keyboard. Without one (no keyboard is plugged in)
    /// it is the desktop's default, from `XKB_DEFAULT_LAYOUT` and friends.
    /// Typing starts as `start` says, as far as the keymap allows.
    pub fn new(seat: Option<String>, start: Start) -> Result<Self> {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let compile = |text: String| {
            xkb::Keymap::new_from_string(&context, text, xkb::KEYMAP_FORMAT_TEXT_V1, xkb::KEYMAP_COMPILE_NO_FLAGS)
        };
        let seats = seat.and_then(|text| Some((compile(text.clone())?, text))).filter(|(keymap, _)| {
            let full = is_full(keymap);
            if !full {
                debug!("the seat's keymap is not a whole keyboard's; using the default layout");
            }
            full
        });
        let (keymap, text) = match seats {
            Some(found) => found,
            None => {
                let keymap = xkb::Keymap::new_from_names(&context, "", "", "", "", None, xkb::KEYMAP_COMPILE_NO_FLAGS)
                    .context("this computer has no keyboard layouts installed")?;
                let text = keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
                (keymap, text)
            }
        };
        let mut state = xkb::State::new(&keymap);
        let lock = |on: bool, name: &str| match keymap.mod_get_index(name) {
            index if on && index != xkb::MOD_INVALID => 1 << index,
            _ => 0,
        };
        let locked = lock(start.num_lock, xkb::MOD_NAME_NUM) | lock(start.caps_lock, xkb::MOD_NAME_CAPS);
        let layout = if start.layout < keymap.num_layouts() { start.layout } else { 0 };
        state.update_mask(0, 0, locked, 0, 0, layout);
        Ok(Self { state, keymap: text, held: HashSet::new() })
    }

    /// The keymap to give the compositor.
    pub fn keymap(&self) -> &str {
        &self.keymap
    }

    /// Follow a key. Returns whether it changed anything: applications repeat
    /// held keys themselves, so a second press is not passed on.
    pub fn key(&mut self, code: u16, pressed: bool) -> bool {
        let changed = if pressed { self.held.insert(code) } else { self.held.remove(&code) };
        if changed {
            let direction = if pressed { xkb::KeyDirection::Down } else { xkb::KeyDirection::Up };
            self.state.update_key(xkb::Keycode::new(code as u32 + EVDEV_OFFSET), direction);
        }
        changed
    }

    pub fn modifiers(&self) -> Modifiers {
        Modifiers {
            depressed: self.state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            latched: self.state.serialize_mods(xkb::STATE_MODS_LATCHED),
            locked: self.state.serialize_mods(xkb::STATE_MODS_LOCKED),
            group: self.state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE),
        }
    }
}

/// The seat's keymap is that of whichever keyboard was used last, which may
/// be a virtual one: tools that type text (`wtype`) bring a keymap of just the
/// characters they need.
fn is_full(keymap: &xkb::Keymap) -> bool {
    let state = xkb::State::new(keymap);
    let sym = |code: u32| state.key_get_one_sym(xkb::Keycode::new(code + EVDEV_OFFSET));
    sym(KEY_ENTER) == xkb::Keysym::Return && sym(KEY_SPACE) == xkb::Keysym::space
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: u16 = 30;
    const Y: u16 = 21;
    const E: u16 = 18;
    const LEFT_SHIFT: u16 = 42;
    const RIGHT_ALT: u16 = 100;
    const CAPS_LOCK: u16 = 58;

    /// A seat whose desktop has these layouts, with the first in use; `None` where this computer
    /// has no layouts installed (a bare build container).
    fn seat(layouts: &str, options: &str) -> Option<Keyboard> {
        seat_on(layouts, options, 0)
    }

    fn seat_on(layouts: &str, options: &str, layout: u32) -> Option<Keyboard> {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let options = Some(options.to_string());
        let keymap = xkb::Keymap::new_from_names(&context, "evdev", "pc105", layouts, "", options, xkb::KEYMAP_COMPILE_NO_FLAGS);
        if keymap.is_none() {
            eprintln!("skipping: no keyboard layouts installed");
        }
        let start = Start { layout, ..Start::default() };
        Some(Keyboard::new(Some(keymap?.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1)), start).unwrap())
    }

    /// What an application reads from the keymap and the modifiers it is
    /// sent, which is all it knows.
    fn typed(keyboard: &Keyboard, code: u16) -> String {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let text = keyboard.keymap().to_string();
        let keymap =
            xkb::Keymap::new_from_string(&context, text, xkb::KEYMAP_FORMAT_TEXT_V1, xkb::KEYMAP_COMPILE_NO_FLAGS).unwrap();
        let mut state = xkb::State::new(&keymap);
        let m = keyboard.modifiers();
        state.update_mask(m.depressed, m.latched, m.locked, 0, 0, m.group);
        state.key_get_utf8(xkb::Keycode::new(code as u32 + EVDEV_OFFSET))
    }

    fn tap(keyboard: &mut Keyboard, code: u16) {
        assert!(keyboard.key(code, true));
        assert!(keyboard.key(code, false));
    }

    #[test]
    fn modifiers_follow_the_keys() {
        let Some(mut k) = seat("us", "") else { return };
        assert_eq!(k.modifiers(), Modifiers::default());
        assert_eq!(typed(&k, A), "a");
        k.key(LEFT_SHIFT, true);
        assert_eq!(typed(&k, A), "A");
        k.key(LEFT_SHIFT, false);
        assert_eq!(typed(&k, A), "a");
        tap(&mut k, CAPS_LOCK);
        assert_eq!(typed(&k, A), "A");
        tap(&mut k, CAPS_LOCK);
        assert_eq!(k.modifiers(), Modifiers::default());
    }

    #[test]
    fn a_second_layout_is_reached_with_the_desktops_own_shortcut() {
        let Some(mut k) = seat("us,de", "grp:shift_caps_toggle") else { return };
        assert_eq!(typed(&k, Y), "y");
        k.key(LEFT_SHIFT, true);
        tap(&mut k, CAPS_LOCK);
        k.key(LEFT_SHIFT, false);
        assert_eq!(k.modifiers().group, 1);
        assert_eq!(typed(&k, Y), "z");
        // AltGr reaches the third level.
        k.key(RIGHT_ALT, true);
        assert_eq!(typed(&k, E), "€");
        k.key(RIGHT_ALT, false);
        assert_eq!(typed(&k, E), "e");
    }

    #[test]
    fn typing_starts_on_the_layout_in_use() {
        let Some(mut k) = seat_on("us,de", "grp:shift_caps_toggle", 1) else { return };
        assert_eq!(typed(&k, Y), "z");
        k.key(LEFT_SHIFT, true);
        assert_eq!(typed(&k, Y), "Z");
        // And the shortcut goes on from there.
        tap(&mut k, CAPS_LOCK);
        k.key(LEFT_SHIFT, false);
        assert_eq!(typed(&k, Y), "y");
        // A layout this keymap hasn't got.
        assert_eq!(typed(&seat_on("us", "", 1).unwrap(), Y), "y");
    }

    #[test]
    fn the_keypad_types_digits_where_num_lock_is_on() {
        const KP1: u16 = 79;
        let Some(off) = seat("us", "") else { return };
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_string(&context, off.keymap().to_string(), xkb::KEYMAP_FORMAT_TEXT_V1, 0).unwrap();
        let on = Keyboard::new(Some(off.keymap().to_string()), Start { num_lock: true, ..Start::default() }).unwrap();
        assert_eq!(typed(&off, KP1), "");
        assert_eq!(typed(&on, KP1), "1");
        let caps = Keyboard::new(Some(off.keymap().to_string()), Start { caps_lock: true, ..Start::default() }).unwrap();
        assert_eq!(typed(&caps, A), "A");
        assert!(keymap.mod_get_index(xkb::MOD_NAME_NUM) != xkb::MOD_INVALID);
    }

    #[test]
    fn a_key_goes_down_and_up_once() {
        let Some(mut k) = seat("us", "") else { return };
        assert!(k.key(LEFT_SHIFT, true));
        assert!(!k.key(LEFT_SHIFT, true), "applications repeat held keys themselves");
        assert!(k.key(LEFT_SHIFT, false));
        assert!(!k.key(LEFT_SHIFT, false));
        assert_eq!(k.modifiers(), Modifiers::default());
        // A code past the keymap's last is followed without harm.
        assert!(k.key(u16::MAX, true));
        assert!(k.key(u16::MAX, false));
    }

    #[test]
    fn a_typing_tools_keymap_is_not_the_seats_layout() {
        if seat("us", "").is_none() {
            return;
        }
        let tool = r#"xkb_keymap {
            xkb_keycodes "x" { minimum = 8; maximum = 10; <K1> = 9; <K2> = 10; };
            xkb_types "x" { include "complete" };
            xkb_compatibility "x" { include "complete" };
            xkb_symbols "x" { key <K1> {[ a ]}; key <K2> {[ b ]}; };
        };"#;
        for useless in [tool.to_string(), "nonsense".to_string()] {
            let k = Keyboard::new(Some(useless.clone()), Start::default()).unwrap();
            assert_ne!(k.keymap(), useless);
        }
        assert!(Keyboard::new(None, Start::default()).unwrap().keymap().contains("xkb_symbols"));
    }
}
