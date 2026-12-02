//! Keyboard input on Windows through SendInput, one batch per call.
//!
//! Building the event list is pure and testable anywhere; only [`send`]
//! touches Windows (cfg-gated). Ported exactly from `_keys.py`, including
//! the deliberate asymmetries in the extended-key set (see [`EXTENDED`]).

pub const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
pub const KEYEVENTF_KEYUP: u32 = 0x0002;
pub const KEYEVENTF_UNICODE: u32 = 0x0004;

pub const VK_TAB: u16 = 0x09;
pub const VK_RETURN: u16 = 0x0D;

/// One key event: (virtual-key code, scan code or UTF-16 unit, flags).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Event {
    pub vk: u16,
    pub scan: u16,
    pub flags: u32,
}

impl Event {
    pub const fn new(vk: u16, scan: u16, flags: u32) -> Self {
        Self { vk, scan, flags }
    }
}

/// Keys that need `KEYEVENTF_EXTENDEDKEY`, or Windows reads them as their
/// numpad twins (shift+up then selects nothing when Num Lock is on).
/// NOTE the asymmetries, which are in the original and must not be "fixed":
/// `shiftleft`/`ctrlleft`/`altleft` are NOT extended; `capslock` and
/// `scrolllock` are NOT extended. The set literally contains `0x6F`
/// (labelled "F1" in the original), but `f1` maps to VK `0x70`, so in
/// practice no F-key is ever flagged extended — the `0x6F` entry never
/// matches any named key. Reproduced exactly, quirk included.
pub const EXTENDED: &[u16] = &[
    0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x2C, 0x2D, 0x2E, 0x5B, 0x5C, 0x5D, 0x6F, 0x90,
    0xA3, 0xA5,
];

/// Look up a key name (already lowercased/stripped) in the `_NAMED` table.
/// Returns the virtual-key code, or `None` if unknown.
pub fn named_vk(name: &str) -> Option<u16> {
    // Single letters a-z -> 0x41-0x5A; single digits 0-9 -> 0x30-0x39.
    if name.len() == 1 {
        let c = name.as_bytes()[0];
        if c.is_ascii_lowercase() {
            return Some(0x41 + (c - b'a') as u16);
        }
        if c.is_ascii_digit() {
            return Some(0x30 + (c - b'0') as u16);
        }
    }
    // f1-f24 -> 0x70-0x87.
    if let Some(n) = name.strip_prefix('f') {
        if let Ok(num) = n.parse::<u16>() {
            if (1..=24).contains(&num) {
                return Some(0x6F + num);
            }
        }
    }
    Some(match name {
        "enter" | "return" => 0x0D,
        "tab" => 0x09,
        "esc" | "escape" => 0x1B,
        "space" => 0x20,
        "backspace" => 0x08,
        "delete" | "del" => 0x2E,
        "insert" => 0x2D,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" => 0x22,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "shift" => 0x10,
        "ctrl" | "control" => 0x11,
        "alt" => 0x12,
        "shiftleft" => 0xA0,
        "shiftright" => 0xA1,
        "ctrlleft" => 0xA2,
        "ctrlright" => 0xA3,
        "altleft" => 0xA4,
        "altright" => 0xA5,
        "win" | "winleft" | "super" | "cmd" => 0x5B,
        "winright" => 0x5C,
        "apps" | "menu" => 0x5D,
        "capslock" => 0x14,
        "numlock" => 0x90,
        "scrolllock" => 0x91,
        "printscreen" | "prtsc" | "prtscr" => 0x2C,
        "pause" => 0x13,
        "volumemute" => 0xAD,
        "volumedown" => 0xAE,
        "volumeup" => 0xAF,
        "nexttrack" => 0xB0,
        "prevtrack" => 0xB1,
        "playpause" => 0xB3,
        // US-layout punctuation, for combos like ctrl+= or ctrl+/.
        ";" => 0xBA,
        "=" => 0xBB,
        "," => 0xBC,
        "-" => 0xBD,
        "." => 0xBE,
        "/" => 0xBF,
        "`" => 0xC0,
        "[" => 0xDB,
        "\\" => 0xDC,
        "]" => 0xDD,
        "'" => 0xDE,
        _ => return None,
    })
}

