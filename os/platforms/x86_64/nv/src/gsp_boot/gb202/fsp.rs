// SPDX-License-Identifier: MIT OR Apache-2.0
//! GB202 R570 FSP channel zero and FMC handoff (doc_id nvidia.gb202-gsp).
//! COT acknowledgement and FMC completion both precede the separate RM init event.

use super::boot::{resources::is_pri_invalid, COT_REQUEST_BYTES, FMC_ARGS_BYTES};
use super::le32;
use crate::regs::*;
use crate::{NvError, NvTransport};
use core::sync::atomic::{fence, Ordering};

pub mod cursors;

pub(super) const SINGLE_PACKET: u32 = 3 << 30;
const NVIDIA_MESSAGE: u32 = 0x10de7e;
const COT_COMMAND: u32 = 0x14;
pub(super) const COT_REQUEST_HEADER: u32 = (COT_COMMAND << 24) | NVIDIA_MESSAGE;
const COT_RESPONSE_HEADER: u32 = (0x15 << 24) | NVIDIA_MESSAGE;
const COT_RESPONSE_BYTES: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FspError {
    Inaccessible,
    BootFailed(u32),
    InvalidCursors,
    InvalidResponse,
    Rejected { task_id: u32, status: u32 },
    InvalidArgumentsAddress,
    FmcFailed { mailbox: [u32; 2] },
}

/// Channel zero head and tail are byte offsets of the first and last EMEM words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EmemPacket {
    offset: u32,
    bytes: usize,
}

impl EmemPacket {
    /// An empty queue has equal cursors. EMEM addresses use bits 15..2.
    pub fn from_cursors(head: u32, tail: u32) -> Result<Option<Self>, FspError> {
        if is_pri_invalid(head) || is_pri_invalid(tail) {
            return Err(FspError::Inaccessible);
        }
        if !cursors::valid_offset(head | tail) || tail < head {
            return Err(FspError::InvalidCursors);
        }
        Ok((head != tail).then_some(Self { offset: head, bytes: (tail - head) as usize + 4 }))
    }

    /// Validate the complete extent before asking the transport for a snapshot.
    pub fn cot_response_offset(self) -> Result<u32, FspError> {
        if self.bytes != COT_RESPONSE_BYTES {
            return Err(FspError::InvalidResponse);
        }
        Ok(self.offset)
    }

