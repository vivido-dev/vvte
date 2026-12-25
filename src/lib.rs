//! Parser for implementing virtual terminal emulators.
//!
//! [`Parser`] implements [Paul Williams' ANSI parser state machine]. The state machine assigns
//! no meaning to the bytes it parses, so it is not a terminal emulator by itself: it reports
//! each action to an implementation of [`Perform`], which decides what the action means.
//!
//! The optional `ansi` feature adds the `ansi` module, whose `Processor` turns these actions
//! into calls on a higher-level `Handler` trait: cursor movement, colors, modes, and so on.
//!
//! # Differences from the original state machine
//!
//! * Input is decoded as UTF-8, including code points split across [`Parser::advance`] calls.
//!   C1 controls arrive as UTF-8 and are passed to [`Perform::execute`].
//! * Only 7-bit escape sequences are recognized.
//! * OSC strings can also be terminated by BEL (`0x07`).
//! * Application program commands (`ESC _`) are delivered through [`Perform::apc_start`],
//!   [`Perform::apc_put`], and [`Perform::apc_end`] instead of being ignored.
//! * [`Perform::osc_capture`] can reject an OSC body once its command is known, and a body
//!   longer than 8 MiB is discarded rather than buffered (see [`Perform::osc_dispatch`]).
//!
//! # Examples
//!
//! ```
//! use vvte::{Parser, Perform};
//!
//! #[derive(Default)]
//! struct Printer(String);
//!
//! impl Perform for Printer {
//!     fn print(&mut self, c: char) {
//!         self.0.push(c);
//!     }
//!
//!     fn execute(&mut self, byte: u8) {
//!         if byte == b'\n' {
//!             self.0.push('\n');
//!         }
//!     }
//! }
//!
//! let mut parser: Parser = Parser::default();
//! let mut printer = Printer::default();
//! parser.advance(&mut printer, b"hello \x1b[1mworld\x1b[0m\r\n");
//! assert_eq!(printer.0, "hello world\n");
//! ```
//!
//! [Paul Williams' ANSI parser state machine]: https://vt100.net/emu/dec_ansi_parser

use core::{fmt, str};

mod params;

#[cfg(feature = "ansi")]
pub mod ansi;
pub use params::{Params, ParamsIter};

const MAX_INTERMEDIATES: usize = 2;
const MAX_OSC_PARAMS: usize = 16;

/// Longest OSC body, in bytes, that the parser buffers.
///
/// The body is everything between `ESC ]` and the terminator, without its `;` separators. A
/// body that would grow past this is discarded and never dispatched, so a program that never
/// terminates an OSC cannot make the parser hold unbounded memory. 8 MiB admits OSC 52 clipboard
/// writes of about 6 MiB of text after base64 expansion; titles, colors, and hyperlinks need a
/// few kilobytes at most. Raising it raises the memory any program on the terminal can pin.
const MAX_OSC_LEN: usize = 8 * 1024 * 1024;

/// OSC buffer capacity kept after a command ends (64 KiB).
///
/// Ordinary commands fit comfortably and never reallocate. The capacity a large clipboard write
/// needed is handed back instead of being held for the life of the parser.
const OSC_RETAINED_CAPACITY: usize = 64 * 1024;

/// Parser for the raw VTE protocol that delegates actions to a [`Perform`].
///
/// A parser holds the state of one byte stream, so each terminal needs its own. Bytes can be fed
/// in chunks of any size; sequences and UTF-8 code points split between chunks are reassembled.
///
/// The const parameter has no effect: OSC bodies grow on demand up to 8 MiB whatever its value.
#[derive(Default)]
pub struct Parser<const OSC_RAW_BUF_SIZE: usize = 1024> {
    state: State,
    intermediates: [u8; MAX_INTERMEDIATES],
    intermediate_idx: usize,
    params: Params,
    param: u16,
    osc_raw: Vec<u8>,
    osc_discard: bool,
    /// End offset of each OSC parameter inside `osc_raw`.
    ///
    /// Parameters are stored back to back without the `;` that divides them, so the
    /// start of parameter `i` is the end of parameter `i - 1`, or `0` for the
    /// first one. Only the ends need to be tracked.
    osc_ends: [usize; MAX_OSC_PARAMS],
    osc_num_params: usize,
    ignoring: bool,
    partial_utf8: [u8; 4],
    partial_utf8_len: usize,
}

impl<const OSC_RAW_BUF_SIZE: usize> Parser<OSC_RAW_BUF_SIZE> {
    #[inline]
    fn params(&self) -> &Params {
        &self.params
    }

    #[inline]
    fn intermediates(&self) -> &[u8] {
        &self.intermediates[..self.intermediate_idx]
    }

    /// Parses `bytes` and reports the resulting actions to `performer`.
    ///
    /// `bytes` can end anywhere, including inside an escape sequence or a UTF-8 code point; the
    /// parser keeps the partial state and resumes with the next call. Feeding a stream in one
    /// call or in many produces the same actions.
    ///
    /// # Examples
    ///
    /// ```
    /// use vvte::{Params, Parser, Perform};
    ///
    /// #[derive(Default)]
    /// struct Sgr(Vec<Vec<u16>>);
    ///
    /// impl Perform for Sgr {
    ///     fn csi_dispatch(&mut self, params: &Params, _: &[u8], _: bool, action: char) {
    ///         if action == 'm' {
    ///             self.0.extend(params.iter().map(<[u16]>::to_vec));
    ///         }
    ///     }
    /// }
    ///
    /// let mut parser: Parser = Parser::default();
    /// let mut sgr = Sgr::default();
    /// parser.advance(&mut sgr, b"\x1b[1;38:2:255:0");
    /// parser.advance(&mut sgr, b":0m");
    /// assert_eq!(sgr.0, [vec![1], vec![38, 2, 255, 0, 0]]);
    /// ```
    #[inline]
    pub fn advance<P: Perform>(&mut self, performer: &mut P, bytes: &[u8]) {
        let mut i = 0;

        // Handle partial codepoints from previous calls to `advance`.
        if self.partial_utf8_len != 0 {
            i += self.advance_partial_utf8(performer, bytes);
        }

        while i != bytes.len() {
            match self.state {
                State::Ground => i += self.advance_ground(performer, &bytes[i..]),
                _ => {
                    // Inlining it results in worse codegen.
                    i += self.change_state(performer, &bytes[i..]);
                },
            }
        }
    }

    /// Partially advance the parser state.
    ///
    /// This is equivalent to [`Self::advance`], but stops when
    /// [`Perform::terminated`] is true after reading a byte.
    ///
    /// Returns the number of bytes read before termination.
    ///
    /// Crate-internal: the synchronized-update machinery in [`crate::ansi`] is
    /// the only caller.
    #[cfg(feature = "ansi")]
    #[inline]
    #[must_use = "Returned value should be used to process the remaining bytes"]
    pub(crate) fn advance_until_terminated<P: Perform>(
        &mut self,
        performer: &mut P,
        bytes: &[u8],
    ) -> usize {
        let mut i = 0;

        // Handle partial codepoints from previous calls to `advance`.
        if self.partial_utf8_len != 0 {
            i += self.advance_partial_utf8(performer, bytes);
        }

        while i != bytes.len() && !performer.terminated() {
            match self.state {
                State::Ground => i += self.advance_ground(performer, &bytes[i..]),
                _ => {
                    // Inlining it results in worse codegen.
                    i += self.change_state(performer, &bytes[i..]);
                },
            }
        }

        i
    }

    /// Advance a non-ground state, returning the number of bytes consumed.
    ///
    /// Every state but `OscString` and `ApcString` consumes exactly the one byte it is given; OSC
    /// and APC payloads are handled in bulk, so those arms report their own run length.
    #[inline(always)]
    fn change_state<P: Perform>(&mut self, performer: &mut P, bytes: &[u8]) -> usize {
        let byte = bytes[0];
        match self.state {
            State::CsiEntry => self.advance_csi_entry(performer, byte),
            State::CsiIgnore => self.advance_csi_ignore(performer, byte),
            State::CsiIntermediate => self.advance_csi_intermediate(performer, byte),
            State::CsiParam => return self.advance_csi_params(performer, bytes),
            State::DcsEntry => self.advance_dcs_entry(performer, byte),
            State::DcsIgnore => self.anywhere(performer, byte),
            State::DcsIntermediate => self.advance_dcs_intermediate(performer, byte),
            State::DcsParam => self.advance_dcs_param(performer, byte),
            State::DcsPassthrough => self.advance_dcs_passthrough(performer, byte),
            State::Escape => self.advance_esc(performer, byte),
            State::EscapeIntermediate => self.advance_esc_intermediate(performer, byte),
            State::OscString => return self.advance_osc_string_bulk(performer, bytes),
            State::SosPmApcString => self.anywhere(performer, byte),
            State::ApcString => return self.advance_apc_string_bulk(performer, bytes),
            State::ApcEscape => self.advance_apc_escape(performer, byte),
            State::Ground => unreachable!(),
        }
        1
    }

