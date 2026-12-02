//! `type_text` / `press_key` (spec §5.14–§5.15).
//!
//! The pure event builders are already ported in `crate::keys`; this
//! module wires them to `keys::send` on Windows and to `enigo` elsewhere,
//! under the shared UI lock.
//!
//! DECISIONS (spec §13 item 15 — non-Windows key names are a porting
//! decision, not pinned by the Python code):
//! * Linux validates every key name through `keys::combo_events` first,
//!   so unknown/malformed keys fail with the exact Python messages
//!   (`ValueError: unknown key 'x' in 'y'`, `ValueError: cannot parse
//!   key 'y'`) before any display is touched. The validated events are
//!   then replayed through enigo by virtual-key code (down in order, up
//!   in reverse — the event list already encodes that order), so the
//!   Linux mapping is the Windows `_NAMED` table, not pyautogui's.
//! * Linux `type_text` types through enigo, which maps characters to
//!   keysyms — unlike pyautogui it does NOT skip non-ASCII characters.
//!   A character enigo cannot map fails the call with a tool error.
//! * Pacing: `interval > 0` types one character at a time with a sleep
//!   **between** characters (pyautogui's `typewrite` semantics on the
//!   Linux path); `interval <= 0` sends the whole string as one burst.
//!   (The Windows path sleeps after the last character too, per §5.14;
//!   the Linux path does not — that is pyautogui's behaviour.)

use crate::keys::combo_events;
#[cfg(windows)]
use crate::keys::text_events;
#[cfg(not(windows))]
use crate::keys::KEYEVENTF_KEYUP;
use crate::redact::Redactor;
use crate::server::AppState;
use crate::tools::{
    arg_f64, arg_str, err_dict, ok_dict, spawn_blocking_deadline, validate_type_interval,
    validate_type_text, ToolResult,
};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

