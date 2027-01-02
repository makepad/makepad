//! The registers of function 0: the CCCR of the card and the FBR of each function.
#![forbid(unsafe_code)]

use super::cmd::{AddressMode, Command, Count, Direction, EncodeError, MAX_ADDRESS, MAX_FUNCTION};
use super::{read_byte, send_io, write_byte, DataPhase, HostError, SdioError, SdioHost};

pub const REVISION: u32 = 0x00;
pub const SD_REVISION: u32 = 0x01;
pub const IO_ENABLE: u32 = 0x02;
pub const IO_READY: u32 = 0x03;
pub const INT_ENABLE: u32 = 0x04;
pub const INT_PENDING: u32 = 0x05;
pub const ABORT: u32 = 0x06;
pub const BUS_INTERFACE: u32 = 0x07;
pub const CAPABILITY: u32 = 0x08;
pub const CIS_POINTER: u32 = 0x09;
pub const BLOCK_SIZE: u32 = 0x10;
pub const POWER_CONTROL: u32 = 0x12;
pub const BUS_SPEED: u32 = 0x13;
pub const UHS_SUPPORT: u32 = 0x14;
pub const INTERRUPT_EXTENSION: u32 = 0x16;
/// [`INTERRUPT_EXTENSION`]: the card can ask for service between transfers on 4 bits without its clock, and
/// does so once the second bit is set.
pub const ASYNC_INTERRUPT: u8 = 1 << 0;
pub const ASYNC_INTERRUPT_ENABLE: u8 = 1 << 1;

/// [`ABORT`]: resets the I/O side of the card.
pub const IO_RESET: u8 = 1 << 3;
/// [`BUS_INTERFACE`]: disconnects the card-detect pull-up on data line 3.
pub const CD_DISABLE: u8 = 1 << 7;
pub const WIDTH_MASK: u8 = 0b11;
pub const WIDTH_FOUR: u8 = 0b10;

/// The interval between reads of [`IO_READY`].
const READY_POLL_MS: u32 = 10;

/// The CCCR as read after selection; `bus_interface` follows [`configure_bus`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cccr {
    pub revision: u8,
    pub sd_revision: u8,
    pub io_enable: u8,
    pub io_ready: u8,
    pub int_enable: u8,
    pub bus_interface: u8,
    pub capability: u8,
    pub bus_speed: u8,
    /// The common CIS, not yet checked.
    pub cis_pointer: u32,
}

impl Cccr {
    pub fn read(host: &mut dyn SdioHost) -> Result<Cccr, SdioError> {
        Ok(Cccr {
            revision: read_byte(host, 0, REVISION)?,
            sd_revision: read_byte(host, 0, SD_REVISION)?,
            io_enable: read_byte(host, 0, IO_ENABLE)?,
            io_ready: read_byte(host, 0, IO_READY)?,
            int_enable: read_byte(host, 0, INT_ENABLE)?,
            bus_interface: read_byte(host, 0, BUS_INTERFACE)?,
            capability: read_byte(host, 0, CAPABILITY)?,
            bus_speed: read_byte(host, 0, BUS_SPEED)?,
            cis_pointer: read_cis_pointer(host, 0)?,
        })
    }

    /// `SMB`: block-mode CMD53 is supported.
    pub const fn has_multi_block(&self) -> bool {
        self.capability >> 1 & 1 != 0
    }

    /// `LSC` without `4BLS`: a low-speed card that has no 4-bit mode.
    pub const fn is_one_bit_only(&self) -> bool {
        self.capability >> 6 & 0b11 == 0b01
    }

    /// The condition for any CMD53.
    pub const fn is_card_detect_disabled(&self) -> bool {
        self.bus_interface & CD_DISABLE != 0
    }
}

/// The registers from [`REVISION`] on, each at its own address.
pub type CccrStart = [u8; 16];

/// Reads the first registers one by one, on the command line alone.
pub fn read_start(host: &mut dyn SdioHost) -> Result<CccrStart, SdioError> {
    let mut start = CccrStart::default();
    for (address, byte) in (REVISION..).zip(&mut start) {
        *byte = read_byte(host, 0, address)?;
    }
    Ok(start)
}

/// The functions that ask for service, bit n for function n. Reading it clears nothing.
pub fn read_int_pending(host: &mut dyn SdioHost) -> Result<u8, SdioError> { read_byte(host, 0, INT_PENDING) }

