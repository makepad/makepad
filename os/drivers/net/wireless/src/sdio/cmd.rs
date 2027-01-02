//! SDIO command arguments and responses, as plain values.
#![forbid(unsafe_code)]

/// The largest register address of a function: 17 bits.
pub const MAX_ADDRESS: u32 = 0x1_FFFF;
pub const MAX_FUNCTION: u8 = 7;
/// The largest byte-mode CMD53.
pub const MAX_BYTES: u32 = 512;
/// The largest block-mode CMD53: a count of 512 would encode as 0, "until aborted".
pub const MAX_BLOCKS: u32 = 511;

const WRITE: u32 = 1 << 31;
const READ_AFTER_WRITE: u32 = 1 << 27;
const BLOCK_MODE: u32 = 1 << 27;
const INCREMENT: u32 = 1 << 26;
const VOLTAGE_WINDOW: u32 = 0x00FF_FFFF;
const S18: u32 = 1 << 24;
const R4_STUFF: u32 = 0b11 << 25;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodeError {
    Function(u8),
    /// The address, or the last address of a transfer that counts up, exceeds 17 bits.
    Address(u32),
    /// A byte or block count of zero, above the limit, or not a whole number of blocks.
    Count(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResponseKind {
    None,
    R1,
    /// R1 followed by busy on data line 0.
    R1b,
    R4,
    R5,
    R6,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Read,
    Write,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressMode {
    /// Every byte goes to the same address, as for a FIFO.
    Fixed,
    Increment,
}

/// The length of a CMD53.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Count {
    /// 1 to [`MAX_BYTES`].
    Bytes(u32),
    /// 1 to [`MAX_BLOCKS`].
    Blocks(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Command {
    arg: u32,
    index: u8,
    response: ResponseKind,
}

const _: () = assert!(core::mem::size_of::<Command>() <= 8 && !core::mem::needs_drop::<Command>());

impl Command {
    pub const GO_IDLE_STATE: Command = Command { arg: 0, index: 0, response: ResponseKind::None };
    pub const SEND_RELATIVE_ADDR: Command = Command { arg: 0, index: 3, response: ResponseKind::R6 };
    /// CMD5 with argument 0: asks for the voltage window.
    pub const IO_QUERY_WINDOW: Command = Command { arg: 0, index: 5, response: ResponseKind::R4 };
    pub const VOLTAGE_SWITCH: Command = Command { arg: 0, index: 11, response: ResponseKind::R1 };

    /// CMD5 with the chosen voltage `window` and a request for 1.8 V signalling.
    pub const fn io_send_op_cond_1v8(window: u32) -> Command {
        Command { arg: S18 | window & VOLTAGE_WINDOW, index: 5, response: ResponseKind::R4 }
    }

    pub const fn select_card(rca: u16) -> Command {
        Command { arg: (rca as u32) << 16, index: 7, response: ResponseKind::R1b }
    }

    pub const fn read_direct(function: u8, address: u32) -> Result<Command, EncodeError> {
        match target(function, address) {
            Ok(arg) => Ok(Command { arg, index: 52, response: ResponseKind::R5 }),
            Err(e) => Err(e),
        }
    }

    /// CMD52 write. With `read_back` the R5 carries the register after the write, otherwise it
    /// carries the byte written.
    pub const fn write_direct(function: u8, address: u32, value: u8, read_back: bool) -> Result<Command, EncodeError> {
        let raw = if read_back { READ_AFTER_WRITE } else { 0 };
        match target(function, address) {
            Ok(arg) => Ok(Command { arg: WRITE | raw | arg | value as u32, index: 52, response: ResponseKind::R5 }),
            Err(e) => Err(e),
        }
    }

    pub const fn extended(direction: Direction, function: u8, address: u32, mode: AddressMode, count: Count) -> Result<Command, EncodeError> {
        let mut arg = match target(function, address) {
            Ok(arg) => arg,
            Err(e) => return Err(e),
        };
        match count {
            Count::Bytes(n) if n >= 1 && n <= MAX_BYTES => arg |= n & 0x1FF,
            Count::Blocks(n) if n >= 1 && n <= MAX_BLOCKS => arg |= BLOCK_MODE | n,
            Count::Bytes(n) | Count::Blocks(n) => return Err(EncodeError::Count(n as usize)),
        }
        if matches!(direction, Direction::Write) {
            arg |= WRITE;
        }
        if matches!(mode, AddressMode::Increment) {
            arg |= INCREMENT;
        }
        Ok(Command { arg, index: 53, response: ResponseKind::R5 })
    }

    pub const fn index(self) -> u8 {
        self.index
    }

    pub const fn arg(self) -> u32 {
        self.arg
    }

    pub const fn response(self) -> ResponseKind {
        self.response
    }
}

/// The function and address fields that CMD52 and CMD53 share.
const fn target(function: u8, address: u32) -> Result<u32, EncodeError> {
    if function > MAX_FUNCTION {
        return Err(EncodeError::Function(function));
    }
    if address > MAX_ADDRESS {
        return Err(EncodeError::Address(address));
    }
    Ok((function as u32) << 28 | address << 9)
}

/// The card status that answers CMD7 and CMD11, with the error bits an SDIO card defines
/// (SDIO 3.00 §4.10.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct R1(u32);

impl R1 {
    pub const OUT_OF_RANGE: u32 = 1 << 31;
    pub const COM_CRC_ERROR: u32 = 1 << 23;
    pub const ILLEGAL_COMMAND: u32 = 1 << 22;
    pub const ERROR: u32 = 1 << 19;
    const ERRORS: u32 = Self::OUT_OF_RANGE | Self::COM_CRC_ERROR | Self::ILLEGAL_COMMAND | Self::ERROR;

    pub const fn from_raw(raw: u32) -> R1 {
        R1(raw)
    }

    /// The error bits that are set, in place.
    pub const fn errors(self) -> u32 {
        self.0 & Self::ERRORS
    }
}

/// The answer to CMD5, every bit as received.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct R4(u32);

impl core::fmt::Debug for R4 {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "R4({:#010x})", self.0)
    }
}

impl R4 {
    pub const fn from_raw(raw: u32) -> R4 {
        R4(raw)
    }

    pub const fn raw(self) -> u32 {
        self.0
    }

    pub const fn is_ready(self) -> bool {
        self.0 >> 31 != 0
    }

    /// The number of I/O functions, 0 to 7, without function 0.
    pub const fn num_functions(self) -> u8 {
        (self.0 >> 28 & 7) as u8
    }

    pub const fn has_memory(self) -> bool {
        self.0 >> 27 & 1 != 0
    }

    /// `S18A`: the card accepts a CMD11 switch. Valid only when ready.
    pub const fn accepts_1v8_switch(self) -> bool {
        self.0 & S18 != 0
    }

    pub const fn voltage_window(self) -> u32 {
        self.0 & VOLTAGE_WINDOW
    }

    /// Whether the stuff bits [26:25] are 0, as SDIO 3.00 §3.3 requires.
    pub const fn has_clear_stuff_bits(self) -> bool {
        self.0 & R4_STUFF == 0
    }
}

/// The answer to CMD52 and CMD53.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct R5(u16);

impl R5 {
    pub const COM_CRC_ERROR: u16 = 1 << 15;
    pub const ILLEGAL_COMMAND: u16 = 1 << 14;
    pub const ERROR: u16 = 1 << 11;
    pub const FUNCTION_NUMBER: u16 = 1 << 9;
    pub const OUT_OF_RANGE: u16 = 1 << 8;
    const ERRORS: u16 = Self::COM_CRC_ERROR | Self::ILLEGAL_COMMAND | Self::ERROR | Self::FUNCTION_NUMBER | Self::OUT_OF_RANGE;

    pub const fn from_raw(raw: u32) -> R5 {
        R5(raw as u16)
    }

    pub const fn has_error(self) -> bool {
        self.0 & Self::ERRORS != 0
    }

    /// Bits [15:8], the I/O state in [13:12] included.
    pub const fn flags(self) -> u8 {
        (self.0 >> 8) as u8
    }

    pub const fn data(self) -> u8 {
        self.0 as u8
    }
}

/// The answer to CMD3: the card address and a short card status (SDIO 3.00 §4.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct R6(u32);

impl R6 {
    pub const COM_CRC_ERROR: u32 = 1 << 15;
    pub const ILLEGAL_COMMAND: u32 = 1 << 14;
    pub const ERROR: u32 = 1 << 13;
    const ERRORS: u32 = Self::COM_CRC_ERROR | Self::ILLEGAL_COMMAND | Self::ERROR;

    pub const fn from_raw(raw: u32) -> R6 {
        R6(raw)
    }

    /// The relative card address.
    pub const fn rca(self) -> u16 {
        (self.0 >> 16) as u16
    }

    /// The error bits that are set, in place.
    pub const fn errors(self) -> u32 {
        self.0 & Self::ERRORS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_match_the_hardware_card() {
        let arg = |c: Result<Command, EncodeError>| c.unwrap().arg();
        assert_eq!(arg(Command::write_direct(0, 0x06, 0x08, false)), 0x8000_0C08);
        assert_eq!(arg(Command::read_direct(0, 0x09)), 0x0000_1200);
        assert_eq!(arg(Command::write_direct(0, 0x07, 0x02, false)), 0x8000_0E02);
        assert_eq!(arg(Command::write_direct(0, 0x07, 0x82, false)), 0x8000_0E82);
        assert_eq!(arg(Command::extended(Direction::Write, 1, 0, AddressMode::Increment, Count::Blocks(8))), 0x9C00_0008);
        // Every field at its largest, so none reaches its neighbour.
        assert_eq!(arg(Command::write_direct(7, MAX_ADDRESS, 0xFF, true)), 0xFBFF_FEFF);
        assert_eq!(arg(Command::read_direct(7, MAX_ADDRESS)), 0x73FF_FE00);
        assert_eq!(arg(Command::extended(Direction::Read, 2, 0x10, AddressMode::Fixed, Count::Bytes(511))), 0x2000_21FF);
        assert_eq!(arg(Command::extended(Direction::Read, 2, 0x10, AddressMode::Fixed, Count::Bytes(512))), 0x2000_2000, "512 bytes encode as 0");
        assert_eq!(arg(Command::extended(Direction::Read, 1, 0, AddressMode::Fixed, Count::Blocks(511))), 0x1800_01FF);
    }

    #[test]
    fn fixed_commands_carry_index_argument_and_response() {
        let fields = |c: Command| (c.index(), c.arg(), c.response());
        assert_eq!(fields(Command::GO_IDLE_STATE), (0, 0, ResponseKind::None));
        assert_eq!(fields(Command::IO_QUERY_WINDOW), (5, 0, ResponseKind::R4));
        assert_eq!(fields(Command::io_send_op_cond_1v8(0xFFFF_8000)), (5, 0x01FF_8000, ResponseKind::R4), "only the window and S18R");
        assert_eq!(fields(Command::VOLTAGE_SWITCH), (11, 0, ResponseKind::R1));
        assert_eq!(fields(Command::SEND_RELATIVE_ADDR), (3, 0, ResponseKind::R6));
        assert_eq!(fields(Command::select_card(0xABCD)), (7, 0xABCD_0000, ResponseKind::R1b));
        assert_eq!(Command::read_direct(0, 0).unwrap().index(), 52);
        assert_eq!(Command::extended(Direction::Read, 0, 0, AddressMode::Fixed, Count::Bytes(1)).unwrap().index(), 53);
    }

    #[test]
    fn out_of_range_fields_are_refused() {
        let ext = |f, a, c| Command::extended(Direction::Read, f, a, AddressMode::Increment, c);
        assert_eq!(Command::read_direct(8, 0), Err(EncodeError::Function(8)));
        assert_eq!(Command::write_direct(255, 0, 0, false), Err(EncodeError::Function(255)));
        assert_eq!(ext(8, 0, Count::Bytes(1)), Err(EncodeError::Function(8)));
        assert_eq!(Command::read_direct(0, 0x2_0000), Err(EncodeError::Address(0x2_0000)));
        assert_eq!(Command::write_direct(0, u32::MAX, 0, false), Err(EncodeError::Address(u32::MAX)));
        assert_eq!(ext(1, 0x2_0000, Count::Bytes(1)), Err(EncodeError::Address(0x2_0000)));
        for count in [Count::Bytes(0), Count::Blocks(0)] {
            assert_eq!(ext(1, 0, count), Err(EncodeError::Count(0)));
        }
        assert_eq!(ext(1, 0, Count::Bytes(513)), Err(EncodeError::Count(513)));
        assert_eq!(ext(1, 0, Count::Blocks(512)), Err(EncodeError::Count(512)), "would run until aborted");
        assert_eq!(ext(1, 0, Count::Blocks(513)), Err(EncodeError::Count(513)));
    }

    #[test]
    fn responses_decode_every_field() {
        let r4 = R4::from_raw(0xB9FF_8000);
        assert!(r4.is_ready() && r4.has_memory() && r4.accepts_1v8_switch());
        assert_eq!((r4.num_functions(), r4.voltage_window()), (3, 0xFF_8000));
        let r4 = R4::from_raw(0x7000_0001);
        assert!(!r4.is_ready() && !r4.has_memory() && !r4.accepts_1v8_switch());
        assert_eq!((r4.num_functions(), r4.voltage_window()), (7, 1));
        for stuff in [1 << 25, 1 << 26] {
            let r4 = R4::from_raw(0x9000_0001 | stuff);
            assert_eq!(r4.raw(), 0x9000_0001 | stuff, "kept as received");
            assert!(!r4.has_clear_stuff_bits() && R4::from_raw(!stuff & !(0b11 << 25)).has_clear_stuff_bits());
        }

        assert_eq!(R6::from_raw(0x1234_FFFF).rca(), 0x1234);
        for bit in 0..32 {
            let raw = 1u32 << bit;
            assert_eq!(R6::from_raw(raw).errors(), if [13, 14, 15].contains(&bit) { raw } else { 0 }, "R6 bit {bit}");
            assert_eq!(R1::from_raw(raw).errors(), if [19, 22, 23, 31].contains(&bit) { raw } else { 0 }, "R1 bit {bit}");
        }

        for bit in 0..8 {
            let r5 = R5::from_raw(0x100 << bit | 0x5A);
            assert_eq!(r5.data(), 0x5A);
            assert_eq!(r5.flags(), 1 << bit);
            assert_eq!(r5.has_error(), ![2, 4, 5].contains(&bit), "flag bit {bit}: only the state and the reserved bit are no error");
        }
    }
}
