//! # USB Human Interface Device (HID) Driver
//!
//! Implements USB HID Boot Protocol decoders and input dispatchers:
//! - **8-byte Keyboard Boot Report**: Modifier keys (Left/Right Ctrl, Shift, Alt, GUI) + 6-key rollover array.
//! - **3/4-byte Mouse Boot Report**: Button bitmask (Left, Right, Middle) + relative signed X/Y deltas.
//! - **Event Routing**: Key events are queued to [`USB_CHAR_QUEUE`] for console/shell consumption
//!   and [`INPUT_QUEUE`] for GUI desktop applications. Mouse events update [`MOUSE`] coordinates
//!   and generate button down/up events.
//!
//! ### USB Keyboard Boot Protocol Format (8 Bytes)
//!
//! ```text
//! Byte 0: Modifier keys bitmask:
//!         Bit 0: Left Ctrl,   Bit 1: Left Shift,   Bit 2: Left Alt,   Bit 3: Left GUI
//!         Bit 4: Right Ctrl,  Bit 5: Right Shift,  Bit 6: Right Alt,  Bit 7: Right GUI
//! Byte 1: Reserved (OEM / padding)
//! Byte 2..7: Key Array (Up to 6 simultaneous USB HID Usage IDs)
//! ```
//!
//! ### USB Mouse Boot Protocol Format (3 Bytes)
//!
//! ```text
//! Byte 0: Button bitmask: Bit 0 = Left, Bit 1 = Right, Bit 2 = Middle
//! Byte 1: Relative X displacement (signed 8-bit integer, two's complement)
//! Byte 2: Relative Y displacement (signed 8-bit integer, two's complement)
//! ```

#![allow(dead_code)]

use crate::drivers::keyboard::CharRing;
use crate::graphics::event::{InputEvent, MouseButton, INPUT_QUEUE};
use crate::graphics::mouse::MOUSE;
use crate::sync::Spinlock;

/// Fixed-capacity RX ring buffer storing decoded characters from USB keyboard inputs (zero heap allocation).
pub static USB_CHAR_QUEUE: Spinlock<CharRing<256>> = Spinlock::new(CharRing::new());

/// State tracker for USB Keyboard Boot Protocol reports.
///
/// Keeps track of previously pressed keys and modifier states to synthesize
/// edge-triggered key-down and key-up events.
#[derive(Clone, Copy, Debug, Default)]
pub struct UsbKeyboardState {
    /// Modifier bitmask from the previous report.
    pub prev_modifiers: u8,
    /// 6-key array from the previous report.
    pub prev_keys: [u8; 6],
    /// CapsLock toggle state.
    pub caps_lock: bool,
}

impl UsbKeyboardState {
    /// Creates a new keyboard state tracker with no keys initially pressed.
    pub const fn new() -> Self {
        Self {
            prev_modifiers: 0,
            prev_keys: [0; 6],
            caps_lock: false,
        }
    }

