//! A 16550A UART on COM1 (`0x3F8`, GSI 4): the guest's `ttyS0` for early boot logs.
//!
//! Transmit is immediate (each byte goes to the TX sink as it is written, so THR is always
//! empty again); receive has the 16-byte FIFO of the real part, filled with
//! [`Uart16550::push_rx`], which takes only what fits so the host keeps the rest for later.
//! Interrupts follow the 16550 priority: line status, received data, THR empty, modem status.
//! Loopback mode (`MCR.LOOP`) is modelled because Linux's port probe tests it.

use std::collections::VecDeque;

use crate::snapshot::{save_bytes, save_deque, SaveState, SnapError, StateReader};

pub const COM1_BASE: u16 = 0x3F8;
pub const COM1_GSI: u32 = 4;
pub const RX_FIFO_LEN: usize = 16;

const IER_RDA: u8 = 0x01;
const IER_THRE: u8 = 0x02;
const IER_RLS: u8 = 0x04;
const IER_MSI: u8 = 0x08;
const IIR_NONE: u8 = 0x01;
const IIR_MSI: u8 = 0x00;
const IIR_THRE: u8 = 0x02;
const IIR_RDA: u8 = 0x04;
const IIR_RLS: u8 = 0x06;
const IIR_FIFO_ON: u8 = 0xC0;
const FCR_ENABLE: u8 = 0x01;
const FCR_CLEAR_RX: u8 = 0x02;
const LCR_DLAB: u8 = 0x80;
const MCR_LOOP: u8 = 0x10;
pub const LSR_DR: u8 = 0x01;
pub const LSR_OE: u8 = 0x02;
pub const LSR_THRE: u8 = 0x20;
pub const LSR_TEMT: u8 = 0x40;
const MSR_DCTS: u8 = 0x01;
const MSR_DELTAS: u8 = 0x0F;

/// Where transmitted bytes go.
pub type TxSink = Box<dyn FnMut(&[u8]) + Send>;

pub struct Uart16550 {
    ier: u8,
    lcr: u8,
    mcr: u8,
    lsr_overrun: bool,
    msr: u8,
    scratch: u8,
    divisor: [u8; 2],
    fifo_enabled: bool,
    rx: VecDeque<u8>,
    /// THR became empty and the guest has not seen it yet (cleared by reading IIR on it or by
    /// writing THR).
    thre_pending: bool,
    tx_sink: Option<TxSink>,
    /// Transmitted bytes kept when no sink is set.
    tx_held: Vec<u8>,
}

impl Default for Uart16550 {
    fn default() -> Self {
        Self::new()
    }
}

impl SaveState for Uart16550 {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        self.ier.save(out)?;
        self.lcr.save(out)?;
        self.mcr.save(out)?;
        self.lsr_overrun.save(out)?;
        self.msr.save(out)?;
        self.scratch.save(out)?;
        self.divisor.save(out)?;
        self.fifo_enabled.save(out)?;
        save_deque(out, &self.rx)?;
        self.thre_pending.save(out)?;
        save_bytes(out, &self.tx_held)
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        self.ier.load(r)?;
        self.lcr.load(r)?;
        self.mcr.load(r)?;
        self.lsr_overrun.load(r)?;
        self.msr.load(r)?;
        self.scratch.load(r)?;
        self.divisor.load(r)?;
        self.fifo_enabled.load(r)?;
        self.rx = r.deque(RX_FIFO_LEN)?;
        self.thre_pending.load(r)?;
        // The sink belongs to this host. Only bytes awaiting pickup cross over.
        self.tx_held = r.bytes(u32::MAX as usize)?.to_vec();
        Ok(())
    }
}

impl Uart16550 {
    pub fn new() -> Self {
        // Carrier and DSR up, as a cable to a host terminal would show.
        Self { ier: 0, lcr: 0x03, mcr: 0, lsr_overrun: false, msr: 0xB0, scratch: 0, divisor: [12, 0], fifo_enabled: false, rx: VecDeque::new(), thre_pending: false, tx_sink: None, tx_held: Vec::new() }
    }

    /// Sends every transmitted byte to `sink` from now on.
    pub fn set_tx_sink(&mut self, sink: TxSink) {
        self.tx_sink = Some(sink);
    }