/// Python `repr()` of a string, for error messages: single-quoted, with
/// backslash and single-quote escaped. (Edge case: a key containing a
/// single quote would make Python switch to double quotes; not reproduced.)
fn py_repr(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// Events that type text exactly as itself, no Shift involved.
/// `\r\n` is collapsed to one `\n` before the loop, so a CRLF pair presses
/// Enter once. Newlines press Enter and tabs press Tab as virtual keys;
/// every other character is sent as `KEYEVENTF_UNICODE` events, one down +
/// one up per UTF-16 code unit (emoji → surrogate pair → four events).
pub fn text_events(text: &str) -> Vec<Event> {
    let mut events = Vec::new();
    let normalized = text.replace("\r\n", "\n");
    for ch in normalized.chars() {
        if ch == '\r' || ch == '\n' {
            events.push(Event::new(VK_RETURN, 0, 0));
            events.push(Event::new(VK_RETURN, 0, KEYEVENTF_KEYUP));
        } else if ch == '\t' {
            events.push(Event::new(VK_TAB, 0, 0));
            events.push(Event::new(VK_TAB, 0, KEYEVENTF_KEYUP));
        } else {
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                events.push(Event::new(0, *unit, KEYEVENTF_UNICODE));
                events.push(Event::new(0, *unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
            }
        }
    }
    events
}

/// Events for one key or a combo like `ctrl+shift+s`: every key down in
/// order, then up in reverse order. Names are case- and space-insensitive.
/// Errors (as `ValueError: ...` strings, matching the Python messages):
/// empty key or an empty part → `cannot parse key '<key>'` (original,
/// unstripped key); unknown name → `unknown key '<name>' in '<key>'`.
pub fn combo_events(key: &str) -> Result<Vec<Event>, String> {
    let names: Vec<String> = key.split('+').map(|k| k.trim().to_lowercase()).collect();
    if names.is_empty() || names.iter().any(|n| n.is_empty()) {
        return Err(format!("ValueError: cannot parse key {}", py_repr(key)));
    }
    let mut vks = Vec::with_capacity(names.len());
    for name in &names {
        match named_vk(name) {
            Some(vk) => vks.push(vk),
            None => {
                return Err(format!(
                    "ValueError: unknown key {} in {}",
                    py_repr(name),
                    py_repr(key)
                ));
            }
        }
    }
    let flags: Vec<u32> = vks
        .iter()
        .map(|vk| {
            if EXTENDED.contains(vk) {
                KEYEVENTF_EXTENDEDKEY
            } else {
                0
            }
        })
        .collect();
    let mut events: Vec<Event> = vks
        .iter()
        .zip(flags.iter())
        .map(|(vk, f)| Event::new(*vk, 0, *f))
        .collect();
    for (vk, f) in vks.iter().zip(flags.iter()).rev() {
        events.push(Event::new(*vk, 0, *f | KEYEVENTF_KEYUP));
    }
    Ok(events)
}

/// Send events as one SendInput batch. Windows only.
///
/// Non-Unicode events get their scan code from `MapVirtualKeyW(vk,
/// MAPVK_VK_TO_VSC)`; Unicode events carry the UTF-16 unit in the scan
/// field. All other fields are zero.
#[cfg(windows)]
pub fn send(events: &[Event]) -> Result<(), String> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS,
        MAPVK_VK_TO_VSC, VIRTUAL_KEY,
    };

    if events.is_empty() {
        return Ok(());
    }
    let mut inputs: Vec<INPUT> = Vec::with_capacity(events.len());
    for ev in events {
        let scan = if ev.flags & KEYEVENTF_UNICODE != 0 {
            ev.scan
        } else {
            unsafe { MapVirtualKeyW(ev.vk as u32, MAPVK_VK_TO_VSC) as u16 }
        };
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(ev.vk),
                    wScan: scan,
                    dwFlags: KEYBD_EVENT_FLAGS(ev.flags),
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent as usize != events.len() {
        return Err(format!(
            "OSError: SendInput inserted {sent} of {} key events; input was blocked, \
             for example because the focused window runs as administrator and this server does not",
            events.len()
        ));
    }
    Ok(())
}

/// Non-Windows stub: SendInput does not exist here. The Linux input tools
/// (wave 2) use `enigo` instead; this function is never called on Linux.
#[cfg(not(windows))]
pub fn send(_events: &[Event]) -> Result<(), String> {
    Err("SendInput is only available on Windows".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOWN: u32 = KEYEVENTF_UNICODE;
    const UP: u32 = KEYEVENTF_UNICODE | KEYEVENTF_KEYUP;

    #[test]
    fn each_character_typed_as_itself_with_no_shift() {
        let events = text_events("L@)_+:");
        let expected: Vec<Event> = "L@)_+:"
            .chars()
            .flat_map(|ch| [Event::new(0, ch as u16, DOWN), Event::new(0, ch as u16, UP)])
            .collect();
        assert_eq!(events, expected);
        assert!(
            events.iter().all(|e| e.vk == 0),
            "no virtual keys, so no Shift"
        );
    }

    #[test]
    fn non_ascii_comes_through() {
        assert_eq!(
            text_events("é—"),
            vec![
                Event::new(0, 0xE9, DOWN),
                Event::new(0, 0xE9, UP),
                Event::new(0, 0x2014, DOWN),
                Event::new(0, 0x2014, UP),
            ]
        );
    }

    #[test]
    fn emoji_sent_as_surrogate_pair() {
        assert_eq!(
            text_events("🙂"),
            vec![
                Event::new(0, 0xD83D, DOWN),
                Event::new(0, 0xD83D, UP),
                Event::new(0, 0xDE42, DOWN),
                Event::new(0, 0xDE42, UP),
            ]
        );
    }

    #[test]
    fn newlines_press_enter_once_each() {
        assert_eq!(
            text_events("a\r\nb\n"),
            vec![
                Event::new(0, b'a' as u16, DOWN),
                Event::new(0, b'a' as u16, UP),
                Event::new(VK_RETURN, 0, 0),
                Event::new(VK_RETURN, 0, KEYEVENTF_KEYUP),
                Event::new(0, b'b' as u16, DOWN),
                Event::new(0, b'b' as u16, UP),
                Event::new(VK_RETURN, 0, 0),
                Event::new(VK_RETURN, 0, KEYEVENTF_KEYUP),
            ]
        );
    }

    #[test]
    fn combo_presses_in_order_and_releases_in_reverse() {
        assert_eq!(
            combo_events("ctrl+shift+s").unwrap(),
            vec![
                Event::new(0x11, 0, 0),
                Event::new(0x10, 0, 0),
                Event::new(0x53, 0, 0),
                Event::new(0x53, 0, KEYEVENTF_KEYUP),
                Event::new(0x10, 0, KEYEVENTF_KEYUP),
                Event::new(0x11, 0, KEYEVENTF_KEYUP),
            ]
        );
    }

    #[test]
    fn arrows_are_extended_keys() {
        assert_eq!(
            combo_events("shift+up").unwrap(),
            vec![
                Event::new(0x10, 0, 0),
                Event::new(0x26, 0, KEYEVENTF_EXTENDEDKEY),
                Event::new(0x26, 0, KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP),
                Event::new(0x10, 0, KEYEVENTF_KEYUP),
            ]
        );
    }

    #[test]
    fn names_are_case_and_space_insensitive() {
        assert_eq!(
            combo_events(" Ctrl + C ").unwrap(),
            combo_events("ctrl+c").unwrap()
        );
        assert_eq!(
            combo_events("F11").unwrap(),
            vec![Event::new(0x7A, 0, 0), Event::new(0x7A, 0, KEYEVENTF_KEYUP)]
        );
    }

    #[test]
    fn unknown_or_malformed_keys_rejected() {
        for bad in ["", "ctrl+", "ctrl+nosuchkey", "hyper+a"] {
            assert!(combo_events(bad).is_err(), "{bad} should be rejected");
        }
        assert_eq!(
            combo_events("ctrl+nosuchkey").unwrap_err(),
            "ValueError: unknown key 'nosuchkey' in 'ctrl+nosuchkey'"
        );
        assert_eq!(
            combo_events("ctrl+").unwrap_err(),
            "ValueError: cannot parse key 'ctrl+'"
        );
    }

    #[test]
    fn f1_vk_is_not_in_extended_set() {
        // The original's _EXTENDED literally contains 0x6F (labelled "F1"),
        // but f1 maps to VK 0x70 (0x6F + 1), so F1 is NOT flagged extended.
        // This reproduces the original exactly, quirk included.
        assert_eq!(named_vk("f1"), Some(0x70));
        assert!(EXTENDED.contains(&0x6F));
        assert!(!EXTENDED.contains(&0x70));
        assert!(!EXTENDED.contains(&0x71));
    }
}