    /// Processes an 8-byte standard USB Boot Protocol Keyboard Report.
    ///
    /// Computes set differences between current and previous keys to fire:
    /// - `pressed: true` events for newly detected key usages.
    /// - `pressed: false` events for keys that were released.
    pub fn process_report(&mut self, report: &[u8; 8]) {
        let modifiers = report[0];
        let keys = [
            report[2], report[3], report[4], report[5], report[6], report[7],
        ];

        // Ignore USB HID ErrorRollOver (0x01) phantom reports so prev_keys isn't clobbered
        if keys[0] == 0x01 {
            return;
        }

        let shift = (modifiers & 0x22) != 0; // Left Shift (0x02) or Right Shift (0x20)
        let ctrl = (modifiers & 0x11) != 0;  // Left Ctrl (0x01) or Right Ctrl (0x10)

        // Detect newly pressed keys (present in current keys, but absent in prev_keys)
        for (idx, &key) in keys.iter().enumerate() {
            if key == 0 || keys[..idx].contains(&key) || self.prev_keys.contains(&key) {
                continue;
            }

            // CapsLock (USB HID usage 0x39)
            if key == 0x39 {
                self.caps_lock = !self.caps_lock;
                continue;
            }

            // Check for multi-byte ANSI navigation / arrow sequences first
            if let Some(seq) = hid_usage_to_seq(key) {
                if let Some(mut q) = USB_CHAR_QUEUE.try_lock() {
                    for ch in seq.chars() {
                        q.push(ch);
                    }
                }
                INPUT_QUEUE.try_push(InputEvent::Key {
                    scancode: key,
                    character: seq.chars().next(),
                    pressed: true,
                });
                continue;
            }

            // Check for F4 (USB HID usage 0x3D) or single character
            let ch = if key == 0x3D && ctrl {
                Some('\x14') // Ctrl+F4 shortcut sentinel (DC4 = 0x14)
            } else if key == 0x3D {
                Some('\u{F004}')
            } else {
                hid_usage_to_char_with_mods(key, shift, ctrl, self.caps_lock)
            };

            if let Some(ch) = ch {
                // Buffer character for interactive shell
                if let Some(mut q) = USB_CHAR_QUEUE.try_lock() {
                    q.push(ch);
                }

                // Push to Desktop Window Manager input queue
                INPUT_QUEUE.try_push(InputEvent::Key {
                    scancode: key,
                    character: Some(ch),
                    pressed: true,
                });
            }
        }

        // Detect released keys
        for &old_key in &self.prev_keys {
            if old_key != 0 && !keys.contains(&old_key) {
                let ch = hid_usage_to_char_with_mods(old_key, shift, ctrl, self.caps_lock);
                INPUT_QUEUE.try_push(InputEvent::Key {
                    scancode: old_key,
                    character: ch,
                    pressed: false,
                });
            }
        }

        self.prev_modifiers = modifiers;
        self.prev_keys = keys;
    }
}

/// State tracker for USB Mouse Boot Protocol reports.
#[derive(Clone, Copy, Debug, Default)]
pub struct UsbMouseState {
    /// Button bitmask from the previous report.
    pub prev_buttons: u8,
}

impl UsbMouseState {
    /// Creates a new mouse state tracker with all buttons unpressed.
    pub const fn new() -> Self {
        Self { prev_buttons: 0 }
    }

    /// Processes a standard 3-byte or 4-byte USB Boot Protocol Mouse Report.
    ///
    /// Updates cursor position on screen and detects button press and release transitions.
    pub fn process_report(&mut self, report: &[u8]) {
        if report.len() < 3 {
            return;
        }

        let buttons = report[0];
        let dx = (report[1] as i8) as isize;
        let dy = (report[2] as i8) as isize;

        // Move cursor via global MOUSE state (use try_lock so IRQ polling never deadlocks)
        if let Some(mut mouse) = MOUSE.try_lock() {
            mouse.move_relative(dx, dy);

            let x = mouse.x;
            let y = mouse.y;

            // Check button state transitions
            let check_btn = |mask: u8, btn: MouseButton, prev: u8, curr: u8| {
                let was_down = (prev & mask) != 0;
                let is_down = (curr & mask) != 0;
                if !was_down && is_down {
                    INPUT_QUEUE.try_push(InputEvent::MouseDown { button: btn, x, y });
                } else if was_down && !is_down {
                    INPUT_QUEUE.try_push(InputEvent::MouseUp { button: btn, x, y });
                }
            };

            check_btn(0x01, MouseButton::Left, self.prev_buttons, buttons);
            check_btn(0x02, MouseButton::Right, self.prev_buttons, buttons);
            check_btn(0x04, MouseButton::Middle, self.prev_buttons, buttons);

            mouse.left_pressed = (buttons & 0x01) != 0;
            mouse.right_pressed = (buttons & 0x02) != 0;
            mouse.middle_pressed = (buttons & 0x04) != 0;
        }

        self.prev_buttons = buttons;
    }
}

/// Global USB keyboard state tracker.
pub static USB_KEYBOARD: Spinlock<UsbKeyboardState> = Spinlock::new(UsbKeyboardState::new());
/// Global USB mouse state tracker.
pub static USB_MOUSE: Spinlock<UsbMouseState> = Spinlock::new(UsbMouseState::new());