    #[inline(always)]
    fn advance_csi_entry<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x1F => performer.execute(byte),
            0x20..=0x2F => {
                self.action_collect(byte);
                self.state = State::CsiIntermediate;
            },
            0x30..=0x39 => {
                self.action_paramnext(byte);
                self.state = State::CsiParam;
            },
            0x3A => {
                self.action_subparam();
                self.state = State::CsiParam;
            },
            0x3B => {
                self.action_param();
                self.state = State::CsiParam;
            },
            0x3C..=0x3F => {
                self.action_collect(byte);
                self.state = State::CsiParam;
            },
            0x40..=0x7E => self.action_csi_dispatch(performer, byte),
            _ => self.anywhere(performer, byte),
        }
    }

    #[inline(always)]
    fn advance_csi_ignore<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x1F => performer.execute(byte),
            0x20..=0x3F => (),
            0x40..=0x7E => self.state = State::Ground,
            0x7F => (),
            _ => self.anywhere(performer, byte),
        }
    }

    #[inline(always)]
    fn advance_csi_intermediate<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x1F => performer.execute(byte),
            0x20..=0x2F => self.action_collect(byte),
            0x30..=0x3F => self.state = State::CsiIgnore,
            0x40..=0x7E => self.action_csi_dispatch(performer, byte),
            _ => self.anywhere(performer, byte),
        }
    }

    /// Consume common parameter spans without re-entering the state dispatcher.
    fn advance_csi_params<P: Perform>(&mut self, performer: &mut P, bytes: &[u8]) -> usize {
        let mut param = self.param;
        for (index, &byte) in bytes.iter().enumerate() {
            match byte {
                b'0'..=b'9' if !self.params.is_full() => {
                    param = param.saturating_mul(10).saturating_add(u16::from(byte - b'0'));
                },
                b';' | b':' if !self.params.is_full() => {
                    if byte == b';' {
                        self.params.push(param);
                    } else {
                        self.params.extend(param);
                    }
                    param = 0;
                },
                _ => {
                    self.param = param;
                    self.advance_csi_param(performer, byte);
                    return index + 1;
                },
            }
        }
        self.param = param;
        bytes.len()
    }

    #[inline(always)]
    fn advance_csi_param<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x1F => performer.execute(byte),
            0x20..=0x2F => {
                self.action_collect(byte);
                self.state = State::CsiIntermediate;
            },
            0x30..=0x39 => self.action_paramnext(byte),
            0x3A => self.action_subparam(),
            0x3B => self.action_param(),
            0x3C..=0x3F => self.state = State::CsiIgnore,
            0x40..=0x7E => self.action_csi_dispatch(performer, byte),
            0x7F => (),
            _ => self.anywhere(performer, byte),
        }
    }

    #[inline(always)]
    fn advance_dcs_entry<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x1F => (),
            0x20..=0x2F => {
                self.action_collect(byte);
                self.state = State::DcsIntermediate;
            },
            0x30..=0x39 => {
                self.action_paramnext(byte);
                self.state = State::DcsParam;
            },
            0x3A => {
                self.action_subparam();
                self.state = State::DcsParam;
            },
            0x3B => {
                self.action_param();
                self.state = State::DcsParam;
            },
            0x3C..=0x3F => {
                self.action_collect(byte);
                self.state = State::DcsParam;
            },
            0x40..=0x7E => self.action_hook(performer, byte),
            0x7F => (),
            _ => self.anywhere(performer, byte),
        }
    }

    #[inline(always)]
    fn advance_dcs_intermediate<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x1F => (),
            0x20..=0x2F => self.action_collect(byte),
            0x30..=0x3F => self.state = State::DcsIgnore,
            0x40..=0x7E => self.action_hook(performer, byte),
            0x7F => (),
            _ => self.anywhere(performer, byte),
        }
    }

    #[inline(always)]
    fn advance_dcs_param<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x1F => (),
            0x20..=0x2F => {
                self.action_collect(byte);
                self.state = State::DcsIntermediate;
            },
            0x30..=0x39 => self.action_paramnext(byte),
            0x3A => self.action_subparam(),
            0x3B => self.action_param(),
            0x3C..=0x3F => self.state = State::DcsIgnore,
            0x40..=0x7E => self.action_hook(performer, byte),
            0x7F => (),
            _ => self.anywhere(performer, byte),
        }
    }

    #[inline(always)]
    fn advance_dcs_passthrough<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x7E => performer.put(byte),
            0x18 | 0x1A => {
                performer.unhook();
                performer.execute(byte);
                self.state = State::Ground;
            },
            0x1B => {
                performer.unhook();
                self.reset_params();
                self.state = State::Escape;
            },
            0x7F => (),
            0x9C => {
                performer.unhook();
                self.state = State::Ground;
            },
            _ => (),
        }
    }

    #[inline(always)]
    fn advance_esc<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x1F => performer.execute(byte),
            0x20..=0x2F => {
                self.action_collect(byte);
                self.state = State::EscapeIntermediate;
            },
            0x30..=0x4F => {
                performer.esc_dispatch(self.intermediates(), self.ignoring, byte);
                self.state = State::Ground;
            },
            0x50 => {
                self.reset_params();
                self.state = State::DcsEntry;
            },
            0x51..=0x57 => {
                performer.esc_dispatch(self.intermediates(), self.ignoring, byte);
                self.state = State::Ground;
            },
            0x58 => self.state = State::SosPmApcString,
            0x59..=0x5A => {
                performer.esc_dispatch(self.intermediates(), self.ignoring, byte);
                self.state = State::Ground;
            },
            0x5B => {
                self.reset_params();
                self.state = State::CsiEntry;
            },
            0x5C => {
                performer.esc_dispatch(self.intermediates(), self.ignoring, byte);
                self.state = State::Ground;
            },
            0x5D => {
                self.osc_discard = false;
                self.osc_raw.clear();
                self.osc_num_params = 0;
                self.state = State::OscString;
            },
            0x5E => self.state = State::SosPmApcString,
            0x5F => {
                performer.apc_start();
                self.state = State::ApcString;
            },
            0x60..=0x7E => {
                performer.esc_dispatch(self.intermediates(), self.ignoring, byte);
                self.state = State::Ground;
            },
            // Anywhere.
            0x18 | 0x1A => {
                performer.execute(byte);
                self.state = State::Ground;
            },
            0x1B => (),
            _ => (),
        }
    }

    #[inline(always)]
    fn advance_esc_intermediate<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x1F => performer.execute(byte),
            0x20..=0x2F => self.action_collect(byte),
            0x30..=0x7E => {
                performer.esc_dispatch(self.intermediates(), self.ignoring, byte);
                self.state = State::Ground;
            },
            0x7F => (),
            _ => self.anywhere(performer, byte),
        }
    }

    #[inline(always)]
    fn advance_osc_string<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x06 | 0x08..=0x17 | 0x19 | 0x1C..=0x1F => (),
            0x07 => {
                self.osc_end(performer, byte);
                self.state = State::Ground;
            },
            0x18 | 0x1A => {
                self.osc_end(performer, byte);
                performer.execute(byte);
                self.state = State::Ground;
            },
            0x1B => {
                self.osc_end(performer, byte);
                self.reset_params();
                self.state = State::Escape;
            },
            0x3B => {
                if self.osc_num_params == 0 && !self.osc_discard {
                    self.osc_discard = !performer.osc_capture(&self.osc_raw);
                }
                if self.osc_discard {
                    return;
                }
                // The last parameter keeps the separators of everything past the limit.
                if self.osc_num_params + 1 < MAX_OSC_PARAMS {
                    self.action_osc_put_param();
                } else {
                    self.action_osc_put(byte);
                }
            },
            _ if !self.osc_discard => self.action_osc_put(byte),
            _ => (),
        }
    }

    /// Advance an OSC string payload in bulk.
    ///
    /// Payload bytes that carry no meaning for the OSC state machine — anything at or above
    /// `0x20` except the `;` parameter separator — are appended to the raw buffer in one step.
    /// The first significant byte is routed through the regular per-byte state handler, which
    /// owns termination (BEL, CAN, SUB, ESC) and parameter splitting.
    ///
    /// Skipping [`Perform::terminated`] for the bulk run is sound: it can only be set by a CSI
    /// dispatch, and from `OscString` only the escape byte can lead there, which always goes
    /// through the per-byte handler before the loop re-checks it.
    ///
    /// Kept out of line so the bulk scan does not enlarge the hot per-byte dispatch.
    #[inline(never)]
    fn advance_osc_string_bulk<P: Perform>(&mut self, performer: &mut P, bytes: &[u8]) -> usize {
        let run = bytes
            .iter()
            .position(|&b| b < 0x20 || (!self.osc_discard && b == b';'))
            .unwrap_or(bytes.len());
        if run > 0 && !self.osc_discard {
            self.osc_append(&bytes[..run]);
        }
        if run == bytes.len() {
            return run;
        }
        self.advance_osc_string(performer, bytes[run]);
        run + 1
    }

    /// Advance an APC string payload in bulk.
    ///
    /// An application program command carries opaque data up to its terminator, and that data can
    /// be megabytes of image payload. Everything before the next ESC, CAN or SUB is handed to
    /// [`Perform::apc_put`] as one slice, so the payload is searched with SIMD instead of being
    /// stepped through the state machine a byte at a time.
    ///
    /// CAN and SUB cancel the string. ESC only might end it: whether it does is decided by the
    /// byte after it, in [`Self::advance_apc_escape`].
    ///
    /// Skipping [`Perform::terminated`] for the bulk run is sound for the reason given on
    /// [`Self::advance_osc_string_bulk`]: only a CSI dispatch sets it.
    ///
    /// Kept out of line so the bulk scan does not enlarge the hot per-byte dispatch.
    #[inline(never)]
    fn advance_apc_string_bulk<P: Perform>(&mut self, performer: &mut P, bytes: &[u8]) -> usize {
        let run = memchr::memchr3(0x1B, 0x18, 0x1A, bytes).unwrap_or(bytes.len());
        if run > 0 {
            performer.apc_put(&bytes[..run]);
        }
        if run == bytes.len() {
            return run;
        }
        match bytes[run] {
            0x1B => self.state = State::ApcEscape,
            byte => {
                performer.apc_end(true);
                performer.execute(byte);
                self.state = State::Ground;
            },
        }
        run + 1
    }

    /// Decide what the ESC that interrupted an APC string meant.
    ///
    /// Followed by `\` it was the string terminator, and the command is complete. Followed by
    /// anything else it began an unrelated escape sequence: the command is cancelled, and the
    /// byte is interpreted as that sequence's second byte.
    ///
    /// Kept out of line: it runs once per command, and inlining it would put a second copy of
    /// the escape dispatch into the hot per-byte path.
    #[inline(never)]
    fn advance_apc_escape<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        if byte == 0x5C {
            performer.apc_end(false);
            self.state = State::Ground;
        } else {
            performer.apc_end(true);
            self.reset_params();
            self.state = State::Escape;
            self.advance_esc(performer, byte);
        }
    }

    #[inline(always)]
    fn anywhere<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x18 | 0x1A => {
                performer.execute(byte);
                self.state = State::Ground;
            },
            0x1B => {
                self.reset_params();
                self.state = State::Escape;
            },
            _ => (),
        }
    }

    #[inline]
    fn action_csi_dispatch<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        if self.params.is_full() {
            self.ignoring = true;
        } else {
            self.params.push(self.param);
        }
        performer.csi_dispatch(self.params(), self.intermediates(), self.ignoring, byte as char);

        self.state = State::Ground;
    }

    #[inline]
    fn action_hook<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        if self.params.is_full() {
            self.ignoring = true;
        } else {
            self.params.push(self.param);
        }
        performer.hook(self.params(), self.intermediates(), self.ignoring, byte as char);
        self.state = State::DcsPassthrough;
    }

    #[inline]
    fn action_collect(&mut self, byte: u8) {
        if self.intermediate_idx == MAX_INTERMEDIATES {
            self.ignoring = true;
        } else {
            self.intermediates[self.intermediate_idx] = byte;
            self.intermediate_idx += 1;
        }
    }

    /// Advance to the next subparameter.
    #[inline]
    fn action_subparam(&mut self) {
        if self.params.is_full() {
            self.ignoring = true;
        } else {
            self.params.extend(self.param);
            self.param = 0;
        }
    }

    /// Advance to the next parameter.
    #[inline]
    fn action_param(&mut self) {
        if self.params.is_full() {
            self.ignoring = true;
        } else {
            self.params.push(self.param);
            self.param = 0;
        }
    }

    /// Advance inside the parameter without terminating it.
    #[inline]
    fn action_paramnext(&mut self, byte: u8) {
        if self.params.is_full() {
            self.ignoring = true;
        } else {
            // Continue collecting bytes into param.
            self.param = self.param.saturating_mul(10);
            self.param = self.param.saturating_add(u16::from(byte - b'0'));
        }
    }

    /// Add OSC param separator.
    #[inline]
    fn action_osc_put_param(&mut self) {
        let param_idx = self.osc_num_params;
        self.osc_ends[param_idx] = self.osc_raw.len();
        self.osc_num_params = param_idx + 1;
    }

    #[inline(always)]
    fn action_osc_put(&mut self, byte: u8) {
        self.osc_append(&[byte]);
    }

    /// Append `bytes` to the OSC body, or discard the body if it would exceed [`MAX_OSC_LEN`].
    ///
    /// A discarded body is dropped at once and the rest of the command is skipped like one that
    /// [`Perform::osc_capture`] rejected: framing still runs, but nothing is dispatched.
    #[inline]
    fn osc_append(&mut self, bytes: &[u8]) {
        // `osc_raw` never holds more than `MAX_OSC_LEN` bytes, so the subtraction cannot wrap.
        if bytes.len() > MAX_OSC_LEN - self.osc_raw.len() {
            self.osc_discard = true;
            self.osc_num_params = 0;
            self.osc_raw.clear();
            self.osc_raw.shrink_to(OSC_RETAINED_CAPACITY);
        } else {
            self.osc_raw.extend_from_slice(bytes);
        }
    }

    fn osc_end<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        if !self.osc_discard {
            self.action_osc_put_param();
            self.osc_dispatch(performer, byte);
        }
        self.osc_raw.clear();
        if self.osc_raw.capacity() > OSC_RETAINED_CAPACITY {
            self.osc_raw.shrink_to(OSC_RETAINED_CAPACITY);
        }
        self.osc_num_params = 0;
    }

    /// Reset escape sequence parameters and intermediates.
    #[inline]
    fn reset_params(&mut self) {
        self.intermediate_idx = 0;
        self.ignoring = false;
        self.param = 0;

        self.params.clear();
    }

    /// Separate method for `osc_dispatch` that borrows self as read-only
    ///
    /// The aliasing is needed here for multiple slices into `self.osc_raw`
    #[inline]
    fn osc_dispatch<P: Perform>(&self, performer: &mut P, byte: u8) {
        let mut slices: [&[u8]; MAX_OSC_PARAMS] = [&[]; MAX_OSC_PARAMS];

        let num_params = self.osc_num_params;
        let mut start = 0;
        for (slice, &end) in slices.iter_mut().zip(&self.osc_ends[..num_params]) {
            *slice = &self.osc_raw[start..end];
            start = end;
        }

        performer.osc_dispatch(&slices[..num_params], byte == 0x07);
    }

    /// Advance the parser state from ground.
    ///
    /// The ground state is handled separately since it can only be left using
    /// the escape character (`\x1b`). This allows more efficient parsing by
    /// using SIMD search with [`memchr`].
    #[inline]
    fn advance_ground<P: Perform>(&mut self, performer: &mut P, bytes: &[u8]) -> usize {
        // Fast path: printable ASCII runs and C0 controls need no UTF-8 decoding. A run that
        // ends at DEL or a non-ASCII byte goes to the general path with the bytes after it, so
        // mixed text still reaches the performer as one run.
        let mut start = 0;
        loop {
            let end = start + printable_ascii_prefix(&bytes[start..]);
            let Some(&byte) = bytes.get(end) else {
                // SAFETY: `printable_ascii_prefix` returned a run of bytes in 0x20..=0x7E.
                unsafe { Self::print_ascii(performer, &bytes[start..end]) };
                return end;
            };
            if byte >= 0x7F {
                break;
            }
            // SAFETY: as above.
            unsafe { Self::print_ascii(performer, &bytes[start..end]) };
            if byte == 0x1B {
                return end + 1 + self.enter_escape(performer, &bytes[end + 1..]);
            }
            performer.execute(byte);
            start = end + 1;
        }
        start + self.advance_ground_general(performer, &bytes[start..])
    }

    /// Enter the escape state after an ESC in ground, given the bytes that follow it; returns how
    /// many of them were consumed.
    ///
    /// A complete ordinary CSI (`[`, an optional private marker, digits, `;` and `:`, and a final
    /// byte) is parsed and dispatched here in one pass, which is what the state machine would do
    /// one byte per step. Anything else (intermediates, controls, a full parameter list, or a
    /// sequence cut off by the end of `bytes`) consumes nothing and is left to the state machine,
    /// so the actions never depend on where reads split.
    #[inline]
    fn enter_escape<P: Perform>(&mut self, performer: &mut P, bytes: &[u8]) -> usize {
        self.state = State::Escape;
        self.reset_params();
        let [b'[', rest @ ..] = bytes else { return 0 };
        let mut index = 0;
        if let Some(&marker @ 0x3C..=0x3F) = rest.first() {
            self.action_collect(marker);
            index = 1;
        }
        while !self.params.is_full() {
            let mut param = 0;
            if let Some(&first @ b'0'..=b'9') = rest.get(index) {
                param = u16::from(first - b'0');
                index += 1;
                while let Some(&next @ b'0'..=b'9') = rest.get(index) {
                    param = param.saturating_mul(10).saturating_add(u16::from(next - b'0'));
                    index += 1;
                }
            }
            let Some(&byte) = rest.get(index) else { break };
            index += 1;
            match byte {
                b';' => self.params.push(param),
                b':' => self.params.extend(param),
                0x40..=0x7E => {
                    self.param = param;
                    self.action_csi_dispatch(performer, byte);
                    return 1 + index;
                },
                _ => break,
            }
        }
        // Not handled here: start over from the escape state with nothing consumed.
        self.reset_params();
        0
    }

    /// Print a run of printable ASCII, if it is not empty.
    ///
    /// # Safety
    ///
    /// Every byte of `run` must be ASCII, so that the run is valid UTF-8.
    #[inline]
    unsafe fn print_ascii<P: Perform>(performer: &mut P, run: &[u8]) {
        debug_assert!(run.is_ascii());
        if !run.is_empty() {
            // SAFETY: the caller guarantees ASCII, which is valid UTF-8.
            performer.print_str(unsafe { str::from_utf8_unchecked(run) });
        }
    }

    /// Advance ground over text that may contain UTF-8, up to and including the next ESC.
    #[inline]
    fn advance_ground_general<P: Perform>(&mut self, performer: &mut P, bytes: &[u8]) -> usize {
        // Find the next escape character.
        let num_bytes = bytes.len();
        let plain_chars = memchr::memchr(0x1B, bytes).unwrap_or(num_bytes);

        // If the next character is ESC, just process it and short-circuit.
        if plain_chars == 0 {
            return 1 + self.enter_escape(performer, &bytes[1..]);
        }

        match simdutf8::compat::from_utf8(&bytes[..plain_chars]) {
            Ok(parsed) => {
                Self::ground_dispatch(performer, parsed);
                let mut processed = plain_chars;

                // If there's another character, it must be escape so process it directly.
                if processed < num_bytes {
                    processed += 1 + self.enter_escape(performer, &bytes[processed + 1..]);
                }

                processed
            },
            // Handle invalid and partial utf8.
            Err(err) => {
                // Dispatch all the valid bytes.
                let valid_bytes = err.valid_up_to();
                // SAFETY: `Utf8Error::valid_up_to` reports the length of a prefix that
                // is guaranteed to be valid UTF-8.
                let parsed = unsafe { str::from_utf8_unchecked(&bytes[..valid_bytes]) };
                Self::ground_dispatch(performer, parsed);

                match err.error_len() {
                    Some(len) => {
                        // Execute C1 escapes or emit replacement character.
                        if len == 1 && bytes[valid_bytes] <= 0x9F {
                            performer.execute(bytes[valid_bytes]);
                        } else {
                            performer.print('�');
                        }

                        // Restart processing after the invalid bytes.
                        //
                        // While we could theoretically try to just re-parse
                        // `bytes[valid_bytes + len..plain_chars]`, it's easier
                        // to just skip it and invalid utf8 is pretty rare anyway.
                        valid_bytes + len
                    },
                    None => {
                        if plain_chars < num_bytes {
                            // Process bytes cut off by escape.
                            performer.print('�');
                            self.state = State::Escape;
                            self.reset_params();
                            plain_chars + 1
                        } else {
                            // Process bytes cut off by the buffer end.
                            let extra_bytes = num_bytes - valid_bytes;
                            let partial_len = self.partial_utf8_len + extra_bytes;
                            self.partial_utf8[self.partial_utf8_len..partial_len]
                                .copy_from_slice(&bytes[valid_bytes..valid_bytes + extra_bytes]);
                            self.partial_utf8_len = partial_len;
                            num_bytes
                        }
                    },
                }
            },
        }
    }

    /// Advance the parser while processing a partial utf8 codepoint.
    #[inline]
    fn advance_partial_utf8<P: Perform>(&mut self, performer: &mut P, bytes: &[u8]) -> usize {
        // Try to copy up to 3 more characters, to ensure the codepoint is complete.
        let old_bytes = self.partial_utf8_len;
        let to_copy = bytes.len().min(self.partial_utf8.len() - old_bytes);
        self.partial_utf8[old_bytes..old_bytes + to_copy].copy_from_slice(&bytes[..to_copy]);
        self.partial_utf8_len += to_copy;

        // Parse the unicode character.
        match str::from_utf8(&self.partial_utf8[..self.partial_utf8_len]) {
            // If the entire buffer is valid, use the first character and continue parsing.
            Ok(parsed) => {
                // SAFETY: This is only reached with `partial_utf8_len >= 1`, so `parsed`
                // is a non-empty `str` and always yields at least one character.
                let c = unsafe { parsed.chars().next().unwrap_unchecked() };
                if matches!(c, '\u{80}'..='\u{9f}') {
                    performer.execute(c as u8);
                } else {
                    performer.print(c);
                }

                self.partial_utf8_len = 0;
                c.len_utf8() - old_bytes
            },
            Err(err) => {
                let valid_bytes = err.valid_up_to();
                // If we have any valid bytes, that means we partially copied another
                // utf8 character into `partial_utf8`. Since we only care about the
                // first character, we just ignore the rest.
                if valid_bytes > 0 {
                    // SAFETY: `Utf8Error::valid_up_to` reports the length of a prefix that
                    // is guaranteed to be valid UTF-8, and the `valid_bytes > 0` check
                    // above means that prefix is non-empty, so it yields a character.
                    let c = unsafe {
                        let parsed = str::from_utf8_unchecked(&self.partial_utf8[..valid_bytes]);
                        parsed.chars().next().unwrap_unchecked()
                    };

                    if matches!(c, '\u{80}'..='\u{9f}') {
                        performer.execute(c as u8);
                    } else {
                        performer.print(c);
                    }

                    // Only the first character is consumed; later valid bytes in the buffer are
                    // parsed again from the input.
                    self.partial_utf8_len = 0;
                    return c.len_utf8() - old_bytes;
                }

                match err.error_len() {
                    // If the partial character was also invalid, emit the replacement
                    // character.
                    Some(invalid_len) => {
                        performer.print('�');

                        self.partial_utf8_len = 0;
                        invalid_len - old_bytes
                    },
                    // If the character still isn't complete, wait for more data.
                    None => to_copy,
                }
            },
        }
    }

    /// Handle ground dispatch of print/execute for all characters in a string.
    #[inline]
    fn ground_dispatch<P: Perform>(performer: &mut P, text: &str) {
        // Controls are found from bytes, without decoding characters: C0 controls are bytes
        // below 0x20, which never occur inside a multi-byte sequence, and C1 controls
        // (U+0080..=U+009F) are encoded as 0xC2 followed by 0x80..=0x9F.
        let bytes = text.as_bytes();
        let mut start = 0;
        let mut from = 0;
        while let Some(found) = control_candidate(&bytes[from..]) {
            let at = from + found;
            let (control, len) = if bytes[at] < 0x20 {
                (bytes[at], 1)
            } else {
                // `text` is valid UTF-8, so a 0xC2 lead byte always has a continuation byte.
                let next = bytes[at + 1];
                if next > 0x9F {
                    from = at + 2;
                    continue;
                }
                (next, 2)
            };
            if start < at {
                performer.print_str(&text[start..at]);
            }
            performer.execute(control);
            start = at + len;
            from = start;
        }
        if start < text.len() {
            performer.print_str(&text[start..]);
        }
    }
}

