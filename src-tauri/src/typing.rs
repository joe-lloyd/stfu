//! Remote desktop mode: types a dictation key by key, as a US keyboard would, instead of pasting
//! it. Remote desktops such as Chrome Remote Desktop send the far computer which keys went down,
//! not the clipboard, so a paste there puts in whatever the far computer last copied, or nothing.
//! The far computer turns each key back into a character with its own layout, so this assumes it
//! uses a US one.

use anyhow::Result;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::Duration;

/// Stamped on every key event typed on macOS, so stfu's own hotkey listener can skip them.
#[cfg(target_os = "macos")]
pub const SYNTHETIC: i64 = 0x7374_6675;

/// Between key events, so a remote desktop and the app on the far side keep up.
const GAP: Duration = Duration::from_millis(3);

/// A key on a US keyboard: Apple's virtual keycode, and the PC scan code (set 1) that Windows
/// takes and Linux numbers its keys by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Key {
    mac: u16,
    pc: u16,
}

const fn key(mac: u16, pc: u16) -> Key {
    Key { mac, pc }
}

const SHIFT: Key = key(0x38, 0x2A);
const RETURN: Key = key(0x24, 0x1C);

/// Every key that types a character: what it types alone, and with Shift.
const US_KEYS: [(char, char, Key); 48] = [
    ('`', '~', key(0x32, 0x29)),
    ('1', '!', key(0x12, 0x02)),
    ('2', '@', key(0x13, 0x03)),
    ('3', '#', key(0x14, 0x04)),
    ('4', '$', key(0x15, 0x05)),
    ('5', '%', key(0x17, 0x06)),
    ('6', '^', key(0x16, 0x07)),
    ('7', '&', key(0x1A, 0x08)),
    ('8', '*', key(0x1C, 0x09)),
    ('9', '(', key(0x19, 0x0A)),
    ('0', ')', key(0x1D, 0x0B)),
    ('-', '_', key(0x1B, 0x0C)),
    ('=', '+', key(0x18, 0x0D)),
    ('q', 'Q', key(0x0C, 0x10)),
    ('w', 'W', key(0x0D, 0x11)),
    ('e', 'E', key(0x0E, 0x12)),
    ('r', 'R', key(0x0F, 0x13)),
    ('t', 'T', key(0x11, 0x14)),
    ('y', 'Y', key(0x10, 0x15)),
    ('u', 'U', key(0x20, 0x16)),
    ('i', 'I', key(0x22, 0x17)),
    ('o', 'O', key(0x1F, 0x18)),
    ('p', 'P', key(0x23, 0x19)),
    ('[', '{', key(0x21, 0x1A)),
    (']', '}', key(0x1E, 0x1B)),
    ('\\', '|', key(0x2A, 0x2B)),
    ('a', 'A', key(0x00, 0x1E)),
    ('s', 'S', key(0x01, 0x1F)),
    ('d', 'D', key(0x02, 0x20)),
    ('f', 'F', key(0x03, 0x21)),
    ('g', 'G', key(0x05, 0x22)),
    ('h', 'H', key(0x04, 0x23)),
    ('j', 'J', key(0x26, 0x24)),
    ('k', 'K', key(0x28, 0x25)),
    ('l', 'L', key(0x25, 0x26)),
    (';', ':', key(0x29, 0x27)),
    ('\'', '"', key(0x27, 0x28)),
    ('z', 'Z', key(0x06, 0x2C)),
    ('x', 'X', key(0x07, 0x2D)),
    ('c', 'C', key(0x08, 0x2E)),
    ('v', 'V', key(0x09, 0x2F)),
    ('b', 'B', key(0x0B, 0x30)),
    ('n', 'N', key(0x2D, 0x31)),
    ('m', 'M', key(0x2E, 0x32)),
    (',', '<', key(0x2B, 0x33)),
    ('.', '>', key(0x2F, 0x34)),
    ('/', '?', key(0x2C, 0x35)),
    (' ', ' ', key(0x31, 0x39)),
];

