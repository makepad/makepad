//! What the MicroDuck's servo loop runs on: UART3 as a half-duplex line, and the face button, the
//! head's bus and the temperature. All of it belongs to the loop's core.
#![forbid(unsafe_code)]

use super::{face_button::FaceButton, head_bus::HeadBus, rt_servo::{BoardIo, Senses}, thermal_fan, wiring};
use dxl2::HalfDuplexSerial;
use makepad_os_rk3399_soc::{mmio::{poll_until, MmioSpace}, uart::{FIFO_DEPTH, IIR_FCR, LSR, LSR_BI, LSR_DR, LSR_FE, LSR_OE, LSR_PE, RBR_THR_DLL, USR}, SocError, SocResult};

pub const BAUD: u64 = 1_000_000;
/// UART status: the transmit FIFO has room.
const HAS_ROOM: u32 = 1 << 1;
/// Line status: the last stop bit has left.
const ALL_SENT: u32 = 1 << 6;
/// Line status: bytes were lost or damaged, or the line was held low. Reading it clears these.
const RX_ERRORS: u32 = LSR_OE | LSR_PE | LSR_FE | LSR_BI;
/// FIFO control: keeps the FIFOs on and empties the receive one. What is being sent stays.
const RESET_RX_FIFO: u32 = 1 << 0 | 1 << 1;
/// A full FIFO leaves in 0.64 ms.
const SEND_TIMEOUT_US: u64 = 2_000;
/// Ends a wait for a byte on a clock that stands still. A look at the port takes far more than 10 ns, so on
/// one that runs the timeout comes first.
const LOOKS_PER_US: u32 = 100;
const MIN_LOOKS: u32 = 10_000;

/// UART3, polled. How the board turns the wire around is not known: `BusConfig::strip_tx_echo`
/// tells whether the receiver hears what is sent.
pub struct ServoUart<M: MmioSpace>(M);

impl<M: MmioSpace + Copy> ServoUart<M> {
    pub fn open(io: M) -> SocResult<Self> {
        wiring::servo_bus(io, BAUD)?;
        Ok(Self(io))
    }

    /// For a port that already runs at its rate, on its pins.
    pub const fn on_open_port(io: M) -> Self { Self(io) }

    fn wait(&self, reg: u64, bit: u32) -> SocResult<()> {
        poll_until(&self.0, SEND_TIMEOUT_US, || self.0.read32(wiring::SERVO_BUS + reg) & bit != 0)
    }

    /// Takes what the FIFO holds, and no more than twice its depth.
    fn drain(&self) -> Drained {
        let mut errors = 0;
        for _ in 0..2 * FIFO_DEPTH {
            let status = self.0.read32(wiring::SERVO_BUS + LSR);
            errors |= status & RX_ERRORS;
            if status & LSR_DR == 0 { return if errors == 0 { Drained::Clean } else { Drained::Damaged }; }
            self.0.read32(wiring::SERVO_BUS + RBR_THR_DLL);
        }
        Drained::Never
    }

    fn receive(&self) -> Option<u8> {
        // Damaged bytes are for the packet's CRC to find.
        (self.0.read32(wiring::SERVO_BUS + LSR) & LSR_DR != 0).then(|| self.0.read32(wiring::SERVO_BUS + RBR_THR_DLL) as u8)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Drained { Clean, Damaged, Never }

impl<M: MmioSpace + Copy> HalfDuplexSerial for ServoUart<M> {
    type Error = SocError;

    fn write_all(&mut self, bytes: &[u8]) -> SocResult<()> {
        for &byte in bytes {
            self.wait(USR, HAS_ROOM)?;
            self.0.write32(wiring::SERVO_BUS + RBR_THR_DLL, u32::from(byte));
        }
        self.wait(LSR, ALL_SENT)
    }

    fn read_byte_timeout(&mut self, timeout_us: u32) -> SocResult<Option<u8>> {
        let start = self.0.now_us();
        for _ in 0..timeout_us.saturating_mul(LOOKS_PER_US).max(MIN_LOOKS) {
            let byte = self.receive();
            if byte.is_some() || self.0.now_us().wrapping_sub(start) >= u64::from(timeout_us) { return Ok(byte); }
        }
        Ok(None)
    }

    fn flush_rx(&mut self) -> SocResult<()> {
        if self.drain() == Drained::Clean { return Ok(()); }
        // A collision on the wire or a cable pulled out must not leave the port wedged.
        self.0.write32(wiring::SERVO_BUS + IIR_FCR, RESET_RX_FIFO);
        if self.drain() == Drained::Never { Err(SocError::Io) } else { Ok(()) }
    }

    fn now_us(&self) -> Option<u64> { Some(self.0.now_us()) }
}

pub struct FaceBoard<M: MmioSpace> {
    pub io: M,
    pub button: FaceButton<M>,
    pub head: HeadBus<M>,
}

impl<M: MmioSpace + Copy> BoardIo for FaceBoard<M> {
    fn sense(&mut self, now_ns: u64) -> Senses {
        // One that fails ends by itself.
        let _ = self.head.beat(now_ns);
        Senses { button_down: self.button.is_down(), soc_temp_mc: thermal_fan::soc_temp_mc(&self.io), head_imu: self.head.read_imu(now_ns) }
    }

    fn set_camera_light(&mut self, on: bool) {
        // A missing or failed LED driver is left alone. It must not stop the servos.
        let _ = self.head.set_camera_light(on);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_rk3399_soc::mmio::{MockDevice, MockMmio, MockRegs};

    /// A receiver: how many bytes it holds, and the errors that its next status tells.
    #[derive(Default)]
    struct Receiver { held: usize, errors: u32, is_wedged: bool, resets: Vec<u32>, resets_help: bool }

    impl MockDevice for Receiver {
        fn read(&mut self, _: &mut MockRegs, addr: u64) -> Option<u32> {
            match addr.checked_sub(wiring::SERVO_BUS)? {
                LSR => Some(std::mem::take(&mut self.errors) | u32::from(self.held > 0 || self.is_wedged)),
                RBR_THR_DLL => { self.held = self.held.saturating_sub(1); Some(0) }
                _ => None,
            }
        }
        fn write(&mut self, _: &mut MockRegs, addr: u64, value: u32) -> bool {
            if addr == wiring::SERVO_BUS + IIR_FCR {
                self.resets.push(value);
                if self.resets_help { (self.held, self.is_wedged) = (0, false); }
            }
            false
        }
    }

    #[test]
    fn a_flush_resets_a_damaged_or_wedged_receiver() {
        let flush = |receiver: Receiver| {
            let io = MockMmio::with_device(receiver);
            let done = ServoUart::on_open_port(&io).flush_rx();
            let left = io.dev.borrow();
            (done, left.held, left.resets.clone())
        };
        assert_eq!(flush(Receiver { held: 20, ..Default::default() }), (Ok(()), 0, vec![]), "late bytes are no damage");
        for errors in [LSR_OE, LSR_PE, LSR_FE, LSR_BI] {
            for held in [0, 3] {
                assert_eq!(flush(Receiver { held, errors, resets_help: true, ..Default::default() }), (Ok(()), 0, vec![3]), "{errors:#x}");
            }
        }
        // The transmit FIFO, bit 2, is never touched.
        assert_eq!(flush(Receiver { is_wedged: true, resets_help: true, ..Default::default() }), (Ok(()), 0, vec![3]));
        assert_eq!(flush(Receiver { is_wedged: true, ..Default::default() }), (Err(SocError::Io), 0, vec![3]), "and the wait ends");
    }
}