/// Position of the first byte in `bytes` that may start a control: below 0x20, or the 0xC2 lead
/// byte of a C1 control. The caller checks a 0xC2 candidate's continuation byte.
///
/// Eight bytes per step with word arithmetic, like [`printable_ascii_prefix`]. The equality test
/// can flag a byte above a true match, never below one, so the lowest flagged byte is a true
/// candidate.
#[inline]
fn control_candidate(bytes: &[u8]) -> Option<usize> {
    /// Every byte's low seven bits.
    const LOW7: u64 = 0x7F7F_7F7F_7F7F_7F7F;
    /// Every byte's high bit.
    const HIGH: u64 = 0x8080_8080_8080_8080;
    /// Added to `LOW7` bytes, sets the high bit exactly for 0x20 and above.
    const SPACE: u64 = 0x6060_6060_6060_6060;
    /// Every byte 0x01.
    const ONES: u64 = 0x0101_0101_0101_0101;
    /// The C1 lead byte in every position.
    const C2: u64 = 0xC2C2_C2C2_C2C2_C2C2;

    let mut offset = 0;
    for word in bytes.as_chunks::<8>().0 {
        let word = u64::from_le_bytes(*word);
        let c0 = !(word & LOW7).wrapping_add(SPACE) & !word & HIGH;
        let lead = word ^ C2;
        let c1 = lead.wrapping_sub(ONES) & !lead & HIGH;
        let found = c0 | c1;
        if found != 0 {
            return Some(offset + (found.trailing_zeros() / 8) as usize);
        }
        offset += 8;
    }
    bytes[offset..].iter().position(|&b| b < 0x20 || b == 0xC2).map(|position| offset + position)
}