/// What the card supports beyond [`Cccr`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Support {
    /// Bit 0 (`SMPC`): the card can draw more than the basic limit, bit 1 (`EMPC`): it may.
    pub power_control: u8,
    /// Bit 0 SDR50, 1 SDR104, 2 DDR50.
    pub uhs: u8,
    /// Bit 0: it can ask for service without a clock, bit 1: it may.
    pub interrupt_extension: u8,
}

/// Three plain reads. Nothing that they report is switched on.
pub fn read_support(host: &mut dyn SdioHost) -> Result<Support, SdioError> {
    Ok(Support {
        power_control: read_byte(host, 0, POWER_CONTROL)?,
        uhs: read_byte(host, 0, UHS_SUPPORT)?,
        interrupt_extension: read_byte(host, 0, INTERRUPT_EXTENSION)?,
    })
}

/// Reads the same registers as [`read_start`] with one CMD53 in byte mode, which brings them over the
/// data lines. Not every card serves it: the WQ9201S accepts it, sends nothing and stays in its
/// transfer, and function 0 has no abort.
pub fn read_start_extended(host: &mut dyn SdioHost) -> Result<CccrStart, SdioError> {
    let mut start = CccrStart::default();
    read_extended(host, REVISION, AddressMode::Increment, &mut start)?;
    Ok(start)
}

/// Fills `buf`, at most 512 bytes, from function 0 with one CMD53 in byte mode.
pub(super) fn read_extended(host: &mut dyn SdioHost, address: u32, mode: AddressMode, buf: &mut [u8]) -> Result<(), SdioError> {
    let too_long = EncodeError::Count(buf.len());
    let block_size = u16::try_from(buf.len()).map_err(|_| too_long)?;
    let command = Command::extended(Direction::Read, 0, address, mode, Count::Bytes(block_size.into()))?;
    // Both are in range and the length is not 0, so this cannot wrap.
    let last = address + (u32::from(block_size) - 1);
    if mode == AddressMode::Increment && last > MAX_ADDRESS {
        return Err(EncodeError::Address(last).into());
    }
    if read_byte(host, 0, BUS_INTERFACE)? & CD_DISABLE == 0 {
        return Err(SdioError::CardDetectConnected);
    }
    send_io(host, command, DataPhase::Read { buf, block_size }).map(|_| ())
}

/// The FBR of one function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fbr {
    pub interface_code: u8,
    pub block_size: u16,
    /// The CIS of the function, not yet checked.
    pub cis_pointer: u32,
}

impl Fbr {
    /// Reads the FBR of `function`, 1 to 7.
    pub fn read(host: &mut dyn SdioHost, function: u8) -> Result<Fbr, SdioError> {
        let base = function_base(function)?;
        Ok(Fbr {
            interface_code: read_byte(host, 0, base)? & 0x0F,
            block_size: u16::from_le_bytes([read_byte(host, 0, base + BLOCK_SIZE)?, read_byte(host, 0, base + BLOCK_SIZE + 1)?]),
            cis_pointer: read_cis_pointer(host, base)?,
        })
    }
}

fn function_base(function: u8) -> Result<u32, SdioError> {
    if !(1..=MAX_FUNCTION).contains(&function) {
        return Err(EncodeError::Function(function).into());
    }
    Ok(function as u32 * 0x100)
}

fn read_cis_pointer(host: &mut dyn SdioHost, base: u32) -> Result<u32, SdioError> {
    let at = base + CIS_POINTER;
    Ok(u32::from_le_bytes([read_byte(host, 0, at)?, read_byte(host, 0, at + 1)?, read_byte(host, 0, at + 2)?, 0]))
}

fn write_verified(host: &mut dyn SdioHost, address: u32, wrote: u8) -> Result<(), SdioError> {
    write_byte(host, 0, address, wrote)?;
    let read = read_byte(host, 0, address)?;
    if read != wrote {
        return Err(SdioError::Readback { address, wrote, read });
    }
    Ok(())
}

/// Disconnects card detect and, where the card can, selects 4 bits; every other bit of the
/// register keeps its value. Returns the register: the host's width is the caller's to follow.
pub fn configure_bus(host: &mut dyn SdioHost, cccr: &Cccr) -> Result<u8, SdioError> {
    let width = if cccr.is_one_bit_only() { 0 } else { WIDTH_FOUR };
    let value = read_byte(host, 0, BUS_INTERFACE)? & !WIDTH_MASK | CD_DISABLE | width;
    write_verified(host, BUS_INTERFACE, value)?;
    Ok(value)
}

pub(super) fn set_block_size(host: &mut dyn SdioHost, function: u8, size: u16) -> Result<(), SdioError> {
    let base = function_base(function)?;
    let [low, high] = size.to_le_bytes();
    write_verified(host, base + BLOCK_SIZE, low)?;
    write_verified(host, base + BLOCK_SIZE + 1, high)
}

