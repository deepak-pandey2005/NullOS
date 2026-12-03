//! # Intel 8042 PS/2 Keyboard and Mouse Controller Driver
//!
//! ## Overview
//! The Intel 8042 Keyboard Controller (KBC) manages legacy PS/2 user input devices on x86_64 PCs.
//! It interfaces via two primary I/O ports:
//! - **Data Port (`0x60`)**: Reads incoming scan codes / mouse packets; writes device commands.
//! - **Status & Command Port (`0x64`)**: Reads status register; writes controller commands.
//!
//! ## Hardware Status Flags (Port 0x64):
//! - Bit 0 (`0x01`): Output Buffer Full (OBF) - Data is available to read from Port `0x60`.
//! - Bit 1 (`0x02`): Input Buffer Full (IBF) - Controller is busy processing previous command.
//! - Bit 5 (`0x20`): Auxiliary Device Output Buffer Full (AUX) - Data at Port `0x60` originated
//!   from the 2nd PS/2 port (PS/2 Mouse) rather than the keyboard.
//!
//! ## Scan Code Set 1 Protocol:
//! - **Make Codes (Key Down)**: Value in `0x01..0x7F` (bit 7 is 0).
//! - **Break Codes (Key Up)**: Value has bit 7 set (`make_code | 0x80`).
//! - **Extended Scancodes**: Prefixed with escape byte `0xE0` (e.g. right Alt, right Ctrl, multimedia keys).
//! - **Modifier Logic**: Letters evaluate `shift ^ caps_lock`. Numbers and symbols evaluate `shift` only.
//!
//! // TODO(phase12-m31-mouse): Implement PS/2 Auxiliary Mouse Driver:
//! // 1. Enable 2nd PS/2 port (auxiliary mouse device) via 8042 command 0xA8.
//! // 2. Enable IRQ12 interrupt delivery via Local APIC / IOAPIC (IDT Vector 0x2C).
//! // 3. Decode 3-byte mouse packets: byte 0 flags (buttons, sign bits), byte 1 (X delta), byte 2 (Y delta).
//! // 4. Dispatch mouse position updates to the graphical window canvas and cursor overlay.

use crate::println;
use crate::sync::Spinlock;

/// I/O Port Addresses for 8042 PS/2 Controller
const DATA_PORT: u16 = 0x60;
const STATUS_PORT: u16 = 0x64;
const COMMAND_PORT: u16 = 0x64;

/// Status Register Flags (Port 0x64)
const STATUS_OUTPUT_BUFFER_FULL: u8 = 0x01; // Bit 0: 1 = data ready to read from port 0x60
const STATUS_INPUT_BUFFER_FULL: u8 = 0x02;  // Bit 1: 1 = controller busy, do not write yet

/// 8042 Controller Commands (Port 0x64)
const CMD_ENABLE_FIRST_PORT: u8 = 0xAE;     // Enable PS/2 keyboard interface

/// Read a single byte from an x86_64 I/O port.
#[inline]
unsafe fn inb(port: u16) -> u8 {
    let value: u8;
    unsafe {
        core::arch::asm!(
            "in al, dx",
            in("dx") port,
            out("al") value,
            options(nomem, nostack),
        );
    }
    value
}

/// Write a single byte to an x86_64 I/O port.
#[inline]
unsafe fn outb(port: u16, val: u8) {
    unsafe {
        core::arch::asm!(
            "out dx, al",
            in("dx") port,
            in("al") val,
            options(nomem, nostack),
        );
    }
}

/// Decoded key output from a PS/2 scan code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyOutput {
    Char(char),
    Seq(&'static str),
}

/// Internal modifier and typematic tracking state for Scan Code Set 1 decoding.
#[derive(Debug, Clone, Copy)]
pub struct KeyboardState {
    pub shift: bool,
    pub caps_lock: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub extended: bool,
    pressed: u128,
    ext_pressed: u128,
    last_repeat_key: u16,
    last_repeat_us: u64,
    repeat_started: bool,
}

const TYPEMATIC_INITIAL_DELAY_US: u64 = 400_000;
const TYPEMATIC_REPEAT_INTERVAL_US: u64 = 50_000;