/// Length of the leading run of printable ASCII (`0x20..=0x7E`).
///
/// Tests eight bytes per step with word arithmetic and finds the first stop byte in the word from
/// its trailing zeros, so no byte is looked at twice. Output is mostly short lines, so most stops
/// are found in the step that reaches them.
#[inline]
fn printable_ascii_prefix(bytes: &[u8]) -> usize {
    /// Every byte's low seven bits.
    const LOW7: u64 = 0x7F7F_7F7F_7F7F_7F7F;
    /// Every byte's high bit.
    const HIGH: u64 = 0x8080_8080_8080_8080;
    /// Added to `LOW7` bytes, sets the high bit exactly for 0x7F.
    const DEL: u64 = 0x0101_0101_0101_0101;
    /// Added to `LOW7` bytes, sets the high bit exactly for 0x20 and above.
    const SPACE: u64 = 0x6060_6060_6060_6060;

    let mut offset = 0;
    for word in bytes.as_chunks::<8>().0 {
        let word = u64::from_le_bytes(*word);
        let low = word & LOW7;
        // No byte carries into the next: `low` bytes are at most 0x7F, and 0x7F + 0x60 = 0xDF.
        let high_or_del = (word | (low + DEL)) & HIGH;
        let control = !(low + SPACE) & HIGH;
        let stops = high_or_del | control;
        if stops != 0 {
            return offset + (stops.trailing_zeros() / 8) as usize;
        }
        offset += 8;
    }
    let is_stop = |b: &u8| b.wrapping_sub(0x20) >= 0x5F;
    offset + bytes[offset..].iter().position(is_stop).unwrap_or(bytes.len() - offset)
}