/// Map a Windows virtual-key code (from `keys::combo_events`) to an enigo
/// `Key`. Covers the whole `_NAMED` table in §7.4.
///
/// Linux fallbacks (enigo 0.6.1 gates these variants to Windows only):
/// right-Alt has no Linux variant, so it maps to `Alt`; right-Win maps to
/// `Meta`; Apps/Menu maps to `LMenu`, which enigo sends as the Menu keysym
/// on X11. macOS lacks several enigo key variants (`Insert`, `LMenu`,
/// `Numlock`, `ScrollLock`, `PrintScr`, `Pause`, F21-F24); left-Alt maps
/// to `Alt` there and the rest are unsupported (`None`).
#[cfg(any(not(windows), test))]
fn enigo_key_for_vk(vk: u16) -> Option<enigo::Key> {
    use enigo::Key;
    Some(match vk {
        0x0D => Key::Return,
        0x09 => Key::Tab,
        0x1B => Key::Escape,
        0x20 => Key::Space,
        0x08 => Key::Backspace,
        0x2E => Key::Delete,
        #[cfg(not(target_os = "macos"))]
        0x2D => Key::Insert,
        #[cfg(target_os = "macos")]
        0x2D => return None,
        0x24 => Key::Home,
        0x23 => Key::End,
        0x21 => Key::PageUp,
        0x22 => Key::PageDown,
        0x25 => Key::LeftArrow,
        0x26 => Key::UpArrow,
        0x27 => Key::RightArrow,
        0x28 => Key::DownArrow,
        0x10 => Key::Shift,
        0x11 => Key::Control,
        0x12 => Key::Alt,
        0xA0 => Key::LShift,
        0xA1 => Key::RShift,
        0xA2 => Key::LControl,
        0xA3 => Key::RControl,
        #[cfg(not(target_os = "macos"))]
        0xA4 => Key::LMenu,
        #[cfg(target_os = "macos")]
        0xA4 => Key::Alt,
        #[cfg(target_os = "windows")]
        0xA5 => Key::RMenu,
        #[cfg(not(target_os = "windows"))]
        0xA5 => Key::Alt,
        0x5B => Key::Meta,
        #[cfg(target_os = "windows")]
        0x5C => Key::RWin,
        #[cfg(not(target_os = "windows"))]
        0x5C => Key::Meta,
        #[cfg(target_os = "windows")]
        0x5D => Key::Apps,
        #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
        0x5D => Key::LMenu,
        #[cfg(target_os = "macos")]
        0x5D => return None,
        0x14 => Key::CapsLock,
        #[cfg(not(target_os = "macos"))]
        0x90 => Key::Numlock,
        #[cfg(target_os = "macos")]
        0x90 => return None,
        #[cfg(target_os = "windows")]
        0x91 => Key::Scroll,
        #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
        0x91 => Key::ScrollLock,
        #[cfg(target_os = "macos")]
        0x91 => return None,
        #[cfg(not(target_os = "macos"))]
        0x2C => Key::PrintScr,
        #[cfg(target_os = "macos")]
        0x2C => return None,
        #[cfg(not(target_os = "macos"))]
        0x13 => Key::Pause,
        #[cfg(target_os = "macos")]
        0x13 => return None,
        0xAD => Key::VolumeMute,
        0xAE => Key::VolumeDown,
        0xAF => Key::VolumeUp,
        0xB0 => Key::MediaNextTrack,
        0xB1 => Key::MediaPrevTrack,
        0xB3 => Key::MediaPlayPause,
        0xBA => Key::Unicode(';'),
        0xBB => Key::Unicode('='),
        0xBC => Key::Unicode(','),
        0xBD => Key::Unicode('-'),
        0xBE => Key::Unicode('.'),
        0xBF => Key::Unicode('/'),
        0xC0 => Key::Unicode('`'),
        0xDB => Key::Unicode('['),
        0xDC => Key::Unicode('\\'),
        0xDD => Key::Unicode(']'),
        0xDE => Key::Unicode('\''),
        0x41..=0x5A => Key::Unicode((b'a' + (vk - 0x41) as u8) as char),
        0x30..=0x39 => Key::Unicode((b'0' + (vk - 0x30) as u8) as char),
        0x70..=0x87 => match vk - 0x70 + 1 {
            1 => Key::F1,
            2 => Key::F2,
            3 => Key::F3,
            4 => Key::F4,
            5 => Key::F5,
            6 => Key::F6,
            7 => Key::F7,
            8 => Key::F8,
            9 => Key::F9,
            10 => Key::F10,
            11 => Key::F11,
            12 => Key::F12,
            13 => Key::F13,
            14 => Key::F14,
            15 => Key::F15,
            16 => Key::F16,
            17 => Key::F17,
            18 => Key::F18,
            19 => Key::F19,
            20 => Key::F20,
            #[cfg(not(target_os = "macos"))]
            21 => Key::F21,
            #[cfg(not(target_os = "macos"))]
            22 => Key::F22,
            #[cfg(not(target_os = "macos"))]
            23 => Key::F23,
            #[cfg(not(target_os = "macos"))]
            24 => Key::F24,
            #[cfg(target_os = "macos")]
            21..=24 => return None,
            _ => return None,
        },
        _ => return None,
    })
}

#[cfg(not(windows))]
fn new_enigo(redactor: &Redactor) -> Result<enigo::Enigo, String> {
    use enigo::{Enigo, Settings};
    Enigo::new(&Settings::default())
        .map_err(|e| redactor.safe_error("OSError", &format!("cannot connect to display: {e}")))
}