    /// The caller must own the channel with a single outstanding request and
    /// exclude stale replies. The echoed command alone cannot identify a request.
    pub fn decode_cot(self, offset: u32, packet: &[u8]) -> Result<CotAck, FspError> {
        if self.cot_response_offset()? != offset || packet.len() != COT_RESPONSE_BYTES {
            return Err(FspError::InvalidResponse);
        }
        let flags = le32(packet, 0);
        let task_id = le32(packet, 8);
        if packet.chunks_exact(4).any(|w| is_pri_invalid(le32(w, 0))) {
            return Err(FspError::Inaccessible);
        }
        if flags & SINGLE_PACKET != SINGLE_PACKET || le32(packet, 4) != COT_RESPONSE_HEADER
            || le32(packet, 12) != COT_COMMAND
        {
            return Err(FspError::InvalidResponse);
        }
        let status = le32(packet, 16);
        if status != 0 {
            return Err(FspError::Rejected { task_id, status });
        }
        Ok(CotAck { task_id })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CotAck {
    task_id: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FmcProgress {
    AccessPending,
    ArgumentsPending,
    Locked,
    Complete,
}

impl CotAck {
    pub fn task_id(self) -> u32 {
        self.task_id
    }

    /// Compare a stable low/high mailbox pair with the original FMC argument
    /// DMA address. A zero low word can still be an unchanged 4 GiB-aligned handoff.
    pub fn fmc_progress(self, args_dma: u64, mailbox: [u32; 2], security: u32) -> Result<FmcProgress, FspError> {
        if args_dma == 0 || args_dma & 7 != 0 || args_dma.checked_add(FMC_ARGS_BYTES as u64).is_none() {
            return Err(FspError::InvalidArgumentsAddress);
        }
        let [low, high] = mailbox;
        if low & 0xffff_ff00 == 0xbadf_4100
            || high & 0xffff_ff00 == 0xbadf_4100
            || security & 0xffff_ff00 == 0xbadf_4100
        {
            return Ok(FmcProgress::AccessPending);
        }
        if is_pri_invalid(low) || is_pri_invalid(high) || is_pri_invalid(security) {
            return Err(FspError::Inaccessible);
        }
        if (u64::from(high) << 32 | u64::from(low)) == args_dma {
            return Ok(FmcProgress::ArgumentsPending);
        }
        if low != 0 {
            return Err(FspError::FmcFailed { mailbox });
        }
        if security & (1 << 13) != 0 {
            return Ok(FmcProgress::Locked);
        }
        Ok(FmcProgress::Complete)
    }
}

fn wait_sample<T: NvTransport>(tx: &T, start: u64, timeout_ms: u32, timeout: NvError) -> Result<(), NvError> {
    let remaining = (u64::from(timeout_ms) * 1_000_000).saturating_sub(tx.monotonic_ns().saturating_sub(start));
    if remaining < 1000 { return Err(timeout); }
    tx.delay_us((remaining / 1000).min(100));
    Ok(())
}

pub fn wait_fsp_ready<T: NvTransport>(tx: &T, timeout_ms: u32) -> Result<u32, NvError> {
    observe_fsp_ready(tx, timeout_ms, None)
}

pub(super) fn observe_fsp_ready<T: NvTransport>(tx: &T, timeout_ms: u32, log_sink: Option<fn(&str)>) -> Result<u32, NvError> {
    let start = tx.monotonic_ns();
    let mut previous = None;
    loop {
        let status = tx.bar0_read32(NV_FSP_BOOT_STATUS);
        if previous != Some(status) {
            if let Some(log) = log_sink { log(&format!("GB202 BAR0 {NV_FSP_BOOT_STATUS:#010x} = {status:#010x}")); }
            previous = Some(status);
        }
        match status {
            0xff => break,
            0 => wait_sample(tx, start, timeout_ms, NvError::GspTimeout("FSP boot status"))?,
            v if is_pri_invalid(v) => return Err(NvError::Fsp(FspError::Inaccessible)),
            v => return Err(NvError::Fsp(FspError::BootFailed(v))),
        }
    }
    let version = tx.bar0_read32(NV_FSP_VERSION);
    if let Some(log) = log_sink { log(&format!("GB202 BAR0 {NV_FSP_VERSION:#010x} = {version:#010x}")); }
    if is_pri_invalid(version) { return Err(NvError::Fsp(FspError::Inaccessible)); }
    Ok(version)
}

/// Exclusive channel owner only. The caller has pinned and synchronized every
/// DMA target and confirmed that the device can initiate memory transactions.
pub fn send_cot_and_wait_ack<T: NvTransport>(
    tx: &T, cot_request: &[u8; COT_REQUEST_BYTES], timeout_ms: u32,
) -> Result<CotAck, NvError> {
    let packet = |head, tail| EmemPacket::from_cursors(tx.bar0_read32(head), tx.bar0_read32(tail)).map_err(NvError::Fsp);
    let start = tx.monotonic_ns();
    while packet(NV_FSP_QUEUE_HEAD0, NV_FSP_QUEUE_TAIL0)?.is_some() {
        wait_sample(tx, start, 1000, NvError::GspTimeout("FSP command queue empty"))?;
    }
    if packet(NV_FSP_MSGQ_HEAD0, NV_FSP_MSGQ_TAIL0)?.is_some() {
        return Err(NvError::FirmwareBad("stale FSP response before COT"));
    }
    tx.bar0_write32(NV_FSP_EMEMC0, 1 << 24);
    for word in cot_request.chunks_exact(4) {
        tx.bar0_write32(NV_FSP_EMEMD0, le32(word, 0));
    }
    fence(Ordering::SeqCst);
    tx.bar0_write32(NV_FSP_QUEUE_TAIL0, (COT_REQUEST_BYTES - 4) as u32);
    tx.bar0_write32(NV_FSP_QUEUE_HEAD0, 0);

    let start = tx.monotonic_ns();
    let pkt = loop {
        if let Some(pkt) = packet(NV_FSP_MSGQ_HEAD0, NV_FSP_MSGQ_TAIL0)? { break pkt; }
        wait_sample(tx, start, timeout_ms, NvError::GspTimeout("FSP COT response"))?;
    };
    let offset = pkt.cot_response_offset().map_err(NvError::Fsp)?;
    tx.bar0_write32(NV_FSP_EMEMC0, (offset & 0xfffc) | (1 << 25));
    let mut reply = [0; COT_RESPONSE_BYTES];
    for word in reply.chunks_exact_mut(4) {
        let value = tx.bar0_read32(NV_FSP_EMEMD0);
        if is_pri_invalid(value) { return Err(NvError::Fsp(FspError::Inaccessible)); }
        word.copy_from_slice(&value.to_le_bytes());
    }
    // Release even a rejected request once the whole reply has been captured.
    tx.bar0_write32(NV_FSP_MSGQ_TAIL0, 0);
    tx.bar0_write32(NV_FSP_MSGQ_HEAD0, 0);
    pkt.decode_cot(offset, &reply).map_err(NvError::Fsp)
}

pub fn wait_fmc_complete<T: NvTransport>(tx: &T, ack: CotAck, fmc_args_dma: u64, timeout_ms: u32) -> Result<(), NvError> {
    let start = tx.monotonic_ns();
    loop {
        let mailbox = [tx.bar0_read32(NV_PGSP_FALCON_MAILBOX0), tx.bar0_read32(NV_PGSP_FALCON_MAILBOX1)];
        let security = tx.bar0_read32(NV_PGSP_FALCON_HWCFG2);
        if ack.fmc_progress(fmc_args_dma, mailbox, security).map_err(NvError::Fsp)? == FmcProgress::Complete {
            return Ok(());
        }
        wait_sample(tx, start, timeout_ms, NvError::FmcTimeout { mailbox, security })?;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use super::super::boot::Gb202PreCotProbe;
    use crate::{DmaAlloc, SimNvTransport};
    use makepad_os_core::pci::{PciDeviceDesc, PCI_CAP_PTR, PCI_COMMAND};
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::{atomic::{AtomicU64, AtomicUsize}, Mutex};

    #[derive(Default)]
    pub(crate) struct Channel {
        pci: Mutex<BTreeMap<u16, VecDeque<u32>>>,
        reads: Mutex<BTreeMap<u32, VecDeque<u32>>>,
        pub(crate) writes: Mutex<Vec<(u32, u32)>>,
        pub(crate) pci_writes: Mutex<Vec<(u16, u32)>>,
        pub(crate) dma: SimNvTransport,
        pub(crate) max_dma_request: AtomicUsize,
        clock: AtomicU64,
        shared: AtomicU64,
        pub(crate) synced: Mutex<BTreeMap<u64, usize>>,
        pub(crate) on_write: Option<fn(&Self, u32, u32, u64)>,
        pub(crate) peer: Mutex<crate::gsp_boot::m1d_tests::Peer>,
    }

    impl Channel {
        pub(crate) fn cold() -> Self {
            let tx = Self::default();
            for (off, value) in [
                (PCI_COMMAND, 0x0010_0003), (PCI_CAP_PTR, 0x40), (0x40, 0x6001), (0x60, 0x10),
                (0x64, 1 << 28), (0x68, 0x000b_2920), (0x6c, 0x0047_f905), (0x2c, 0x1234_5678),
            ] {
                tx.pci_samples(off, [value]);
            }
            for (reg, value) in [
                (NV_PMC_BOOT_0, 1), (NV_PMC_BOOT_42, 2), (NV_EP_PCFGM, 0x2b85_10de),
                (NV_FSP_BOOT_STATUS, 0xff), (NV_FSP_VERSION, 0x44c),
                (NV_FSP_QUEUE_HEAD0, 0), (NV_FSP_QUEUE_TAIL0, 0), (NV_FSP_MSGQ_HEAD0, 0), (NV_FSP_MSGQ_TAIL0, 0),
                (NV_USABLE_FB_SIZE_IN_MB, 32768), (NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE_LEGACY, 0),
                (NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE_GB, 32768 << 4),
                (NV_PFB_PRI_MMU_WPR1_ADDR_LO, 0xffff_fff0), (NV_PFB_PRI_MMU_WPR1_ADDR_HI, 0),
                (NV_PFB_PRI_MMU_WPR2_ADDR_LO, 0xffff_fff0), (NV_PFB_PRI_MMU_WPR2_ADDR_HI, 0),
                (NV_PDISP_VGA_WORKSPACE_BASE, 0x07ff_f008),
            ] {
                tx.samples(reg, [value]);
            }
            tx
        }

        pub(crate) fn samples<const N: usize>(&self, reg: u32, values: [u32; N]) {
            self.reads.lock().unwrap().insert(reg, values.into());
        }

        pub(crate) fn pci_samples<const N: usize>(&self, off: u16, values: [u32; N]) {
            self.pci.lock().unwrap().insert(off, values.into());
        }

        pub(crate) fn response(&self, status: u32) {
            self.samples(NV_FSP_MSGQ_HEAD0, [0, 0, 0x1234]);
            self.samples(NV_FSP_MSGQ_TAIL0, [0, 0, 0x1244]);
            self.samples(NV_FSP_EMEMD0, [0xc0000000, 0x1510de7e, 37, 0x14, status]);
        }
    }

    impl NvTransport for Channel {
        fn pci_desc(&self) -> PciDeviceDesc { self.dma.pci_desc() }
        fn pci_cfg_read32(&self, offset: u16) -> Result<u32, NvError> {
            let mut pci = self.pci.lock().unwrap();
            let samples = pci.get_mut(&offset).unwrap_or_else(|| panic!("unexpected PCI read {offset:#x}"));
            Ok(if samples.len() == 1 { samples[0] } else { samples.pop_front().unwrap() })
        }
        fn pci_cfg_write32(&self, off: u16, value: u32) -> Result<(), NvError> {
            self.pci_writes.lock().unwrap().push((off, value));
            assert_eq!(off, PCI_COMMAND);
            assert_eq!(value >> 16, 0);
            let mut pci = self.pci.lock().unwrap();
            let cmd = pci.get_mut(&off).unwrap();
            cmd[0] = (cmd[0] & 0xffff_0000) | value;
            Ok(())
        }
        fn bar0_read32(&self, offset: u32) -> u32 {
            let mut regs = self.reads.lock().unwrap();
            let samples = regs.get_mut(&offset).unwrap_or_else(|| panic!("unexpected BAR0 read {offset:#x}"));
            if samples.len() == 1 { samples[0] } else { samples.pop_front().unwrap() }
        }
        fn bar0_write32(&self, offset: u32, value: u32) {
            self.writes.lock().unwrap().push((offset, value));
            if let Some(on_write) = self.on_write {
                on_write(self, offset, value, self.shared.load(Ordering::Acquire));
            }
        }
        fn bar1_read(&self, _: u64, _: &mut [u8]) -> Result<(), NvError> { panic!("BAR1 read") }
        fn bar1_write(&self, _: u64, _: &[u8]) -> Result<(), NvError> { panic!("BAR1 write") }
        fn dma_alloc(&self, bytes: usize, flags: u32) -> Result<DmaAlloc, NvError> {
            self.max_dma_request.fetch_max(bytes, Ordering::Relaxed);
            if bytes > 8 << 20 { return Err(NvError::DmaOutOfMemory); }
            let buffer = self.dma.dma_alloc(bytes, flags)?;
            if bytes == crate::gsp_rpc::gb202::SHARED_BYTES {
                // The GR push ring later requests the same size as the boot queues.
                let _ = self.shared.compare_exchange(0, buffer.dma, Ordering::Release, Ordering::Relaxed);
            }
            Ok(buffer)
        }
        fn dma_sync(&self, a: &DmaAlloc, off: usize, len: usize) {
            if off == 0 && len == a.len {
                self.synced.lock().unwrap().insert(a.dma, len);
            }
        }
        fn dma_free(&self, a: DmaAlloc) { self.dma.dma_free(a); }
        fn enable_irq(&self, entry: u16) -> Result<u32, NvError> {
            assert!(self.peer.lock().unwrap().runtime && entry == IRQ_ENTRY_FENCE);
            Err(NvError::Pci(-1))
        }
        fn wait_irq(&self, _: u32, _: u32, _: u32) -> Result<u32, NvError> { panic!("IRQ wait") }
        fn monotonic_ns(&self) -> u64 { self.clock.load(Ordering::Relaxed) }
        fn delay_us(&self, us: u64) { self.clock.fetch_add(us * 1000, Ordering::Relaxed); }
    }

    #[test]
    fn passive_admission_rejects_bad_evidence_without_writes_or_emem() {
        let probe = |tx: &Channel| Gb202PreCotProbe::observe(tx, None);
        let tx = Channel::cold();
        let observed = probe(&tx).unwrap();
        assert_eq!((observed.fb_bytes, observed.vga_workspace_size), (32 << 30, 0x100000));
        assert_eq!((observed.pcie_cap, observed.link_caps, observed.flr_supported), (0x60, 0x0047_f905, true));
        assert_eq!((observed.command, observed.subsystem), (0x0010_0003, 0x1234_5678));
        tx.samples(NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE_LEGACY, [(32 << 4) | 10]);
        tx.samples(NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE_GB, [0]);
        assert_eq!(probe(&tx), Ok(observed));
        tx.samples(NV_PFB_PRI_MMU_WPR2_ADDR_HI, [16]);
        assert_eq!(probe(&tx), Err(NvError::InvalidArg("WPR2 already active; GB202 requires SBR or cold power cycle")));
        assert!(tx.writes.lock().unwrap().is_empty());
        assert!(tx.pci_writes.lock().unwrap().is_empty());
        for (reg, bad) in [
            (NV_EP_PCFGM, 0), (NV_FSP_BOOT_STATUS, 2), (NV_FSP_VERSION, u32::MAX),
            (NV_FSP_QUEUE_TAIL0, 864), (NV_FSP_MSGQ_TAIL0, 16), (NV_USABLE_FB_SIZE_IN_MB, 0),
            (NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE_LEGACY, 1 << 4), (NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE_GB, 0),
            (NV_PFB_PRI_MMU_WPR2_ADDR_HI, 0xbadf_0000), (NV_PDISP_VGA_WORKSPACE_BASE, u32::MAX),
        ] {
            let tx = Channel::cold();
            tx.samples(reg, [bad]);
            assert!(probe(&tx).is_err(), "BAR0 {reg:#x}");
            assert!(tx.writes.lock().unwrap().is_empty());
            assert!(tx.pci_writes.lock().unwrap().is_empty());
        }
        for (offset, bad) in [(PCI_COMMAND, 0x0010_0007), (PCI_CAP_PTR, 0x41), (0x40, 0x6101), (0x68, 1 << 21)] {
            let tx = Channel::cold();
            tx.pci_samples(offset, [bad]);
            assert!(probe(&tx).is_err());
            assert!(tx.writes.lock().unwrap().is_empty());
            assert!(tx.pci_writes.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn channel_zero_publishes_all_words_then_acknowledges_and_waits_for_fmc() {
        let tx = Channel::cold();
        tx.samples(NV_FSP_BOOT_STATUS, [0, 0xff]);
        assert_eq!(wait_fsp_ready(&tx, 4000), Ok(0x44c));
        tx.samples(NV_FSP_QUEUE_TAIL0, [864, 0]);
        tx.response(0);
        let bytes = core::array::from_fn(|i| i as u8);
        let ack = send_cot_and_wait_ack(&tx, &bytes, 1000).unwrap();
        assert_eq!(ack.task_id(), 37);
        let mut expected = vec![(NV_FSP_EMEMC0, 1 << 24)];
        expected.extend(bytes.chunks_exact(4).map(|w| (NV_FSP_EMEMD0, u32::from_le_bytes(w.try_into().unwrap()))));
        expected.extend([
            (NV_FSP_QUEUE_TAIL0, 864), (NV_FSP_QUEUE_HEAD0, 0), (NV_FSP_EMEMC0, (1 << 25) | 0x1234),
            (NV_FSP_MSGQ_TAIL0, 0), (NV_FSP_MSGQ_HEAD0, 0),
        ]);
        assert_eq!(*tx.writes.lock().unwrap(), expected);
        tx.samples(NV_PGSP_FALCON_MAILBOX0, [0xbadf_4100, 0x40, 0, 0]);
        tx.samples(NV_PGSP_FALCON_MAILBOX1, [2]);
        tx.samples(NV_PGSP_FALCON_HWCFG2, [1 << 13, 1 << 13, 1 << 13, 0]);
        assert_eq!(wait_fmc_complete(&tx, ack, 0x2_0000_0040, 4000), Ok(()));
        assert_eq!(tx.monotonic_ns(), 600_000);
    }

    #[test]
    fn stale_or_failed_fsp_replies_and_bounded_handoff() {
        let tx = Channel::cold();
        let send = || send_cot_and_wait_ack(&tx, &[0; COT_REQUEST_BYTES], 1);
        tx.samples(NV_FSP_BOOT_STATUS, [0]);
        assert!(matches!(wait_fsp_ready(&tx, 1), Err(NvError::GspTimeout(_))));
        assert_eq!(tx.monotonic_ns(), 1_000_000);
        tx.samples(NV_FSP_MSGQ_TAIL0, [16]);
        assert!(send().is_err());
        assert!(tx.writes.lock().unwrap().is_empty());
        tx.samples(NV_FSP_MSGQ_TAIL0, [0]);
        assert!(matches!(send(), Err(NvError::GspTimeout(_))));
        tx.response(7);
        assert_eq!(send(), Err(NvError::Fsp(FspError::Rejected { task_id: 37, status: 7 })));
        assert!(tx.writes.lock().unwrap().ends_with(&[(NV_FSP_MSGQ_TAIL0, 0), (NV_FSP_MSGQ_HEAD0, 0)]));
        tx.response(u32::MAX);
        assert_eq!(send(), Err(NvError::Fsp(FspError::Inaccessible)));
        assert_eq!(tx.writes.lock().unwrap().last().unwrap().0, NV_FSP_EMEMC0);
        let wait = || wait_fmc_complete(&tx, CotAck { task_id: 37 }, 0x2_0000_0040, 1);
        tx.samples(NV_PGSP_FALCON_MAILBOX0, [0x40, 0]);
        tx.samples(NV_PGSP_FALCON_MAILBOX1, [2]);
        tx.samples(NV_PGSP_FALCON_HWCFG2, [1 << 13]);
        assert_eq!(wait(), Err(NvError::FmcTimeout { mailbox: [0, 2], security: 1 << 13 }));
        tx.samples(NV_PGSP_FALCON_MAILBOX0, [3]);
        assert_eq!(wait(), Err(NvError::Fsp(FspError::FmcFailed { mailbox: [3, 2] })));
    }

    fn reply() -> [u8; 20] {
        let mut bytes = [0; 20];
        for (word, value) in bytes.chunks_exact_mut(4).zip([0xc0000000u32, 0x1510de7e, 37, 0x14, 0]) {
            word.copy_from_slice(&value.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn emem_cursors_are_inclusive_aligned_and_bounded() {
        assert_eq!(EmemPacket::from_cursors(4, 4), Ok(None));
        let command = EmemPacket::from_cursors(0, 864).unwrap().unwrap();
        assert_eq!(command.bytes, COT_REQUEST_BYTES);
        assert_eq!(command.cot_response_offset(), Err(FspError::InvalidResponse));
        for (head, tail) in [(1, 1), (2, 16), (0, 18), (16, 0), (0xfff0, 0x10000), (0x10000, 0x10000)] {
            assert_eq!(EmemPacket::from_cursors(head, tail), Err(FspError::InvalidCursors));
        }
        assert_eq!(EmemPacket::from_cursors(u32::MAX, u32::MAX), Err(FspError::Inaccessible));
    }

    #[test]
    fn cot_ack_requires_the_exact_published_packet_and_success() {
        let window = EmemPacket::from_cursors(0xffec, 0xfffc).unwrap().unwrap();
        let at = window.cot_response_offset().unwrap();
        let bytes = reply();
        assert_eq!(window.decode_cot(at, &bytes).unwrap().task_id(), 37);
        assert!(window.decode_cot(0, &bytes).is_err());
        assert!(window.decode_cot(at, &bytes[..19]).is_err());
        assert!(window.decode_cot(at, &[0; 21]).is_err());
        for (offset, mask) in [(3, 0x80), (3, 0x40), (4, 1), (5, 1), (6, 1), (7, 1), (12, 1), (15, 1)] {
            let mut bad = bytes;
            bad[offset] ^= mask;
            assert_eq!(window.decode_cot(at, &bad), Err(FspError::InvalidResponse));
        }
        let mut rejected = bytes;
        rejected[16..].copy_from_slice(&0x01000002u32.to_le_bytes());
        assert_eq!(window.decode_cot(at, &rejected), Err(FspError::Rejected { task_id: 37, status: 0x01000002 }));
    }

    #[test]
    fn fmc_retries_lockdown_on_either_mailbox_or_hwcfg2_until_deadline() {
        let tx = Channel::cold();
        let wait = || wait_fmc_complete(&tx, CotAck { task_id: 1 }, 0x2_0000_0040, 1);
        let locked = 0xbadf_4100;
        let regs = [NV_PGSP_FALCON_MAILBOX0, NV_PGSP_FALCON_MAILBOX1, NV_PGSP_FALCON_HWCFG2];
        for reg in regs {
            tx.samples(reg, [locked]);
        }
        assert_eq!(wait(), Err(NvError::FmcTimeout { mailbox: [locked; 2], security: locked }));
        assert_eq!(tx.monotonic_ns(), 1_000_000);
        tx.samples(NV_PGSP_FALCON_MAILBOX0, [locked, 0, 0, 0]);
        tx.samples(NV_PGSP_FALCON_MAILBOX1, [0, locked, 0, 0]);
        tx.samples(NV_PGSP_FALCON_HWCFG2, [0, 0, locked, 0]);
        assert_eq!(wait(), Ok(()));
        assert_eq!(tx.monotonic_ns(), 1_300_000);
        for reg in regs {
            tx.samples(reg, [0xbadf_5040, 0]);
            assert_eq!(wait(), Err(NvError::Fsp(FspError::Inaccessible)));
        }
        assert_eq!(tx.monotonic_ns(), 1_300_000);
    }

    #[test]
    fn fmc_waits_for_mailbox_transition_and_lockdown_release() {
        let ack = EmemPacket::from_cursors(0, 16).unwrap().unwrap().decode_cot(0, &reply()).unwrap();
        let args = 0x2_0000_0040;
        assert_eq!(ack.fmc_progress(args, [0xbadf_41ab, 2], 0), Ok(FmcProgress::AccessPending));
        assert_eq!(ack.fmc_progress(args, [0x40, 2], 0), Ok(FmcProgress::ArgumentsPending));
        assert_eq!(ack.fmc_progress(2 << 32, [0, 2], 0), Ok(FmcProgress::ArgumentsPending));
        assert_eq!(ack.fmc_progress(args, [0, 2], 1 << 13), Ok(FmcProgress::Locked));
        assert_eq!(ack.fmc_progress(args, [0, 2], 1), Ok(FmcProgress::Complete));
        assert_eq!(ack.fmc_progress(args, [0x40, 3], 0), Err(FspError::FmcFailed { mailbox: [0x40, 3] }));
        assert_eq!(ack.fmc_progress(args, [0, 0], u32::MAX), Err(FspError::Inaccessible));
        assert_eq!(ack.fmc_progress(args, [u32::MAX, 0], 0), Err(FspError::Inaccessible));
        for invalid in [0, 7, u64::MAX - 7] {
            assert_eq!(ack.fmc_progress(invalid, [0, 0], 0), Err(FspError::InvalidArgumentsAddress));
        }
    }
}