    /// Transmitted bytes held since the last call (when no sink is set).
    pub fn take_tx(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.tx_held)
    }

    /// Queues received bytes; returns how many fit in the FIFO (the caller keeps the rest).
    pub fn push_rx(&mut self, bytes: &[u8]) -> usize {
        let room = RX_FIFO_LEN - self.rx.len();
        let take = room.min(bytes.len());
        self.rx.extend(&bytes[..take]);
        take
    }

    /// Room left in the receive FIFO.
    pub fn rx_room(&self) -> usize {
        RX_FIFO_LEN - self.rx.len()
    }

    fn dlab(&self) -> bool {
        self.lcr & LCR_DLAB != 0
    }

    fn lsr(&self) -> u8 {
        LSR_THRE | LSR_TEMT | if self.rx.is_empty() { 0 } else { LSR_DR } | if self.lsr_overrun { LSR_OE } else { 0 }
    }

    /// The highest-priority interrupt the guest enabled and has pending.
    fn pending(&self) -> u8 {
        if self.ier & IER_RLS != 0 && self.lsr_overrun {
            IIR_RLS
        } else if self.ier & IER_RDA != 0 && !self.rx.is_empty() {
            IIR_RDA
        } else if self.ier & IER_THRE != 0 && self.thre_pending {
            IIR_THRE
        } else if self.ier & IER_MSI != 0 && self.msr & MSR_DELTAS != 0 {
            IIR_MSI
        } else {
            IIR_NONE
        }
    }

    /// The level of the interrupt line.
    pub fn irq_level(&self) -> bool {
        self.pending() != IIR_NONE
    }

    /// A guest `IN` from `COM1_BASE + offset`.
    pub fn read(&mut self, offset: u16) -> u8 {
        match offset {
            0 if self.dlab() => self.divisor[0],
            0 => self.rx.pop_front().unwrap_or(0),
            1 if self.dlab() => self.divisor[1],
            1 => self.ier,
            2 => {
                let iir = self.pending();
                if iir == IIR_THRE {
                    self.thre_pending = false;
                }
                iir | if self.fifo_enabled { IIR_FIFO_ON } else { 0 }
            }
            3 => self.lcr,
            4 => self.mcr,
            5 => {
                let lsr = self.lsr();
                self.lsr_overrun = false;
                lsr
            }
            6 => {
                let msr = self.modem_status();
                self.msr &= !MSR_DELTAS;
                msr
            }
            _ => self.scratch,
        }
    }

    fn modem_status(&self) -> u8 {
        if self.mcr & MCR_LOOP == 0 {
            return self.msr;
        }
        // Loopback: DTR -> DSR, RTS -> CTS, OUT1 -> RI, OUT2 -> DCD.
        let m = self.mcr;
        (self.msr & MSR_DELTAS) | ((m & 0x02) << 3) | ((m & 0x01) << 5) | ((m & 0x04) << 4) | ((m & 0x08) << 4)
    }

    /// A guest `OUT` to `COM1_BASE + offset`.
    pub fn write(&mut self, offset: u16, value: u8) {
        match offset {
            0 if self.dlab() => self.divisor[0] = value,
            0 => self.transmit(value),
            1 if self.dlab() => self.divisor[1] = value,
            1 => {
                // Enabling THRE with THR empty raises it at once, as on the real part.
                if value & IER_THRE != 0 && self.ier & IER_THRE == 0 {
                    self.thre_pending = true;
                }
                self.ier = value & 0x0F;
            }
            2 => {
                self.fifo_enabled = value & FCR_ENABLE != 0;
                if value & FCR_CLEAR_RX != 0 {
                    self.rx.clear();
                }
            }
            3 => self.lcr = value,
            4 => {
                let changed = (self.mcr ^ value) & 0x0F;
                self.mcr = value & 0x1F;
                if self.mcr & MCR_LOOP != 0 && changed != 0 {
                    self.msr |= MSR_DCTS;
                }
            }
            7 => self.scratch = value,
            _ => {}
        }
    }

    fn transmit(&mut self, byte: u8) {
        if self.mcr & MCR_LOOP != 0 {
            if self.rx.len() < RX_FIFO_LEN {
                self.rx.push_back(byte);
            } else {
                self.lsr_overrun = true;
            }
        } else if let Some(sink) = &mut self.tx_sink {
            sink(&[byte]);
        } else {
            self.tx_held.push(byte);
        }
        // The byte left at once: THR is empty again.
        self.thre_pending = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn snapshot_rejects_rx_longer_than_uart_fifo() {
        let mut bytes = Vec::new();
        let mut uart = Uart16550::new();
        uart.rx.resize(RX_FIFO_LEN + 1, 0);
        uart.save(&mut bytes).unwrap();
        assert_eq!(Uart16550::new().load(&mut StateReader::new(&bytes)), Err(SnapError::Invalid));
    }

    #[test]
    fn snapshot_preserves_uart_fifos_and_rebinds_tx_sink() {
        let mut uart = Uart16550::new();
        uart.write(0, b'A');
        uart.write(1, IER_RDA | IER_THRE);
        uart.write(2, FCR_ENABLE);
        uart.write(3, LCR_DLAB);
        uart.write(0, 7);
        uart.write(1, 2);
        uart.write(3, 0x07);
        uart.write(4, MCR_LOOP | 1);
        uart.write(7, 42);
        uart.push_rx(&[b'B'; RX_FIFO_LEN]);
        uart.write(0, b'C');

        let mut restored = Uart16550::new();
        let sunk = Arc::new(Mutex::new(Vec::new()));
        let sink = sunk.clone();
        restored.set_tx_sink(Box::new(move |bytes| sink.lock().unwrap().extend_from_slice(bytes)));
        crate::snapshot::round_trip(&uart, &mut restored);
        assert_eq!(restored.take_tx(), b"A");
        assert_ne!(restored.read(5) & LSR_OE, 0);
        assert_eq!(restored.read(0), b'B');
        assert_eq!(restored.divisor, [7, 2]);
        restored.write(4, 0);
        restored.write(0, b'D');
        assert_eq!(sunk.lock().unwrap().as_slice(), b"D");
    }

    #[test]
    fn uart16550_tx_rx_fifo_and_interrupts() {
        let mut uart = Uart16550::new();
        let sunk = Arc::new(Mutex::new(Vec::new()));
        let sink = sunk.clone();
        uart.set_tx_sink(Box::new(move |bytes| sink.lock().unwrap().extend_from_slice(bytes)));

        // Divisor latch: 115200 baud, 8N1, FIFO on.
        uart.write(3, 0x83);
        uart.write(0, 1);
        uart.write(1, 0);
        uart.write(3, 0x03);
        assert_eq!(uart.divisor, [1, 0], "DLAB writes reach the divisor");
        uart.write(2, FCR_ENABLE | FCR_CLEAR_RX);
        assert!(!uart.irq_level(), "no interrupt before IER");

        // TX: exact bytes reach the sink; with IER.THRE the line rises after each byte.
        uart.write(1, IER_THRE);
        assert!(uart.irq_level(), "enabling THRE with THR empty raises it");
        assert_eq!(uart.read(2), IIR_THRE | IIR_FIFO_ON, "IIR names THRE");
        assert!(!uart.irq_level(), "reading IIR on THRE clears it");
        for &b in b"hello\n" {
            assert_ne!(uart.read(5) & LSR_THRE, 0, "THR empty before each byte");
            uart.write(0, b);
        }
        assert_eq!(sunk.lock().unwrap().as_slice(), b"hello\n", "TX sink got the exact bytes");
        assert!(uart.irq_level(), "THRE interrupt after transmitting");
        assert_eq!(uart.read(2) & 0x0F, IIR_THRE);

        // RX: the FIFO takes 16 bytes, DR shows data, RDA outranks THRE.
        assert_eq!(uart.read(5) & LSR_DR, 0, "no data yet");
        assert_eq!(uart.push_rx(b"0123456789abcdefXYZ"), RX_FIFO_LEN, "FIFO holds 16 bytes");
        assert_eq!(uart.push_rx(b"XYZ"), 0, "a full FIFO takes nothing");
        assert_ne!(uart.read(5) & LSR_DR, 0, "LSR.DR set");
        assert!(!uart.irq_level(), "RDA not enabled yet");
        uart.write(1, IER_RDA | IER_THRE);
        assert!(uart.irq_level(), "RDA interrupt");
        assert_eq!(uart.read(2) & 0x0F, IIR_RDA, "RDA outranks THRE");
        let got: Vec<u8> = (0..RX_FIFO_LEN).map(|_| uart.read(0)).collect();
        assert_eq!(got, b"0123456789abcdef");
        assert_eq!(uart.read(5) & LSR_DR, 0, "FIFO drained");
        assert_eq!(uart.read(2) & 0x0F, IIR_NONE, "nothing pending once RDA is served (THRE was already read)");
        assert!(!uart.irq_level());

        // Loopback, as Linux's probe drives it: TX comes back as RX, MCR shows in MSR.
        uart.write(4, MCR_LOOP | 0x0A);
        assert_eq!(uart.read(6) & 0xF0, 0x90, "loopback maps RTS->CTS and OUT2->DCD");
        uart.write(0, 0x5A);
        assert_eq!(uart.read(0), 0x5A, "loopback TX returns as RX");
        assert_eq!(sunk.lock().unwrap().len(), 6, "loopback bytes do not reach the sink");
        uart.write(4, 0);
        uart.write(7, 0x42);
        assert_eq!(uart.read(7), 0x42, "scratch register");
    }
}
