//! How register bytes reach the observer. Every trait here is read-only.

/// The longest register the observer reads (DP status).
pub const MAX_REGISTER_LEN: usize = 17;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bus {
    I2c,
    Spmi,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportError {
    Timeout,
    /// The controller did not acknowledge.
    NoAcknowledge,
    /// Any other bus or framing error.
    Bus,
}

/// Reads the registers of one port controller. The implementation owns the bus address and
/// bounds its own waiting.
///
/// On I2C use [`I2cTransport`]. On SPMI the kernel implements this trait directly: how the
/// controller's register numbers and byte counts map to SPMI addresses is not documented, so this
/// crate contains no SPMI framing.
pub trait PortTransport {
    fn bus(&self) -> Bus;

    /// Read `register` into `out` and return the length the controller gave for it. That may differ
    /// from `out.len()`; the observer refuses the value then. Bytes past `out` are discarded.
    fn read_register(&mut self, register: u8, out: &mut [u8]) -> Result<usize, TransportError>;
}

/// One I2C read transaction, bound to the controller's address.
pub trait I2cReadBus {
    /// Send the register number, issue a repeated start and fill `out`.
    fn read_from(&mut self, register: u8, out: &mut [u8]) -> Result<(), TransportError>;
}

/// The controller's I2C framing: the first byte of each reply is the register's byte count.
pub struct I2cTransport<B> {
    bus: B,
}

impl<B: I2cReadBus> I2cTransport<B> {
    pub fn new(bus: B) -> Self {
        Self { bus }
    }
}

impl<B: I2cReadBus> PortTransport for I2cTransport<B> {
    fn bus(&self) -> Bus {
        Bus::I2c
    }

    fn read_register(&mut self, register: u8, out: &mut [u8]) -> Result<usize, TransportError> {
        let mut reply = [0; 1 + MAX_REGISTER_LEN];
        let reply = reply.get_mut(..1 + out.len()).ok_or(TransportError::Bus)?;
        self.bus.read_from(register, reply)?;
        let count = usize::from(reply[0]);
        let valid = count.min(out.len());
        out[..valid].copy_from_slice(&reply[1..1 + valid]);
        Ok(count)
    }
}
