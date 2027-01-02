//! The read sequence and its failure rules.

use crate::chip::{self, Evidence};
use crate::regs::{DataStatus, DpStatus, Mode, PortRegisters, PowerStatus, Register, Status, ThunderboltStatus};
use crate::state::{classify, Contradiction, PortState};
use crate::transport::{Bus, PortTransport, TransportError};

/// Why no observer exists for a controller. No register was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The hardware paper names no port controller for this chip.
    UnknownChip(u32),
    WrongBus { expected: Bus, actual: Bus },
}

/// Why an observation is [`PortState::Disconnected`] although the port may not be empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Transport { register: Register, error: TransportError },
    /// The controller gave a register another length than documented.
    Length { register: Register, expected: usize, actual: usize },
    /// Every bit is set, which no register here can hold: nothing drives the bus.
    AllOnes(Register),
    /// The controller is not running its application firmware, or is not a known controller.
    NotRunning(Mode),
    /// The connection changed between the first and the last read. Observe again.
    ChangedDuringRead,
    Overcurrent,
    /// Thunderbolt is reported together with this error code.
    Thunderbolt(u8),
    Contradiction(Contradiction),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Observation {
    pub state: PortState,
    /// Set only when `state` is [`PortState::Disconnected`].
    pub fault: Option<Fault>,
    /// The registers behind `state`, also behind a contradiction. `None` if the reads failed.
    pub registers: Option<PortRegisters>,
    pub evidence: Evidence,
}

/// Observes one port. It never writes to the controller.
pub struct PortObserver<T> {
    transport: T,
    evidence: Evidence,
}

impl<T: PortTransport> PortObserver<T> {
    /// `chip_id` is the SoC's number, such as 0x8132 for T8132. Touches no hardware.
    pub fn new(chip_id: u32, transport: T) -> Result<Self, Refusal> {
        let chip = chip::profile(chip_id).ok_or(Refusal::UnknownChip(chip_id))?;
        let actual = transport.bus();
        if actual != chip.bus {
            return Err(Refusal::WrongBus { expected: chip.bus, actual });
        }
        Ok(Self { transport, evidence: chip.evidence })
    }

    pub fn evidence(&self) -> Evidence {
        self.evidence
    }

    /// Read the port once. The answer holds for the moment of the last read only: an unplug and
    /// replug between two reads is visible in the controller's interrupt events, not here.
    pub fn observe(&mut self) -> Observation {
        let (registers, result) = match self.read_all() {
            Ok(registers) => (Some(registers), evaluate(&registers)),
            Err(fault) => (None, Err(fault)),
        };
        let (state, fault) = match result {
            Ok(state) => (state, None),
            Err(fault) => (PortState::Disconnected, Some(fault)),
        };
        Observation { state, fault, registers, evidence: self.evidence }
    }

    fn read_all(&mut self) -> Result<PortRegisters, Fault> {
        let mode = Mode::from_bytes(self.read(Register::Mode)?);
        if mode != Mode::App {
            return Err(Fault::NotRunning(mode));
        }
        let first_status = self.read_status()?;
        let first_data = self.read_data()?;
        let power = PowerStatus(u16::from_le_bytes(self.read(Register::PowerStatus)?));
        let display_port = DpStatus::from_bytes(self.read(Register::DpStatus)?);
        let [thunderbolt, ..] = self.read::<13>(Register::ThunderboltStatus)?;
        let data = self.read_data()?;
        let status = self.read_status()?;
        if data != first_data || status.attachment() != first_status.attachment() {
            return Err(Fault::ChangedDuringRead);
        }
        Ok(PortRegisters { status, power, display_port, thunderbolt: ThunderboltStatus(thunderbolt), data })
    }

    fn read_status(&mut self) -> Result<Status, Fault> {
        Ok(Status(u32::from_le_bytes(self.read(Register::Status)?)))
    }

    fn read_data(&mut self) -> Result<DataStatus, Fault> {
        Ok(DataStatus(u32::from_le_bytes(self.read(Register::DataStatus)?)))
    }

    fn read<const N: usize>(&mut self, register: Register) -> Result<[u8; N], Fault> {
        let mut bytes = [0; N];
        let actual = self
            .transport
            .read_register(register.number(), &mut bytes)
            .map_err(|error| Fault::Transport { register, error })?;
        // Before the length: a floating I2C bus also returns a count of 0xff.
        if bytes == [0xff; N] {
            return Err(Fault::AllOnes(register));
        }
        if actual != N {
            return Err(Fault::Length { register, expected: N, actual });
        }
        Ok(bytes)
    }
}

fn evaluate(registers: &PortRegisters) -> Result<PortState, Fault> {
    if registers.status.overcurrent() || registers.data.overcurrent() {
        return Err(Fault::Overcurrent);
    }
    let state = classify(registers).map_err(Fault::Contradiction)?;
    let error = registers.thunderbolt.error_code();
    if registers.data.thunderbolt() && error != 0 {
        return Err(Fault::Thunderbolt(error));
    }
    Ok(state)
}
