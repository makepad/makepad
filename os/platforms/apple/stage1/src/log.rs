//! The boot log: every line stage-1 reports goes at once to a 4 KiB buffer, to the HDMI console
//! when one is up and to the ADT's S5L UART when serial output is requested. USB `MAKEPAD1`
//! sends the whole buffer when a host asserts DTR, so a dark screen still yields the full record.
use crate::{arch, dart_hw::Registers, fb::Console, Racy};
use core::{cell::UnsafeCell, fmt};

pub const BOOT_LOG_BYTES: usize = 4096;
const UTRSTAT: u32 = 0x10;
const UTRSTAT_TX_EMPTY: u32 = 1 << 1;
const UTXH: u32 = 0x20;

struct BootLog {
    buf: [u8; BOOT_LOG_BYTES],
    len: usize,
    console: Option<Console>,
    uart: Option<Registers>,
}
static LOG: Racy<BootLog> =
    Racy(UnsafeCell::new(BootLog { buf: [0; BOOT_LOG_BYTES], len: 0, console: None, uart: None }));

/// Every borrow below ends inside its function: nothing here calls back into this module.
fn log() -> &'static mut BootLog {
    unsafe { &mut *LOG.0.get() } // SAFETY: the boot CPU alone, interrupts masked; see above.
}

/// Writes `line` and a newline to the buffer and UART, and to the console when `screen`.
pub fn line(args: fmt::Arguments, screen: bool) {
    let l = log();
    let mut sink = Sink { l: &mut *l };
    let _ = fmt::write(&mut sink, args);
    let _ = fmt::Write::write_str(&mut sink, "\n");
    if screen {
        if let Some(c) = l.console.as_mut() {
            let _ = fmt::write(c, args);
            c.newline();
        }
    }
}

struct Sink<'a> {
    l: &'a mut BootLog,
}
impl fmt::Write for Sink<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let n = s.len().min(BOOT_LOG_BYTES - self.l.len);
        self.l.buf[self.l.len..self.l.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.l.len += n;
        if let Some(u) = self.l.uart {
            if s.bytes().any(|b| !uart_put(u, b)) {
                self.l.uart = None;
            }
        }
        Ok(())
    }
}

/// One byte into the TX holding register once the FIFO drains; false on an abort or after 1 ms.
fn uart_put(u: Registers, b: u8) -> bool {
    let start = arch::cntpct();
    loop {
        match u.read(UTRSTAT) {
            Ok(s) if s & UTRSTAT_TX_EMPTY != 0 => return u.write(UTXH, b.into()).is_ok(),
            Ok(_) if arch::cntpct().wrapping_sub(start) < crate::timer_freq() / 1000 => {}
            _ => return false,
        }
    }
}

/// Starts mirroring to the S5L UART at `uart` if its status register reads sanely.
pub fn set_uart(uart: Option<Registers>) {
    log().uart = uart.filter(|u| u.read(UTRSTAT).is_ok_and(|s| s != u32::MAX));
}

pub fn set_console(c: Option<Console>) {
    log().console = c;
}

/// Takes the console out, so a reporter that cannot return owns it alone.
pub fn take_console() -> Option<Console> {
    log().console.take()
}

/// Runs `f` on the console, if any.
pub fn with_console<R>(f: impl FnOnce(&mut Console) -> R) -> Option<R> {
    log().console.as_mut().map(f)
}

/// Draws the lines logged so far, for a console that came up after them.
pub fn replay() {
    let l = log();
    if let Some(c) = l.console.as_mut() {
        for &b in &l.buf[..l.len] {
            c.put(b);
        }
    }
}

pub fn len() -> usize { log().len }

/// Copies log bytes from `pos` into `dst`; returns how many.
pub fn copy(pos: usize, dst: &mut [u8]) -> usize {
    let l = log();
    let src = l.buf.get(pos..l.len).unwrap_or(&[]);
    let n = src.len().min(dst.len());
    dst[..n].copy_from_slice(&src[..n]);
    n
}

/// `say!(...)`: one line to the log, the UART and the screen.
#[macro_export]
macro_rules! say {
    ($($t:tt)*) => { $crate::log::line(format_args!($($t)*), true) };
}
/// `note!(...)`: one line to the log and the UART only (the screen keeps its layout).
#[macro_export]
macro_rules! note {
    ($($t:tt)*) => { $crate::log::line(format_args!($($t)*), false) };
}
