//! PL011 UART (`ttyAMA0`, `earlycon=pl011`). Transmit completes instantly
//! into a host ring; receive comes from a host ring. Both hold 64 KiB and
//! drop what does not fit.
use crate::SoftVmError;
use alloc::{collections::VecDeque, vec::Vec};

pub const PL011_RING_CAP: usize = 65_536;
pub const INT_RX: u32 = 1 << 4;
pub const INT_TX: u32 = 1 << 5;
const FR_RXFE: u32 = 1 << 4;
const FR_RXFF: u32 = 1 << 6;
const FR_TXFE: u32 = 1 << 7;
const PRIMECELL_ID: [u32; 8] = [0x11, 0x10, 0x14, 0x00, 0x0d, 0xf0, 0x05, 0xb1];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pl011State {
    pub tx: Vec<u8>,
    pub rx: Vec<u8>,
    pub ris: u32,
    pub imsc: u32,
    pub cr: u32,
    pub lcr_h: u32,
    pub ibrd: u32,
    pub fbrd: u32,
    pub ifls: u32,
    pub dmacr: u32,
}

pub struct Pl011Uart {
    tx: VecDeque<u8>,
    rx: VecDeque<u8>,
    ris: u32,
    imsc: u32,
    cr: u32,
    lcr_h: u32,
    ibrd: u32,
    fbrd: u32,
    ifls: u32,
    dmacr: u32,
    pub tx_dropped: u64,
    pub rx_dropped: u64,
}

impl Default for Pl011Uart {
    fn default() -> Self {
        Self::new()
    }
}

fn push_capped(ring: &mut VecDeque<u8>, byte: u8) -> bool {
    ring.len() < PL011_RING_CAP && ring.try_reserve(1).is_ok() && {
        ring.push_back(byte);
        true
    }
}

fn copy_ring(ring: &VecDeque<u8>) -> Result<Vec<u8>, SoftVmError> {
    let mut out = Vec::new();
    out.try_reserve_exact(ring.len()).map_err(|_| SoftVmError::OutOfMemory)?;
    out.extend(ring.iter().copied());
    Ok(out)
}

impl Pl011Uart {
    pub fn new() -> Self {
        Self {
            tx: VecDeque::new(),
            rx: VecDeque::new(),
            ris: 0,
            imsc: 0,
            cr: 0x300,
            lcr_h: 0,
            ibrd: 0,
            fbrd: 0,
            ifls: 0x12,
            dmacr: 0,
            tx_dropped: 0,
            rx_dropped: 0,
        }
    }

    pub fn effective_ris(&self) -> u32 {
        self.ris | if self.rx.is_empty() { 0 } else { INT_RX }
    }

    pub fn irq_asserted(&self) -> bool {
        self.effective_ris() & self.imsc != 0
    }

    /// Queues host input; bytes past the 64 KiB cap are dropped and counted.
    pub fn push_rx(&mut self, data: &[u8]) {
        for &byte in data {
            if !push_capped(&mut self.rx, byte) {
                self.rx_dropped = self.rx_dropped.saturating_add(1);
            }
        }
    }

    /// Takes everything the guest has transmitted.
    pub fn drain_tx(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        if out.try_reserve_exact(self.tx.len()).is_ok() {
            out.extend(self.tx.drain(..));
        }
        out
    }

    pub fn tx_len(&self) -> usize {
        self.tx.len()
    }

    pub fn rx_len(&self) -> usize {
        self.rx.len()
    }

    pub fn read(&mut self, off: u64, _size: usize) -> u64 {
        u64::from(match off {
            0x000 => {
                let byte = self.rx.pop_front().map_or(0, u32::from);
                if self.rx.is_empty() {
                    self.ris &= !INT_RX;
                }
                byte
            }
            0x018 => {
                let rxfe = if self.rx.is_empty() { FR_RXFE } else { 0 };
                let rxff = if self.rx.len() >= PL011_RING_CAP { FR_RXFF } else { 0 };
                FR_TXFE | rxfe | rxff
            }
            0x024 => self.ibrd,
            0x028 => self.fbrd,
            0x02c => self.lcr_h,
            0x030 => self.cr,
            0x034 => self.ifls,
            0x038 => self.imsc,
            0x03c => self.effective_ris(),
            0x040 => self.effective_ris() & self.imsc,
            0x048 => self.dmacr,
            0xfe0..=0xffc if off & 3 == 0 => PRIMECELL_ID[((off - 0xfe0) / 4) as usize],
            _ => 0,
        })
    }

    /// Returns true when the write can change the interrupt line.
    pub fn write(&mut self, off: u64, _size: usize, value: u64) -> bool {
        let v = value as u32;
        match off {
            0x000 => {
                if !push_capped(&mut self.tx, v as u8) {
                    self.tx_dropped = self.tx_dropped.saturating_add(1);
                }
                self.ris |= INT_TX;
            }
            0x024 => self.ibrd = v & 0xffff,
            0x028 => self.fbrd = v & 0x3f,
            0x02c => self.lcr_h = v & 0xff,
            0x030 => self.cr = v & 0xffff,
            0x034 => self.ifls = v & 0x3f,
            0x038 => self.imsc = v & 0x7ff,
            0x044 => self.ris &= !v,
            0x048 => self.dmacr = v & 7,
            _ => return false,
        }
        matches!(off, 0x000 | 0x030 | 0x038 | 0x044)
    }

    pub fn snapshot(&self) -> Result<Pl011State, SoftVmError> {
        Ok(Pl011State {
            tx: copy_ring(&self.tx)?,
            rx: copy_ring(&self.rx)?,
            ris: self.ris,
            imsc: self.imsc,
            cr: self.cr,
            lcr_h: self.lcr_h,
            ibrd: self.ibrd,
            fbrd: self.fbrd,
            ifls: self.ifls,
            dmacr: self.dmacr,
        })
    }

    pub fn restore(&mut self, state: Pl011State) -> Result<(), SoftVmError> {
        if state.tx.len() > PL011_RING_CAP || state.rx.len() > PL011_RING_CAP || state.ris & !0x7ff != 0 {
            return Err(SoftVmError::InvalidSnapshot("PL011 state"));
        }
        let (tx_dropped, rx_dropped) = (self.tx_dropped, self.rx_dropped);
        *self = Self {
            tx: VecDeque::from(state.tx),
            rx: VecDeque::from(state.rx),
            ris: state.ris,
            imsc: state.imsc & 0x7ff,
            cr: state.cr & 0xffff,
            lcr_h: state.lcr_h & 0xff,
            ibrd: state.ibrd & 0xffff,
            fbrd: state.fbrd & 0x3f,
            ifls: state.ifls & 0x3f,
            dmacr: state.dmacr & 7,
            tx_dropped,
            rx_dropped,
        };
        Ok(())
    }
}