/// Characters a US keyboard has no key for, and what is typed in their place.
const SUBSTITUTES: &[(&str, &str)] = &[
    ("‘’‚‛′‹›", "'"),
    ("“”„‟″«»", "\""),
    ("‐‑‒–—―−•◦‣∙", "-"),
    ("…", "..."),
    ("\t\u{a0}\u{2002}\u{2003}\u{2007}\u{2009}\u{200a}\u{202f}", " "),
    ("\u{200b}\u{200c}\u{200d}\u{2060}\u{feff}", ""),
    ("\r", "\n"),
    ("×", "x"),
    ("àáâãäåāăą", "a"),
    ("ÀÁÂÃÄÅĀĂĄ", "A"),
    ("çćč", "c"),
    ("ÇĆČ", "C"),
    ("ďđ", "d"),
    ("ĎĐ", "D"),
    ("èéêëēėęě", "e"),
    ("ÈÉÊËĒĖĘĚ", "E"),
    ("ğ", "g"),
    ("Ğ", "G"),
    ("ìíîïīįı", "i"),
    ("ÌÍÎÏĪĮİ", "I"),
    ("ł", "l"),
    ("Ł", "L"),
    ("ñńň", "n"),
    ("ÑŃŇ", "N"),
    ("òóôõöøōő", "o"),
    ("ÒÓÔÕÖØŌŐ", "O"),
    ("ř", "r"),
    ("Ř", "R"),
    ("śšş", "s"),
    ("ŚŠŞ", "S"),
    ("ťţ", "t"),
    ("ŤŢ", "T"),
    ("ùúûüūůű", "u"),
    ("ÙÚÛÜŪŮŰ", "U"),
    ("ýÿ", "y"),
    ("ÝŸ", "Y"),
    ("źżž", "z"),
    ("ŹŻŽ", "Z"),
    ("æ", "ae"),
    ("Æ", "AE"),
    ("œ", "oe"),
    ("Œ", "OE"),
    ("ß", "ss"),
    ("ĳ", "ij"),
    ("Ĳ", "IJ"),
];

/// One character's keys: the key, held with Shift or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stroke {
    key: Key,
    shift: bool,
}

/// A new line is Shift+Return: in chat apps a plain Return sends the message half written.
fn stroke(c: char) -> Option<Stroke> {
    if c == '\n' {
        return Some(Stroke { key: RETURN, shift: true });
    }
    US_KEYS
        .iter()
        .find_map(|&(plain, shifted, key)| (c == plain || c == shifted).then_some(Stroke { key, shift: c != plain }))
}

/// The text as a US keyboard can type it, and how many characters had to be left out.
fn spell(text: &str) -> (String, usize) {
    let text = text.replace("\r\n", "\n");
    let mut out = String::with_capacity(text.len());
    let mut left_out = 0;
    for c in text.chars() {
        if stroke(c).is_some() {
            out.push(c);
            continue;
        }
        match SUBSTITUTES.iter().find(|(from, _)| from.contains(c)) {
            Some((_, to)) => out.push_str(to),
            None => left_out += 1,
        }
    }
    (out, left_out)
}

/// Types `text` into whatever has the keyboard focus. Waits between characters while `paused` is
/// set, so keys typed never mix with the hotkey held for the next take. Returns how many
/// characters could not be typed.
pub fn type_text(text: &str, paused: &AtomicBool) -> Result<usize> {
    let (typed, left_out) = spell(text);
    let mut keyboard = imp::Keyboard::new()?;
    for stroke in typed.chars().filter_map(stroke) {
        while paused.load(Ordering::SeqCst) {
            sleep(Duration::from_millis(25));
        }
        keyboard.press(stroke)?;
    }
    Ok(left_out)
}

#[cfg(target_os = "macos")]
mod imp {
    use super::{Key, Stroke, GAP, SHIFT, SYNTHETIC};
    use anyhow::{anyhow, Result};
    use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, EventField};
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

    pub struct Keyboard {
        source: CGEventSource,
    }

    impl Keyboard {
        pub fn new() -> Result<Self> {
            let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
                .map_err(|_| anyhow!("creating event source"))?;
            Ok(Self { source })
        }

        /// All of a stroke's events are made before any is posted, so Shift is never left down.
        pub fn press(&mut self, stroke: Stroke) -> Result<()> {
            for ev in events(&self.source, stroke)? {
                ev.post(CGEventTapLocation::HID);
                std::thread::sleep(GAP);
            }
            Ok(())
        }
    }

    /// Shift goes down and up as events of its own: a remote desktop passes on key presses, and
    /// ignores the Shift flag on the letter.
    pub(super) fn events(source: &CGEventSource, stroke: Stroke) -> Result<Vec<CGEvent>> {
        let (shift, none) = (CGEventFlags::CGEventFlagShift, CGEventFlags::CGEventFlagNull);
        let flags = if stroke.shift { shift } else { none };
        let mut out = Vec::with_capacity(4);
        if stroke.shift {
            out.push(modifier(source, true, shift)?);
        }
        out.push(event(source, stroke.key, true, flags)?);
        out.push(event(source, stroke.key, false, flags)?);
        if stroke.shift {
            out.push(modifier(source, false, none)?);
        }
        Ok(out)
    }

    fn modifier(source: &CGEventSource, down: bool, flags: CGEventFlags) -> Result<CGEvent> {
        let ev = event(source, SHIFT, down, flags)?;
        ev.set_type(CGEventType::FlagsChanged);
        Ok(ev)
    }

    fn event(source: &CGEventSource, key: Key, down: bool, flags: CGEventFlags) -> Result<CGEvent> {
        let ev = CGEvent::new_keyboard_event(source.clone(), key.mac, down)
            .map_err(|_| anyhow!("creating key event"))?;
        ev.set_flags(flags);
        ev.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, SYNTHETIC);
        Ok(ev)
    }
}