/// Shows the parser state, not the OSC body it is buffering, which can be megabytes of
/// clipboard data.
impl<const OSC_RAW_BUF_SIZE: usize> fmt::Debug for Parser<OSC_RAW_BUF_SIZE> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Parser")
            .field("state", &self.state)
            .field("params", &self.params)
            .field("intermediates", &self.intermediates())
            .field("osc_len", &self.osc_raw.len())
            .finish_non_exhaustive()
    }
}

#[derive(PartialEq, Eq, Debug, Default, Copy, Clone)]
enum State {
    CsiEntry,
    CsiIgnore,
    CsiIntermediate,
    CsiParam,
    DcsEntry,
    DcsIgnore,
    DcsIntermediate,
    DcsParam,
    DcsPassthrough,
    Escape,
    EscapeIntermediate,
    OscString,
    /// SOS and PM strings, which are consumed and ignored.
    SosPmApcString,
    /// An APC string, whose payload is delivered through [`Perform::apc_put`].
    ApcString,
    /// An ESC inside an APC string, which is its terminator only if `\` follows.
    ApcEscape,
    #[default]
    Ground,
}

/// Performs actions requested by the Parser
///
/// Actions in this case mean, for example, handling a CSI escape sequence
/// describing cursor movement, or simply printing characters to the screen.
///
/// The methods on this type correspond to actions described in
/// <http://vt100.net/emu/dec_ansi_parser>. I've done my best to describe them in
/// a useful way in my own words for completeness, but the site should be
/// referenced if something isn't clear. If the site disappears at some point in
/// the future, consider checking archive.org.
pub trait Perform {
    /// Draw a character to the screen and update states.
    fn print(&mut self, _c: char) {}

    /// Print a borrowed run with the same semantics as individual characters.
    fn print_str(&mut self, text: &str) {
        for c in text.chars() {
            self.print(c);
        }
    }

    /// Decide whether to capture an OSC body after its command separator.
    ///
    /// `command` is the OSC's first parameter, called when the first `;` arrives. Returning
    /// false discards the body and suppresses [`Self::osc_dispatch`], while preserving framing
    /// and control handling. The default captures every command.
    fn osc_capture(&mut self, _command: &[u8]) -> bool {
        true
    }

    /// Execute a C0 or C1 control function.
    fn execute(&mut self, _byte: u8) {}

    /// Invoked when a final character arrives in first part of device control
    /// string.
    ///
    /// The control function should be determined from the private marker, final
    /// character, and execute with a parameter list. A handler should be
    /// selected for remaining characters in the string; the handler
    /// function should subsequently be called by `put` for every character in
    /// the control string.
    ///
    /// The `ignore` flag indicates that more than two intermediates arrived and
    /// subsequent characters were ignored.
    fn hook(&mut self, _params: &Params, _intermediates: &[u8], _ignore: bool, _action: char) {}

    /// Pass bytes as part of a device control string to the handle chosen in
    /// `hook`. C0 controls will also be passed to the handler.
    fn put(&mut self, _byte: u8) {}

    /// Called when a device control string is terminated.
    ///
    /// The previously selected handler should be notified that the DCS has
    /// terminated.
    fn unhook(&mut self) {}

    /// Dispatch an operating system command.
    ///
    /// `params` are the command's `;`-separated parameters; the first is the command number.
    /// At most sixteen parameters are reported; the last holds the rest of a longer command with
    /// its separators.
    /// `bell_terminated` is `true` when BEL ended the command and `false` for `ESC \`.
    ///
    /// A command is dispatched only if its body, without separators, is at most 8 MiB. A longer
    /// body is discarded as it arrives and never dispatched, so input that never terminates an
    /// OSC cannot grow the parser without bound.
    fn osc_dispatch(&mut self, _params: &[&[u8]], _bell_terminated: bool) {}

    /// An application program command (`ESC _`) has started.
    ///
    /// Every start is followed by zero or more [`Self::apc_put`] calls and exactly one
    /// [`Self::apc_end`], unless the parser itself is dropped or replaced mid-string.
    fn apc_start(&mut self) {}

    /// Deliver the next run of bytes of the current application program command.
    ///
    /// The command's data arrives split wherever the input was split, so a run carries no
    /// framing of its own. Runs never contain ESC, CAN or SUB, and are never empty.
    fn apc_put(&mut self, _bytes: &[u8]) {}

    /// The current application program command has ended.
    ///
    /// `cancelled` is `false` when the `ESC \` string terminator closed it. It is `true` when
    /// CAN, SUB, or the start of another escape sequence cut it short, in which case whatever
    /// had been delivered is incomplete.
    fn apc_end(&mut self, _cancelled: bool) {}

    /// A final character has arrived for a CSI sequence
    ///
    /// The `ignore` flag indicates that either more than two intermediates
    /// arrived or the number of parameters exceeded the maximum supported
    /// length, and subsequent characters were ignored.
    fn csi_dispatch(
        &mut self,
        _params: &Params,
        _intermediates: &[u8],
        _ignore: bool,
        _action: char,
    ) {
    }

    /// The final character of an escape sequence has arrived.
    ///
    /// The `ignore` flag indicates that more than two intermediates arrived and
    /// subsequent characters were ignored.
    fn esc_dispatch(&mut self, _intermediates: &[u8], _ignore: bool, _byte: u8) {}

