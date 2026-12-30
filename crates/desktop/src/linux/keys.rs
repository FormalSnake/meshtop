//! Which key of the kernel a key of a browser is, and which keys write a character on this keyboard.

use std::{collections::HashMap, ffi::c_void, ptr::null};

use libloading::Library;

pub const LEFT_SHIFT: u16 = 42;
pub const RIGHT_ALT: u16 = 100;
/// What XKB adds to the number of a key.
const XKB: u32 = 8;

/// DOM `KeyboardEvent.code` to the numbers of `linux/input-event-codes.h`.
const KEYS: &[(&str, u16)] = &[
    ("Escape", 1),
    ("Digit1", 2),
    ("Digit2", 3),
    ("Digit3", 4),
    ("Digit4", 5),
    ("Digit5", 6),
    ("Digit6", 7),
    ("Digit7", 8),
    ("Digit8", 9),
    ("Digit9", 10),
    ("Digit0", 11),
    ("Minus", 12),
    ("Equal", 13),
    ("Backspace", 14),
    ("Tab", 15),
    ("KeyQ", 16),
    ("KeyW", 17),
    ("KeyE", 18),
    ("KeyR", 19),
    ("KeyT", 20),
    ("KeyY", 21),
    ("KeyU", 22),
    ("KeyI", 23),
    ("KeyO", 24),
    ("KeyP", 25),
    ("BracketLeft", 26),
    ("BracketRight", 27),
    ("Enter", 28),
    ("ControlLeft", 29),
    ("KeyA", 30),
    ("KeyS", 31),
    ("KeyD", 32),
    ("KeyF", 33),
    ("KeyG", 34),
    ("KeyH", 35),
    ("KeyJ", 36),
    ("KeyK", 37),
    ("KeyL", 38),
    ("Semicolon", 39),
    ("Quote", 40),
    ("Backquote", 41),
    ("ShiftLeft", LEFT_SHIFT),
    ("Backslash", 43),
    ("KeyZ", 44),
    ("KeyX", 45),
    ("KeyC", 46),
    ("KeyV", 47),
    ("KeyB", 48),
    ("KeyN", 49),
    ("KeyM", 50),
    ("Comma", 51),
    ("Period", 52),
    ("Slash", 53),
    ("ShiftRight", 54),
    ("NumpadMultiply", 55),
    ("AltLeft", 56),
    ("Space", 57),
    ("CapsLock", 58),
    ("F1", 59),
    ("F2", 60),
    ("F3", 61),
    ("F4", 62),
    ("F5", 63),
    ("F6", 64),
    ("F7", 65),
    ("F8", 66),
    ("F9", 67),
    ("F10", 68),
    ("NumLock", 69),
    ("ScrollLock", 70),
    ("Numpad7", 71),
    ("Numpad8", 72),
    ("Numpad9", 73),
    ("NumpadSubtract", 74),
    ("Numpad4", 75),
    ("Numpad5", 76),
    ("Numpad6", 77),
    ("NumpadAdd", 78),
    ("Numpad1", 79),
    ("Numpad2", 80),
    ("Numpad3", 81),
    ("Numpad0", 82),
    ("NumpadDecimal", 83),
    ("IntlBackslash", 86),
    ("F11", 87),
    ("F12", 88),
    ("IntlRo", 89),
    ("Convert", 92),
    ("KanaMode", 93),
    ("NonConvert", 94),
    ("NumpadEnter", 96),
    ("ControlRight", 97),
    ("NumpadDivide", 98),
    ("PrintScreen", 99),
    ("AltRight", RIGHT_ALT),
    ("Home", 102),
    ("ArrowUp", 103),
    ("PageUp", 104),
    ("ArrowLeft", 105),
    ("ArrowRight", 106),
    ("End", 107),
    ("ArrowDown", 108),
    ("PageDown", 109),
    ("Insert", 110),
    ("Delete", 111),
    ("AudioVolumeMute", 113),
    ("AudioVolumeDown", 114),
    ("AudioVolumeUp", 115),
    ("NumpadEqual", 117),
    ("Pause", 119),
    ("NumpadComma", 121),
    ("Lang1", 122),
    ("Lang2", 123),
    ("IntlYen", 124),
    ("MetaLeft", 125),
    ("MetaRight", 126),
    ("ContextMenu", 127),
    ("MediaTrackNext", 163),
    ("MediaPlayPause", 164),
    ("MediaTrackPrevious", 165),
    ("MediaStop", 166),
    ("F13", 183),
    ("F14", 184),
    ("F15", 185),
    ("F16", 186),
    ("F17", 187),
    ("F18", 188),
    ("F19", 189),
    ("F20", 190),
    ("F21", 191),
    ("F22", 192),
    ("F23", 193),
    ("F24", 194),
];

pub fn all() -> impl Iterator<Item = u16> {
    KEYS.iter().map(|(_, key)| *key)
}

pub fn key(code: &str) -> Option<u16> {
    KEYS.iter().find(|(name, _)| *name == code).map(|(_, key)| *key)
}

/// A key that writes a character, with what has to be held for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stroke {
    pub key: u16,
    pub shift: bool,
    pub alt_graph: bool,
}

/// The characters of a keyboard layout.
pub struct Layout(HashMap<char, Stroke>);