/// Enables `function` and waits up to `timeout_ms` for it to be ready. One that stays unready is
/// disabled again.
pub(super) fn enable_function(host: &mut dyn SdioHost, function: u8, timeout_ms: u32) -> Result<(), SdioError> {
    function_base(function)?;
    let bit = 1u8 << function;
    let before = read_byte(host, 0, IO_ENABLE)?;
    write_verified(host, IO_ENABLE, before | bit)?;
    let mut waited = 0;
    while read_byte(host, 0, IO_READY)? & bit == 0 {
        let failure = if waited >= timeout_ms {
            Some(SdioError::FunctionNotReady(function))
        } else {
            host.delay_ms(READY_POLL_MS).err().map(SdioError::Host)
        };
        if let Some(e) = failure {
            write_byte(host, 0, IO_ENABLE, before & !bit)?;
            return Err(e);
        }
        waited = waited.saturating_add(READY_POLL_MS);
    }
    Ok(())
}

/// Disables `function`, 1 to 7, and reads that back. Every other function keeps its state.
pub fn disable_function(host: &mut dyn SdioHost, function: u8) -> Result<(), SdioError> {
    function_base(function)?;
    let value = read_byte(host, 0, IO_ENABLE)? & !(1 << function);
    write_verified(host, IO_ENABLE, value)
}

/// Ends the transfer of `function`, 1 to 7, after a failed CMD53.
pub(super) fn abort_function(host: &mut dyn SdioHost, function: u8) -> Result<(), SdioError> {
    function_base(function)?;
    write_byte(host, 0, ABORT, function)
}

/// Resets the I/O side of a card that may already be running. One that has just powered up may
/// not answer, so silence is no failure. An error flag is: CMD0 does not reset the I/O side, so
/// the card would go on in its old state.
pub fn reset_io(host: &mut dyn SdioHost) -> Result<(), SdioError> {
    match send_io(host, Command::write_direct(0, ABORT, IO_RESET, false)?, DataPhase::None) {
        Ok(_) | Err(SdioError::Command { error: HostError::Timeout, .. }) => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdio::{sim::{CardState, SimSdioCard}, BusWidth};

    fn selected() -> SimSdioCard {
        SimSdioCard { state: CardState::Selected, reg_on: true, now_ms: 1_000, clock_hz: 400_000, ..SimSdioCard::stock() }
    }

    #[test]
    fn a_read_that_counts_up_ends_within_the_address_space() {
        let mut card = SimSdioCard { width: BusWidth::Four, ..selected() };
        card.f0[BUS_INTERFACE as usize] = CD_DISABLE | WIDTH_FOUR;
        card.f0.resize(MAX_ADDRESS as usize + 1, 0);
        card.f0[MAX_ADDRESS as usize - 1..].copy_from_slice(&[0x5A, 0xA5]);
        let mut buf = [0; 3];
        for (address, len) in [(MAX_ADDRESS - 1, 3), (MAX_ADDRESS, 2)] {
            assert_eq!(read_extended(&mut card, address, AddressMode::Increment, &mut buf[..len]), Err(EncodeError::Address(MAX_ADDRESS + 1).into()));
        }
        assert!(card.commands.is_empty(), "refused before the bus");
        read_extended(&mut card, MAX_ADDRESS - 1, AddressMode::Increment, &mut buf[..2]).unwrap();
        assert_eq!(buf, [0x5A, 0xA5, 0]);
        // A fixed address has no end to run past.
        read_extended(&mut card, MAX_ADDRESS, AddressMode::Fixed, &mut buf).unwrap();
        assert_eq!(buf, [0xA5; 3]);
    }

    #[test]
    fn the_pending_interrupts_are_one_plain_read() {
        let mut card = selected();
        card.f0[INT_PENDING as usize] = 0x04;
        assert_eq!(read_int_pending(&mut card), Ok(0x04));
        assert_eq!(card.commands, [(52, 0x0A00)]);
    }

    #[test]
    fn what_the_card_supports_is_only_read() {
        let mut card = selected();
        card.f0[0x12..0x17].copy_from_slice(&[1, 0xEE, 3, 0xEE, 2]);
        assert_eq!(read_support(&mut card), Ok(Support { power_control: 1, uhs: 3, interrupt_extension: 2 }));
        assert_eq!(card.commands, [(52, 0x2400), (52, 0x2800), (52, 0x2C00)]);
    }
}