impl KeyboardState {
    pub const fn new() -> Self {
        Self {
            shift: false,
            caps_lock: false,
            ctrl: false,
            alt: false,
            extended: false,
            pressed: 0,
            ext_pressed: 0,
            last_repeat_key: 0xFFFF,
            last_repeat_us: 0,
            repeat_started: false,
        }
    }

    /// Processes a single raw scan code and updates state, returning an ASCII
    /// character if a printable or control key event occurred.
    pub fn process_scancode(&mut self, scancode: u8) -> Option<char> {
        match self.process_scancode_output(scancode, None) {
            Some(KeyOutput::Char(c)) => Some(c),
            Some(KeyOutput::Seq(s)) => s.chars().next(),
            None => None,
        }
    }

    /// Processes a single raw scan code with optional monotonic microsecond timestamp
    /// for typematic/duplicate keystroke suppression, returning either a single `char`
    /// or an ANSI escape sequence.
    pub fn process_scancode_output(&mut self, scancode: u8, now_us: Option<u64>) -> Option<KeyOutput> {
        // Handle extended prefix (0xE0)
        if scancode == 0xE0 {
            self.extended = true;
            return None;
        }

        let is_extended = self.extended;
        self.extended = false;

        // Check for Break code (Key Release: bit 7 set)
        if (scancode & 0x80) != 0 {
            let make_code = scancode & 0x7F;
            let bit = 1u128 << make_code;
            if is_extended {
                self.ext_pressed &= !bit;
            } else {
                self.pressed &= !bit;
            }
            let key_id = ((is_extended as u16) << 8) | (make_code as u16);
            if self.last_repeat_key == key_id {
                self.last_repeat_key = 0xFFFF;
                self.repeat_started = false;
            }

            if is_extended {
                match make_code {
                    0x1D => self.ctrl = false, // Right Ctrl release
                    0x38 => self.alt = false,  // Right Alt release
                    _ => {}
                }
            } else {
                match make_code {
                    0x2A | 0x36 => self.shift = false, // Left / Right Shift released
                    0x1D => self.ctrl = false,         // Ctrl released
                    0x38 => self.alt = false,          // Alt released
                    _ => {}
                }
            }
            return None;
        }

        // Typematic / duplicate make-code filtering when timestamp is provided
        let make_code = scancode & 0x7F;
        let bit = 1u128 << make_code;
        let key_id = ((is_extended as u16) << 8) | (make_code as u16);
        let is_modifier_or_lock = (!is_extended && matches!(make_code, 0x2A | 0x36 | 0x1D | 0x38 | 0x3A))
            || (is_extended && matches!(make_code, 0x1D | 0x38));

        if let Some(t) = now_us {
            let already_pressed = if is_extended {
                (self.ext_pressed & bit) != 0
            } else {
                (self.pressed & bit) != 0
            };

            if already_pressed {
                if is_modifier_or_lock || self.last_repeat_key != key_id {
                    return None;
                }
                let elapsed = t.saturating_sub(self.last_repeat_us);
                if !self.repeat_started {
                    if elapsed < TYPEMATIC_INITIAL_DELAY_US {
                        return None;
                    }
                    self.repeat_started = true;
                    self.last_repeat_us = t;
                } else {
                    if elapsed < TYPEMATIC_REPEAT_INTERVAL_US {
                        return None;
                    }
                    self.last_repeat_us = t;
                }
            } else {
                if is_extended {
                    self.ext_pressed |= bit;
                } else {
                    self.pressed |= bit;
                }
                if !is_modifier_or_lock {
                    self.last_repeat_key = key_id;
                    self.last_repeat_us = t;
                    self.repeat_started = false;
                }
            }
        }

        // Handle extended Make codes (0xE0 prefix)
        if is_extended {
            return match make_code {
                0x1D => { self.ctrl = true; None }              // Right Ctrl press
                0x38 => { self.alt = true; None }               // Right Alt press
                0x48 => Some(KeyOutput::Seq("\x1b[A")),         // Up Arrow
                0x50 => Some(KeyOutput::Seq("\x1b[B")),         // Down Arrow
                0x4D => Some(KeyOutput::Seq("\x1b[C")),         // Right Arrow
                0x4B => Some(KeyOutput::Seq("\x1b[D")),         // Left Arrow
                0x47 => Some(KeyOutput::Seq("\x1b[H")),         // Home
                0x4F => Some(KeyOutput::Seq("\x1b[F")),         // End
                0x53 => Some(KeyOutput::Seq("\x1b[3~")),        // Delete
                0x49 => Some(KeyOutput::Seq("\x1b[5~")),        // Page Up
                0x51 => Some(KeyOutput::Seq("\x1b[6~")),        // Page Down
                0x1C => Some(KeyOutput::Char('\n')),            // Keypad Enter
                0x35 => Some(KeyOutput::Char('/')),             // Keypad /
                _ => None,
            };
        }

        // Handle standard Make codes (bit 7 clear)
        match make_code {
            0x2A | 0x36 => {
                self.shift = true;
                None
            }
            0x1D => {
                self.ctrl = true;
                None
            }
            0x38 => {
                self.alt = true;
                None
            }
            0x3A => {
                // CapsLock toggles state
                self.caps_lock = !self.caps_lock;
                None
            }
            0x3E => {
                // F4 key (make code 0x3E)
                if self.ctrl {
                    Some(KeyOutput::Char('\x14'))
                } else {
                    Some(KeyOutput::Char('\u{F004}'))
                }
            }
            0x1C => Some(KeyOutput::Char('\n')),     // Enter
            0x0E => Some(KeyOutput::Char('\x08')),   // Backspace
            0x0F => Some(KeyOutput::Char('\t')),     // Tab
            0x01 => Some(KeyOutput::Char('\x1B')),   // Escape
            0x39 => Some(KeyOutput::Char(' ')),      // Spacebar
            // Printable & Ctrl+<key> characters
            code => self.translate_printable(code).map(KeyOutput::Char),
        }
    }

