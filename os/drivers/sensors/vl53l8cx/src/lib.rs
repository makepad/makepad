//! ST VL53L8CX: 8x8 zone time-of-flight depth sensor, over SPI.
//!
//! Written from `os/docs/hw/rk3566/rk3566-spi3-tof.md` only. That file leaves much of what ranging
//! needs [UNKNOWN]: the first firmware page, the start routine, the message header, and the layout
//! and scale of a result. Here each of those is a value the caller must give, never a default.
//!
//! The order of use is fixed by types: `probe_id` takes the bus and gives it back inside a
//! `Vl53l8cx` only if that chip answered. Firmware goes only through a `Vl53l8cx`, so it cannot
//! reach a bus that was not probed, or another chip.
//!
//! DOD budget:
//! - Layout: `TofFrame` is a flat 200 byte `Copy` block; messages and firmware stay in the caller's
//!   buffers.
//! - Alloc/lock: none. The crate does not link `alloc`.
//! - Reuse: one write path, so the page select guard is in one place.
//! - Forbid: unbounded waits, copies of the firmware, built-in firmware.
#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate std;

pub mod dci;
pub mod firmware;
pub mod frame;

#[cfg(test)]
mod tests;

pub use dci::{BitField, Block, DciCodec, DciError};
pub use firmware::{FirmwareError, FirmwareImage, FirmwareLayout, FirmwareLoader, FirmwarePlan};
pub use frame::{FrameError, FrameLayout, FrameParser, RangeAxis, TofFrame, WordFormat, ZoneValidity};

use core::num::NonZeroU32;

/// Selects the page, on every page. It is also the last address of a page, and where a write that
/// runs into it goes is unknown. So no data is ever written to it.
pub const PAGE_SELECT: u16 = 0x7fff;
/// Registers in a page, `PAGE_SELECT` included.
pub const PAGE_SIZE: usize = 0x8000;
/// On page 0: the device ID, then the revision ID.
pub const DEVICE_ID: u16 = 0x0000;

/// Device and revision ID. [PROVISIONAL] until read from a real sensor.
pub const VL53L8CX_ID: [u8; 2] = [0xf0, 0x0c];
pub const VL53L5CX_ID: [u8; 2] = [0xf0, 0x02];

const WRITE: u16 = 0x8000;

/// SPI transactions with one sensor. The board implements it: mode 3, most significant bit first,
/// 3 MHz at most. Chip select stays low from the header to the last data byte.
pub trait TofSpi {
    type Error;
    /// Most data bytes in one transaction, without the header. At least 1, checked when a driver
    /// for the bus is compiled. `probe_id` needs 2.
    const MAX_DATA: usize;

    /// Sends `header`, then `data`.
    fn write(&mut self, header: [u8; 2], data: &[u8]) -> Result<(), Self::Error>;
    /// Sends `header`, then reads `data`. Returns what MISO carried during the header: a working
    /// sensor repeats the address there.
    fn read(&mut self, header: [u8; 2], data: &mut [u8]) -> Result<[u8; 2], Self::Error>;
    fn delay_us(&mut self, us: u32);
}

/// So that a board can lend its bus to the driver.
impl<T: TofSpi> TofSpi for &mut T {
    type Error = T::Error;
    const MAX_DATA: usize = T::MAX_DATA;

