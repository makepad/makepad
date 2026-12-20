//! Capability-scoped USB printers: IPP-over-USB (class 07/01/04) and the raw
//! bidirectional and unidirectional printer protocols (02 and 01).
//!
//! An IPP printer offers two or more channels, so a status question never
//! waits behind a streaming job: [`UsbPrinter::begin`] takes an idle one,
//! [`UsbPrinter::send`] streams into it and [`UsbPrinter::finish`] reads the
//! reply. A device with fewer than two IPP interfaces is driven raw when it
//! offers that, and over its one channel otherwise.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
extern crate alloc;

mod desc;
mod ieee1284;
mod ipp_usb;
mod raw_usb;

use alloc::{vec, vec::Vec};
use desc::Interface;
pub use desc::{CLASS_PRINTER, MAX_IPP_CHANNELS, SUBCLASS_PRINTER};
pub use ieee1284::{DeviceId, PortFault, PortStatus};
pub use ipp_usb::HttpResponse;
use makepad_os_core::safe_hw::{UsbDeviceCap, UsbError};

/// Attempts after the first for a transfer that moved nothing.
pub const RETRIES: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrinterError {
    Usb(UsbError),
    /// A job transfer failed after the printer took `sent` bytes of the last write.
    Incomplete { sent: usize, cause: UsbError },
    /// Every IPP channel is in a request.
    Busy,
    /// This printer, or this channel, cannot do that.
    Unsupported,
    Protocol(&'static str),
}

impl From<UsbError> for PrinterError {
    fn from(error: UsbError) -> Self {
        Self::Usb(error)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Ipp { channels: usize },
    Raw { bidirectional: bool },
}

/// One request in flight. Hand it back to [`UsbPrinter::finish`] or
/// [`UsbPrinter::abort`].
#[derive(Debug, PartialEq, Eq)]
pub struct Channel(usize);

pub struct UsbPrinter<D: UsbDeviceCap> {
    dev: D,
    id: DeviceId,
    interfaces: Vec<Interface>,
    busy: Vec<bool>,
    ipp: bool,
}

fn activate(dev: &mut impl UsbDeviceCap, i: &Interface) -> Result<(), UsbError> {
    if i.alt != 0 {
        return dev.set_interface(i.number, i.alt);
    }
    let mut pipes = vec![i.output];
    pipes.extend(i.input);
    dev.configure_endpoints(&pipes)
}

pub fn usb_printer_probe<D: UsbDeviceCap>(mut dev: D) -> Result<UsbPrinter<D>, UsbError> {
    let functions = desc::find(dev.config_desc()).ok_or(UsbError::InvalidArg)?;
    let (interfaces, ipp) = match functions.raw {
        Some(raw) if functions.ipp.len() < 2 => (vec![raw], false),
        _ => (functions.ipp, true),
    };
    for i in &interfaces {
        activate(&mut dev, i)?;
    }
    // A printer that will not name itself still prints.
    let id = ieee1284::device_id(&mut dev, interfaces[0].number, interfaces[0].alt).unwrap_or_default();
    let busy = vec![false; interfaces.len()];
    Ok(UsbPrinter { dev, id, interfaces, busy, ipp })
}

impl<D: UsbDeviceCap> UsbPrinter<D> {
    pub fn device_id(&self) -> &DeviceId {
        &self.id
    }

    pub fn mode(&self) -> Mode {
        if self.ipp {
            Mode::Ipp { channels: self.interfaces.len() }
        } else {
            Mode::Raw { bidirectional: self.interfaces[0].input.is_some() }
        }
    }

    pub fn into_inner(self) -> D {
        self.dev
    }

    /// Starts `POST path` on an idle IPP channel.
    pub fn begin(&mut self, path: &str) -> Result<Channel, PrinterError> {
        if !self.ipp {
            return Err(PrinterError::Unsupported);
        }
        let head = ipp_usb::request_head(path)?;
        let at = self.busy.iter().position(|busy| !busy).ok_or(PrinterError::Busy)?;
        self.busy[at] = true;
        let ep = self.interfaces[at].output.0.address;
        if let Err(error) = raw_usb::write_all(&mut self.dev, ep, &head) {
            self.abort(Channel(at));
            return Err(error);
        }
        Ok(Channel(at))
    }

    /// Streams the next piece of the request body. On an error the request is
    /// over and only [`Self::abort`] is left to do.
    pub fn send(&mut self, channel: &Channel, data: &[u8]) -> Result<(), PrinterError> {
        let ep = self.interfaces[channel.0].output.0.address;
        ipp_usb::write_chunk(&mut self.dev, ep, data)
    }

    /// Ends the body and reads the response. A channel that fails is reset.
    pub fn finish(&mut self, channel: Channel) -> Result<HttpResponse, PrinterError> {
        let interface = &self.interfaces[channel.0];
        let output = interface.output.0.address;
        let input = interface.input.ok_or(PrinterError::Unsupported)?.0.address;
        let response = raw_usb::write_all(&mut self.dev, output, b"0\r\n\r\n")
            .and_then(|()| ipp_usb::read_response(&mut self.dev, input));
        match response {
            Ok(response) => {
                self.busy[channel.0] = false;
                Ok(response)
            }
            Err(error) => {
                self.abort(channel);
                Err(error)
            }
        }
    }

    /// Gives up a request. The channel's pipes are returned to idle; one that
    /// cannot be stays out of use.
    pub fn abort(&mut self, channel: Channel) {
        let i = self.interfaces[channel.0];
        let reset = if i.alt != 0 {
            self.dev.set_interface(i.number, i.alt)
        } else {
            let input = i.input.map(|p| self.dev.reset_endpoint(p.0.address)).unwrap_or(Ok(()));
            self.dev.reset_endpoint(i.output.0.address).and(input)
        };
        // drop what is left of an unfinished response
        if let (Ok(()), Some((input, _))) = (reset, i.input) {
            let mut stale = vec![0; raw_usb::TRANSFER];
            for _ in 0..=RETRIES {
                if !matches!(self.dev.bulk_in(input.address, &mut stale, 10), Ok(n) if n > 0) {
                    break;
                }
            }
        }
        self.busy[channel.0] = reset.is_err();
    }

    /// One whole request: the IPP message, with any document already appended.
    pub fn post(&mut self, path: &str, body: &[u8]) -> Result<HttpResponse, PrinterError> {
        let channel = self.begin(path)?;
        if let Err(error) = self.send(&channel, body) {
            self.abort(channel);
            return Err(error);
        }
        self.finish(channel)
    }

    /// Streams page-language bytes to a raw printer.
    pub fn write_raw(&mut self, data: &[u8]) -> Result<(), PrinterError> {
        if self.ipp {
            return Err(PrinterError::Unsupported);
        }
        raw_usb::write_all(&mut self.dev, self.interfaces[0].output.0.address, data)
    }

    /// Reads what a bidirectional raw printer says back.
    pub fn read_raw(&mut self, buf: &mut [u8]) -> Result<usize, PrinterError> {
        let input = self.interfaces[0].input.filter(|_| !self.ipp).ok_or(PrinterError::Unsupported)?;
        raw_usb::read(&mut self.dev, input.0.address, buf)
    }

    pub fn port_status(&mut self) -> Result<PortStatus, PrinterError> {
        Ok(ieee1284::port_status(&mut self.dev, self.interfaces[0].number)?)
    }

    /// Flushes a raw printer after a failed or canceled job.
    pub fn soft_reset(&mut self) -> Result<(), PrinterError> {
        if self.ipp {
            return Err(PrinterError::Unsupported);
        }
        Ok(ieee1284::soft_reset(&mut self.dev, self.interfaces[0].number)?)
    }
}

#[cfg(test)]
mod tests;