impl Layout {
    /// The first layout of a keymap in XKB's text format. None if the keyboard switches between several,
    /// since it is not known which one it is in, or if this machine has no libxkbcommon.
    pub fn parse(text: &[u8]) -> Option<Self> {
        let text = text.strip_suffix(&[0]).unwrap_or(text);
        type Handle = *mut c_void;
        // SAFETY: these are the signatures of `xkbcommon.h`. The context and the keymap are used while
        // they are alive, and nothing of them is left when the library goes.
        unsafe {
            let library = Library::new("libxkbcommon.so.0").ok()?;
            macro_rules! function {
                ($name:literal, $kind:ty) => {
                    library.get::<$kind>(concat!($name, "\0").as_bytes()).ok()?
                };
            }
            let context_new = function!("xkb_context_new", unsafe extern "C" fn(u32) -> Handle);
            let context_unref = function!("xkb_context_unref", unsafe extern "C" fn(Handle));
            let keymap_new = function!(
                "xkb_keymap_new_from_buffer",
                unsafe extern "C" fn(Handle, *const u8, usize, u32, u32) -> Handle
            );
            let keymap_unref = function!("xkb_keymap_unref", unsafe extern "C" fn(Handle));
            let layouts = function!("xkb_keymap_num_layouts", unsafe extern "C" fn(Handle) -> u32);
            let levels = function!("xkb_keymap_num_levels_for_key", unsafe extern "C" fn(Handle, u32, u32) -> u32);
            let symbols = function!(
                "xkb_keymap_key_get_syms_by_level",
                unsafe extern "C" fn(Handle, u32, u32, u32, *mut *const u32) -> i32
            );
            let masks = function!(
                "xkb_keymap_key_get_mods_for_level",
                unsafe extern "C" fn(Handle, u32, u32, u32, *mut u32, usize) -> usize
            );
            let modifier = function!("xkb_keymap_mod_get_index", unsafe extern "C" fn(Handle, *const u8) -> u32);
            let character = function!("xkb_keysym_to_utf32", unsafe extern "C" fn(u32) -> u32);

            let context = context_new(0);
            let keymap = if context.is_null() { context } else { keymap_new(context, text.as_ptr(), text.len(), 1, 0) };
            let mut all = HashMap::new();
            if !keymap.is_null() && layouts(keymap) == 1 {
                let bit = |name: &[u8]| 1u32.checked_shl(modifier(keymap, name.as_ptr())).unwrap_or(0);
                // By convention the fifth modifier is what the right Alt key holds for the third level.
                let (shift, third) = (bit(b"Shift\0"), bit(b"Mod5\0"));
                for key in self::all() {
                    let code = u32::from(key) + XKB;
                    for level in 0..levels(keymap, code, 0) {
                        let mut found = null();
                        if symbols(keymap, code, 0, level, &mut found) != 1 {
                            continue;
                        }
                        let Some(character) = char::from_u32(character(*found)).filter(|c| *c >= ' ') else {
                            continue;
                        };
                        let mut ways = [0; 8];
                        let count = masks(keymap, code, 0, level, ways.as_mut_ptr(), ways.len());
                        let way = ways[..count.min(8)].iter().find(|mask| **mask & !(shift | third) == 0);
                        if let Some(mask) = way {
                            let (shift, alt_graph) = (mask & shift != 0, mask & third != 0);
                            all.entry(character).or_insert(Stroke { key, shift, alt_graph });
                        }
                    }
                }
                for (character, code) in [('\n', "Enter"), ('\t', "Tab"), ('\u{8}', "Backspace")] {
                    all.extend(key(code).map(|key| (character, Stroke { key, shift: false, alt_graph: false })));
                }
            }
            if !keymap.is_null() {
                keymap_unref(keymap);
            }
            if !context.is_null() {
                context_unref(context);
            }
            (!all.is_empty()).then_some(Self(all))
        }
    }

    pub fn strokes(&self, text: &str) -> Option<Vec<Stroke>> {
        text.chars().map(|character| self.0.get(&character).copied()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_has_one_number_and_one_name() {
        let mut numbers: Vec<_> = all().collect();
        numbers.sort_unstable();
        numbers.dedup();
        assert_eq!(numbers.len(), KEYS.len());
        assert_eq!((key("KeyC"), key("ArrowUp"), key("Nothing")), (Some(46), Some(103), None));
    }

    #[test]
    fn a_layout_knows_what_its_keys_write() {
        let map = br#"xkb_keymap {
            xkb_keycodes "t" { minimum = 8; maximum = 255; <AC01> = 38; <AE02> = 11; <LFSH> = 50; <RALT> = 108; };
            xkb_types "t" { include "complete" };
            xkb_compatibility "t" { include "complete" };
            xkb_symbols "t" {
                key <AC01> { [ a, A ] };
                key <AE02> { type = "FOUR_LEVEL", [ 2, quotedbl, at, NoSymbol ] };
                key <LFSH> { [ Shift_L ] };
                key <RALT> { type = "ONE_LEVEL", [ ISO_Level3_Shift ] };
                modifier_map Shift { <LFSH> };
                modifier_map Mod5 { <RALT> };
            };
        };"#;
        let layout = Layout::parse(map).expect("libxkbcommon and the data of its layouts have to be installed");
        let stroke = |key, shift, alt_graph| Stroke { key, shift, alt_graph };
        let expected = [stroke(30, true, false), stroke(3, false, true), stroke(28, false, false)];
        assert_eq!(layout.strokes("A@\n").as_deref(), Some(&expected[..]));
        assert_eq!(layout.strokes("a\u{20ac}"), None);
    }
}