    fn write(&mut self, header: [u8; 2], data: &[u8]) -> Result<(), T::Error> {
        T::write(self, header, data)
    }
    fn read(&mut self, header: [u8; 2], data: &mut [u8]) -> Result<[u8; 2], T::Error> {
        T::read(self, header, data)
    }
    fn delay_us(&mut self, us: u32) {
        T::delay_us(self, us)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TofError<E> {
    Bus(E),
    /// The registers do not fit in a page. Nothing was sent.
    OutOfPage,
    /// The write would put data on `PAGE_SELECT`. Nothing was sent.
    WritesPageSelect,
    /// Not ready after the last poll.
    Timeout,
}

/// One read, and what MISO carried during its header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading<const N: usize> {
    pub echo: [u8; 2],
    pub data: [u8; N],
}

/// What the probe saw, for a log. The address of the first read is not zero, so its echo tells a
/// dead MISO line from a wrong page or register.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProbeTrace {
    /// `PAGE_SELECT` before the probe changed it.
    pub page: Option<Reading<1>>,
    pub id: Option<Reading<2>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeError<E> {
    /// The ID needs one read of two bytes, and the bus has `MAX_DATA` 1. Nothing was sent.
    TransferTooShort,
    /// `PAGE_SELECT` could not be read. Nothing was written.
    ReadPage(E),
    SelectPage(E),
    ReadId(E),
    /// A VL53L5CX answered. It has no SPI, so this is a fault, although a known one.
    NotSpiCapable,
    /// Not the ID of a sensor this driver knows.
    UnknownId([u8; 2]),
}

/// A probe that found a VL53L8CX.
#[derive(Debug)]
pub struct VerifiedVl53l8cx<B: TofSpi> {
    pub device: Vl53l8cx<B>,
    pub trace: ProbeTrace,
    /// The old page could not be selected again. See `probe_id`.
    pub restore_error: Option<B::Error>,
}

/// A probe that did not. The bus comes back for another try.
#[derive(Debug)]
pub struct RejectedProbe<B: TofSpi> {
    pub bus: B,
    pub error: ProbeError<B::Error>,
    pub trace: ProbeTrace,
    /// The old page could not be selected again, on top of `error`. See `probe_id`.
    pub restore_error: Option<B::Error>,
}

pub type ProbeResult<B> = Result<VerifiedVl53l8cx<B>, RejectedProbe<B>>;

/// Identifies the sensor. Until the chip is known this writes only `PAGE_SELECT`: page 0, then the
/// value it had before. If its first read fails, nothing is written.
///
/// The old value is written back whether or not the ID could be read, also when selecting page 0
/// failed, as that write may have reached the chip.
///
/// The selected page is unknown afterwards if `restore_error` is set. It is also unknown if
/// `PAGE_SELECT` does not read back the page, which no document settles. `Vl53l8cx` does not
/// depend on it: each of its operations selects its own page.
pub fn probe_id<B: TofSpi>(mut bus: B) -> ProbeResult<B> {
    const { assert!(B::MAX_DATA >= 1, "TofSpi::MAX_DATA must be at least 1") };
    let mut trace = ProbeTrace::default();
    if B::MAX_DATA < 2 {
        return Err(RejectedProbe { bus, error: ProbeError::TransferTooShort, trace, restore_error: None });
    }
    let page = match read_once::<B, 1>(&mut bus, PAGE_SELECT) {
        Ok(page) => page,
        Err(error) => return Err(RejectedProbe { bus, error: ProbeError::ReadPage(error), trace, restore_error: None }),
    };
    trace.page = Some(page);

    let id = match select_page(&mut bus, 0) {
        Ok(()) => read_once::<B, 2>(&mut bus, DEVICE_ID).map_err(ProbeError::ReadId),
        Err(error) => Err(ProbeError::SelectPage(error)),
    };
    let restore_error = select_page(&mut bus, page.data[0]).err();

    let error = match id {
        Ok(id) => {
            trace.id = Some(id);
            match id.data {
                VL53L8CX_ID => return Ok(VerifiedVl53l8cx { device: Vl53l8cx { bus }, trace, restore_error }),
                VL53L5CX_ID => ProbeError::NotSpiCapable,
                other => ProbeError::UnknownId(other),
            }
        }
        Err(error) => error,
    };
    Err(RejectedProbe { bus, error, trace, restore_error })
}

/// A VL53L8CX and the bus it answered on. Only `probe_id` makes one.
#[derive(Debug)]
pub struct Vl53l8cx<B: TofSpi> {
    bus: B,
}

impl<B: TofSpi> Vl53l8cx<B> {
    /// Gives the bus back. To use the sensor again, probe it again.
    pub fn release(self) -> B {
        self.bus
    }

    /// Writes `data` to consecutive registers from `addr`. Refused before anything is sent if any
    /// byte would land on `PAGE_SELECT`, however the bus splits the transfer.
    pub fn write(&mut self, page: u8, addr: u16, data: &[u8]) -> Result<(), TofError<B::Error>> {
        check_range(addr, data.len())?;
        if usize::from(addr) + data.len() > usize::from(PAGE_SELECT) {
            return Err(TofError::WritesPageSelect);
        }
        if data.is_empty() {
            return Ok(());
        }
        select_page(&mut self.bus, page).map_err(TofError::Bus)?;
        let mut at = addr;
        for chunk in data.chunks(B::MAX_DATA) {
            self.bus.write((at | WRITE).to_be_bytes(), chunk).map_err(TofError::Bus)?;
            at += chunk.len() as u16;
        }
        Ok(())
    }

    /// Reads consecutive registers from `addr`. A read may include `PAGE_SELECT`. After an error
    /// `data` may be partly filled.
    pub fn read(&mut self, page: u8, addr: u16, data: &mut [u8]) -> Result<(), TofError<B::Error>> {
        check_range(addr, data.len())?;
        if data.is_empty() {
            return Ok(());
        }
        select_page(&mut self.bus, page).map_err(TofError::Bus)?;
        let mut at = addr;
        for chunk in data.chunks_mut(B::MAX_DATA) {
            self.bus.read(at.to_be_bytes(), chunk).map_err(TofError::Bus)?;
            at += chunk.len() as u16;
        }
        Ok(())
    }

    /// Waits until `ready` says so. It is asked at once, then after each `interval_us`, `polls`
    /// times in all.
    ///
    /// The interrupt lasts about 100 us, so `ready` must take a flag that the board latched on the
    /// pin's edge, not look at the pin. An edge from before this call then counts, without a delay.
    /// `ready` gets the sensor, for a status register once one is known.
    pub fn wait_ready(
        &mut self,
        polls: NonZeroU32,
        interval_us: u32,
        mut ready: impl FnMut(&mut Self) -> Result<bool, TofError<B::Error>>,
    ) -> Result<(), TofError<B::Error>> {
        for poll in 0..polls.get() {
            if poll > 0 {
                self.bus.delay_us(interval_us);
            }
            if ready(self)? {
                return Ok(());
            }
        }
        Err(TofError::Timeout)
    }
}

fn check_range<E>(addr: u16, len: usize) -> Result<(), TofError<E>> {
    // `addr` itself must be a register, also for an empty transfer.
    if addr > PAGE_SELECT || len > PAGE_SIZE - usize::from(addr) {
        return Err(TofError::OutOfPage);
    }
    Ok(())
}

/// The only write to `PAGE_SELECT`.
fn select_page<B: TofSpi>(bus: &mut B, page: u8) -> Result<(), B::Error> {
    bus.write((PAGE_SELECT | WRITE).to_be_bytes(), &[page])
}

fn read_once<B: TofSpi, const N: usize>(bus: &mut B, addr: u16) -> Result<Reading<N>, B::Error> {
    let mut data = [0; N];
    let echo = bus.read(addr.to_be_bytes(), &mut data)?;
    Ok(Reading { echo, data })
}