/// Returns true if an unread character is waiting in the USB keyboard RX ring.
pub fn has_data() -> bool {
    USB_CHAR_QUEUE.try_lock().map_or(false, |q| !q.is_empty())
}

/// Reads a pending character from the USB keyboard input queue, if one is available.
pub fn read_char() -> Option<char> {
    USB_CHAR_QUEUE.lock().pop()
}

/// Translates USB HID navigation/arrow key usage IDs to ANSI escape sequences.
pub fn hid_usage_to_seq(usage: u8) -> Option<&'static str> {
    match usage {
        0x4A => Some("\x1b[H"),  // Home
        0x4B => Some("\x1b[5~"), // Page Up
        0x4C => Some("\x1b[3~"), // Delete Forward
        0x4D => Some("\x1b[F"),  // End
        0x4E => Some("\x1b[6~"), // Page Down
        0x4F => Some("\x1b[C"),  // Right Arrow
        0x50 => Some("\x1b[D"),  // Left Arrow
        0x51 => Some("\x1b[B"),  // Down Arrow
        0x52 => Some("\x1b[A"),  // Up Arrow
        0x58 => Some("\n"),      // Keypad Enter
        _ => None,
    }
}

/// Translates a standard USB HID Keyboard Usage ID to its corresponding ASCII character,
/// accounting for `shift`, `ctrl`, and `caps_lock` modifier states.
pub fn hid_usage_to_char_with_mods(usage: u8, shift: bool, ctrl: bool, caps_lock: bool) -> Option<char> {
    if ctrl {
        return match usage {
            0x04..=0x1D => Some(((usage - 0x04) + 1) as char), // Ctrl+A..Z -> 0x01..0x1A
            0x28 => Some('\n'),                                // Enter
            0x29 => Some('\x1B'),                              // Esc
            0x2A => Some('\x08'),                              // Backspace
            0x2B => Some('\t'),                                // Tab
            0x2C => Some(' '),                                 // Space
            0x2F => Some('\x1B'),                              // Ctrl+[
            0x31 => Some('\x1C'),                              // Ctrl+\
            0x30 => Some('\x1D'),                              // Ctrl+]
            0x23 => Some('\x1E'),                              // Ctrl+6 / ^
            0x2D => Some('\x1F'),                              // Ctrl+- / _
            _ => None,
        };
    }

    match usage {
        // Letters A-Z (Shift XOR CapsLock)
        0x04..=0x1D => {
            let base = if shift ^ caps_lock { b'A' } else { b'a' };
            Some((base + (usage - 0x04)) as char)
        }
        _ => hid_usage_to_char(usage, shift),
    }
}

/// Translates a standard USB HID Keyboard Usage ID to its corresponding ASCII character.
///
/// Handles letters, numerical digits, control keys (Enter, Esc, Backspace, Tab, Space),
/// and punctuation symbols, accounting for the `shift` modifier state.
pub fn hid_usage_to_char(usage: u8, shift: bool) -> Option<char> {
    match usage {
        // Letters A-Z
        0x04..=0x1D => {
            let base = if shift { b'A' } else { b'a' };
            Some((base + (usage - 0x04)) as char)
        }
        // Numbers 1-9, 0
        0x1E => Some(if shift { '!' } else { '1' }),
        0x1F => Some(if shift { '@' } else { '2' }),
        0x20 => Some(if shift { '#' } else { '3' }),
        0x21 => Some(if shift { '$' } else { '4' }),
        0x22 => Some(if shift { '%' } else { '5' }),
        0x23 => Some(if shift { '^' } else { '6' }),
        0x24 => Some(if shift { '&' } else { '7' }),
        0x25 => Some(if shift { '*' } else { '8' }),
        0x26 => Some(if shift { '(' } else { '9' }),
        0x27 => Some(if shift { ')' } else { '0' }),

        // Control characters
        0x28 => Some('\n'),   // Enter / Return
        0x29 => Some('\x1B'), // Escape
        0x2A => Some('\x08'), // Backspace
        0x2B => Some('\t'),   // Tab
        0x2C => Some(' '),    // Space

        // Symbols
        0x2D => Some(if shift { '_' } else { '-' }),
        0x2E => Some(if shift { '+' } else { '=' }),
        0x2F => Some(if shift { '{' } else { '[' }),
        0x30 => Some(if shift { '}' } else { ']' }),
        0x31 => Some(if shift { '|' } else { '\\' }),
        0x33 => Some(if shift { ':' } else { ';' }),
        0x34 => Some(if shift { '"' } else { '\'' }),
        0x35 => Some(if shift { '~' } else { '`' }),
        0x36 => Some(if shift { '<' } else { ',' }),
        0x37 => Some(if shift { '>' } else { '.' }),
        0x38 => Some(if shift { '?' } else { '/' }),

        _ => None,
    }
}