    /// Maps standard Scan Code Set 1 make codes to ASCII characters.
    fn translate_printable(&self, code: u8) -> Option<char> {
        let is_uppercase = self.shift ^ self.caps_lock;

        // Letters
        let letter = match code {
            0x1E => Some('a'),
            0x30 => Some('b'),
            0x2E => Some('c'),
            0x20 => Some('d'),
            0x12 => Some('e'),
            0x21 => Some('f'),
            0x22 => Some('g'),
            0x23 => Some('h'),
            0x17 => Some('i'),
            0x24 => Some('j'),
            0x25 => Some('k'),
            0x26 => Some('l'),
            0x32 => Some('m'),
            0x31 => Some('n'),
            0x18 => Some('o'),
            0x19 => Some('p'),
            0x10 => Some('q'),
            0x13 => Some('r'),
            0x1F => Some('s'),
            0x14 => Some('t'),
            0x16 => Some('u'),
            0x2F => Some('v'),
            0x11 => Some('w'),
            0x2D => Some('x'),
            0x15 => Some('y'),
            0x2C => Some('z'),
            _ => None,
        };

        if let Some(ch) = letter {
            if self.ctrl {
                return Some((((ch as u8) - b'a') + 1) as char);
            }
            return if is_uppercase {
                Some(ch.to_ascii_uppercase())
            } else {
                Some(ch)
            };
        }

        if self.ctrl {
            return match code {
                0x1A => Some('\x1B'), // Ctrl+[
                0x2B => Some('\x1C'), // Ctrl+\
                0x1B => Some('\x1D'), // Ctrl+]
                0x07 => Some('\x1E'), // Ctrl+^ / Ctrl+6
                0x0C => Some('\x1F'), // Ctrl+_ / Ctrl+-
                _ => None,
            };
        }

        // Numbers & Symbols (affected only by shift, not caps lock)
        let symbol = if self.shift {
            match code {
                0x02 => Some('!'),
                0x03 => Some('@'),
                0x04 => Some('#'),
                0x05 => Some('$'),
                0x06 => Some('%'),
                0x07 => Some('^'),
                0x08 => Some('&'),
                0x09 => Some('*'),
                0x0A => Some('('),
                0x0B => Some(')'),
                0x0C => Some('_'),
                0x0D => Some('+'),
                0x1A => Some('{'),
                0x1B => Some('}'),
                0x27 => Some(':'),
                0x28 => Some('"'),
                0x29 => Some('~'),
                0x2B => Some('|'),
                0x33 => Some('<'),
                0x34 => Some('>'),
                0x35 => Some('?'),
                _ => None,
            }
        } else {
            match code {
                0x02 => Some('1'),
                0x03 => Some('2'),
                0x04 => Some('3'),
                0x05 => Some('4'),
                0x06 => Some('5'),
                0x07 => Some('6'),
                0x08 => Some('7'),
                0x09 => Some('8'),
                0x0A => Some('9'),
                0x0B => Some('0'),
                0x0C => Some('-'),
                0x0D => Some('='),
                0x1A => Some('['),
                0x1B => Some(']'),
                0x27 => Some(';'),
                0x28 => Some('\''),
                0x29 => Some('`'),
                0x2B => Some('\\'),
                0x33 => Some(','),
                0x34 => Some('.'),
                0x35 => Some('/'),
                _ => None,
            }
        };

        symbol
    }
}

