//! Bulk streaming, shared by the raw printer protocols and the IPP channels.

use crate::{PrinterError, RETRIES};
use makepad_os_core::safe_hw::{UsbDeviceCap, UsbError};

/// A printer holds the pipe while it feeds or prints a page.
pub(crate) const OUT_TIMEOUT_MS: u32 = 30_000;
pub(crate) const IN_TIMEOUT_MS: u32 = 1000;
/// A multiple of every bulk packet size.
pub(crate) const TRANSFER: usize = 16 * 1024;

/// Writes all of `data`. A transfer that fails may already have delivered part
/// of itself, so it is never sent again (that would print it twice): the error
/// says how much the printer is known to have taken. Only a transfer that
/// moved nothing is retried.
pub(crate) fn write_all(dev: &mut impl UsbDeviceCap, ep: u8, data: &[u8]) -> Result<(), PrinterError> {
    let mut sent = 0;
    let mut idle = 0;
    while sent < data.len() {
        let end = data.len().min(sent + TRANSFER);
        match dev.bulk_out(ep, &data[sent..end], OUT_TIMEOUT_MS) {
            Ok(0) if idle < RETRIES => idle += 1,
            Ok(0) => return Err(PrinterError::Incomplete { sent, cause: UsbError::Timeout }),
            Ok(n) if n <= end - sent => {
                sent += n;
                idle = 0;
            }
            Ok(_) => return Err(PrinterError::Incomplete { sent, cause: UsbError::Overflow }),
            Err(cause) => {
                if cause == UsbError::Stall {
                    let _ = dev.reset_endpoint(ep);
                }
                return Err(PrinterError::Incomplete { sent, cause });
            }
        }
    }
    Ok(())
}

/// One read, retrying a stalled or quiet pipe at most [`RETRIES`] times.
/// Zero-length transfers count as quiet.
pub(crate) fn read(dev: &mut impl UsbDeviceCap, ep: u8, buf: &mut [u8]) -> Result<usize, PrinterError> {
    let mut last = UsbError::Timeout;
    for _ in 0..=RETRIES {
        match dev.bulk_in(ep, buf, IN_TIMEOUT_MS) {
            Ok(0) => last = UsbError::Timeout,
            Ok(n) if n <= buf.len() => return Ok(n),
            Ok(_) => return Err(UsbError::Overflow.into()),
            Err(UsbError::Stall) => {
                dev.reset_endpoint(ep)?;
                last = UsbError::Stall;
            }
            Err(UsbError::Timeout) => last = UsbError::Timeout,
            Err(error) => return Err(error.into()),
        }
    }
    Err(last.into())
}