/// True while a stroke's keys are going out, so the hotkey listener does not take them for the
/// user's. Off while typing waits for the hotkey, so the user's keys still cancel that take.
#[cfg(not(target_os = "macos"))]
static TYPING: AtomicBool = AtomicBool::new(false);

#[cfg(not(target_os = "macos"))]
pub fn active() -> bool {
    TYPING.load(Ordering::SeqCst)
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::{Key, Stroke, GAP, SHIFT, TYPING};
    use anyhow::{Context, Result};
    use enigo::{Direction, Enigo, Keyboard as _, Settings};
    use std::sync::atomic::Ordering;

    /// Enigo releases any key still held when it is dropped, so an error never leaves Shift down.
    pub struct Keyboard {
        enigo: Enigo,
    }

    impl Keyboard {
        pub fn new() -> Result<Self> {
            let enigo = Enigo::new(&Settings::default()).context("initialising input synthesis")?;
            Ok(Self { enigo })
        }

        pub fn press(&mut self, stroke: Stroke) -> Result<()> {
            TYPING.store(true, Ordering::SeqCst);
            let sent = self.send(stroke);
            TYPING.store(false, Ordering::SeqCst);
            sent
        }

        fn send(&mut self, stroke: Stroke) -> Result<()> {
            if stroke.shift {
                self.key(SHIFT, Direction::Press)?;
            }
            self.key(stroke.key, Direction::Press)?;
            self.key(stroke.key, Direction::Release)?;
            if stroke.shift {
                self.key(SHIFT, Direction::Release)?;
            }
            Ok(())
        }

        fn key(&mut self, key: Key, direction: Direction) -> Result<()> {
            self.enigo.raw(code(key), direction)?;
            std::thread::sleep(GAP);
            Ok(())
        }
    }

    #[cfg(windows)]
    fn code(key: Key) -> u16 {
        key.pc
    }

    /// X11 numbers keys from 8, so a key's code there is its scan code plus 8.
    #[cfg(not(windows))]
    fn code(key: Key) -> u16 {
        key.pc + 8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictations_are_spelled_with_the_keys_a_us_keyboard_has() {
        let cases = [
            ("It’s “fine” — really…", "It's \"fine\" - really...", 0),
            ("Café naïve Straße, Łódź.", "Cafe naive Strasse, Lodz.", 0),
            ("Points:\r\n• one\r\n• two", "Points:\n- one\n- two", 0),
            ("50\u{a0}km\u{200b} away", "50 km away", 0),
            ("Costs €5 🎉 now", "Costs 5  now", 2),
            ("Привет, Joe", ", Joe", 6),
        ];
        for (said, typed, left_out) in cases {
            assert_eq!(spell(said), (typed.to_string(), left_out), "{said:?}");
        }
    }

    #[test]
    fn characters_map_to_their_us_key_and_new_lines_to_shift_return() {
        let strokes: Vec<(u16, u16, bool)> =
            "Hi!\n".chars().filter_map(stroke).map(|s| (s.key.mac, s.key.pc, s.shift)).collect();
        assert_eq!(strokes, [(0x04, 0x23, true), (0x22, 0x17, false), (0x12, 0x02, true), (0x24, 0x1C, true)]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_shifted_letter_presses_shift_as_a_modifier_change_of_its_own() {
        use core_graphics::event::{CGEventFlags, CGEventType, EventField};
        use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState).unwrap();
        let events = imp::events(&source, stroke('A').unwrap()).unwrap();
        let seen: Vec<(bool, i64, bool)> = events
            .iter()
            .map(|e| {
                assert_eq!(e.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA), SYNTHETIC);
                (
                    matches!(e.get_type(), CGEventType::FlagsChanged),
                    e.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE),
                    e.get_flags().contains(CGEventFlags::CGEventFlagShift),
                )
            })
            .collect();
        assert_eq!(seen, [(true, 0x38, true), (false, 0x00, true), (false, 0x00, true), (true, 0x38, false)]);
    }
}
