// SPDX-License-Identifier: MIT OR Apache-2.0
//! R570 interrupt assignments from the active GSP. Engine indices in this
//! table differ from the engine selectors used to allocate channels.
#![forbid(unsafe_code)]

use super::{bar0_checked, DmaBuf, NvError, NvTransport, Objects, SUBDEVICE};
use crate::gsp_rpc::le32;
use crate::regs::{NV_CTRL_CPU_INTR_LEAF, NV_CTRL_CPU_INTR_TOP};

const GET_KERNEL_TABLE: u32 = 0x2080_0a5c;
const TABLE_BYTES: usize = 0x814;
const SUBTREES: usize = 0x804;
const DISP: u16 = 2;
const FIFO: u16 = 4;
const CE0: u16 = 15;
const GR0: u16 = 84;
const DISP_GSP: u16 = 165;
const DISP_LOW: u16 = 176;

struct Table<'a> {
    engines: &'a [u8],
    ranges: &'a [u8],
}

impl<'a> Table<'a> {
    fn parse(reply: &'a [u8]) -> Result<Self, NvError> {
        if reply.len() != TABLE_BYTES || le32(reply, 0) > 128 {
            return Err(NvError::FirmwareBad("invalid R570 interrupt table size"));
        }
        let count = le32(reply, 0) as usize;
        Ok(Self { engines: &reply[4..4 + 16 * count], ranges: &reply[SUBTREES..SUBTREES + 14] })
    }

    fn vectors(&self, engine: u16) -> Option<(u32, u32)> {
        let row = self.engines.chunks_exact(16).find(|e| u16::from_le_bytes([e[0], e[1]]) == engine)?;
        Some((le32(row, 8), le32(row, 12)))
    }
}

fn copy_index(engine: u32) -> Result<u16, NvError> {
    match engine {
        0x09..=0x12 => Ok(CE0 + (engine - 0x09) as u16),
        0x34..=0x3d => Ok(CE0 + 10 + (engine - 0x34) as u16),
        _ => Err(NvError::FirmwareBad("invalid R570 copy engine selector")),
    }
}

#[derive(Default)]
pub(super) struct Sources {
    pub copy: Option<u32>,
    pub gr: Option<u32>,
    pub display: Option<(u32, u32)>,
}

// Discovery is diagnostic. An unsupported control or an incompatible table
// must not prevent GPU startup or override actual PCI delivery.
pub(super) fn discover<T: NvTransport>(objects: &mut Objects<'_, '_, T>, copy: u32, log: fn(&str)) -> Result<Sources, NvError> {
    let reply = objects.control(SUBDEVICE, GET_KERNEL_TABLE, &[0; TABLE_BYTES])?;
    let table = Table::parse(&reply)?;
    let ce = copy_index(copy)?;
    log(&format!("[nv-rt] IRQ subtree ranges {:02x?}", table.ranges));
    for (engine, name) in [(GR0, "GR0"), (ce, "COPY"), (FIFO, "FIFO"), (DISP, "DISP"), (DISP_LOW, "DISP_LOW"), (DISP_GSP, "DISP_GSP")] {
        if let Some((stall, nonstall)) = table.vectors(engine) {
            log(&format!("[nv-rt] IRQ {name} index={engine} stall={stall:#x} nonstall={nonstall:#x}"));
        }
    }
    Ok(Sources {
        copy: table.vectors(ce).map(|v| v.1),
        gr: table.vectors(GR0).map(|v| v.1),
        display: table.vectors(DISP_LOW),
    })
}

// Compare the pre/post state without acknowledging anything. Only sample a
// candidate leaf in the documented PF0 range, even for an invalid vector.
fn leaf(tx: &impl NvTransport, vector: u32) -> Option<(u32, u32)> {
    let word = vector / 32;
    if word >= 16 { return None }
    Some((word, bar0_checked(tx, NV_CTRL_CPU_INTR_LEAF + 4 * word).ok()?))
}

pub(super) fn sample_channel<T: NvTransport>(
    tx: &T, inst: &DmaBuf<'_, T>, vector: Option<u32>, engine: &str, phase: &str, log: Option<fn(&str)>,
) {
    let Some(log) = log else { return };
    let top = bar0_checked(tx, NV_CTRL_CPU_INTR_TOP).ok();
    let pending = vector.and_then(|v| leaf(tx, v));
    // RAMFC byte 0x4c is the GB100 notification control candidate.
    let ramfc = inst.sync_range(0x4c, 4).and_then(|_| inst.read_u32(0x4c)).ok();
    log(&format!("[nv-rt] IRQ {engine} {phase} RAMFC+4c={ramfc:x?} top={top:x?} leaf(index,pending)={pending:x?}"));
}

#[derive(Default, Clone, Copy)]
pub(super) struct DisplayProbe {
    pub host: Option<u32>,
    pub vectors: Option<(u32, u32)>,
}

impl DisplayProbe {
    // Flip one latches by notifier. Flip two releases its predecessor and
    // exposes the difference between window AWAKEN and SEM_WIN, if visible.
    pub(super) fn sample(&self, tx: &impl NvTransport, head: u32, window: u32, seq: u64, phase: &str, log: Option<fn(&str)>) {
        if seq > 2 { return }
        let Some(log) = log else { return };
        let read = |reg| bar0_checked(tx, reg).ok();
        let timing = read(0x611800 + 4 * head);
        let en1 = read(0x611ef0 + 4 * head);
        let dispatch = read(0x611a00);
        let summary = read(0x611c30);
        let awaken = read(0x611858);
        let sem = read(0x611868);
        let top = read(NV_CTRL_CPU_INTR_TOP);
        let pending = self.vectors.map(|(stall, nonstall)| (leaf(tx, stall), leaf(tx, nonstall)));
        let count = self.host.and_then(|handle| tx.irq_seq(handle).ok());
        log(&format!("[nv-rt] IRQ head={head} window={window} flip={seq} {phase} timing={timing:x?} en1={en1:x?} dispatch={dispatch:x?} ctrl={summary:x?} awaken={awaken:x?} sem={sem:x?} top={top:x?} DISP_LOW={pending:x?} entry1={count:?}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r570_interrupt_sources_respect_table_length_and_engine_family() {
        let mut bytes = [0xffu8; TABLE_BYTES];
        assert!(Table::parse(&bytes).is_err());
        bytes[..4].copy_from_slice(&2u32.to_le_bytes());
        assert!(Table::parse(&bytes[..TABLE_BYTES - 1]).is_err());
        for (i, engine) in [GR0, CE0 + 4, DISP].into_iter().enumerate() {
            let at = 4 + i * 16;
            bytes[at..at + 2].copy_from_slice(&engine.to_le_bytes());
            bytes[at + 8..at + 12].copy_from_slice(&(100 + i as u32).to_le_bytes());
            bytes[at + 12..at + 16].copy_from_slice(&(200 + i as u32).to_le_bytes());
        }
        let table = Table::parse(&bytes).unwrap();
        assert_eq!(table.vectors(GR0), Some((100, 200)));
        assert_eq!(table.vectors(copy_index(0x0d).unwrap()), Some((101, 201)));
        assert_eq!(table.vectors(DISP), None);
        assert!(copy_index(0x1b).is_err());
        assert_eq!(copy_index(0x34), Ok(CE0 + 10));
        assert_eq!(copy_index(0x3d), Ok(CE0 + 19));
    }
}