/// Runs automated unit tests on USB HID keyboard report decoding (`CapsLock`, `Ctrl+<letter>`,
/// ANSI arrow sequences, intra-report deduplication, and ErrorRollOver handling).
pub fn run_hid_self_tests() {
    let mut kbd = UsbKeyboardState::new();

    // 1. CapsLock toggle + letter 'a' -> 'A', then toggle off -> 'a'
    kbd.process_report(&[0, 0, 0x39, 0, 0, 0, 0, 0]); // CapsLock press
    kbd.process_report(&[0, 0, 0, 0, 0, 0, 0, 0]);    // Release
    kbd.process_report(&[0, 0, 0x04, 0, 0, 0, 0, 0]); // 'a' with CapsLock -> 'A'
    assert_eq!(read_char(), Some('A'), "USB HID CapsLock should produce 'A'");
    kbd.process_report(&[0, 0, 0, 0, 0, 0, 0, 0]);

    // Shift + CapsLock -> lowercase 'a'
    kbd.process_report(&[0x02, 0, 0x04, 0, 0, 0, 0, 0]); // Left Shift + 'a'
    assert_eq!(read_char(), Some('a'), "USB HID Shift+CapsLock should produce 'a'");
    kbd.process_report(&[0, 0, 0, 0, 0, 0, 0, 0]);

    // CapsLock off
    kbd.process_report(&[0, 0, 0x39, 0, 0, 0, 0, 0]);
    kbd.process_report(&[0, 0, 0, 0, 0, 0, 0, 0]);

    // 2. Ctrl+C -> \x03, Ctrl+D -> \x04, Ctrl+L -> \x0c
    kbd.process_report(&[0x01, 0, 0x06, 0, 0, 0, 0, 0]); // Left Ctrl + 'c'
    assert_eq!(read_char(), Some('\x03'), "USB HID Ctrl+C should produce \\x03");
    kbd.process_report(&[0x01, 0, 0x07, 0, 0, 0, 0, 0]); // Left Ctrl + 'd'
    assert_eq!(read_char(), Some('\x04'), "USB HID Ctrl+D should produce \\x04");
    kbd.process_report(&[0x10, 0, 0x0F, 0, 0, 0, 0, 0]); // Right Ctrl + 'l'
    assert_eq!(read_char(), Some('\x0c'), "USB HID Ctrl+L should produce \\x0c");
    kbd.process_report(&[0, 0, 0, 0, 0, 0, 0, 0]);

    // 3. Up Arrow (0x52) -> "\x1b[A" and intra-report duplicate suppression
    kbd.process_report(&[0, 0, 0x52, 0x52, 0, 0, 0, 0]);
    assert_eq!(read_char(), Some('\x1b'));
    assert_eq!(read_char(), Some('['));
    assert_eq!(read_char(), Some('A'));
    assert_eq!(read_char(), None, "Duplicate usage in same report must be ignored");

    // 4. ErrorRollOver (0x01) must not clobber prev_keys
    kbd.process_report(&[0, 0, 0x04, 0, 0, 0, 0, 0]); // 'a' held
    assert_eq!(read_char(), Some('a'));
    kbd.process_report(&[0, 0, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01]); // ErrorRollOver
    kbd.process_report(&[0, 0, 0x04, 0, 0, 0, 0, 0]); // 'a' still held
    assert_eq!(read_char(), None, "ErrorRollOver must not cause duplicate 'a'");

    // Clean up any queued GUI InputEvents generated during the test
    INPUT_QUEUE.drain_into(|_| {});
}