/// Fixed-capacity ring buffer for decoded keyboard characters (zero heap allocation).
pub struct CharRing<const N: usize> {
    buf: [char; N],
    head: usize,
    tail: usize,
    len: usize,
}

impl<const N: usize> CharRing<N> {
    pub const fn new() -> Self {
        Self {
            buf: ['\0'; N],
            head: 0,
            tail: 0,
            len: 0,
        }
    }

    pub fn push(&mut self, ch: char) {
        if self.len < N {
            self.buf[self.tail] = ch;
            self.tail = (self.tail + 1) % N;
            self.len += 1;
        } else {
            // Overwrite oldest character on overflow so newest input isn't lost
            self.buf[self.tail] = ch;
            self.tail = (self.tail + 1) % N;
            self.head = (self.head + 1) % N;
        }
    }

    pub fn pop(&mut self) -> Option<char> {
        if self.len == 0 {
            return None;
        }
        let ch = self.buf[self.head];
        self.head = (self.head + 1) % N;
        self.len -= 1;
        Some(ch)
    }

    pub fn peek(&self) -> Option<char> {
        if self.len == 0 {
            None
        } else {
            Some(self.buf[self.head])
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// Global synchronized keyboard decoder state.
pub static KEYBOARD: Spinlock<KeyboardState> = Spinlock::new(KeyboardState::new());

/// Global RX ring buffer for decoded PS/2 keyboard characters.
pub static KBD_RX_RING: Spinlock<CharRing<256>> = Spinlock::new(CharRing::new());

/// Checks if an unread keyboard byte is pending in the PS/2 controller output buffer
/// (excluding auxiliary mouse bytes where bit 5 `0x20` is set).
#[inline]
fn has_hw_data() -> bool {
    unsafe {
        let status = inb(STATUS_PORT);
        (status & 0x21) == STATUS_OUTPUT_BUFFER_FULL
    }
}

/// Checks if an unread decoded character is available in the keyboard RX ring
/// (draining any pending PS/2 scancodes first via `poll_try`).
#[inline]
pub fn has_data() -> bool {
    poll_try();
    KBD_RX_RING.try_lock().map_or(false, |ring| !ring.is_empty())
}

/// Drains pending bytes from PS/2 port 0x60 into `KBD_RX_RING` (or `MOUSE`) using `try_lock`
/// so it is safe to call from the APIC timer IRQ handler without deadlocking.
pub fn poll_try() {
    for _ in 0..64 {
        let status = unsafe { inb(STATUS_PORT) };
        if (status & STATUS_OUTPUT_BUFFER_FULL) == 0 {
            break;
        }
        let is_mouse = (status & 0x20) != 0;
        if is_mouse {
            let Some(mut mouse) = crate::graphics::mouse::MOUSE.try_lock() else {
                break;
            };
            let byte = unsafe { inb(DATA_PORT) };
            mouse.process_byte(byte);
        } else {
            let Some(mut kbd) = KEYBOARD.try_lock() else {
                break;
            };
            let Some(mut ring) = KBD_RX_RING.try_lock() else {
                break;
            };
            let byte = unsafe { inb(DATA_PORT) };
            let now_us = crate::perf::tsc::uptime_us();
            match kbd.process_scancode_output(byte, Some(now_us)) {
                Some(KeyOutput::Char(ch)) => ring.push(ch),
                Some(KeyOutput::Seq(seq)) => {
                    for ch in seq.chars() {
                        ring.push(ch);
                    }
                }
                None => {}
            }
        }
    }
}

/// Reads a byte from port 0x60 and indicates whether it originated from the mouse (true) or keyboard (false).
pub fn read_port60() -> Option<(bool, u8)> {
    unsafe {
        let status = inb(STATUS_PORT);
        if (status & STATUS_OUTPUT_BUFFER_FULL) != 0 {
            let is_mouse = (status & 0x20) != 0;
            let data = inb(DATA_PORT);
            Some((is_mouse, data))
        } else {
            None
        }
    }
}

/// Reads a raw scan code from the PS/2 controller data port, or returns `None`
/// if no key event is currently waiting.
#[allow(dead_code)]
pub fn read_scancode() -> Option<u8> {
    if let Some((is_mouse, byte)) = read_port60() {
        if !is_mouse {
            return Some(byte);
        }
    }
    None
}

/// Polls for an available scan code and returns the next buffered ASCII/control character.
///
/// Returns `Some(char)` if a valid key or control character was pressed.
pub fn read_char() -> Option<char> {
    poll_try();
    KBD_RX_RING.lock().pop()
}

/// Checks if the next pending character in `KBD_RX_RING` equals `target`, and if so consumes it.
pub fn try_consume_char(target: char) -> bool {
    poll_try();
    let mut ring = KBD_RX_RING.lock();
    if ring.peek() == Some(target) {
        ring.pop();
        true
    } else {
        false
    }
}

/// Enables the PS/2 2nd port (auxiliary mouse device) on the 8042 controller.
pub fn enable_mouse() {
    unsafe {
        wait_for_input_buffer();
        outb(COMMAND_PORT, 0xA8); // Enable 2nd PS/2 port

        wait_for_input_buffer();
        outb(COMMAND_PORT, 0xD4); // Route next byte to mouse

        wait_for_input_buffer();
        outb(DATA_PORT, 0xF4);    // Enable data reporting

        for _ in 0..10_000 {
            if has_hw_data() {
                let _ = inb(DATA_PORT);
                break;
            }
        }
    }
}

/// Waits until the PS/2 controller input buffer is empty and ready to receive a command.
fn wait_for_input_buffer() {
    for _ in 0..100_000 {
        let status = unsafe { inb(STATUS_PORT) };
        if (status & STATUS_INPUT_BUFFER_FULL) == 0 {
            break;
        }
        core::hint::spin_loop();
    }
}

/// Initializes the PS/2 8042 Keyboard Controller.
///
/// 1. Flushes any residual or stale scan codes from the controller output buffer.
/// 2. Enables the first PS/2 port (keyboard interface).
pub fn init() {
    println!("----------------------------------------");
    println!(" [KEYBOARD] Initializing PS/2 Controller");
    println!("----------------------------------------");

    // Flush any pending data in the output buffer (up to 32 bytes)
    for _ in 0..32 {
        if has_hw_data() {
            unsafe {
                let _ = inb(DATA_PORT);
            }
        } else {
            break;
        }
    }

    // Wait for input buffer to clear, then enable first PS/2 port
    wait_for_input_buffer();
    unsafe {
        outb(COMMAND_PORT, CMD_ENABLE_FIRST_PORT);
    }

    println!("[KEYBOARD] Intel 8042 PS/2 Keyboard Driver active (Scan Code Set 1).");
}

/// Runs automated verification tests on the Scan Code Set 1 decoder and state machine.
pub fn run_self_tests() {
    println!("[KEYBOARD] Running PS/2 keyboard verification self-tests...");

    let mut state = KeyboardState::new();

    // Test 1: Simple lowercase letter 'a' (make code 0x1E)
    let c = state.process_scancode(0x1E);
    assert_eq!(c, Some('a'), "Expected 'a'");

    // Test 2: Shift + 'a' -> 'A'
    state.process_scancode(0x2A); // Left Shift press
    let c = state.process_scancode(0x1E);
    assert_eq!(c, Some('A'), "Expected 'A' with Shift held");

    // Test 3: Shift release -> 'a'
    state.process_scancode(0xAA); // Left Shift release (0x2A | 0x80)
    let c = state.process_scancode(0x1E);
    assert_eq!(c, Some('a'), "Expected 'a' after Shift released");

    // Test 4: CapsLock toggle -> 'A'
    state.process_scancode(0x3A); // CapsLock make
    let c = state.process_scancode(0x1E);
    assert_eq!(c, Some('A'), "Expected 'A' with CapsLock on");

    // Test 5: Number key '1' (0x02) and Shift + '1' -> '!'
    state.process_scancode(0x3A); // CapsLock off
    let c = state.process_scancode(0x02);
    assert_eq!(c, Some('1'), "Expected '1'");
    state.process_scancode(0x2A); // Shift press
    let c = state.process_scancode(0x02);
    assert_eq!(c, Some('!'), "Expected '!' with Shift");
    state.process_scancode(0xAA); // Shift release

    // Test 6: Control keys: Enter (0x1C), Backspace (0x0E), Space (0x39)
    assert_eq!(state.process_scancode(0x1C), Some('\n'), "Expected newline for Enter");
    assert_eq!(state.process_scancode(0x0E), Some('\x08'), "Expected backspace for 0x0E");
    assert_eq!(state.process_scancode(0x39), Some(' '), "Expected space for 0x39");

    // Test 7: Ctrl+<letter> (Ctrl+C -> \x03, Ctrl+D -> \x04, Ctrl+L -> \x0c)
    state.process_scancode(0x1D); // Left Ctrl press
    assert_eq!(state.process_scancode(0x2E), Some('\x03'), "Expected Ctrl+C -> \\x03");
    assert_eq!(state.process_scancode(0x20), Some('\x04'), "Expected Ctrl+D -> \\x04");
    assert_eq!(state.process_scancode(0x26), Some('\x0c'), "Expected Ctrl+L -> \\x0c");
    state.process_scancode(0x9D); // Left Ctrl release

    // Test 8: Extended Arrow keys -> ANSI escape sequences
    state.process_scancode_output(0xE0, None);
    assert_eq!(state.process_scancode_output(0x48, None), Some(KeyOutput::Seq("\x1b[A")));
    state.process_scancode_output(0xE0, None);
    assert_eq!(state.process_scancode_output(0x50, None), Some(KeyOutput::Seq("\x1b[B")));
    state.process_scancode_output(0xE0, None);
    assert_eq!(state.process_scancode_output(0x4D, None), Some(KeyOutput::Seq("\x1b[C")));
    state.process_scancode_output(0xE0, None);
    assert_eq!(state.process_scancode_output(0x4B, None), Some(KeyOutput::Seq("\x1b[D")));

    // Test 9: PS/2 typematic/duplicate keystroke suppression & break reset
    let mut tstate = KeyboardState::new();
    assert_eq!(tstate.process_scancode_output(0x26, Some(100_000)), Some(KeyOutput::Char('l')));
    // Duplicate make within <400ms must be suppressed
    assert_eq!(tstate.process_scancode_output(0x26, Some(150_000)), None);
    assert_eq!(tstate.process_scancode_output(0x26, Some(300_000)), None);
    // After break code, next press is immediate
    assert_eq!(tstate.process_scancode_output(0xA6, Some(310_000)), None);
    assert_eq!(tstate.process_scancode_output(0x26, Some(320_000)), Some(KeyOutput::Char('l')));
    // Long hold (>=400ms) repeats cleanly
    assert_eq!(tstate.process_scancode_output(0x26, Some(750_000)), Some(KeyOutput::Char('l')));

    println!("[KEYBOARD] All PS/2 keyboard self-tests passed successfully!");
}