    /// Whether the parser should terminate prematurely.
    ///
    /// The crate-internal `Parser::advance_until_terminated` consults this to
    /// stop the parser after receiving certain escape sequences like
    /// synchronized updates.
    ///
    /// This is checked after every parsed byte, so no expensive computation
    /// should take place in this function.
    #[inline(always)]
    fn terminated(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_printable_prefix_stops_at_every_kind_of_stop_byte_in_every_position() {
        let scalar = |bytes: &[u8]| bytes.iter().take_while(|b| (0x20..=0x7E).contains(*b)).count();
        for stop in (0..=0xFF_u8).filter(|b| !(0x20..=0x7E).contains(b)) {
            for at in 0..20 {
                let mut bytes = vec![b'a'; 20];
                bytes[at] = stop;
                assert_eq!(printable_ascii_prefix(&bytes), at, "{stop:#04x} at {at}");
            }
        }
        for printable in 0x20..=0x7E_u8 {
            let bytes = vec![printable; 19];
            assert_eq!(printable_ascii_prefix(&bytes), 19);
        }
        let mixed = b"ab\x7Fcd \x1Bx\xC3\xA9";
        for start in 0..mixed.len() {
            assert_eq!(printable_ascii_prefix(&mixed[start..]), scalar(&mixed[start..]));
        }
    }

    const OSC_BYTES: &[u8] = &[
        0x1B, 0x5D, // Begin OSC
        b'2', b';', b'j', b'w', b'i', b'l', b'm', b'@', b'j', b'w', b'i', b'l', b'm', b'-', b'd',
        b'e', b's', b'k', b':', b' ', b'~', b'/', b'c', b'o', b'd', b'e', b'/', b'a', b'l', b'a',
        b'c', b'r', b'i', b't', b't', b'y', 0x07, // End OSC
    ];

    #[derive(Default)]
    struct Dispatcher {
        dispatched: Vec<Sequence>,
        /// Data of the application program command currently being received.
        apc: Option<Vec<u8>>,
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Sequence {
        Osc(Vec<Vec<u8>>, bool),
        Csi(Vec<Vec<u16>>, Vec<u8>, bool, char),
        Esc(Vec<u8>, bool, u8),
        DcsHook(Vec<Vec<u16>>, Vec<u8>, bool, char),
        DcsPut(u8),
        Print(char),
        Execute(u8),
        DcsUnhook,
        Apc(Vec<u8>, bool),
    }

    impl Perform for Dispatcher {
        fn osc_dispatch(&mut self, params: &[&[u8]], bell_terminated: bool) {
            let params = params.iter().map(|p| p.to_vec()).collect();
            self.dispatched.push(Sequence::Osc(params, bell_terminated));
        }

        fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, c: char) {
            let params = params.iter().map(<[u16]>::to_vec).collect();
            let intermediates = intermediates.to_vec();
            self.dispatched.push(Sequence::Csi(params, intermediates, ignore, c));
        }

        fn esc_dispatch(&mut self, intermediates: &[u8], ignore: bool, byte: u8) {
            let intermediates = intermediates.to_vec();
            self.dispatched.push(Sequence::Esc(intermediates, ignore, byte));
        }

        fn hook(&mut self, params: &Params, intermediates: &[u8], ignore: bool, c: char) {
            let params = params.iter().map(<[u16]>::to_vec).collect();
            let intermediates = intermediates.to_vec();
            self.dispatched.push(Sequence::DcsHook(params, intermediates, ignore, c));
        }

        fn put(&mut self, byte: u8) {
            self.dispatched.push(Sequence::DcsPut(byte));
        }

        fn unhook(&mut self) {
            self.dispatched.push(Sequence::DcsUnhook);
        }

        fn print(&mut self, c: char) {
            self.dispatched.push(Sequence::Print(c));
        }

        fn execute(&mut self, byte: u8) {
            self.dispatched.push(Sequence::Execute(byte));
        }

        fn apc_start(&mut self) {
            assert!(self.apc.is_none(), "an APC started inside another");
            self.apc = Some(Vec::new());
        }

        fn apc_put(&mut self, bytes: &[u8]) {
            assert!(!bytes.is_empty(), "an APC run must carry data");
            self.apc.as_mut().expect("APC data outside a command").extend_from_slice(bytes);
        }

        fn apc_end(&mut self, cancelled: bool) {
            let data = self.apc.take().expect("APC end outside a command");
            self.dispatched.push(Sequence::Apc(data, cancelled));
        }
    }

    #[test]
    fn rejected_osc_body_is_not_buffered_and_next_command_survives() {
        #[derive(Default)]
        struct Sink {
            text: String,
            commands: usize,
        }
        impl Perform for Sink {
            fn print(&mut self, c: char) {
                self.text.push(c);
            }
            fn osc_capture(&mut self, command: &[u8]) -> bool {
                command == b"2"
            }
            fn osc_dispatch(&mut self, _: &[&[u8]], _: bool) {
                self.commands += 1;
            }
        }
        let mut parser = Parser::<1024>::default();
        let mut sink = Sink::default();
        parser.advance(&mut sink, b"\x1b]6;");
        let capacity = parser.osc_raw.capacity();
        let chunk = vec![b'x'; 65536];
        for _ in 0..16 {
            parser.advance(&mut sink, &chunk);
        }
        assert_eq!(parser.osc_raw.capacity(), capacity);
        parser.advance(&mut sink, b";tail\x07ok\x1b]2;title\x1b\\end");
        assert_eq!(sink.commands, 1);
        assert_eq!(sink.text, "okend");
    }

    /// An OSC that never ends must not grow the parser past the limit, and the parser must
    /// recover for the next command.
    #[test]
    #[cfg_attr(miri, ignore = "feeds 16 MiB, which is too slow under Miri")]
    fn osc_bodies_are_bounded() {
        #[derive(Default)]
        struct Sink {
            body_lens: Vec<usize>,
            text: String,
        }
        impl Perform for Sink {
            fn print(&mut self, c: char) {
                self.text.push(c);
            }
            fn osc_dispatch(&mut self, params: &[&[u8]], _: bool) {
                self.body_lens.push(params.iter().map(|param| param.len()).sum());
            }
        }
        // Feeds an OSC 52 whose body, "52" and "c" included, is `len` bytes long.
        fn feed_clipboard(parser: &mut Parser, sink: &mut Sink, len: usize) {
            parser.advance(sink, b"\x1b]52;c;");
            for chunk in vec![b'A'; len - 3].chunks(65536) {
                parser.advance(sink, chunk);
            }
        }

        let mut parser = Parser::default();
        let mut sink = Sink::default();

        feed_clipboard(&mut parser, &mut sink, MAX_OSC_LEN);
        parser.advance(&mut sink, b"\x07");
        assert_eq!(sink.body_lens, [MAX_OSC_LEN], "a body at the limit is dispatched");
        assert!(
            parser.osc_raw.capacity() <= OSC_RETAINED_CAPACITY,
            "the capacity a large body needed is handed back"
        );

        feed_clipboard(&mut parser, &mut sink, MAX_OSC_LEN + 1);
        assert!(
            parser.osc_raw.capacity() <= OSC_RETAINED_CAPACITY,
            "a body past the limit is dropped as it arrives"
        );
        let chunk = vec![b'A'; 65536];
        for _ in 0..16 {
            parser.advance(&mut sink, &chunk);
        }
        assert!(parser.osc_raw.capacity() <= OSC_RETAINED_CAPACITY, "and stays dropped");

        parser.advance(&mut sink, b"\x07ok\x1b]2;title\x1b\\");
        assert_eq!(sink.body_lens, [MAX_OSC_LEN, 6], "only the next command is dispatched");
        assert_eq!(sink.text, "ok");
    }

    #[test]
    fn printable_runs_reach_the_batch_callback() {
        #[derive(Default)]
        struct Sink {
            runs: Vec<String>,
        }
        impl Perform for Sink {
            fn print(&mut self, _: char) {
                panic!("complete runs must stay batched");
            }
            fn print_str(&mut self, text: &str) {
                self.runs.push(text.into());
            }
        }
        let mut parser = Parser::<1024>::default();
        let mut sink = Sink::default();
        parser.advance(&mut sink, "hello界\nworld\u{80}after".as_bytes());
        assert_eq!(sink.runs, ["hello界", "world", "after"]);
    }

    #[test]
    fn a_split_character_does_not_swallow_the_byte_after_it() {
        // `é` split after its lead byte, then `x`, then the start of another character: the
        // completion buffer holds `é`, `x` and a partial lead, and only `é` may be consumed.
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::<1024>::default();
        parser.advance(&mut dispatcher, b"\xc3");
        parser.advance(&mut dispatcher, b"\xa9x\xe7\x95\x8c");
        assert_eq!(
            dispatcher.dispatched,
            [Sequence::Print('é'), Sequence::Print('x'), Sequence::Print('界')]
        );
    }

    #[test]
    fn bulk_and_byte_feeds_have_identical_actions() {
        let inputs: &[&[u8]] = &[
            b"abc\tdef\r\n\x1b[1;2:3;999999999999999999mtext\x1b[0m",
            "a界\u{301}😀\u{80}z".as_bytes(),
            b"a\xf0\x9f\x1b[31mx\xff\x80",
            b"\x1b[1;2\x18abc\x1b[?2026habc\x1b[?2026l",
            b"\x1b]6;ignored;body\x07ok\x1b_Ga=t;AAAA\x1b\\end",
            // Runs that cross the printable-ASCII scanner's 16-byte blocks and stop on each
            // kind of byte it hands elsewhere: C0, DEL, ESC, and non-ASCII.
            b"0123456789abcdef0123456789abcde\n0123456789abcdef\x7f0123456789abcdefg\x1b[mtail",
            "0123456789abcdef\t~\u{7f}0123456789abcde\u{e9}0123456789abcdef".as_bytes(),
            // Multi-byte runs whose controls are found from bytes: C0 and C1 controls at word
            // boundaries and inside words, Latin-1 text that shares C1's 0xC2 lead byte, and an
            // invalid byte after valid CJK.
            "界界界\n界\u{85}界\u{9b}x\u{a0}\u{bf}é\u{80}界界界界界界\t😀\u{9f}".as_bytes(),
            b"\xe7\x95\x8c\xc2\x85\xc2\xa0\xc3\xa9\x01\xe7\x95\x8c\xff\xe7\x95",
            // CSI sequences the ESC transition parses whole (Kitty's "CSI codes with few chars"
            // chunks, empty and colon parameters, private markers), and ones it must leave to
            // the state machine: intermediates, a second marker, a control or ESC inside, DEL,
            // and more parameters than fit.
            b"\x1b[m\x1b[?1h\x1b[H\x1b[1;2;3;4:3;31m\x1b[38:5:24;48:2:125:136:147m\x1b[58;5;44;2m",
            b"\x1b[m\x1b[10A\x1b[3E\x1b[2K\x1b[39m\x1b[10`a\x1b[100b\x1b[?1l\x1b[;;m\x1b[:5m",
            "é\x1b[31mé\x1b[3 q\x1b[?1;2$p\x1b[>?c\x1b[1\n2m\x1b[1\x1b[2m\x1b[1\x7f2m\x1b[99999999m".as_bytes(),
            b"\x1b[1;2;3;4;5;6;7;8;9;10;11;12;13;14;15;16;17;18;19;20;21;22;23;24;25;26;27;28;29;30;31;32;33m",
            b"\x1b[0:10:100:1000;65534:65535:65536;000000099999m",
        ];
        for input in inputs {
            let mut expected = Dispatcher::default();
            let mut parser = Parser::<1024>::default();
            for byte in *input {
                parser.advance(&mut expected, std::slice::from_ref(byte));
            }
            for split in 0..=input.len() {
                let mut actual = Dispatcher::default();
                let mut parser = Parser::<1024>::default();
                parser.advance(&mut actual, &input[..split]);
                parser.advance(&mut actual, &input[split..]);
                assert_eq!(actual.dispatched, expected.dispatched, "split {split}");
            }
        }
    }

    #[test]
    fn parse_osc() {
        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, OSC_BYTES);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Osc(params, _) => {
                assert_eq!(params.len(), 2);
                assert_eq!(params[0], &OSC_BYTES[2..3]);
                assert_eq!(params[1], &OSC_BYTES[4..(OSC_BYTES.len() - 1)]);
            },
            _ => panic!("expected osc sequence"),
        }
    }

    #[test]
    fn parse_empty_osc() {
        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, &[0x1B, 0x5D, 0x07]);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Osc(..) => (),
            _ => panic!("expected osc sequence"),
        }
    }

    #[test]
    fn parse_osc_max_params() {
        let params = ";".repeat(params::MAX_PARAMS + 1);
        let input = format!("\x1b]{}\x1b", &*params).into_bytes();
        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, &input);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Osc(params, _) => {
                assert_eq!(params.len(), MAX_OSC_PARAMS);
                let (last, params) = params.split_last().unwrap();
                assert!(params.iter().all(Vec::is_empty));
                let separators = params::MAX_PARAMS + 1 - (MAX_OSC_PARAMS - 1);
                assert_eq!(*last, vec![b';'; separators]);
            },
            _ => panic!("expected osc sequence"),
        }
    }

    #[test]
    fn last_osc_param_keeps_the_rest_at_every_split() {
        let fields: Vec<_> = (0..40).map(|i| format!("field{i}")).collect();
        let input = format!("\x1b]{}\x07", fields.join(";")).into_bytes();
        for split in 0..=input.len() {
            let mut dispatcher = Dispatcher::default();
            let mut parser: Parser = Parser::default();
            parser.advance(&mut dispatcher, &input[..split]);
            parser.advance(&mut dispatcher, &input[split..]);

            let [Sequence::Osc(params, true)] = dispatcher.dispatched.as_slice() else {
                panic!("expected one osc sequence");
            };
            assert_eq!(params.len(), MAX_OSC_PARAMS);
            assert_eq!(params.join(&b';'), fields.join(";").into_bytes(), "split at {split}");
        }
    }

    #[test]
    fn osc_bell_terminated() {
        const INPUT: &[u8] = b"\x1b]11;ff/00/ff\x07";
        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Osc(_, true) => (),
            _ => panic!("expected osc with bell terminator"),
        }
    }

    #[test]
    fn osc_c0_st_terminated() {
        const INPUT: &[u8] = b"\x1b]11;ff/00/ff\x1b\\";
        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 2);
        match &dispatcher.dispatched[0] {
            Sequence::Osc(_, false) => (),
            _ => panic!("expected osc with ST terminator"),
        }
    }

    #[test]
    fn parse_osc_with_utf8_arguments() {
        const INPUT: &[u8] = &[
            0x0D, 0x1B, 0x5D, 0x32, 0x3B, 0x65, 0x63, 0x68, 0x6F, 0x20, 0x27, 0xC2, 0xAF, 0x5C,
            0x5F, 0x28, 0xE3, 0x83, 0x84, 0x29, 0x5F, 0x2F, 0xC2, 0xAF, 0x27, 0x20, 0x26, 0x26,
            0x20, 0x73, 0x6C, 0x65, 0x65, 0x70, 0x20, 0x31, 0x07,
        ];
        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched[0], Sequence::Execute(b'\r'));
        let osc_data = INPUT[5..(INPUT.len() - 1)].into();
        assert_eq!(dispatcher.dispatched[1], Sequence::Osc(vec![vec![b'2'], osc_data], true));
        assert_eq!(dispatcher.dispatched.len(), 2);
    }

    #[test]
    fn osc_containing_string_terminator() {
        const INPUT: &[u8] = b"\x1b]2;\xe6\x9c\xab\x1b\\";
        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 2);
        match &dispatcher.dispatched[0] {
            Sequence::Osc(params, _) => {
                assert_eq!(params[1], &INPUT[4..(INPUT.len() - 2)]);
            },
            _ => panic!("expected osc sequence"),
        }
    }

    #[test]
    fn exceed_max_buffer_size() {
        const NUM_BYTES: usize = 1124;
        const INPUT_START: &[u8] = b"\x1b]52;s";
        const INPUT_END: &[u8] = b"\x07";

        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        // Create valid OSC escape
        parser.advance(&mut dispatcher, INPUT_START);

        // Exceed max buffer size
        parser.advance(&mut dispatcher, &[b'a'; NUM_BYTES]);

        // Terminate escape for dispatch
        parser.advance(&mut dispatcher, INPUT_END);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Osc(params, _) => {
                assert_eq!(params.len(), 2);
                assert_eq!(params[0], b"52");

                assert_eq!(params[1].len(), NUM_BYTES + INPUT_END.len());
            },
            _ => panic!("expected osc sequence"),
        }
    }

    #[test]
    fn parse_csi_max_params() {
        // This will build a list of repeating '1;'s
        // The length is MAX_PARAMS - 1 because the last semicolon is interpreted
        // as an implicit zero, making the total number of parameters MAX_PARAMS
        let params = "1;".repeat(params::MAX_PARAMS - 1);
        let input = format!("\x1b[{}p", &*params).into_bytes();

        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, &input);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Csi(params, _, ignore, _) => {
                assert_eq!(params.len(), params::MAX_PARAMS);
                assert!(!ignore);
            },
            _ => panic!("expected csi sequence"),
        }
    }

    #[test]
    fn parse_csi_params_ignore_long_params() {
        // This will build a list of repeating '1;'s
        // The length is MAX_PARAMS because the last semicolon is interpreted
        // as an implicit zero, making the total number of parameters MAX_PARAMS + 1
        let params = "1;".repeat(params::MAX_PARAMS);
        let input = format!("\x1b[{}p", &*params).into_bytes();

        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, &input);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Csi(params, _, ignore, _) => {
                assert_eq!(params.len(), params::MAX_PARAMS);
                assert!(ignore);
            },
            _ => panic!("expected csi sequence"),
        }
    }

    #[test]
    fn parse_csi_params_trailing_semicolon() {
        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, b"\x1b[4;m");

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Csi(params, ..) => assert_eq!(params, &[[4], [0]]),
            _ => panic!("expected csi sequence"),
        }
    }

    #[test]
    fn parse_csi_params_leading_semicolon() {
        // Create dispatcher and check state
        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, b"\x1b[;4m");

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Csi(params, ..) => assert_eq!(params, &[[0], [4]]),
            _ => panic!("expected csi sequence"),
        }
    }

    #[test]
    fn parse_long_csi_param() {
        // The important part is the parameter, which is (i64::MAX + 1)
        const INPUT: &[u8] = b"\x1b[9223372036854775808m";
        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Csi(params, ..) => assert_eq!(params, &[[u16::MAX]]),
            _ => panic!("expected csi sequence"),
        }
    }

    #[test]
    fn csi_reset() {
        const INPUT: &[u8] = b"\x1b[3;1\x1b[?1049h";
        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Csi(params, intermediates, ignore, _) => {
                assert_eq!(intermediates, b"?");
                assert_eq!(params, &[[1049]]);
                assert!(!ignore);
            },
            _ => panic!("expected csi sequence"),
        }
    }

    #[test]
    fn csi_subparameters() {
        const INPUT: &[u8] = b"\x1b[38:2:255:0:255;1m";
        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Csi(params, intermediates, ignore, _) => {
                assert_eq!(params, &[vec![38, 2, 255, 0, 255], vec![1]]);
                assert_eq!(intermediates, &[]);
                assert!(!ignore);
            },
            _ => panic!("expected csi sequence"),
        }
    }

    #[test]
    fn parse_dcs_max_params() {
        let params = "1;".repeat(params::MAX_PARAMS + 1);
        let input = format!("\x1bP{}p", &*params).into_bytes();
        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, &input);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::DcsHook(params, _, ignore, _) => {
                assert_eq!(params.len(), params::MAX_PARAMS);
                assert!(params.iter().all(|param| param == &[1]));
                assert!(ignore);
            },
            _ => panic!("expected dcs sequence"),
        }
    }

    #[test]
    fn dcs_reset() {
        const INPUT: &[u8] = b"\x1b[3;1\x1bP1$tx\x9c";
        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 3);
        match &dispatcher.dispatched[0] {
            Sequence::DcsHook(params, intermediates, ignore, _) => {
                assert_eq!(intermediates, b"$");
                assert_eq!(params, &[[1]]);
                assert!(!ignore);
            },
            _ => panic!("expected dcs sequence"),
        }
        assert_eq!(dispatcher.dispatched[1], Sequence::DcsPut(b'x'));
        assert_eq!(dispatcher.dispatched[2], Sequence::DcsUnhook);
    }

    #[test]
    fn parse_dcs() {
        const INPUT: &[u8] = b"\x1bP0;1|17/ab\x9c";
        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 7);
        match &dispatcher.dispatched[0] {
            Sequence::DcsHook(params, _, _, c) => {
                assert_eq!(params, &[[0], [1]]);
                assert_eq!(c, &'|');
            },
            _ => panic!("expected dcs sequence"),
        }
        for (i, byte) in b"17/ab".iter().enumerate() {
            assert_eq!(dispatcher.dispatched[1 + i], Sequence::DcsPut(*byte));
        }
        assert_eq!(dispatcher.dispatched[6], Sequence::DcsUnhook);
    }

    #[test]
    fn intermediate_reset_on_dcs_exit() {
        const INPUT: &[u8] = b"\x1bP=1sZZZ\x1b+\x5c";
        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 6);
        match &dispatcher.dispatched[5] {
            Sequence::Esc(intermediates, ..) => assert_eq!(intermediates, b"+"),
            _ => panic!("expected esc sequence"),
        }
    }

    #[test]
    fn esc_reset() {
        const INPUT: &[u8] = b"\x1b[3;1\x1b(A";
        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Esc(intermediates, ignore, byte) => {
                assert_eq!(intermediates, b"(");
                assert_eq!(*byte, b'A');
                assert!(!ignore);
            },
            _ => panic!("expected esc sequence"),
        }
    }

    #[test]
    fn esc_reset_intermediates() {
        const INPUT: &[u8] = b"\x1b[?2004l\x1b#8";
        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 2);
        assert_eq!(dispatcher.dispatched[0], Sequence::Csi(vec![vec![2004]], vec![63], false, 'l'));
        assert_eq!(dispatcher.dispatched[1], Sequence::Esc(vec![35], false, 56));
    }

    #[test]
    fn params_buffer_filled_with_subparam() {
        const INPUT: &[u8] = b"\x1b[::::::::::::::::::::::::::::::::x\x1b";
        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Csi(params, intermediates, ignore, c) => {
                assert_eq!(intermediates, &[]);
                assert_eq!(params, &[[0; 32]]);
                assert_eq!(c, &'x');
                assert!(ignore);
            },
            _ => panic!("expected csi sequence"),
        }
    }

    #[test]
    fn unicode() {
        const INPUT: &[u8] = b"\xF0\x9F\x8E\x89_\xF0\x9F\xA6\x80\xF0\x9F\xA6\x80_\xF0\x9F\x8E\x89";

        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 6);
        assert_eq!(dispatcher.dispatched[0], Sequence::Print('🎉'));
        assert_eq!(dispatcher.dispatched[1], Sequence::Print('_'));
        assert_eq!(dispatcher.dispatched[2], Sequence::Print('🦀'));
        assert_eq!(dispatcher.dispatched[3], Sequence::Print('🦀'));
        assert_eq!(dispatcher.dispatched[4], Sequence::Print('_'));
        assert_eq!(dispatcher.dispatched[5], Sequence::Print('🎉'));
    }

    #[test]
    fn invalid_utf8() {
        const INPUT: &[u8] = b"a\xEF\xBCb";

        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 3);
        assert_eq!(dispatcher.dispatched[0], Sequence::Print('a'));
        assert_eq!(dispatcher.dispatched[1], Sequence::Print('�'));
        assert_eq!(dispatcher.dispatched[2], Sequence::Print('b'));
    }

    #[test]
    fn partial_utf8() {
        const INPUT: &[u8] = b"\xF0\x9F\x9A\x80";

        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, &INPUT[..1]);
        parser.advance(&mut dispatcher, &INPUT[1..2]);
        parser.advance(&mut dispatcher, &INPUT[2..3]);
        parser.advance(&mut dispatcher, &INPUT[3..]);

        assert_eq!(dispatcher.dispatched.len(), 1);
        assert_eq!(dispatcher.dispatched[0], Sequence::Print('🚀'));
    }

    #[test]
    fn partial_utf8_separating_utf8() {
        // This is different from the `partial_utf8` test since it has a multi-byte UTF8
        // character after the partial UTF8 state, causing a partial byte to be present
        // in the `partial_utf8` buffer after the 2-byte codepoint.

        // "ĸ🎉"
        const INPUT: &[u8] = b"\xC4\xB8\xF0\x9F\x8E\x89";

        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, &INPUT[..1]);
        parser.advance(&mut dispatcher, &INPUT[1..]);

        assert_eq!(dispatcher.dispatched.len(), 2);
        assert_eq!(dispatcher.dispatched[0], Sequence::Print('ĸ'));
        assert_eq!(dispatcher.dispatched[1], Sequence::Print('🎉'));
    }

    #[test]
    fn partial_invalid_utf8() {
        const INPUT: &[u8] = b"a\xEF\xBCb";

        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, &INPUT[..1]);
        parser.advance(&mut dispatcher, &INPUT[1..2]);
        parser.advance(&mut dispatcher, &INPUT[2..3]);
        parser.advance(&mut dispatcher, &INPUT[3..]);

        assert_eq!(dispatcher.dispatched.len(), 3);
        assert_eq!(dispatcher.dispatched[0], Sequence::Print('a'));
        assert_eq!(dispatcher.dispatched[1], Sequence::Print('�'));
        assert_eq!(dispatcher.dispatched[2], Sequence::Print('b'));
    }

    #[test]
    fn partial_invalid_utf8_split() {
        const INPUT: &[u8] = b"\xE4\xBF\x99\xB5";

        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, &INPUT[..2]);
        parser.advance(&mut dispatcher, &INPUT[2..]);

        assert_eq!(dispatcher.dispatched[0], Sequence::Print('俙'));
        assert_eq!(dispatcher.dispatched[1], Sequence::Print('�'));
    }

    #[test]
    fn partial_utf8_into_esc() {
        const INPUT: &[u8] = b"\xD8\x1b012";

        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 4);
        assert_eq!(dispatcher.dispatched[0], Sequence::Print('�'));
        assert_eq!(dispatcher.dispatched[1], Sequence::Esc(Vec::new(), false, b'0'));
        assert_eq!(dispatcher.dispatched[2], Sequence::Print('1'));
        assert_eq!(dispatcher.dispatched[3], Sequence::Print('2'));
    }

    #[test]
    fn c1s() {
        const INPUT: &[u8] = b"\x00\x1f\x80\x90\x98\x9b\x9c\x9d\x9e\x9fa";

        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 11);
        assert_eq!(dispatcher.dispatched[0], Sequence::Execute(0));
        assert_eq!(dispatcher.dispatched[1], Sequence::Execute(31));
        assert_eq!(dispatcher.dispatched[2], Sequence::Execute(128));
        assert_eq!(dispatcher.dispatched[3], Sequence::Execute(144));
        assert_eq!(dispatcher.dispatched[4], Sequence::Execute(152));
        assert_eq!(dispatcher.dispatched[5], Sequence::Execute(155));
        assert_eq!(dispatcher.dispatched[6], Sequence::Execute(156));
        assert_eq!(dispatcher.dispatched[7], Sequence::Execute(157));
        assert_eq!(dispatcher.dispatched[8], Sequence::Execute(158));
        assert_eq!(dispatcher.dispatched[9], Sequence::Execute(159));
        assert_eq!(dispatcher.dispatched[10], Sequence::Print('a'));
    }

    #[test]
    fn execute_anywhere() {
        const INPUT: &[u8] = b"\x18\x1a";

        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 2);
        assert_eq!(dispatcher.dispatched[0], Sequence::Execute(0x18));
        assert_eq!(dispatcher.dispatched[1], Sequence::Execute(0x1A));
    }
    /// Feed `input` split at `split` and return what the parser dispatched.
    fn dispatch_split(input: &[u8], split: usize) -> Vec<Sequence> {
        let mut dispatcher = Dispatcher::default();
        let mut parser: Parser = Parser::default();
        parser.advance(&mut dispatcher, &input[..split]);
        parser.advance(&mut dispatcher, &input[split..]);
        assert!(dispatcher.apc.is_none(), "an APC was left open");
        dispatcher.dispatched
    }

    #[test]
    fn apc_data_is_delivered_whole_across_every_split() {
        const INPUT: &[u8] = b"a\x1b_Gf=32,m=1;QUJDRA==\x1b\\b";
        let expected = vec![
            Sequence::Print('a'),
            Sequence::Apc(b"Gf=32,m=1;QUJDRA==".to_vec(), false),
            Sequence::Print('b'),
        ];

        for split in 0..=INPUT.len() {
            assert_eq!(dispatch_split(INPUT, split), expected, "split at {split}");
        }
    }

    #[test]
    fn an_empty_apc_still_starts_and_ends() {
        for split in 0..=4 {
            assert_eq!(dispatch_split(b"\x1b_\x1b\\", split), vec![Sequence::Apc(vec![], false)]);
        }
    }

    #[test]
    fn can_and_sub_cancel_an_apc() {
        for cancel in [0x18, 0x1A] {
            let input = [b"\x1b_Gabc".as_slice(), &[cancel], b"d"].concat();
            for split in 0..=input.len() {
                assert_eq!(
                    dispatch_split(&input, split),
                    vec![
                        Sequence::Apc(b"Gabc".to_vec(), true),
                        Sequence::Execute(cancel),
                        Sequence::Print('d'),
                    ],
                    "cancel {cancel:#x} split at {split}"
                );
            }
        }
    }

    /// Only `ESC \` completes a command. Any other escape cancels it and is then interpreted
    /// normally, so a command cut off by other output never runs half-received.
    #[test]
    fn another_escape_sequence_cancels_an_apc_and_is_still_dispatched() {
        const INPUT: &[u8] = b"\x1b_Gabc\x1b[31mz";
        for split in 0..=INPUT.len() {
            assert_eq!(
                dispatch_split(INPUT, split),
                vec![
                    Sequence::Apc(b"Gabc".to_vec(), true),
                    Sequence::Csi(vec![vec![31]], vec![], false, 'm'),
                    Sequence::Print('z'),
                ],
                "split at {split}"
            );
        }
        assert_eq!(
            dispatch_split(b"\x1b_Gabc\x1bM", 3),
            vec![Sequence::Apc(b"Gabc".to_vec(), true), Sequence::Esc(vec![], false, b'M')]
        );
    }

    #[test]
    fn an_apc_can_follow_one_that_its_introducer_cancelled() {
        assert_eq!(
            dispatch_split(b"\x1b_one\x1b_two\x1b\\", 5),
            vec![Sequence::Apc(b"one".to_vec(), true), Sequence::Apc(b"two".to_vec(), false)]
        );
    }

    #[test]
    fn apc_data_passes_control_bytes_through_untouched() {
        assert_eq!(
            dispatch_split(b"\x1b_a\nb\x07c\x7f\x1b\\", 3),
            vec![Sequence::Apc(b"a\nb\x07c\x7f".to_vec(), false)]
        );
    }

    #[test]
    fn sos_and_pm_strings_stay_ignored() {
        for introducer in *b"X^" {
            let input = [b"\x1b".as_slice(), &[introducer], b"ignored\x1b\\z"].concat();
            assert_eq!(
                dispatch_split(&input, 5),
                vec![Sequence::Esc(vec![], false, b'\\'), Sequence::Print('z'),]
            );
        }
    }
}
