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

/// Internal modifier tracking state for Scan Code Set 1 decoding.
#[derive(Debug, Clone, Copy)]
pub struct KeyboardState {
    pub shift: bool,
    pub caps_lock: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub extended: bool,
}

impl KeyboardState {
    pub const fn new() -> Self {
        Self {
            shift: false,
            caps_lock: false,
            ctrl: false,
            alt: false,
            extended: false,
        }
    }

    /// Processes a single raw scan code and updates state, returning an ASCII
    /// character if a printable or control key event occurred.
    pub fn process_scancode(&mut self, scancode: u8) -> Option<char> {
        // Handle extended prefix (0xE0)
        if scancode == 0xE0 {
            self.extended = true;
            return None;
        }

        // If extended sequence active
        if self.extended {
            self.extended = false;
            // Handled extended release or special keys
            match scancode {
                0x1D => { self.ctrl = true; return None; }       // Right Ctrl press
                0x9D => { self.ctrl = false; return None; }      // Right Ctrl release
                0x38 => { self.alt = true; return None; }        // Right Alt press
                0xB8 => { self.alt = false; return None; }       // Right Alt release
                0x48 => return Some('\x10'),                     // Up Arrow (mapped to DLE 0x10)
                0x50 => return Some('\x0E'),                     // Down Arrow (mapped to SO 0x0E)
                0x4B => return Some('\x02'),                     // Left Arrow (mapped to STX 0x02)
                0x4D => return Some('\x06'),                     // Right Arrow (mapped to ACK 0x06)
                _ => return None,
            }
        }

        // Check for Break code (Key Release: bit 7 set)
        if (scancode & 0x80) != 0 {
            let make_code = scancode & 0x7F;
            match make_code {
                0x2A | 0x36 => self.shift = false, // Left / Right Shift released
                0x1D => self.ctrl = false,         // Ctrl released
                0x38 => self.alt = false,          // Alt released
                _ => {}
            }
            return None;
        }

        // Handle Make codes (Key Press: bit 7 clear)
        match scancode {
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
                // If Ctrl is held down, return a dedicated sentinel for Ctrl+F4: '\x14' (DC4 = 0x14)
                if self.ctrl {
                    Some('\x14')
                } else {
                    Some('\u{F004}') // Unicode private use area for F4
                }
            }
            0x1C => Some('\n'),     // Enter
            0x0E => Some('\x08'),   // Backspace
            0x0F => Some('\t'),     // Tab
            0x01 => Some('\x1B'),   // Escape
            0x39 => Some(' '),      // Spacebar
            // Printable characters
            code => self.translate_printable(code),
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
            return if is_uppercase {
                Some(ch.to_ascii_uppercase())
            } else {
                Some(ch)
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

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// Global synchronized keyboard decoder state.
pub static KEYBOARD: Spinlock<KeyboardState> = Spinlock::new(KeyboardState::new());

/// Global RX ring buffer for decoded PS/2 keyboard characters.
pub static KBD_RX_RING: Spinlock<CharRing<256>> = Spinlock::new(CharRing::new());

/// Checks if an unread byte is pending in the PS/2 controller output buffer.
#[inline]
fn has_hw_data() -> bool {
    unsafe {
        let status = inb(STATUS_PORT);
        (status & STATUS_OUTPUT_BUFFER_FULL) != 0
    }
}

/// Checks if an unread character is in the keyboard RX ring or pending in the PS/2 controller.
#[inline]
pub fn has_data() -> bool {
    if let Some(ring) = KBD_RX_RING.try_lock() {
        if !ring.is_empty() {
            return true;
        }
    }
    has_hw_data()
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
            if let Some(ch) = kbd.process_scancode(byte) {
                ring.push(ch);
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

    println!("[KEYBOARD] All PS/2 keyboard self-tests passed successfully!");
}