pub async fn type_text(args: &Value, state: &AppState) -> ToolResult {
    let text = arg_str(args, "text", "").to_string();
    let interval = arg_f64(args, "interval", 0.01);
    // Validate before the UI lock / any display access.
    if let Err(msg) = validate_type_interval(interval).and_then(|()| validate_type_text(&text)) {
        return err_dict(state.redactor.sanitize(&msg));
    }
    let length = text.chars().count() as u64;
    if text.is_empty() {
        // Nothing is sent either way (spec §5.14).
        return ok_dict(serde_json::json!({"success": true, "length": 0}));
    }
    let guard = state.ui_lock.clone().lock_owned().await;
    let redactor: Arc<Redactor> = state.redactor.clone();
    let out = spawn_blocking_deadline("type_text", move || -> Result<(), String> {
        let _guard = guard; // serialisation survives a caller timeout
        #[cfg(windows)]
        {
            if interval > 0.0 {
                // Per character, one batch each, then sleep(interval) —
                // including after the last character (spec §5.14).
                for ch in text.chars() {
                    let single = ch.to_string();
                    crate::keys::send(&text_events(&single)).map_err(|e| redactor.sanitize(&e))?;
                    std::thread::sleep(Duration::from_secs_f64(interval));
                }
            } else {
                crate::keys::send(&text_events(&text)).map_err(|e| redactor.sanitize(&e))?;
            }
            Ok(())
        }
        #[cfg(not(windows))]
        {
            use enigo::Keyboard;
            let mut enigo = new_enigo(&redactor)?;
            if interval > 0.0 {
                // One character at a time, sleeping between characters.
                let chars: Vec<char> = text.chars().collect();
                let n = chars.len();
                for (i, ch) in chars.iter().enumerate() {
                    enigo
                        .text(&ch.to_string())
                        .map_err(|e| redactor.safe_error("OSError", &e.to_string()))?;
                    if i + 1 < n {
                        std::thread::sleep(Duration::from_secs_f64(interval));
                    }
                }
            } else {
                enigo
                    .text(&text)
                    .map_err(|e| redactor.safe_error("OSError", &e.to_string()))?;
            }
            Ok(())
        }
    })
    .await?;
    match out {
        Ok(()) => ok_dict(serde_json::json!({"success": true, "length": length})),
        Err(msg) => err_dict(msg),
    }
}

pub async fn press_key(args: &Value, state: &AppState) -> ToolResult {
    let key = arg_str(args, "key", "").to_string();
    // Validate through the pure builder first: unknown/malformed keys
    // fail with the exact Python messages, before any display is touched.
    let events = match combo_events(&key) {
        Ok(e) => e,
        Err(msg) => return err_dict(state.redactor.sanitize(&msg)),
    };
    let guard = state.ui_lock.clone().lock_owned().await;
    let redactor: Arc<Redactor> = state.redactor.clone();
    let out = spawn_blocking_deadline("press_key", move || -> Result<(), String> {
        let _guard = guard;
        #[cfg(windows)]
        {
            // The whole combo as ONE SendInput batch (spec §5.15).
            crate::keys::send(&events).map_err(|e| redactor.sanitize(&e))
        }
        #[cfg(not(windows))]
        {
            use enigo::{Direction, Keyboard};
            let mut enigo = new_enigo(&redactor)?;
            for ev in &events {
                let enigo_key = enigo_key_for_vk(ev.vk).ok_or_else(|| {
                    redactor.safe_error(
                        "ValueError",
                        &format!(
                            "key with virtual-key code {:#x} is not supported on Linux",
                            ev.vk
                        ),
                    )
                })?;
                let dir = if ev.flags & KEYEVENTF_KEYUP != 0 {
                    Direction::Release
                } else {
                    Direction::Press
                };
                enigo
                    .key(enigo_key, dir)
                    .map_err(|e| redactor.safe_error("OSError", &e.to_string()))?;
            }
            Ok(())
        }
    })
    .await?;
    match out {
        Ok(()) => ok_dict(serde_json::json!({"success": true, "key": key})),
        Err(msg) => err_dict(msg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vk_mapping_covers_named_table() {
        // Spot-checks across the table; the full table is exercised by
        // keys::combo_events tests plus this mapping's match arms.
        assert!(matches!(enigo_key_for_vk(0x11), Some(enigo::Key::Control)));
        assert!(matches!(
            enigo_key_for_vk(0x41),
            Some(enigo::Key::Unicode('a'))
        ));
        assert!(matches!(enigo_key_for_vk(0x7A), Some(enigo::Key::F11)));
        assert!(matches!(enigo_key_for_vk(0x26), Some(enigo::Key::UpArrow)));
        assert!(enigo_key_for_vk(0xFFFF).is_none());
    }
}
