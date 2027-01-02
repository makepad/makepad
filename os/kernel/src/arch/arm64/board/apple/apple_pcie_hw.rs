//! The internal PCIe of the Apple bring-up (`apple,pcie` in the FDT): the root complex and its
//! ports through `apple_pcie` (Gen3 on M1/M2/M3 and Gen4 `apcie,t8132` on M4), each port's DART
//! (created lazily after port enable so gated M4 DARTs never abort), then the endpoints behind them:
//!
//! * Broadcom BCM57762 (1 GbE, on its interrupt once that proved itself) and Realtek RTL8127 /
//!   RTL8126 (10 / 5 GbE, likewise): polled from the boot loop and then serviced by `apple-eth`,
//!   answering ARP, ICMP echo, and UDP OTA (`NET_SAFE_UDP_PORT = 9000`: Ping, Reboot, chunked
//!   `KernelKexec`) on a link-local address `169.254.x.y` derived from the MAC;
//! * xHCI controllers (ASMedia ASM3142 USB-A ports).
//!
//! Interrupts: on Gen4 an xHCI, the Bluetooth function or a NIC gets a message vector
//! where the device tree says which AIC lines the port has. It stays polled otherwise, and
//! until the line proves itself ([`DeviceIrq`], [`NicIrq`]). `mkp_irq=0` in the boot arguments
//! leaves them all polled.
//!
//! A NIC only ever reaches the kernel's own rings; an image's frames are copied. After a DMA
//! fault it is stopped, its rings are unmapped and its stream goes off. It then starts again
//! with fresh rings ([`NicRecovery`]), so Ethernet OTA outlives the fault. A NIC whose stop is
//! not confirmed keeps its rings pinned and stays down until the machine restarts.
use super::super::{apple_kexec::{Prepared, SmpKexecHandoff}, boot_store, timer};
use super::apple_dma::{AppleDma, AppleDmaBuf};
use super::apple_hw::{self, pmgr_power_on, Regs, TimerClock, DMA_OWNER_PCIE, DMA_OWNER_SERROR};
use super::apple_net_ota::{NetOta, NetOtaContext};
use super::apple_aic::media::{self, Engine};
use super::apple_jit::{self, house_policy::{self, NicHealth, NicRecovery, Verdict}};
use super::apple_usb_host::{describe, DeviceIrq, XhciHost};
use alloc::{boxed::Box, collections::VecDeque, format, string::String, sync::Arc, vec, vec::Vec};
use apple_bcm57762::{regs::{host_ctrl, MAILBOX_INTERRUPT_0, MISC_HOST_CTRL, MSGINT_MODE}, Bcm57762, StatusBlock, StatusSnapshot, PCI_DEV_BCM57762, PCI_VENDOR_BROADCOM};
use apple_dart::{Dart, DartGen};
use apple_pcie::{
    gen4, ApplePciDmaAlloc, ApplePciDmaBuf, ApplePcie, DartDomain, PcieConfig, PciePlatform,
    PcieRange, PortState, RcGen, SharedDart, T8101Gpio, Tunable32,
};
use apple_pcie::regs::{core_rc, intr2axi, pcie_cap, phy_common::*, phy_glue, phy_ip};
use core::{cell::{Cell, RefCell}, fmt::Write, sync::atomic::{fence, Ordering}};
use makepad_os_core::abi::{VirtioInputEvent, NET_SAFE_UDP_PORT};
use makepad_os_core::drv::{DmaAlloc, DmaMem, Mmio, MmioBar};
use makepad_os_core::dtb::{DtbMemRegion, DtbNode, DtbView};
use makepad_os_core::hal::HalError;
use makepad_os_core::net_proto::{auto_reply, parse_maintenance_frame, Endpoint, NetDevice, Packet};
use makepad_os_core::pci::{
    find_cap, ConfigAccess, PciAddr, PCI_BAR0, PCI_BAR_64BIT, PCI_BAR_UNASSIGNED,
    PCI_BRIDGE_MEM_WINDOW, PCI_BRIDGE_PREF_WINDOW, PCI_CAP_ID_EXP, PCI_CMD_BUS_MASTER,
    PCI_CMD_INTX_DISABLE, PCI_CMD_MEM_SPACE, PCI_COMMAND,
};
use makepad_os_core::r8125::{self, PCI_DEV_RTL8126, PCI_DEV_RTL8127};
use wireless::bt::bcm_pcie::{BcmBootConfig, BcmBootDiag, BcmPcieTransport};
use wireless::bt::bcm_pcie_regs::{
    match_bcm_bt_pci, parse_otp, BcmBtPciId, BAR0_OTP_LEN, BAR0_WRAP_IRQ_MASK,
    PCI_CFG_BAR0_CORE2_WINDOW1, PCI_CFG_BAR0_CORE2_WINDOW2, PCI_CFG_BAR0_WINDOW1,
    PCI_CFG_BAR0_WINDOW2, PCI_CFG_BAR2_WINDOW, PCI_CFG_SUBSYSTEM_CTRL, SUBSYS_CTRL_CLEAR_BIT19,
    SUBSYS_CTRL_RESET_BUSY, SUBSYS_CTRL_SET_BIT16, SUBSYS_CTRL_WRAP_IRQ,
};
use wireless::bt::pairing::{HidPairRequest, PairingDbError, PairingStore, BT_BD_ADDR_PATH, LEGACY_BT_BD_ADDR_PATH, LEGACY_VAULT_PAIRED_DB_PATH, PAIRED_DB_PATH};
use wireless::bt::transport::TransportError;
use wireless::bt::{BtController, BtError, BtUiEvent, PairingMode};
use wireless::firmware::FirmwareStore;

#[path = "apple_net_tx.rs"]
mod apple_net_tx;
use apple_net_tx::{trusted_rest_ns, NextPoll, NicLine, FRAMES_PER_TICK};

const PCI_VENDOR_REALTEK: u16 = 0x10ec;
const MAX_PORTS: u8 = 8;
const MAX_RANGES: usize = 8;

pub fn dart_gen(chip: u16) -> DartGen {
    match chip {
        0x8103 => DartGen::T8020,
        0x6000..=0x6002 => DartGen::T6000,
        _ => DartGen::T8110,
    }
}

type PDart = SharedDart<Dart<Regs, AppleDma, TimerClock>>;
type PDma = ApplePciDmaAlloc<PDart, AppleDma>;
type PBuf = ApplePciDmaBuf<AppleDmaBuf>;
type BcmTransport = BcmPcieTransport<Regs, Regs, PDma, TimerClock>;

/// `FirmwareStore` backed by the kernel's mounted `MKPSTORE` (`/firmware/brcm/...`).
struct KernelFwStore;

impl FirmwareStore for KernelFwStore {
    fn load_firmware(&self, path: &str) -> Option<Vec<u8>> {
        boot_store::with_store(|s| {
            let rec = s.stat_kv(path.as_bytes())?.ok_or(HalError::NotFound)?;
            let len = usize::try_from(rec.byte_len).map_err(|_| HalError::InvalidArg)?;
            let mut buf = vec![0u8; len];
            let n = s.get_kv(path.as_bytes(), &mut buf)?;
            buf.truncate(n);
            Ok(buf)
        })
        .ok()
    }
}

/// `PairingStore` backed by `/etc/bt/paired.bin` in `MKPSTORE` (dual-boot `MKPBT001` DB,
/// with read fallback to `/secrets/bt/paired.bin`).
struct KernelPairingStore;

impl KernelPairingStore {
    /// Restore the installer's cache only when neither runtime path exists.
    /// Even a deliberately empty runtime database is authoritative.
    fn restore_installer_bonds(mut controller: [u8; 6], log: &mut dyn Write) {
        use wireless::bt::pairing::decode_paired_db;
        controller.reverse(); // HCI little endian to installer network order.
        let result = boot_store::with_store(|s| {
            for path in [PAIRED_DB_PATH, LEGACY_VAULT_PAIRED_DB_PATH] {
                if s.stat_kv(path.as_bytes())?.is_some() { return Ok(()); }
            }
            let boot_store::StoreDev::AnsNvme(cache) = s.device() else { return Ok(()) };
            let (blob, addr) = match cache.inner_mut().installer_bluetooth() {
                Ok(pair) => pair,
                Err(e) => {
                    let _ = writeln!(log, "[bt] installer Data cache unavailable: {e:?}");
                    return Ok(());
                }
            };
            if addr.is_some_and(|a| a != controller) || controller == [0; 6] || controller == [0xff; 6] {
                let _ = writeln!(log, "[bt] installer Data controller mismatch");
                return Ok(());
            }
            let count = decode_paired_db(&blob).map_err(|_| HalError::Corrupt)?.len();
            if count > 0 {
                s.put_kv(PAIRED_DB_PATH.as_bytes(), &blob)?;
                s.flush()?;
                let _ = writeln!(log, "[bt] restored {count} bonds from MakepadOS-Data");
            }
            Ok(())
        });
        if let Err(e) = result {
            let _ = writeln!(log, "[bt] installer Data cache restore failed: {e:?}");
        }
    }

    fn read_blob(path: &[u8]) -> Result<Vec<u8>, HalError> {
        boot_store::with_store(|s| {
            let rec = s.stat_kv(path)?.ok_or(HalError::NotFound)?;
            let len = usize::try_from(rec.byte_len).map_err(|_| HalError::InvalidArg)?;
            let mut buf = vec![0u8; len];
            let n = s.get_kv(path, &mut buf)?;
            buf.truncate(n);
            Ok(buf)
        })
    }
}

impl PairingStore for KernelPairingStore {
    fn load_paired_blob(&self) -> Result<Option<Vec<u8>>, PairingDbError> {
        for path in [PAIRED_DB_PATH, LEGACY_VAULT_PAIRED_DB_PATH] {
            match Self::read_blob(path.as_bytes()) {
                Ok(blob) => return Ok(Some(blob)),
                Err(HalError::NotFound) => {}
                Err(_) => return Err(PairingDbError::ReadFailed),
            }
        }
        Ok(None)
    }

    fn save_paired_blob(&mut self, data: &[u8]) -> Result<(), TransportError> {
        boot_store::with_store(|s| s.put_kv(PAIRED_DB_PATH.as_bytes(), data))
            .map_err(|_| TransportError::NotReady)
    }
}

struct PendingBt {
    ep: usize,
    id: &'static BcmBtPciId,
    bar0: MmioBar<Regs>,
    bar2: MmioBar<Regs>,
    dma: PDma,
    dma_window: Option<(u64, u64)>,
    line: Option<u32>,
    /// Of a controller that ran before: a failed start is tried again.
    recovery: Option<NicRecovery>,
}

struct LiveBt {
    ep: usize,
    dma_window: Option<(u64, u64)>,
    recovery: NicRecovery,
    controller: Box<BtController<BcmTransport>>,
    irq: DeviceIrq,
    input_events: u64,
    air_check_until_ns: Option<u64>,
    air_check_seen: u32,
}

/// A controller that broke, stopped and with its stream off, until its next start.
struct ParkedBt {
    ep: usize,
    id: &'static BcmBtPciId,
    dart: PDart,
    sid: u16,
    dma_window: Option<(u64, u64)>,
    recovery: NicRecovery,
}

enum BtSlot {
    Pending(Box<PendingBt>),
    Live(Box<LiveBt>),
    Parked(Box<ParkedBt>),
}

enum Chip {
    Bcm(Bcm57762<Regs, RingBuf>),
    Rtl(r8125::Nic<Regs, RingBuf>),
}

/// One ring of a NIC. [`RingDma`] holds the other reference.
struct RingBuf(Arc<PBuf>);

impl DmaMem for RingBuf {
    fn bus(&self) -> u64 { self.0.bus() }
    fn len(&self) -> usize { self.0.len() }
    fn read(&self, off: usize, dst: &mut [u8]) { self.0.read(off, dst) }
    fn write(&self, off: usize, src: &[u8]) { self.0.write(off, src) }
    fn r32(&self, off: usize) -> u32 { self.0.r32(off) }
    fn w32(&self, off: usize, v: u32) { self.0.w32(off, v) }
    fn r64(&self, off: usize) -> u64 { self.0.r64(off) }
    fn w64(&self, off: usize, v: u64) { self.0.w64(off, v) }
}

/// A NIC's allocator, which knows every ring it handed out: the drivers keep theirs until
/// they are dropped, and dropped DMA memory is never reused.
struct RingDma {
    dma: PDma,
    rings: Vec<Arc<PBuf>>,
}

impl RingDma {
    /// Unmaps the rings of a stopped and dropped NIC and gives their pages back. A ring whose
    /// unmap is not acknowledged stays pinned.
    fn release(mut self) -> PDma {
        for ring in self.rings.drain(..) {
            if let Some(ring) = Arc::into_inner(ring) { self.dma.free(ring); }
        }
        self.dma
    }
}

impl DmaAlloc for RingDma {
    type Buf = RingBuf;
    fn alloc(&mut self, bytes: usize, below_4g: bool) -> Result<RingBuf, HalError> {
        let ring = Arc::new(self.dma.alloc(bytes, below_4g)?);
        self.rings.push(ring.clone());
        Ok(RingBuf(ring))
    }
    /// [`Self::release`] frees it: a driver gives a ring back only after a failed start.
    fn free(&mut self, _: RingBuf) {}
}

/// What an RTL8126/8127 reports that a pass has work for. It holds a sent frame's completion back:
/// a full ring is retried on a timer.
const RTL_WAKES: u32 = r8125::INTR_ENABLED & !r8125::INTR_TX_OK;

/// The message interrupt of a NIC. It wakes `apple-eth` alone, so it is open only while
/// that thread owns the NIC.
struct NicIrq {
    id: u32,
    regs: Regs,
    /// The PCI configuration space of a BCM57762, whose interrupt mask is there too.
    config: Option<Regs>,
    line: NicLine,
    open: bool,
    /// The line was given up: the NIC is polled until it starts anew.
    off: bool,
    /// Interrupts and, of a BCM57762, the status block as of the last pass.
    hits: u32,
    status: StatusSnapshot,
    fired: bool,
    moved: bool,
}

impl NicIrq {
    fn new(id: u32, regs: Regs, config: Option<Regs>) -> Self {
        Self {
            id, regs, config, line: NicLine::new(timer::monotonic_ns()), open: false, off: false,
            hits: 0, status: StatusSnapshot::default(), fired: false, moved: false,
        }
    }

    fn status(rings: &RingDma) -> StatusSnapshot {
        // The driver allocates its status block first.
        rings.rings.first().map_or_else(StatusSnapshot::default, |block| StatusBlock::snapshot(&**block))
    }

    /// Whether the chip has news a pass has not taken: its status block moved, or its status
    /// register holds an unacknowledged event.
    fn has_news(&self, chip: &Chip, rings: &RingDma) -> bool {
        match chip {
            Chip::Bcm(_) => Self::status(rings) != self.status,
            Chip::Rtl(_) => self.rtl_status() & RTL_WAKES != 0,
        }
    }

    /// An absent function reads as all ones.
    fn rtl_status(&self) -> u32 { self.regs.read(r8125::reg::INTR_STATUS).ok().filter(|&s| s != u32::MAX).unwrap_or(0) }

    /// An RTL sends its message when an enabled event appears, or is enabled while it is there.
    /// Its mask is therefore open only while the line is armed. The read completes the write.
    fn mask_rtl(&self, wakes: u32) -> apple_hw::Result<u32> {
        self.regs.write(r8125::reg::INTR_MASK, wakes)?;
        self.regs.read(r8125::reg::INTR_MASK)
    }

    /// False if the chip does not report the state asked for.
    fn set_bcm(&self, chip: &mut Bcm57762<Regs, RingBuf>, on: bool) -> bool {
        self.config.is_some_and(|config| config.write(MISC_HOST_CTRL, host_ctrl(on)).is_ok()) & chip.set_interrupts(on)
    }

    fn silence(&self, chip: &mut Chip) {
        match chip {
            Chip::Bcm(n) => { let _ = self.set_bcm(n, false); }
            Chip::Rtl(_) => { let _ = self.mask_rtl(0); }
        }
    }

    /// Routes the line to the calling thread. True when that took the notifications of its wake
    /// word, and a pass has to follow.
    fn open(&mut self, chip: &mut Chip) -> bool {
        // External interrupts stay off until another engine has them on.
        if self.open || self.off || !media::ready() { return false; }
        if !media::register_engine(Engine::Ethernet, &[self.id], Some(super::super::raw_net::service_word())) {
            self.give_up(chip, "cannot be routed");
            return true;
        }
        self.hits = media::hits(Engine::Ethernet);
        self.open = true;
        let unmasked = match chip {
            Chip::Bcm(n) => self.set_bcm(n, true),
            Chip::Rtl(_) => true,
        };
        if !unmasked { self.give_up(chip, "stays masked in the NIC"); }
        true
    }

    /// Silences the NIC and masks its line.
    fn close(&mut self, chip: &mut Chip) {
        if core::mem::take(&mut self.open) {
            self.silence(chip);
            media::disarm(Engine::Ethernet);
        }
        self.line.close();
    }

    fn give_up(&mut self, chip: &mut Chip, why: &str) {
        let _ = writeln!(apple_hw::LogWriter, "[irq] Ethernet {:#x} {why}; polling", self.id);
        self.close(chip);
        self.off = true;
    }

    /// Before a pass looks at the rings. The NIC writes its status before its message, so
    /// the interrupt count is read first.
    fn begin(&mut self, chip: &Chip, rings: &RingDma) {
        self.fired = self.open && media::hits(Engine::Ethernet) != self.hits;
        fence(Ordering::Acquire);
        self.moved = self.has_news(chip, rings);
        if let Chip::Bcm(_) = chip { self.status = Self::status(rings); }
    }

    /// After the pass, whose acknowledgement read back from the NIC: the message of the work it
    /// found has arrived by now.
    fn finish(&mut self, chip: &mut Chip) {
        if let Chip::Rtl(n) = chip {
            // What came during the pass was taken with it. The read completes its acknowledgement.
            self.moved |= n.take_events() & RTL_WAKES != 0;
            let _ = self.rtl_status();
        }
        let hits = if self.open { media::hits(Engine::Ethernet) } else { self.hits };
        let fired = self.line.is_armed() && hits != self.hits && (self.fired || self.moved);
        if fired {
            self.hits = hits;
            if let Chip::Rtl(_) = chip { self.silence(chip); }
        }
        match self.line.judge(fired, self.moved, timer::monotonic_ns()) {
            Verdict::Same => {}
            Verdict::Live => { let _ = writeln!(apple_hw::LogWriter, "[irq] Ethernet live on {:#x}", self.id); }
            Verdict::Off => self.give_up(chip, if self.moved { "missed work" } else { "keeps firing for nothing" }),
        }
    }

    /// Lets the next message through: the receiver first, then the NIC, which is told how far
    /// its status was consumed and sends one for anything newer. False if the line is lost.
    fn arm(&mut self, chip: &mut Chip) -> bool {
        if !self.open || self.line.is_armed() { return true; }
        if !media::arm_after(Engine::Ethernet, self.line.was_useful()) {
            self.give_up(chip, "is masked as a fault");
            return false;
        }
        self.line.arm();
        // The read completes the write.
        let told = match chip {
            Chip::Bcm(_) => self.regs.write(MAILBOX_INTERRUPT_0, u32::from(self.status.tag) << 24).and_then(|()| self.regs.read(MAILBOX_INTERRUPT_0)),
            Chip::Rtl(_) => self.mask_rtl(RTL_WAKES),
        };
        if told.is_err() {
            self.give_up(chip, "cannot be acknowledged");
            return false;
        }
        true
    }

    /// Whether anything came since the last pass, so that nobody may wake the thread for it.
    fn overtaken(&self, chip: &Chip, rings: &RingDma) -> bool {
        self.line.is_armed() && (media::hits(Engine::Ethernet) != self.hits || self.has_news(chip, rings))
    }
}

struct Nic {
    ep: usize,
    kind: u8,
    chip: Chip,
    irq: Option<NicIrq>,
    dma: RingDma,
    io: NicIo,
    recovery: NicRecovery,
}

/// A NIC between a fault and its next start: no rings, its stream off.
struct ParkedNic {
    ep: usize,
    kind: u8,
    name: &'static str,
    dart: PDart,
    sid: u16,
    io: NicIo,
    recovery: NicRecovery,
}

// Shared by the worker's sequential NIC passes. A receive and its reply
// expose only their initialized lengths, including Ethernet padding.
type FrameBuffers = [[u8; 1536]; 2];

struct NicIo {
    local: Endpoint,
    lan_ip: Option<[u8; 4]>,
    ident: u16,
    rx: u64,
    replies: u64,
    raw_tx: Option<Box<apple_net_tx::RawTx>>,
}

impl Nic {
    fn dev(&mut self) -> &mut dyn NetDevice {
        match &mut self.chip {
            Chip::Bcm(n) => n,
            Chip::Rtl(n) => n,
        }
    }
    fn name(&self) -> &'static str {
        match self.chip {
            Chip::Bcm(_) => "BCM57762",
            Chip::Rtl(_) => "RTL8127",
        }
    }
    fn poll(&mut self, ota: &mut NetOta, frames: &mut FrameBuffers, log: &mut dyn Write) -> NextPoll {
        let name = self.name();
        if let Some(irq) = &mut self.irq { irq.begin(&self.chip, &self.dma); }
        let next = match &mut self.chip {
            Chip::Bcm(n) => self.io.poll(&mut n.batch(), name, ota, frames, log),
            Chip::Rtl(n) => self.io.poll(n, name, ota, frames, log),
        };
        if let Some(irq) = &mut self.irq { irq.finish(&mut self.chip); }
        next
    }
    /// The chip and its interrupt, of a NIC that has one.
    fn irq(&mut self) -> Option<(&mut NicIrq, &mut Chip)> {
        let Self { irq, chip, .. } = self;
        irq.as_mut().map(|irq| (irq, chip))
    }
    fn sampling_link(&self) -> bool { matches!(&self.chip, Chip::Bcm(n) if n.link_poll_active()) }
    fn stop(&mut self) -> Result<(), HalError> {
        if let Some((irq, chip)) = self.irq() { irq.close(chip); }
        let start = timer::monotonic_ns();
        while !self.dev().tx_idle() && timer::monotonic_ns().saturating_sub(start) < 10_000_000 {
            core::hint::spin_loop();
        }
        match &mut self.chip {
            Chip::Bcm(n) => n.stop(&TimerClock),
            Chip::Rtl(n) => n.stop(&TimerClock),
        }
    }
}

impl NicIo {
    fn poll(&mut self, dev: &mut dyn NetDevice, name: &str, ota: &mut NetOta, frames: &mut FrameBuffers, log: &mut dyn Write) -> NextPoll {
        ota.poll_job(dev, self.local.mac, &mut self.ident);
        let [frame, out] = frames;
        // Only the NIC that supplied the PAL MAC consumes the shared TX queue.
        let raw = &mut self.raw_tx;
        let mut sent = 0;
        if let Some(tx) = raw.as_mut() {
            tx.drain(timer::monotonic_ns(), FRAMES_PER_TICK, super::super::raw_net::pop_raw_tx, |out| {
                if !dev.send(out) { return false }
                sent += 1;
                // Snoop the active DHCP/LAN IPv4 source address so kernel UDP 9000 OTA + ARP + ICMP
                // stay reachable on the LAN IP independently of `makepad-relax` / `apps/wm`.
                if out.len() >= 34 && out[12] == 0x08 && out[13] == 0x00 && (out[14] >> 4) == 4 {
                    let src_ip = [out[26], out[27], out[28], out[29]];
                    if src_ip != [0, 0, 0, 0] && src_ip[0] != 169 && src_ip[0] != 127 && self.lan_ip != Some(src_ip) {
                        self.lan_ip = Some(src_ip);
                        let _ = writeln!(
                            log,
                            "[eth] {} kernel OTA active on LAN {}.{}.{}.{} udp/{NET_SAFE_UDP_PORT}",
                            name, src_ip[0], src_ip[1], src_ip[2], src_ip[3]
                        );
                    }
                }
                true
            });
        }
        let rx_before = self.rx;
        let mut lost = 0;
        for _ in 0..FRAMES_PER_TICK {
            if ota.kexec.is_some() || ota.reboot {
                break;
            }
            let Some(n) = dev.recv(frame) else { break };
            let n = n.min(frame.len());
            self.rx += 1;
            if let Some(ref pkt) = parse_maintenance_frame(&frame[..n]) {
                if let Some(m) = auto_reply(&self.local, pkt, self.ident, out) {
                    self.ident = self.ident.wrapping_add(1);
                    if dev.send(&out[..m]) {
                        self.replies += 1;
                    }
                    continue;
                }
                if let Some(lan_ip) = self.lan_ip {
                    let lan_ep = Endpoint::new(self.local.mac, lan_ip, NET_SAFE_UDP_PORT);
                    if let Some(m) = auto_reply(&lan_ep, pkt, self.ident, out) {
                        self.ident = self.ident.wrapping_add(1);
                        if dev.send(&out[..m]) {
                            self.replies += 1;
                        }
                        continue;
                    }
                }
                if let Packet::Udp { src, dst, payload } = *pkt {
                    let for_ota = dst.port == NET_SAFE_UDP_PORT
                        && (dst.ip == self.local.ip || self.lan_ip == Some(dst.ip));
                    if for_ota {
                        let mut ident = self.ident;
                        let reply_ep = Endpoint::new(self.local.mac, dst.ip, NET_SAFE_UDP_PORT);
                        let sent = ota.on_udp(dev, &reply_ep, src, dst.port, payload, &mut ident, log);
                        self.ident = ident;
                        if sent {
                            self.replies += 1;
                        }
                        continue;
                    }
                }
            }
            if !super::super::raw_net::push_raw_rx(&frame[..n]) { lost += 1; }
        }
        if let Some(t) = raw.as_mut().and_then(|tx| tx.report(self.rx - rx_before, lost)) {
            let _ = writeln!(log,
                "[eth-io] dt_ms={} polls={} gap_us={} tx={} bytes={} full={} refused={} retry_us={} rx={} rx_lost={}",
                t.elapsed_ns / 1_000_000, t.polls, t.max_gap_ns / 1000, t.sent, t.bytes,
                t.full_batches, t.refused, t.max_retry_ns / 1000, t.received, t.rx_lost);
        }
        NextPoll::after_batch(sent, self.rx - rx_before, raw.as_deref())
    }
}

fn be_cell(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes[..4].try_into().unwrap())
}

/// Synthesized properties contain either controller triples or port-prefixed triples.
fn tunables(n: &DtbNode, key: &str, port: Option<u8>) -> Vec<Tunable32> {
    let bytes = n.prop(key).map_or(&[][..], |p| p.value);
    let prefix = if port.is_some() { 4 } else { 0 };
    bytes.chunks_exact(prefix + 12).filter_map(|r| {
        if port.is_some_and(|i| u32::from(i) != be_cell(r)) { return None; }
        let r = &r[prefix..];
        Some(Tunable32 { offset: be_cell(r), mask: be_cell(&r[4..]), value: be_cell(&r[8..]) })
    }).collect()
}

struct PortMeta {
    index: u8,
    phy_glue: Option<Regs>,
    intr2axi: Option<Regs>,
    config_tunables: Vec<Tunable32>,
    rc_tunables: Vec<Tunable32>,
    gen3_shadow: Vec<Tunable32>,
    gen4_shadow: Vec<Tunable32>,
    appclk_auto_dis: bool,
    perst_active_high: bool,
    t_refclk_to_perst_us: u32,
    perst_to_config_ms: u32,
    clkreq_wait_ms: u32,
    perst_pin: Option<u32>,
    clkreq_pin: Option<u32>,
    max_link_speed: u8,
    manual_enable: bool,
    has_bridge: bool,
    has_bt_pcie: bool,
    dart_reg: Option<(u64, u64)>,
    dart_vm_base: u64,
    dart_vm_size: u64,
    dart_tunables: Vec<Tunable32>,
    mac: Option<[u8; 6]>,
}

struct Platform {
    is_gen4: bool,
    rc: Regs,
    phy: Option<Regs>,
    phy_ip: Option<Regs>,
    cio3pll: Option<Regs>,
    clkgen: Option<Regs>,
    lane_cfg: u32,
    common_tunables: Vec<Tunable32>,
    phy_tunables: Vec<Tunable32>,
    phy_ip_pll_tunables: Vec<Tunable32>,
    phy_ip_auspma_tunables: Vec<Tunable32>,
    gpio: Option<T8101Gpio<Regs>>,
    ports: Vec<PortMeta>,
    handoff_failed: Cell<bool>,
}

impl Platform {
    fn port(&self, port: u8) -> Option<&PortMeta> {
        self.ports.iter().find(|p| p.index == port)
    }
    fn check_serror(&self, tag: &'static str) -> Result<(), &'static str> {
        if apple_hw::serror_pending() {
            apple_hw::mark_dma_owner(DMA_OWNER_SERROR);
            self.handoff_failed.set(true);
            let _ = writeln!(apple_hw::LogWriter, "[pcie] SError pending after {tag}");
            return Err("pending SError");
        }
        Ok(())
    }

    fn apply_tunables(&self, regs: Regs, table: &[Tunable32], tag: &'static str) -> Result<(), &'static str> {
        gen4::try_apply_tunables_rw(table, |off| {
            let word = regs.read(off);
            self.check_serror(tag)?;
            word
        }, |off, value| {
            let written = regs.write(off, value);
            self.check_serror(tag)?;
            written
        })
    }

    fn probe_phy_ip(&self) -> Result<Regs, &'static str> {
        let ip = self.phy_ip.ok_or("no PHY-IP window")?;
        let probe = ip.read(phy_ip::FIRST_PROBE_OFF);
        let checked = self.check_serror("PHY-IP probe");
        let serr = checked.is_err();
        let ip38 = probe?;
        let _ = writeln!(apple_hw::LogWriter, "[pcie] Gen4 PHY-IP probe IP+0x38={ip38:#x} serr={serr}");
        checked?;
        Ok(ip)
    }

    fn wake_phy(&self) -> Result<(), &'static str> {
        let phy = self.phy.ok_or("no PHY window")?;
        self.apply_tunables(self.rc, &self.common_tunables, "RC tunables")?;
        self.rc.write(0x04, self.lane_cfg)?;
        self.check_serror("RC lane-cfg")?;
        self.apply_tunables(phy, &self.phy_tunables, "PHY tunables")?;
        phy.wait(REFPLL_CTL, REFPLL_CLK_GOOD, REFPLL_CLK_GOOD, "refpll_clk_good timeout")?;

        let clocks = PHY_PCLK_EN | PHY_PCLK_RUN;
        let r4000 = phy.read(REFPLL_CTL)?;
        let r8000 = phy.read(PHY_CTL)?;
        let r8004 = phy.read(PHY_PCLK_CTL)?;
        let r8008 = phy.read(PHY_PCLK_STS)?;
        let rc50 = self.rc.read(core_rc::CTL)?;
        let rc58 = self.rc.read(core_rc::STAT)?;
        self.check_serror("PHY state")?;
        if r8000 & PHY_POST_INIT != 0 || r4000 & REFPLL_EN != 0 || r8004 & clocks != 0 || rc50 & core_rc::CTL_RUN != 0 {
            let _ = writeln!(
                apple_hw::LogWriter,
                "[pcie] Gen4 PHY still awake (r4000={r4000:#x} r8000={r8000:#x} r8004={r8004:#x} r8008={r8008:#x} rc50={rc50:#x} rc58={rc58:#x}); resetting"
            );
            self.shutdown_gen4_phy()?;
        } else {
            self.reset_gen4_lane_refclks()?;
        }
        phy.update(PHY_CTL, 0, PHY_SLEEP_SML_REQ)?;
        let sml = phy.wait(PHY_CTL, PHY_SLEEP_SML_OUT, PHY_SLEEP_SML_OUT, "sleep_b_sml_out timeout")?;
        timer::delay_us(1);
        phy.write(PHY_CTL, sml | PHY_SLEEP_BIG_REQ)?;
        let big = phy.wait(PHY_CTL, PHY_SLEEP_BIG_OUT, PHY_SLEEP_BIG_OUT, "sleep_b_big_out timeout")?;
        phy.write(PHY_CTL, big & !PHY_CLKGATE)?;
        timer::delay_us(1);
        phy.update(PHY_PCLK_CTL, 0, PHY_PCLK_EN)?;
        self.check_serror("PHY+0x8004 |= 1")?;

        let ip = self.probe_phy_ip()?;
        self.apply_tunables(ip, &self.phy_ip_pll_tunables, "PHY-IP PLL tunables")?;
        self.apply_tunables(ip, &self.phy_ip_auspma_tunables, "PHY-IP AUSPMA tunables")?;
        self.check_serror("PHY-IP tunables")?;
        ip.update(phy_ip::CLK_CTL, phy_ip::CLK_GATE_BIT16, 0)?;
        phy.update(PHY_PCLK_CTL, 0, PHY_PCLK_RUN)?;
        let pclk_sts = phy.wait(PHY_PCLK_STS, MAX_PCLK_GOOD, MAX_PCLK_GOOD, "max_pclk_good timeout")?;
        phy.update(REFPLL_CTL, 0, REFPLL_EN)?;
        phy.update(PHY_CTL, 0, PHY_POST_INIT)?;
        self.check_serror("PHY post-init")?;
        let _ = writeln!(apple_hw::LogWriter, "[pcie] Gen4 PHY awake (sml={sml:#x} big={big:#x} max_pclk_good={pclk_sts:#x})");
        Ok(())
    }

    fn reset_gen4_lane_refclks(&self) -> Result<(), &'static str> {
        use phy_glue::*;
        let mask = REFCLK_CLKGATE | REFCLK_BIT31 | REFCLK_REQ_RUN | REFCLK_REQ_EN | REFCLK_EN_A | REFCLK_EN_B;
        for port in &self.ports {
            let Some(glue) = port.phy_glue else { continue };
            let before = glue.read(REFCLK_CTL)?;
            if before & mask == REFCLK_CLKGATE { continue; }
            let faults = apple_hw::seam_faults();
            gen4::disable_gen4_refclk(&glue);
            let after = glue.read(REFCLK_CTL)?;
            let _ = writeln!(apple_hw::LogWriter, "[pcie] Gen4 port {} lane refclk reset ({before:#x}->{after:#x})", port.index);
            if after & mask != REFCLK_CLKGATE || apple_hw::seam_faults() != faults {
                return Err("lane refclk reset failed");
            }
        }
        self.check_serror("lane refclk")
    }

    /// Mirrors `AppleT8132PCIe::_disableRootComplex` so warm kexec re-enters a clean cold PHY.
    fn shutdown_gen4_phy(&self) -> Result<(), &'static str> {
        let phy = self.phy.ok_or("no PHY window")?;
        let r8000 = phy.read(PHY_CTL)?;
        let r8004 = phy.read(PHY_PCLK_CTL)?;
        let r4000 = phy.read(REFPLL_CTL)?;
        let rc50 = self.rc.read(core_rc::CTL)?;
        let phy_active = r8000 & (PHY_POST_INIT | PHY_SLEEP_SML_OUT | PHY_SLEEP_BIG_OUT) != 0
            || r8004 & (PHY_PCLK_EN | PHY_PCLK_RUN) != 0;
        let gtb_active = rc50 & core_rc::CTL_RUN != 0;
        if !phy_active && !gtb_active && r4000 & REFPLL_EN == 0 {
            return self.reset_gen4_lane_refclks();
        }
        if gtb_active {
            self.rc.update(core_rc::CTL, core_rc::CTL_RUN, 0)?;
        }
        if phy_active {
            let ip = self.phy_ip.ok_or("no PHY-IP window")?;
            timer::delay_us(10);
            phy.update(PHY_CTL, 0, PHY_POST_INIT)?;
            timer::delay_us(10);
            ip.update(phy_ip::FIRST_PROBE_OFF, 0x0c00_0000, 0)?;
            ip.update(0x8c, 0, 0x0f00_0000)?;
            timer::delay_us(5);
            phy.update(PHY_CTL, 0, PHY_CLKGATE)?;
            timer::delay_us(1);
            phy.update(PHY_CTL, PHY_SLEEP_BIG_REQ, 0)?;
            phy.wait(PHY_CTL, PHY_SLEEP_BIG_OUT, 0, "sleep_b_big_out clear timeout")?;
            timer::delay_us(1);
            phy.update(PHY_CTL, PHY_SLEEP_SML_REQ, 0)?;
            phy.wait(PHY_CTL, PHY_SLEEP_SML_OUT, 0, "sleep_b_sml_out clear timeout")?;
            timer::delay_us(1);
            phy.update(PHY_CTL, PHY_POST_INIT, 0)?;
            timer::delay_us(10);
            phy.update(PHY_PCLK_CTL, PHY_PCLK_RUN, 0)?;
            phy.update(PHY_PCLK_CTL, PHY_PCLK_EN, 0)?;
        }
        if phy.read(REFPLL_CTL)? & REFPLL_EN != 0 {
            phy.update(REFPLL_CTL, REFPLL_EN, 0)?;
        }
        self.reset_gen4_lane_refclks()?;
        self.check_serror("PHY shutdown")
    }
}

impl PciePlatform for Platform {
    fn init_gen4_phy(&mut self) -> Result<(), HalError> {
        self.wake_phy().map_err(|why| {
            let _ = self.check_serror("PHY init");
            let _ = writeln!(apple_hw::LogWriter, "[pcie] Gen4 PHY init failed: {why}");
            HalError::Io
        })
    }

    fn port_config_tunables(&self, port: u8) -> &[Tunable32] { self.port(port).map_or(&[], |p| &p.config_tunables) }
    fn rc_tunables(&self, port: u8) -> &[Tunable32] { self.port(port).map_or(&[], |p| &p.rc_tunables) }
    fn rc_gen3_shadow_tunables(&self, port: u8) -> &[Tunable32] { self.port(port).map_or(&[], |p| &p.gen3_shadow) }
    fn rc_gen4_shadow_tunables(&self, port: u8) -> &[Tunable32] { self.port(port).map_or(&[], |p| &p.gen4_shadow) }
    fn expected_link_width(&self, port: u8) -> u8 {
        if port == 1 && self.lane_cfg & (1 << 2) != 0 { 2 } else { 1 }
    }
    fn appclk_auto_dis(&self, port: u8) -> bool { self.port(port).is_some_and(|p| p.appclk_auto_dis) }
    fn discard_lane_read(&self, port: u8) {
        if let Some(glue) = self.port(port).and_then(|p| p.phy_glue) { let _ = glue.r32(phy_glue::REFCLK_CTL); }
    }
    fn enable_intr2axi(&mut self, port: u8) {
        if let Some(regs) = self.port(port).and_then(|p| p.intr2axi) { regs.w32(intr2axi::ENABLE, 1); }
    }
    fn clkreq_wait_ns(&self, port: u8) -> u64 { self.port(port).map_or(0, |p| u64::from(p.clkreq_wait_ms) * 1_000_000) }
    fn t_refclk_to_perst_ns(&self, port: u8) -> u64 { self.port(port).map_or(100_000, |p| u64::from(p.t_refclk_to_perst_us) * 1_000) }
    fn perst_to_config_ns(&self, port: u8) -> u64 { self.port(port).map_or(100_000_000, |p| u64::from(p.perst_to_config_ms) * 1_000_000) }

    fn on_linksts_busy_cleared(&mut self, port: u8, polls: u32, linksts: u32, root_id: u32, exp_cap: u8) {
        let _ = writeln!(apple_hw::LogWriter, "[pcie] port {port} LINKSTS_BUSY cleared (polls={polls} LINKSTS={linksts:#x} root={root_id:#x} exp={exp_cap:#x})");
    }

    fn on_link_timeout(&mut self, port: u8, linksts: u32, ltssmctl: u32, intstat: u32, appclk: u32, status: u32, perst_reg: u32, rp_lnksts: u16, rp_lnkctl2: u16) {
        let lane0 = self.port(port).and_then(|p| p.phy_glue).map(|g| g.r32(0));
        let perst = self.port(port).and_then(|p| p.perst_pin.and_then(|pin| self.gpio.as_ref()?.read_raw(pin).ok()));
        let clkreq = self.port(port).and_then(|p| p.clkreq_pin.and_then(|pin| self.gpio.as_ref()?.read_raw(pin).ok()));
        let cio0 = self.cio3pll.and_then(|r| r.read(0).ok());
        let clk0 = self.clkgen.and_then(|r| r.read(0).ok());
        let _ = writeln!(
            apple_hw::LogWriter,
            "[pcie] port {port} link_timeout linksts={linksts:#x} ltssm={ltssmctl:#x} int={intstat:#x} appclk={appclk:#x} sts={status:#x} rperst={perst_reg:#x} lnksts={rp_lnksts:#x} lnkctl2={rp_lnkctl2:#x} lane0={lane0:x?} perst={perst:x?} clkreq={clkreq:x?} cio0={cio0:x?} clk0={clk0:x?}"
        );
    }

    fn on_port_ready(&mut self, port: u8) {
        let Some(meta) = self.port(port) else { return };
        let perst = self.gpio.as_ref().and_then(|g| meta.perst_pin.and_then(|p| g.read_raw(p).ok()));
        let clkreq = self.gpio.as_ref().and_then(|g| meta.clkreq_pin.and_then(|p| g.read_raw(p).ok()));
        let _ = writeln!(
            apple_hw::LogWriter,
            "[pcie] port {port} READY (perst={perst:x?} clkreq={clkreq:x?} serr={})",
            apple_hw::serror_pending()
        );
    }

    fn enable_port_refclk(&mut self, port: u8) -> Result<(), HalError> {
        let glue = self.port(port).and_then(|p| p.phy_glue).ok_or(HalError::NotFound)?;
        gen4::init_gen4_refclk(&glue, &TimerClock)?;
        let _ = writeln!(apple_hw::LogWriter, "[pcie] port {port} refclk up ({:#010x})", glue.r32(0));
        self.check_serror("port refclk").map_err(|_| HalError::Io)
    }

    fn disable_port_refclk(&mut self, port: u8) {
        if let Some(glue) = self.port(port).and_then(|p| p.phy_glue) {
            gen4::disable_gen4_refclk(&glue);
        }
    }

    fn on_quiesce_failed(&mut self, port: u8) {
        self.handoff_failed.set(true);
        apple_hw::mark_dma_owner(DMA_OWNER_PCIE);
        let _ = writeln!(apple_hw::LogWriter, "[pcie] port {port} quiesce failed");
    }

    fn wait_clkreq(&mut self, port: u8) -> Result<(), HalError> {
        if !self.is_gen4 {
            return Ok(());
        }
        let (Some(gpio), Some(pin)) = (&self.gpio, self.port(port).and_then(|p| p.clkreq_pin)) else { return Err(HalError::NotFound) };
        let start = timer::monotonic_ns();
        let timeout = self.clkreq_wait_ns(port);
        while timer::monotonic_ns().wrapping_sub(start) < timeout {
            if !gpio.read_level(pin)? {
                return Ok(());
            }
            timer::delay_us(100);
        }
        let _ = writeln!(apple_hw::LogWriter, "[pcie] port {port} CLKREQ# pin {pin:#x} timeout (raw={:x?})", gpio.read_raw(pin));
        Err(HalError::Io)
    }

    fn set_perst_gpio(&mut self, port: u8, asserted: bool) -> Result<(), HalError> {
        if !self.is_gen4 {
            return Ok(());
        }
        let meta = self.port(port).ok_or(HalError::InvalidArg)?;
        let Some(pin) = meta.perst_pin else { return Ok(()) };
        self.gpio.as_ref().ok_or(HalError::InvalidArg)?.set_output(pin, asserted == meta.perst_active_high)
    }

    fn max_link_speed(&self, port: u8) -> u8 {
        self.port(port).map_or(0, |p| p.max_link_speed)
    }

    fn apply_rp_tunables(&mut self, port: u8, cfg: &impl ConfigAccess) {
        let Some(meta) = self.port(port) else { return };
        if !meta.has_bt_pcie || meta.max_link_speed == 0 {
            return;
        }
        // Clamp root-port link capabilities to ADT `maximum-link-speed` (Gen2 = 5.0 GT/s on M4
        // `pci-bridge0`) while `DBI_RO_WR_EN` is set (`docs/hw-specs/apple-m4-bcm4388-bt.md` §1.1).
        let cap = find_cap(cfg, PCI_CAP_ID_EXP);
        if cap != 0 {
            let clamped = u32::from(meta.max_link_speed.min(4));
            let lnkcap = u16::from(cap) + pcie_cap::LNKCAP;
            cfg.write32(lnkcap, (cfg.read32(lnkcap) & !pcie_cap::LNKCAP_SLS_MASK) | clamped);
            let lnkcap2 = u16::from(cap) + pcie_cap::LNKCAP2;
            let sls_mask = ((1u32 << clamped) - 1) << 1;
            cfg.write32(lnkcap2, (cfg.read32(lnkcap2) & !pcie_cap::LNKCAP2_SLS_MASK) | sls_mask);
        }
    }

    fn adt_mac_for_port(&self, port: u8) -> Option<[u8; 6]> {
        self.port(port).and_then(|p| p.mac)
    }
}

/// Moves as one unit between the boot loop and the resident Ethernet worker.
/// Only the PCIe owner may detach a failed endpoint or tear down its stream.
pub(super) struct Ethernet {
    nics: Vec<Nic>,
    frames: FrameBuffers,
    ota: NetOta,
    fault: Option<usize>,
    /// The last pass found every NIC idle.
    idle: bool,
}

impl Ethernet {
    pub(super) fn poll(&mut self, start_ns: u64, check_faults: bool, log: &mut dyn Write) -> i64 {
        let mut next = NextPoll::Idle;
        let mut linked = false;
        for (i, nic) in self.nics.iter_mut().enumerate() {
            if let Chip::Bcm(n) = &mut nic.chip {
                let prev = n.link();
                let cur = n.service_link(&TimerClock, check_faults);
                if prev != cur {
                    let _ = writeln!(log, "[eth] BCM57762 link up={} {} Mb/s fd={}", cur.up, cur.speed_mbps, cur.full_duplex);
                }
            }
            linked |= match &nic.chip {
                Chip::Bcm(n) => n.link().up,
                Chip::Rtl(_) => true,
            };
            if check_faults {
                if let Some(f) = nic.dma.dma.take_fault() {
                    let _ = writeln!(log, "[eth] {} stopped: DART fault {f:?}", nic.name());
                    self.fault = Some(i);
                    break;
                }
                // The image's TCP is paced to the link of the NIC that carries its frames.
                if nic.io.raw_tx.is_some() {
                    super::super::raw_net::set_link_mbps(u32::from(nic.dev().link().speed_mbps));
                }
            }
            next = next.min(nic.poll(&mut self.ota, &mut self.frames, log));
            if self.ota.reboot || self.ota.kexec.is_some() { break; }
        }
        self.idle = next == NextPoll::Idle;
        if !linked && next == NextPoll::Idle && !self.sampling_link() {
            // No cable, no frames: the next look is the next second's link sample.
            return (1_000_000_000 - start_ns % 1_000_000_000) as i64;
        }
        let elapsed = if next == NextPoll::Idle { timer::monotonic_ns().saturating_sub(start_ns) } else { 0 };
        let wait_ns = next.wait_ns(apple_bcm57762::RING_LEN, elapsed);
        // The shorter ring of a multi-gigabit NIC fills sooner. Its trusted interrupt ends this pace.
        let short = self.nics.iter().any(|nic| matches!(nic.chip, Chip::Rtl(_)));
        if short { wait_ns.min(NextPoll::Active.wait_ns(apple_bcm57762::RING_LEN, 0)) } else { wait_ns }
    }

    /// A link sample is on its way: it takes a few register transactions.
    fn sampling_link(&self) -> bool { self.nics.iter().any(Nic::sampling_link) }

    /// `apple-eth` sleeps after a pass that asked for the next one in `wait_ns`. Once their
    /// interrupts are trusted, idle NICs get a longer rest.
    pub(super) fn rest(&mut self, wait_ns: i64) {
        if wait_ns <= 0 { return; }
        let mut opened = false;
        for (irq, chip) in self.nics.iter_mut().filter_map(Nic::irq) { opened |= irq.open(chip); }
        if opened { return; }
        let idle = self.idle;
        let trusted = idle && self.nics.iter().all(|nic| nic.irq.as_ref().is_some_and(|irq| irq.line.is_trusted()));
        let now = timer::monotonic_ns();
        let wait_ns = if trusted { trusted_rest_ns(wait_ns, now, self.sampling_link()) } else { wait_ns };
        let lost = Cell::new(false);
        let nics = RefCell::new(&mut self.nics);
        let slept = super::super::raw_net::wait_device(wait_ns, || {
            // A burst is polled to its end with the line masked.
            if !idle { return; }
            for (irq, chip) in nics.borrow_mut().iter_mut().filter_map(Nic::irq) {
                if !irq.arm(chip) { lost.set(true); }
            }
        }, || lost.get() || nics.borrow().iter().any(|nic| nic.irq.as_ref().is_some_and(|irq| irq.overtaken(&nic.chip, &nic.dma))));
        if slept {
            for (irq, _) in self.nics.iter_mut().filter_map(Nic::irq) { irq.line.rested(); }
        }
    }

    /// Before `apple-eth` gives the NICs away: another thread polls them.
    pub(super) fn close_irqs(&mut self) {
        for (irq, chip) in self.nics.iter_mut().filter_map(Nic::irq) { irq.close(chip); }
    }

    pub(super) fn needs_service(&self) -> bool {
        self.fault.is_some() || self.ota.reboot || self.ota.kexec.is_some()
    }
}

pub struct PcieHw {
    is_gen4: bool,
    pcie: ApplePcie<Regs, TimerClock>,
    platform: Platform,
    net: Option<Box<Ethernet>>,
    parked: Vec<ParkedNic>,
    /// The AIC line of port 0's first message vector and how many lines the ports have.
    /// (0, 0): not on record, so nothing leaves polling.
    msi_lines: (u32, u32),
    xhcis: Vec<(usize, XhciHost<Regs, PDma>)>,
    bt: Option<BtSlot>,
    bt_mac: Option<[u8; 6]>,
    bt_board: Option<String>,
    bt_input: VecDeque<VirtioInputEvent>,
    links: usize,
    ports: usize,
    probed_ports: Vec<u8>,
    errors: Vec<String>,
    quiesce_ok: bool,
    dma_active: bool,
}

fn map_bar(pcie: &ApplePcie<Regs, TimerClock>, ep: usize, bar: usize) -> Result<Regs, &'static str> {
    let b = pcie.endpoints()[ep].bars[bar];
    if b.size == 0 || b.flags & PCI_BAR_UNASSIGNED != 0 {
        return Err("BAR not assigned");
    }
    Regs::map(b.cpu_phys, u32::try_from(b.size).map_err(|_| "BAR larger than 4 GiB")?)
}

/// Before and after the chip's reset, which clears what is written here.
fn configure_bcm_pci(pcie: &ApplePcie<Regs, TimerClock>, ep: usize) {
    let addr = pcie.endpoints()[ep].desc.addr;
    let cfg = pcie.config(addr);
    cfg.write16(PCI_COMMAND, cfg.read16(PCI_COMMAND) | PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER | PCI_CMD_INTX_DISABLE);
    let exp = find_cap(&cfg, PCI_CAP_ID_EXP);
    if exp != 0 {
        let devctl = u16::from(exp) + 0x08;
        // Clear Relaxed Ordering (bit 4) and No Snoop (bit 11) per BCM57762 errata.
        cfg.write16(devctl, cfg.read16(devctl) & !((1 << 4) | (1 << 11)));
    }
    // Tagged status, and the interrupt masked until `apple-eth` listens.
    cfg.write32(MISC_HOST_CTRL as u16, host_ctrl(false));
}

/// The AIC lines of every port's messages. The device tree comes from Stage-1, which an update
/// over the network does not replace, and an older one names the first port's 32 only. The
/// firmware's own tree completes them.
fn all_ports_msi_lines(named: (u32, u32), reserved: &[DtbMemRegion]) -> (u32, u32) {
    if named.0 == 0 || named.1 != 32 { return named; }
    match super::apple_gpu::find_adt(reserved).map(|adt| adt.pcie_msi_lines()) {
        Some(Ok((base, count))) if base == named.0 => (base, named.1.max(u32::from(count))),
        _ => named,
    }
}

/// Prepares a Broadcom PCIe Bluetooth function before any BAR0/BAR2 MMIO access
/// (`docs/hw-specs/apple-m4-bcm4388-bt.md` §1.3, §2.1, §2.5):
/// - On warm/pre-trained links and for a `restart` of a chip whose firmware ran, issues PCIe
///   FLR, clears `DevCtl.FLR`, and waits for `SUBSYSTEM_CTRL` bit 13 (`ssResetStatus`) to clear + 25 ms before restoring BAR0/BAR2.
/// - On cold boot (`gP13` + `PERST#`), skips FLR (macOS does not FLR cold BCM4388), still
///   waiting for `SUBSYSTEM_CTRL` bit 13 to be 0.
/// - Disables ASPM, enables `MEM|BM|INTX_DISABLE` + 4-register Gen4 MSI sink, and writes the
///   6 Broadcom backplane config windows. Returns the post-write `SUBSYSTEM_CTRL` value and
///   the AIC line the function's messages raise, if it has one.
fn configure_bcm_bt_pci(
    pcie: &mut ApplePcie<Regs, TimerClock>, ep: usize, id: &BcmBtPciId, msi_lines: (u32, u32), restart: bool, log: &mut dyn Write,
) -> (u32, Option<u32>) {
    let endpoint = pcie.endpoints()[ep];
    let addr = endpoint.desc.addr;
    let pre_trained = restart || matches!(pcie.port_state(endpoint.port_index), PortState::LinkUp { pre_trained: true, .. });
    {
        let cfg = pcie.config(addr);
        let exp = find_cap(&cfg, PCI_CAP_ID_EXP);
        if exp != 0 {
            if pre_trained {
                let devcap = cfg.read32(u16::from(exp) + 0x04);
                if devcap & (1 << 28) != 0 {
                    let devctl = u16::from(exp) + 0x08;
                    cfg.write16(devctl, cfg.read16(devctl) | (1 << 15));
                    timer::delay_us(55_000);
                    for _ in 0..50 {
                        if cfg.read16(0x02) != u16::MAX {
                            break;
                        }
                        timer::delay_us(10_000);
                    }
                    cfg.write16(devctl, cfg.read16(devctl) & !(1 << 15));
                    let _ = writeln!(log, "[bt] PCIe FLR issued on pre-trained {:?}", addr);
                }
            }
            // Wait for BT subsystem internal reset (`cfg(0x88) BIT(13)`) to release before BAR2 access.
            let mut waited_reset = false;
            for _ in 0..50 {
                if cfg.read32(PCI_CFG_SUBSYSTEM_CTRL) & SUBSYS_CTRL_RESET_BUSY == 0 {
                    break;
                }
                waited_reset = true;
                timer::delay_us(10_000);
            }
            if waited_reset || pre_trained {
                timer::delay_us(25_000);
            }
            // Ensure BAR0 / BAR2 bus addresses match enumeration (mandatory after FLR).
            for bar_idx in [0usize, 2] {
                let b = endpoint.bars[bar_idx];
                if b.size != 0 && b.flags & PCI_BAR_UNASSIGNED == 0 {
                    let reg = PCI_BAR0 + 4 * bar_idx as u16;
                    cfg.write32(reg, b.pci_bus as u32);
                    if b.flags & PCI_BAR_64BIT != 0 {
                        cfg.write32(reg + 4, (b.pci_bus >> 32) as u32);
                    }
                }
            }
            // Keep ASPM disabled during bring-up (§1.1 step 10).
            let lnkctl = u16::from(exp) + pcie_cap::LNKCTL;
            cfg.write16(lnkctl, cfg.read16(lnkctl) & !pcie_cap::LNKCTL_ASPM_MASK);
        }
        cfg.write16(PCI_COMMAND, cfg.read16(PCI_COMMAND) | PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER | PCI_CMD_INTX_DISABLE);
    }
    let line = pcie.enable_gen4_msi(ep, msi_lines.0, msi_lines.1).ok();
    if line.is_none() {
        if let Err(e) = pcie.enable_gen4_polled_msi_sink(ep) {
            let _ = writeln!(log, "[bt] MSI sink setup warning: {e:?}");
        }
    }
    let sub_after = {
        let cfg = pcie.config(addr);
        let w = id.windows;
        cfg.write32(PCI_CFG_BAR0_WINDOW1, w.bar0_window1);
        cfg.write32(PCI_CFG_BAR0_WINDOW2, w.bar0_window2);
        cfg.write32(PCI_CFG_BAR0_CORE2_WINDOW1, w.bar0_core2_window1);
        if let Some(c2w2) = w.bar0_core2_window2 {
            cfg.write32(PCI_CFG_BAR0_CORE2_WINDOW2, c2w2);
        }
        cfg.write32(PCI_CFG_BAR2_WINDOW, w.bar2_window);
        let sub_before = cfg.read32(PCI_CFG_SUBSYSTEM_CTRL);
        let mut sub = sub_before | SUBSYS_CTRL_SET_BIT16;
        if w.clear_subsys_bit19 {
            sub &= !SUBSYS_CTRL_CLEAR_BIT19;
        }
        cfg.write32(PCI_CFG_SUBSYSTEM_CTRL, sub);
        let sub_rb = cfg.read32(PCI_CFG_SUBSYSTEM_CTRL);
        let cmd_rb = cfg.read16(PCI_COMMAND);
        let b0_lo = cfg.read32(PCI_BAR0);
        let b0_hi = cfg.read32(PCI_BAR0 + 4);
        let b2_lo = cfg.read32(PCI_BAR0 + 8);
        let b2_hi = cfg.read32(PCI_BAR0 + 12);
        let w84_rb = cfg.read32(PCI_CFG_BAR2_WINDOW);
        let rp_cfg = pcie.config(PciAddr::new(0, 0, endpoint.port_index, 0));
        let rp_cmd = rp_cfg.read16(PCI_COMMAND);
        let rp_mem = rp_cfg.read32(PCI_BRIDGE_MEM_WINDOW);
        let rp_pref = rp_cfg.read32(PCI_BRIDGE_PREF_WINDOW);
        let _ = writeln!(
            log,
            "[bt] cfg pre={pre_trained} rp(cmd={rp_cmd:#x} mem={rp_mem:#010x} pref={rp_pref:#010x}) ep(cmd={cmd_rb:#x} b0={b0_hi:#x}:{b0_lo:#010x} b2={b2_hi:#x}:{b2_lo:#010x} w84={w84_rb:#010x} sub={sub_before:#010x}->{sub_rb:#010x})"
        );
        sub_rb
    };
    (sub_after, line)
}

fn init_port_dart(meta: &PortMeta, chip: u16, apply_tunables: bool, log: &mut dyn Write) -> Result<PDart, String> {
    let (base, len) = meta.dart_reg.ok_or("no DART window")?;
    let regs = Regs::map(base, len.min(0x10000) as u32)?;
    let p1 = regs.read(0).map_err(|e| format!("DART read: {e}"))?;
    if apple_hw::serror_pending() {
        apple_hw::mark_dma_owner(DMA_OWNER_SERROR);
        return Err(String::from("SError reading DART"));
    }
    if apply_tunables {
        gen4::try_apply_tunables_rw(&meta.dart_tunables, |off| regs.read(off), |off, v| regs.write(off, v))?;
        if apple_hw::serror_pending() {
            apple_hw::mark_dma_owner(DMA_OWNER_SERROR);
            return Err(String::from("SError applying DART tunables"));
        }
    }
    let dart = Dart::new(regs, AppleDma, TimerClock, dart_gen(chip)).map_err(|e| format!("DART init: {e:?}"))?;
    let _ = writeln!(log, "[pcie] port {} DART up (PARAMS1={p1:#x} sids={} va={}b tunables={})",
        meta.index, dart.num_sids(), dart.ias_bits(), if apply_tunables { meta.dart_tunables.len() } else { 0 });
    Ok(SharedDart::new(dart))
}

impl PcieHw {
    pub fn probe(dtb: &DtbView, chip: u16, ota_ctx: NetOtaContext, log: &mut dyn Write) -> Result<Self, String> {
        let n = dtb.find_by_compatible("apple,pcie").filter(|n| n.is_enabled()).ok_or("no PCIe node")?;
        let is_gen4 = n.is_compatible("apple,pcie-gen4");
        if chip == 0x8132 && !is_gen4 {
            return Err(String::from("t8132 PCIe requires Gen4 apcie FDT layout (pass override DTB)"));
        }
        if is_gen4 {
            if let Some(chain) = n.prop("apple,pmgr-ps-chain").filter(|p| !p.value.is_empty()) {
                for chunk in chain.value.chunks_exact(8) {
                    let pa = u64::from_be_bytes(chunk.try_into().unwrap());
                    pmgr_power_on(pa).map_err(|e| format!("power {pa:#x}: {e}"))?;
                }
            }
        } else if let Some(ps) = n.prop("apple,pmgr-ps-reg").and_then(|p| p.as_u64()) {
            pmgr_power_on(ps).map_err(|e| format!("power: {e}"))?;
        }
        let (ecam_base, ecam_len) = n.reg_by_name("ecam").ok_or("no ECAM")?;
        let (rc_base, rc_len) = n.reg_by_name("rc").ok_or("no root-complex registers")?;
        let window = |len: u64| u32::try_from(len).map_err(|_| String::from("register window too large"));
        let ecam = Regs::map(ecam_base, window(ecam_len)?)?;
        let rc = Regs::map(rc_base, window(rc_len)?)?;
        let map_named = |name: &str, max_len: u64| {
            n.reg_by_name(name).map(|(b, l)| Regs::map(b, l.min(max_len) as u32)).transpose()
        };
        let phy = map_named("phy", 0x40000)?;
        let phy_ip = map_named("phy-ip", 0x20000)?;
        let axi2af = map_named("axi2af", 0x4000)?;
        let cio3pll = map_named("cio3pll", 0x4000)?;
        let clkgen = map_named("clkgen", 0x4000)?;
        if is_gen4 {
            if let Some(axi) = axi2af {
                if let Ok(before) = axi.read(0x108) {
                    if before & 1 == 0 {
                        let _ = axi.write(0x108, before | 1);
                    }
                    let after = axi.read(0x108).unwrap_or(0);
                    let _ = writeln!(log, "[pcie] axi2af AXI_IDLE_CTRL {before:#x}->{after:#x}");
                }
            }
        }
        let gpio = n.reg_by_name("gpio0").map(|(b, l)| {
            let len = l.min(0x10000) as u32;
            Regs::map(b, len).map(|r| T8101Gpio::new(r, len / 4))
        }).transpose()?;

        let is_j773g = dtb.find_by_compatible("apple,j773g").is_some();
        let bt_mac = n.prop("apple,bt-mac").and_then(|p| (p.value.len() == 6).then(|| p.value.try_into().unwrap()));
        let bt_board = n
            .prop("apple,bt-board")
            .and_then(|p| p.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| is_j773g.then(|| String::from("sakhalin")));

        let mut metas = Vec::new();
        for i in 0..MAX_PORTS {
            if n.reg_by_name(&format!("port{i}")).is_none() { continue; }

            metas.push(PortMeta {
                index: i, phy_glue: None, intr2axi: None, perst_pin: None, clkreq_pin: None, max_link_speed: 0,
                manual_enable: false, has_bridge: false, has_bt_pcie: false, dart_reg: n.reg_by_name(&format!("dart{i}")),
                dart_vm_base: 0, dart_vm_size: 0, mac: None,
                appclk_auto_dis: false, perst_active_high: false, clkreq_wait_ms: 0,
                t_refclk_to_perst_us: 100, perst_to_config_ms: 100,
                dart_tunables: tunables(&n, "apple,dart-tunables", Some(i)),
                config_tunables: tunables(&n, "apple,apcie-config-tunables", Some(i)),
                rc_tunables: tunables(&n, "apple,pcie-rc-tunables", Some(i)),
                gen3_shadow: tunables(&n, "apple,pcie-rc-gen3-shadow-tunables", Some(i)),
                gen4_shadow: tunables(&n, "apple,pcie-rc-gen4-shadow-tunables", Some(i)),
            });
        }
        if let Some(p) = n.prop("apple,port-macs") {
            for r in p.value.chunks_exact(8) {
                if let Some(m) = metas.iter_mut().find(|m| m.index == r[0]) {
                    m.mac = Some([r[2], r[3], r[4], r[5], r[6], r[7]]);
                }
            }
        }
        if let Some(p) = n.prop("apple,dart-vm-base") {
            for r in p.value.chunks_exact(16) {
                let port = u32::from_be_bytes(r[0..4].try_into().unwrap()) as u8;
                if let Some(m) = metas.iter_mut().find(|m| m.index == port) {
                    m.dart_vm_base = u64::from_be_bytes(r[8..16].try_into().unwrap());
                }
            }
        }
        if let Some(p) = n.prop("apple,dart-vm-size") {
            for r in p.value.chunks_exact(16) {
                let port = u32::from_be_bytes(r[0..4].try_into().unwrap()) as u8;
                if let Some(m) = metas.iter_mut().find(|m| m.index == port) {
                    m.dart_vm_size = u64::from_be_bytes(r[8..16].try_into().unwrap());
                }
            }
        }
        if let Some(p) = n.prop("apple,port-perst-gpio") {
            for r in p.value.chunks_exact(16) {
                let port = u32::from_be_bytes(r[0..4].try_into().unwrap()) as u8;
                let perst = u32::from_be_bytes(r[4..8].try_into().unwrap());
                let clkreq = u32::from_be_bytes(r[8..12].try_into().unwrap());
                let flags = u32::from_be_bytes(r[12..16].try_into().unwrap());
                if let Some(m) = metas.iter_mut().find(|m| m.index == port) {
                    m.perst_pin = (perst != u32::MAX).then_some(perst);
                    m.clkreq_pin = (clkreq != u32::MAX).then_some(clkreq);
                    m.manual_enable = flags & 1 != 0;
                    m.max_link_speed = ((flags >> 4) & 0xff) as u8;
                    m.has_bridge = flags & (1 << 12) != 0;
                    m.appclk_auto_dis = flags & (1 << 16) != 0;
                    m.perst_active_high = flags & (1 << 17) != 0;
                    m.has_bt_pcie = flags & (1 << 18) != 0;
                }
            }
        }
        if let Some(p) = n.prop("apple,port-timing") {
            for r in p.value.chunks_exact(12) {
                if let Some(m) = metas.iter_mut().find(|m| u32::from(m.index) == be_cell(r)) {
                    m.t_refclk_to_perst_us = be_cell(&r[4..]);
                    m.perst_to_config_ms = be_cell(&r[8..]);
                }
            }
        }
        if let Some(p) = n.prop("apple,clkreq-wait-time") {
            for r in p.value.chunks_exact(8) {
                if let Some(m) = metas.iter_mut().find(|m| u32::from(m.index) == be_cell(r)) {
                    m.clkreq_wait_ms = be_cell(&r[4..]);
                }
            }
        }
        if is_gen4 {
            // Stage-1 v16 compatibility for M4 Mac mini (`apple,j773g`): port 0 is the BCM4388 bridge.
            if is_j773g && !metas.iter().any(|m| m.has_bt_pcie) {
                if let Some(m) = metas.iter_mut().find(|m| m.index == 0 && m.has_bridge && m.manual_enable) {
                    m.has_bt_pcie = true;
                }
            }
            metas.retain(|m| m.has_bridge && (!m.manual_enable || m.has_bt_pcie));
            if let Some(ref g) = gpio {
                for m in &metas {
                    if m.has_bt_pcie {
                        if let Some(pin) = m.clkreq_pin {
                            let _ = g.set_peripheral_func(pin, 2);
                        }
                    }
                }
            }
        }
        let mut ports = Vec::new();
        let mut probed_ports = Vec::new();
        for m in &mut metas {
            m.phy_glue = map_named(&format!("port{}-phy", m.index), 0x4000)?;
            m.intr2axi = map_named(&format!("port{}-intr2axi", m.index), 0x4000)?;
            let Some((base, len)) = n.reg_by_name(&format!("port{}", m.index)) else { continue };
            ports.push((m.index, Regs::map(base, window(len)?)?));
            probed_ports.push(m.index);
        }
        let mut ranges = [None; MAX_RANGES];
        let count = n.prop("ranges").map_or(0, |p| PcieRange::parse_fdt_ranges(p.value, &mut ranges));
        let ranges: Vec<PcieRange> = ranges[..count.min(MAX_RANGES)].iter().flatten().copied().collect();
        let cfg = PcieConfig {
            bus_end: ((ecam_len >> 20).clamp(1, 256) - 1) as u8,
            ecam_len,
            msi_count: 0,
            gen: if is_gen4 { RcGen::Gen4 } else { RcGen::Gen3 },
            ..PcieConfig::default()
        };
        let mut platform = Platform {
            is_gen4, rc, phy, phy_ip, cio3pll, clkgen, gpio, ports: metas, handoff_failed: Cell::new(false),
            lane_cfg: n.prop("apple,lane-cfg").and_then(|p| p.as_u32()).unwrap_or(0),
            common_tunables: tunables(&n, "apple,apcie-common-tunables", None),
            phy_tunables: tunables(&n, "apple,apcie-phy-tunables", None),
            phy_ip_pll_tunables: tunables(&n, "apple,apcie-phy-ip-pll-tunables", None),
            phy_ip_auspma_tunables: tunables(&n, "apple,apcie-phy-ip-auspma-tunables", None),
        };
        // `<die base count>`; the vectors arrive on die 0's controller.
        let msi_lines = n.prop("apple,msi-range").map(|p| p.value).filter(|v| is_gen4 && v.len() == 12 && be_cell(v) == 0)
            .map_or((0, 0), |v| (be_cell(&v[4..]), be_cell(&v[8..])));
        let msi_lines = if !super::apple_aic::media::allowed(dtb.chosen_bootargs()) {
            let _ = writeln!(log, "[pcie] device interrupts left off");
            (0, 0)
        } else {
            all_ports_msi_lines(msi_lines, ota_ctx.reserved.as_slice())
        };
        let _ = writeln!(log, "[pcie] message lines {:#x}+{}", msi_lines.0, msi_lines.1);
        let port_count = ports.len();
        let pcie = ApplePcie::probe(cfg, ecam, rc, ports, &ranges, &mut platform, TimerClock)
            .map_err(|e| format!("root complex: {e:?}"))?;
        let mut hw = Self {
            is_gen4, pcie, platform, xhcis: Vec::new(), bt: None, bt_mac, bt_board,
            bt_input: VecDeque::new(),
            net: Some(Box::new(Ethernet { nics: Vec::new(), frames: [[0; 1536]; 2], ota: NetOta::new(ota_ctx), fault: None, idle: false })),
            parked: Vec::new(), msi_lines,
            links: 0, ports: port_count, probed_ports, errors: Vec::new(), quiesce_ok: true, dma_active: false,
        };
        for &i in &hw.probed_ports {
            if let PortState::LinkUp { secondary_bus, pre_trained, .. } = hw.pcie.port_state(i) {
                hw.links += 1;
                let rp = makepad_os_core::pci::PciAddr::new(0, 0, i, 0);
                let rp_cfg = hw.pcie.config(rp);
                let exp = find_cap(&rp_cfg, PCI_CAP_ID_EXP);
                if exp != 0 && hw.platform.port(i).is_some_and(|m| m.has_bt_pcie) {
                    let lnkctl = u16::from(exp) + pcie_cap::LNKCTL;
                    rp_cfg.write16(lnkctl, rp_cfg.read16(lnkctl) & !pcie_cap::LNKCTL_ASPM_MASK);
                }
                let lnksta = if exp != 0 { rp_cfg.read16(u16::from(exp) + 0x12) } else { 0 };
                let _ = writeln!(log, "[pcie] port {i} link up (Gen{} x{}), bus {secondary_bus}{}",
                    lnksta & 0xf, (lnksta >> 4) & 0x3f, if pre_trained { " (firmware trained)" } else { "" });
            } else {
                let _ = writeln!(log, "[pcie] port {i} state {:?}", hw.pcie.port_state(i));
            }
        }
        if apple_hw::serror_pending() {
            apple_hw::mark_dma_owner(DMA_OWNER_SERROR);
            hw.quiesce_ports();
            return Err(String::from("SError during PCIe link training"));
        }
        let mut darts: Vec<(u8, PDart, u16)> = Vec::new();
        for ep in 0..hw.pcie.endpoints().len() {
            let e = hw.pcie.endpoints()[ep];
            let (vendor, device) = (e.desc.vendor_id, e.desc.device_id);
            let _ = writeln!(log, "[pcie] {:?} {vendor:04x}:{device:04x} class {:02x}{:02x}{:02x} bar0={:#x}+{:#x} bar2={:#x}+{:#x}",
                e.desc.addr, e.desc.class, e.desc.subclass, e.desc.prog_if,
                e.bars[0].cpu_phys, e.bars[0].size, e.bars[2].cpu_phys, e.bars[2].size);
            let bcm_bt = match_bcm_bt_pci(vendor, device);
            let kind = match (vendor, device, e.desc.class, e.desc.subclass, e.desc.prog_if) {
                (PCI_VENDOR_BROADCOM, PCI_DEV_BCM57762, ..) => 0,
                (PCI_VENDOR_REALTEK, PCI_DEV_RTL8127 | PCI_DEV_RTL8126, ..) => 1,
                (_, _, 0x0c, 0x03, 0x30) => 2,
                _ if bcm_bt.is_some() => 3,
                _ => continue,
            };
            if kind == 3 && hw.bt.is_some() {
                continue;
            }
            if !darts.iter().any(|d| d.0 == e.port_index) {
                let Some(meta) = hw.platform.port(e.port_index) else {
                    hw.errors.push(format!("{vendor:04x}:{device:04x} has no port meta"));
                    continue;
                };
                match init_port_dart(meta, chip, is_gen4, log) {
                    Ok(d) => darts.push((e.port_index, d, 1)),
                    Err(err) => {
                        let _ = writeln!(log, "[pcie] port {} DART: {err}", e.port_index);
                        hw.errors.push(err);
                        continue;
                    }
                }
            }
            let vm_window = is_gen4.then(|| {
                hw.platform.port(e.port_index)
                    .filter(|m| m.dart_vm_base != 0 && m.dart_vm_size != 0)
                    .map(|m| (m.dart_vm_base, m.dart_vm_size))
            }).flatten();
            let slot = darts.iter_mut().find(|d| d.0 == e.port_index).unwrap();
            let sid = slot.2;
            slot.2 += 1;
            let dma = match hw.pcie.attach_dma_with_window(ep, slot.1.clone(), AppleDma, sid, vm_window) {
                Ok(d) => d,
                Err(err) => {
                    hw.errors.push(format!("{vendor:04x}:{device:04x} DMA: {err:?}"));
                    continue;
                }
            };
            apple_hw::mark_dma_owner(DMA_OWNER_PCIE);
            hw.dma_active = true;
            let start_res = if let Some(id) = bcm_bt {
                hw.prepare_bt(ep, id, dma, vm_window, None, log)
            } else {
                hw.start(ep, kind, dma, log)
            };
            if let Err(err) = start_res {
                let _ = writeln!(log, "[pcie] {vendor:04x}:{device:04x}: {err}");
                hw.errors.push(err);
                hw.pcie.detach_endpoint(ep);
                let _ = slot.1.disable_stream(sid);
            }
        }
        if hw.dma_active && !hw.has_net() && hw.xhcis.is_empty() && hw.bt.is_none() {
            hw.quiesce_ports();
        }
        Ok(hw)
    }

    /// Maps BAR0/BAR2, performs FLR + Broadcom backplane config writes + MSI sink setup, and
    /// reads early OTP/bootstage telemetry. Firmware upload waits until `MKPSTORE` mounts.
    fn prepare_bt(
        &mut self,
        ep: usize,
        id: &'static BcmBtPciId,
        dma: PDma,
        dma_window: Option<(u64, u64)>,
        recovery: Option<NicRecovery>,
        log: &mut dyn Write,
    ) -> Result<(), String> {
        let (sub_ctrl, line) = configure_bcm_bt_pci(&mut self.pcie, ep, id, self.msi_lines, recovery.is_some(), log);
        let r0 = map_bar(&self.pcie, ep, 0)?;
        let r2 = map_bar(&self.pcie, ep, 2)?;
        if r0.len() < id.regs.bar0_len() || r2.len() < id.regs.bar2_len() {
            return Err(format!(
                "{} BARs too small (bar0={:#x} need {:#x}, bar2={:#x} need {:#x})",
                id.name, r0.len(), id.regs.bar0_len(), r2.len(), id.regs.bar2_len()
            ));
        }
        let bar0 = MmioBar::new(r0, r0.len());
        let bar2 = MmioBar::new(r2, r2.len());
        if sub_ctrl & SUBSYS_CTRL_WRAP_IRQ != 0 && r0.len() > BAR0_WRAP_IRQ_MASK {
            let _ = bar0.w32(BAR0_WRAP_IRQ_MASK, 0);
        }
        let mut otp_raw = [0u8; BAR0_OTP_LEN];
        for (i, b) in otp_raw.iter_mut().enumerate() {
            *b = bar0.r8(id.regs.bar0_otp + i as u32).unwrap_or(0);
        }
        let otp = parse_otp(&otp_raw);
        let bs = bar2.r32(id.regs.bar2_bootstage).unwrap_or(u32::MAX);
        let rti = bar2.r32(id.regs.bar2_rti_status).unwrap_or(u32::MAX);
        let serr = apple_hw::serror_pending();
        let _ = writeln!(
            log,
            "[bt] {} ready (msi={line:#x?} sid={} board={:?} otp(step={:?} vendor={:?} mod={:?}) bootstage={bs:#x} rti={rti:#x} serr={serr})",
            id.name, dma.sid(), self.bt_board, otp.stepping, otp.vendor, otp.module
        );
        self.bt = Some(BtSlot::Pending(Box::new(PendingBt { ep, id, bar0, bar2, dma, dma_window, line, recovery })));
        Ok(())
    }

    /// Reads Bluetooth factory MAC (`/arm-io/bluetooth/local-mac-address` or
    /// `/chosen/mac-address-bluetooth0`, MSB-first) and module board name (`/arm-io/wlan/module-instance`)
    /// directly from iBoot's reserved-memory Apple Device Tree.
    fn read_bt_adt_meta(reserved: &[DtbMemRegion]) -> (Option<[u8; 6]>, Option<String>) {
        let Some(adt) = super::apple_gpu::find_adt(reserved) else { return (None, None) };
        let valid_mac = |raw: &[u8]| -> Option<[u8; 6]> {
            let a: [u8; 6] = raw.try_into().ok()?;
            (a != [0; 6] && a != [0xFF; 6]).then_some(a)
        };
        let mac = adt
            .find_path("/arm-io/bluetooth")
            .and_then(|n| {
                n.prop("local-mac-address")
                    .or_else(|| n.prop("bluetooth-mac-address"))
                    .and_then(valid_mac)
            })
            .or_else(|| {
                adt.find_path("/chosen")
                    .and_then(|n| n.prop("mac-address-bluetooth0"))
                    .and_then(valid_mac)
            });
        let board = adt.find_path("/arm-io/wlan").and_then(|n| {
            let bytes = n.prop("module-instance")?;
            let s = core::str::from_utf8(bytes.split(|&b| b == 0).next()?).ok()?;
            (!s.is_empty()).then(|| String::from(s))
        });
        (mac, board)
    }

    /// Boots the pending PCIe Bluetooth function from the mounted `MKPSTORE` (`/firmware/brcm/...`,
    /// `/etc/bt/paired.bin` with fallback to `/secrets/bt/paired.bin`), preserving existing
    /// dual-boot link keys / LTKs.
    pub fn start_bluetooth_from_store(&mut self, reserved: &[DtbMemRegion], log: &mut dyn Write) {
        let pend = match self.bt.take() {
            Some(BtSlot::Pending(pend)) => *pend,
            other => {
                self.bt = other;
                return;
            }
        };
        let ep = pend.ep;
        let sid = pend.dma.sid();
        let dart = pend.dma.dart().clone();
        let (adt_mac, adt_board) = Self::read_bt_adt_meta(reserved);
        if self.bt_board.is_none() { self.bt_board = adt_board; }
        let read_store_mac = |key: &[u8]| {
            boot_store::with_store(|s| {
                let mut buf = [0u8; 6];
                let n = s.get_kv(key, &mut buf)?;
                if n == 6 { Ok(buf) } else { Err(HalError::InvalidArg) }
            })
            .ok()
        };
        let (raw_mac, mac_src) = if let Some(m) = self.bt_mac {
            (Some(m), "fdt")
        } else if let Some(m) = adt_mac {
            (Some(m), "adt")
        } else if let Some(m) = read_store_mac(BT_BD_ADDR_PATH) {
            (Some(m), "store")
        } else if let Some(m) = read_store_mac(LEGACY_BT_BD_ADDR_PATH) {
            (Some(m), "store-legacy")
        } else {
            (None, "none")
        };
        let bd_addr = raw_mac.map(|mut a| {
            a.reverse();
            a
        });
        // A restart has no device tree to ask.
        if mac_src == "adt" { self.bt_mac = raw_mac; }
        let board = self.bt_board.as_deref();
        let cfg = BcmBootConfig {
            board_type: board,
            bd_addr,
            dma_window: pend.dma_window,
        };
        let mut diag = BcmBootDiag::default();
        let transport = match BcmPcieTransport::boot_with_diag(pend.id, pend.bar0, pend.bar2, pend.dma, TimerClock, &KernelFwStore, cfg, &mut diag) {
            Ok(t) => t,
            Err(e) => {
                let dart_fault = dart.take_fault();
                let ep_info = self.pcie.endpoints()[ep];
                let ep_cfg = self.pcie.config(ep_info.desc.addr);
                let ep_cmd = ep_cfg.read16(PCI_COMMAND);
                let ep_sub = ep_cfg.read32(PCI_CFG_SUBSYSTEM_CTRL);
                let _ = writeln!(
                    log,
                    "[bt] {} boot failed: {e:?} stage={:?} bs={:#x} rti={:#x} fw={} ({} B) fw_iova={:#x} bwin={:#x}+{:#x} rwin={:#x}+{:#x} ctx={:#x} comp_h={:?} xfer_t={:?} ptb={} dart_fault={dart_fault:?} ep_cmd={ep_cmd:#x} sub={ep_sub:#010x} serr={}",
                    pend.id.name,
                    diag.stage,
                    diag.last_bootstage,
                    diag.last_rti_status,
                    diag.fw_path,
                    diag.fw_len,
                    diag.fw_iova,
                    diag.boot_win_base,
                    diag.boot_win_size,
                    diag.rti_win_base,
                    diag.rti_win_size,
                    diag.ctx_iova,
                    diag.comp_heads,
                    diag.xfer_tails,
                    diag.ptb_chunks_sent,
                    apple_hw::serror_pending()
                );
                self.errors.push(format!("{} boot: {e:?} ({:?})", pend.id.name, diag.stage));
                self.bt_start_failed(ep, pend.id, dart, sid, pend.dma_window, pend.recovery);
                return;
            }
        };
        let bd_addr_ok = bd_addr.is_some() && transport.confirmed_bd_addr() == bd_addr;
        let _ = writeln!(
            log,
            "[bt] {} booted fw={} ptb={} ({} chunks) otp(step={:?} vendor={:?}) bd_addr(src={mac_src} ok={bd_addr_ok})",
            transport.id().name,
            transport.fw_path(),
            transport.ptb_path(),
            transport.stats.ptb_chunks_sent,
            transport.otp().stepping,
            transport.otp().vendor
        );
        let mut controller = match BtController::init_boxed(transport) {
            Ok(c) => c,
            Err(e) => {
                let _ = writeln!(log, "[bt] HCI init failed: {e:?}");
                self.errors.push(format!("BT HCI init: {e:?}"));
                self.bt_start_failed(ep, pend.id, dart, sid, pend.dma_window, pend.recovery);
                return;
            }
        };
        controller.set_preserve_bonds(true);
        KernelPairingStore::restore_installer_bonds(controller.bd_addr(), log);
        let load_res = controller.load_paired(Box::new(KernelPairingStore));
        // Consume an operator's selection before starting SSP/SMP. A restart cannot
        // accidentally pair the same address again after a successful enrollment.
        let request = boot_store::with_store(|s| {
            const PATH: &[u8] = b"/etc/bt/pair-once";
            let mut buf = [0; 32];
            let n = s.get_kv(PATH, &mut buf)?;
            let request = HidPairRequest::parse(&buf[..n]).ok_or(HalError::InvalidArg)?;
            if load_res.is_err() { return Err(HalError::Corrupt); }
            s.delete_kv(PATH)?;
            Ok(request)
        });
        let mut pairing = false;
        match request {
            Ok(request) if !controller.paired().iter().any(|d| d.addr == request.address()) => {
                controller.set_pairing_mode(PairingMode::DisplayPasskey);
                let result = match request {
                    HidPairRequest::Classic(addr) => controller.pair_hid(addr),
                    HidPairRequest::Le { addr, random } => controller.pair_le(addr, u8::from(random)),
                };
                pairing = result.is_ok();
                let _ = writeln!(log, "[bt] selected HID pairing: {result:?}");
            }
            Ok(_) => { let _ = writeln!(log, "[bt] selected HID already bonded; reconnecting"); }
            Err(HalError::NotFound) => {}
            Err(e) => { let _ = writeln!(log, "[bt] cannot use pairing request: {e:?}"); }
        }
        controller.user_wake();
        let paired_count = controller.paired().len();
        let classic = controller.paired().iter().filter(|p| !p.is_ble()).count();
        let ble = paired_count.saturating_sub(classic);
        let hci_bd_match = bd_addr.is_some_and(|want| controller.bd_addr() == want);
        let air_check_until_ns = if !pairing && paired_count == 0 && controller.le_enabled() && controller.start_le_scan().is_ok() {
            Some(timer::monotonic_ns().saturating_add(3_000_000_000))
        } else {
            None
        };
        let _ = writeln!(
            log,
            "[bt] controller online (dual-boot preserve_bonds=true, bd_match={hci_bd_match}, le={}, load={load_res:?}, paired={paired_count}: {classic} classic, {ble} BLE)",
            controller.le_enabled()
        );
        let now = timer::monotonic_ns();
        let mut recovery = pend.recovery.unwrap_or(NicRecovery::new(now));
        recovery.restarted(true, true, now);
        self.bt = Some(BtSlot::Live(Box::new(LiveBt {
            ep,
            dma_window: pend.dma_window,
            recovery,
            controller,
            irq: DeviceIrq::new("Bluetooth", Some(Engine::Bluetooth), pend.line.into_iter().collect()),
            input_events: 0,
            air_check_until_ns,
            air_check_seen: 0,
        })));
    }

    /// Takes down what a failed start left. A restart is tried again, for as long as nothing of
    /// the controller can still reach memory.
    fn bt_start_failed(
        &mut self, ep: usize, id: &'static BcmBtPciId, mut dart: PDart, sid: u16, dma_window: Option<(u64, u64)>, recovery: Option<NicRecovery>,
    ) {
        self.pcie.detach_endpoint(ep);
        let quiet = dart.disable_stream(sid).is_ok() && !apple_hw::serror_pending();
        let Some(mut recovery) = recovery else { return };
        self.quiesce_ok &= quiet;
        recovery.restarted(false, quiet, timer::monotonic_ns());
        self.bt = quiet.then(|| BtSlot::Parked(Box::new(ParkedBt { ep, id, dart, sid, dma_window, recovery })));
    }

    /// Stops a controller that broke. It comes back in [`Self::recover_bt`] if the stop is
    /// confirmed.
    fn park_bt(&mut self, log: &mut dyn Write) {
        let Some(BtSlot::Live(live)) = &mut self.bt else { return };
        let mut released = VecDeque::new();
        live.controller.release_input(&mut |ev| released.push_back(ev));
        let transport = live.controller.transport();
        let (id, dart, sid) = (transport.id(), transport.dma().dart().clone(), transport.dma().sid());
        let (ep, dma_window, mut recovery) = (live.ep, live.dma_window, live.recovery);
        let others_ok = core::mem::replace(&mut self.quiesce_ok, true);
        self.quiesce_bt();
        self.bt_input = released;
        let quiet = self.quiesce_ok;
        self.quiesce_ok &= others_ok;
        recovery.faulted(quiet, timer::monotonic_ns());
        if quiet {
            self.bt = Some(BtSlot::Parked(Box::new(ParkedBt { ep, id, dart, sid, dma_window, recovery })));
        } else {
            let _ = writeln!(log, "[bt] did not stop cleanly: off until a restart");
        }
    }

    /// Starts a parked controller that is due, from the firmware and pairings in the store.
    fn recover_bt(&mut self, log: &mut dyn Write) {
        let now = timer::monotonic_ns();
        match &self.bt {
            Some(BtSlot::Parked(p)) if p.recovery.due(now) => {}
            Some(BtSlot::Parked(p)) => {
                if let NicHealth::Restart { at_ns } = p.recovery.health() { apple_jit::note_deadline(at_ns); }
                return;
            }
            _ => return,
        }
        let Some(BtSlot::Parked(parked)) = self.bt.take() else { return };
        let ParkedBt { ep, id, dart, sid, dma_window, recovery } = *parked;
        // What the stream still reported from before the stop is no fault of the new start.
        let _ = dart.take_fault();
        let prepared = self.pcie.attach_dma_with_window(ep, dart.clone(), AppleDma, sid, dma_window)
            .map_err(|e| format!("DMA: {e:?}"))
            .and_then(|dma| self.prepare_bt(ep, id, dma, dma_window, Some(recovery), log));
        match prepared {
            Ok(()) => self.start_bluetooth_from_store(&[], log),
            Err(why) => {
                let _ = writeln!(log, "[bt] restart failed: {why}");
                self.bt_start_failed(ep, id, dart, sid, dma_window, Some(recovery));
            }
        }
    }

    /// Resets the NIC of `kind` behind `ep` and starts it on rings from `dma`. Its interrupt
    /// stays masked until `apple-eth` opens it.
    fn start_chip(&mut self, ep: usize, kind: u8, dma: &mut RingDma, log: &mut dyn Write) -> Result<(Chip, Option<NicIrq>), String> {
        let adt_mac = self.pcie.endpoints()[ep].adt_mac;
        if kind != 0 {
            let regs = map_bar(&self.pcie, ep, 2)?;
            let nic = r8125::Nic::start_with_mac(regs, dma, &TimerClock, adt_mac).map_err(|e| format!("RTL8127: {e:?}"))?;
            let irq = self.pcie.enable_gen4_msi(ep, self.msi_lines.0, self.msi_lines.1).ok().map(|id| NicIrq::new(id, regs, None));
            // The start opened the chip's mask. Nobody listens before `apple-eth` arms the line.
            if let Some(irq) = &irq { let _ = irq.mask_rtl(0); }
            let _ = writeln!(log, "[eth] RTL8127 started (msi={:#x?})", irq.as_ref().map(|irq| irq.id));
            return Ok((Chip::Rtl(nic), irq));
        }
        configure_bcm_pci(&self.pcie, ep);
        let bar0 = map_bar(&self.pcie, ep, 0)?;
        let vid = bar0.read(0).unwrap_or(u32::MAX);
        let rev1 = bar0.read(0x68).map(|v| v >> 16).unwrap_or(u32::MAX);
        let rev2 = bar0.read(0xfc).unwrap_or(u32::MAX);
        let _ = writeln!(log, "[eth] BCM57762 BAR0 id={vid:#010x} rev68={rev1:#06x} revfc={rev2:#010x}");
        let mut bcm = Bcm57762::start(bar0, dma, &TimerClock, adt_mac).map_err(|e| format!("BCM57762: {e:?}"))?;
        configure_bcm_pci(&self.pcie, ep);
        let link = bcm.poll_link(&TimerClock);
        // The reset is over, so the function keeps its message address.
        let line = self.pcie.enable_gen4_msi(ep, self.msi_lines.0, self.msi_lines.1).ok();
        let desc = &self.pcie.endpoints()[ep].desc;
        let config = self.pcie.config(desc.addr);
        if line.is_some() {
            bcm.enable_messages();
            let msi = u16::from(desc.msi_cap);
            let cap: [u32; 4] = core::array::from_fn(|i| config.read32(msi + 4 * i as u16));
            let [host, mode] = [MISC_HOST_CTRL, MSGINT_MODE].map(|reg| bar0.read(reg).unwrap_or(u32::MAX));
            let port = self.pcie.gen4_msi_state(ep).unwrap_or_default();
            let _ = writeln!(log, "[eth] BCM57762 msi host={host:#x} mode={mode:#x} cap@{msi:#x}={cap:x?} port intstat/cfg/addr/map={port:x?}");
        }
        let config = config.window().map(|(ecam, off)| ecam.sub(off, 0x1000));
        let _ = writeln!(log, "[eth] BCM57762 started (link up={} {} Mb/s fd={} msi={line:#x?})", link.up, link.speed_mbps, link.full_duplex);
        Ok((Chip::Bcm(bcm), line.map(|id| NicIrq::new(id, bar0, config))))
    }

    fn start(&mut self, ep: usize, kind: u8, dma: PDma, log: &mut dyn Write) -> Result<(), String> {
        if kind == 2 {
            let line = self.pcie.enable_gen4_msi(ep, self.msi_lines.0, self.msi_lines.1).ok();
            let irq = DeviceIrq::new("PCIe xHCI", Engine::pcie_usb(self.xhcis.len()), line.into_iter().collect());
            let host = XhciHost::start(map_bar(&self.pcie, ep, 0)?, dma, 16 + ep as u8, irq).map_err(|e| format!("xHCI: {e:?}"))?;
            let _ = writeln!(log, "[pcie] xHCI up (msi={line:#x?})");
            self.xhcis.push((ep, host));
            return Ok(());
        }
        let mut dma = RingDma { dma, rings: Vec::new() };
        let (chip, irq) = self.start_chip(ep, kind, &mut dma, log)?;
        let mut nic = Nic { ep, kind, chip, irq, dma, recovery: NicRecovery::new(timer::monotonic_ns()), io: NicIo {
            local: Endpoint::new([0; 6], [0; 4], NET_SAFE_UDP_PORT), lan_ip: None, ident: 1, rx: 0, replies: 0, raw_tx: None,
        } };
        let mac = nic.dev().mac();
        nic.io.local = Endpoint::new(mac, [169, 254, 1 + mac[4] % 254, mac[5]], NET_SAFE_UDP_PORT);
        let ip = nic.io.local.ip;
        let _ = writeln!(
            log,
            "[eth] {} {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} ip {}.{}.{}.{} udp/{NET_SAFE_UDP_PORT}",
            nic.name(), mac[0], mac[1], mac[2], mac[3], mac[4], mac[5], ip[0], ip[1], ip[2], ip[3]
        );
        let net = self.net.as_mut().expect("boot owns Ethernet");
        if net.nics.is_empty() {
            super::super::raw_net::init_raw_bridge(mac);
            nic.io.raw_tx = Some(Box::new(apple_net_tx::RawTx::new(timer::monotonic_ns())));
        }
        net.nics.push(nic);
        Ok(())
    }

    /// Takes a faulted NIC down. It comes back in [`Self::restart_nic`] if every step of that
    /// is confirmed.
    fn park_nic(&mut self, mut nic: Nic, log: &mut dyn Write) {
        let faults_before = apple_hw::seam_faults();
        let name = nic.name();
        self.errors.push(format!("{name} DART fault"));
        let stopped = nic.stop().is_ok();
        self.pcie.detach_endpoint(nic.ep);
        let Nic { ep, kind, chip, irq: _, dma, io, mut recovery } = nic;
        drop(chip);
        let sid = dma.dma.sid();
        let mut dart = dma.dma.dart().clone();
        if stopped { drop(dma.release()); }
        let quiet = dart.disable_stream(sid).is_ok() && stopped && apple_hw::seam_faults() == faults_before;
        self.quiesce_ok &= quiet;
        recovery.faulted(quiet, timer::monotonic_ns());
        if recovery.health() == NicHealth::Quarantined {
            let _ = writeln!(log, "[eth] {name} did not stop cleanly: quarantined until a restart");
            return;
        }
        if io.raw_tx.is_some() { super::super::raw_net::set_link_mbps(0); }
        self.parked.push(ParkedNic { ep, kind, name, dart, sid, io, recovery });
    }

    /// Starts `parked` with a new stream and new rings, or parks it again for longer.
    fn restart_nic(&mut self, mut parked: ParkedNic, log: &mut dyn Write) {
        let faults_before = apple_hw::seam_faults();
        let ParkedNic { ep, kind, name, sid, .. } = parked;
        let window = self.platform.port(self.pcie.endpoints()[ep].port_index)
            .filter(|m| self.is_gen4 && m.dart_vm_base != 0 && m.dart_vm_size != 0)
            .map(|m| (m.dart_vm_base, m.dart_vm_size));
        // What the stream still reported from before the stop is no fault of the new start.
        let _ = parked.dart.take_fault();
        let result = self.pcie.attach_dma_with_window(ep, parked.dart.clone(), AppleDma, sid, window)
            .map_err(|e| format!("DMA: {e:?}"))
            .and_then(|dma| {
                let mut dma = RingDma { dma, rings: Vec::new() };
                match self.start_chip(ep, kind, &mut dma, log) {
                    Ok((chip, irq)) => Ok((chip, irq, dma)),
                    Err(e) => {
                        drop(dma.release());
                        Err(e)
                    }
                }
            });
        let now = timer::monotonic_ns();
        match result {
            Ok((chip, irq, dma)) => {
                let _ = writeln!(log, "[eth] {name} restarted after a DMA fault");
                parked.recovery.restarted(true, true, now);
                let net = self.net.as_mut().expect("the caller holds Ethernet");
                net.nics.push(Nic { ep, kind, chip, irq, dma, io: parked.io, recovery: parked.recovery });
            }
            Err(why) => {
                self.pcie.detach_endpoint(ep);
                let quiet = parked.dart.disable_stream(sid).is_ok() && apple_hw::seam_faults() == faults_before;
                self.quiesce_ok &= quiet;
                parked.recovery.restarted(false, quiet, now);
                let _ = writeln!(log, "[eth] {name} restart failed: {why} ({:?})", parked.recovery.health());
                if quiet { self.parked.push(parked); }
            }
        }
    }

    /// Restarts what is due, and says whether anything was. A running worker hands the other
    /// NICs over first.
    fn recover_nics(&mut self, log: &mut dyn Write) -> bool {
        let now = timer::monotonic_ns();
        let mut tried = false;
        while let Some(i) = self.parked.iter().position(|p| p.recovery.due(now)) {
            if self.net.is_none() {
                apple_jit::recall_eth();
                return tried;
            }
            let parked = self.parked.remove(i);
            self.restart_nic(parked, log);
            tried = true;
        }
        for p in &self.parked {
            if let NicHealth::Restart { at_ns } = p.recovery.health() { apple_jit::note_deadline(at_ns); }
        }
        tried
    }

    pub fn has_net(&self) -> bool { !self.parked.is_empty() || self.net.as_ref().is_none_or(|net| !net.nics.is_empty()) }
    pub fn has_net_control(&self) -> bool { self.net.as_ref().is_some_and(|net| !net.nics.is_empty() && net.ota.has_key()) }
    pub fn set_ota_key(&mut self, key: [u8; 32]) {
        if let Some(net) = &mut self.net { net.ota.set_ota_key(key); }
    }
    pub fn take_kexec(&mut self) -> Option<Prepared> { self.net.as_mut()?.ota.kexec.take() }
    pub fn take_reboot(&mut self) -> bool {
        self.net.as_mut().is_some_and(|net| core::mem::take(&mut net.ota.reboot))
    }
    pub fn take_host_contact(&mut self) -> bool { self.net.as_mut().is_some_and(|net| net.ota.take_host_contact()) }
    pub fn configure_smp_kexec(&mut self, safe: bool, handoff: Option<SmpKexecHandoff>) {
        if let Some(net) = &mut self.net { net.ota.configure_smp_kexec(safe, handoff); }
    }

    pub fn poll_net(&mut self, log: &mut dyn Write) {
        if super::super::sched_arm64::thread_current() != 0 && self.has_net() {
            apple_jit::start_eth(&mut self.net);
        }
        if let Some(net) = &mut self.net { net.poll(timer::monotonic_ns(), false, log); }
    }

    pub fn drain_input_events(&mut self, out: &mut Vec<VirtioInputEvent>) {
        for (_, xhci) in &mut self.xhcis {
            xhci.drain_input_events(out);
        }
        while let Some(ev) = self.bt_input.pop_front() {
            out.push(ev);
        }
    }

    pub fn poll(&mut self, check_faults: bool, log: &mut dyn Write) {
        let worker = self.net.is_none();
        if worker {
            self.net = apple_jit::returned_eth();
        }
        let mut fault = None;
        if let Some(net) = &mut self.net {
            if !worker {
                let now = timer::monotonic_ns();
                let wait = net.poll(now, check_faults, log).max(1_000_000);
                apple_jit::note_deadline(now.saturating_add(wait as u64));
            }
            fault = net.fault.take().map(|i| net.nics.remove(i));
        }
        if let Some(nic) = fault { self.park_nic(nic, log); }
        let restarted = self.recover_nics(log);
        if (worker || restarted) && super::super::sched_arm64::thread_current() != 0
            && self.net.as_ref().is_some_and(|net| !net.nics.is_empty() && !net.needs_service())
        {
            apple_jit::start_eth(&mut self.net);
        }
        let mut i = 0;
        while i < self.xhcis.len() {
            let fault = if check_faults { self.xhcis[i].1.dma.take_fault() } else { None };
            if self.xhcis[i].1.poll() && fault.is_none() {
                i += 1;
                continue;
            }
            let (ep, host) = self.xhcis.remove(i);
            let _ = writeln!(log, "[pcie] xHCI stopped{}", fault.map(|f| format!(": DART fault {f:?}")).unwrap_or_default());
            let sid = host.dma.sid();
            let (mut dma, quiet) = host.stop();
            if quiet {
                self.pcie.detach_endpoint(ep);
                let _ = dma.dart_mut().disable_stream(sid);
            } else {
                self.quiesce_ok = false;
            }
        }
        let mut bt_fault = None;
        if let Some(BtSlot::Live(live)) = self.bt.as_mut() {
            if check_faults {
                if let Some(f) = live.controller.transport().dma().take_fault() {
                    bt_fault = Some(format!("DART fault {f:?}"));
                }
            }
            if bt_fault.is_none() {
                let received = |live: &LiveBt| {
                    let s = live.controller.transport().stats;
                    s.events_received.wrapping_add(s.acl_received)
                };
                let (before, inputs) = (received(live), live.input_events);
                let woken = live.irq.begin();
                let now_ms = (timer::monotonic_ns() / 1_000_000) as u32;
                let input_q = &mut self.bt_input;
                let input_count = &mut live.input_events;
                if let Err(e) = live.controller.poll_at(now_ms, &mut |ev| {
                    *input_count += 1;
                    if input_q.len() >= 512 {
                        input_q.pop_front();
                    }
                    input_q.push_back(ev);
                }) {
                    match e {
                        // The controller works and declined one command, for one device.
                        BtError::Hci { .. } => { let _ = writeln!(log, "[bt] {e:?}"); }
                        e => bt_fault = Some(format!("poll error {e:?}")),
                    }
                }
                if bt_fault.is_none() {
                    let seen = &mut live.air_check_seen;
                    live.controller.drain_ui_events(&mut |ev| match ev {
                        BtUiEvent::Discovered(_) => {
                            *seen = seen.saturating_add(1);
                        }
                        BtUiEvent::HidReady { identity, .. } => {
                            let _ = writeln!(log, "[bt] HID ready ({identity:?})");
                        }
                        BtUiEvent::Disconnected { .. } => {
                            let _ = writeln!(log, "[bt] peer disconnected");
                        }
                        BtUiEvent::PasskeyNotify { passkey, .. } => {
                            let _ = writeln!(log, "[bt] type {passkey:06} on the selected keyboard and press Enter");
                        }
                        BtUiEvent::Paired { .. } => {
                            let _ = writeln!(log, "[bt] peer paired");
                        }
                        BtUiEvent::PairingFailed { status, .. } => {
                            let _ = writeln!(log, "[bt] pairing failed (status={status:#x})");
                        }
                        BtUiEvent::StoreFailed(err) => {
                            let _ = writeln!(log, "[bt] pairing store error: {err:?}");
                        }
                        _ => {}
                    });
                    if let Some(until) = live.air_check_until_ns {
                        if timer::monotonic_ns() < until {
                            apple_jit::note_deadline(until);
                        } else {
                            live.air_check_until_ns = None;
                            let _ = live.controller.stop_le_scan();
                            let _ = writeln!(
                                log,
                                "[bt] radio check: saw {} BLE device(s) over the air (scan stopped)",
                                live.air_check_seen
                            );
                        }
                    }
                    let linked = !live.controller.links().is_empty() || live.controller.le_links().next().is_some();
                    let work = received(live) != before;
                    let progress = live.input_events != inputs;
                    // Only a trackpad coasts, and holds motion back to even out its reports.
                    let coasts = live.controller.links().iter()
                        .any(|l| live.controller.hid(l.handle).is_some_and(|h| h.touchpad().is_some()));
                    live.irq.finish(woken, work, progress, linked, coasts);
                }
            }
        }
        if let Some(why) = bt_fault {
            let _ = writeln!(log, "[bt] stopped: {why}");
            self.errors.push(format!("BT {why}"));
            self.park_bt(log);
        }
        self.recover_bt(log);
    }

    pub fn status(&mut self) -> String {
        let mut text = format!("PCIe {}/{} links", self.links, self.ports);
        for nic in self.net.iter_mut().flat_map(|net| &mut net.nics) {
            let link = nic.dev().link();
            let ip = nic.io.local.ip;
            let state = if link.up { format!("{} Mb/s", link.speed_mbps) } else { String::from("no link") };
            text += &format!("  {} {state} {}.{}.{}.{} rx {} re {}", nic.name(), ip[0], ip[1], ip[2], ip[3], nic.io.rx, nic.io.replies);
        }
        for p in &self.parked { text += &format!("  {} restarting", p.name); }
        for (_, x) in &self.xhcis {
            text += &format!("  xHCI {}", describe(&x.summary(), x.input_events));
        }
        match &self.bt {
            Some(BtSlot::Pending(p)) => text += &format!("  {} (awaiting store)", p.id.name),
            Some(BtSlot::Live(l)) => {
                let links = l.controller.links().len() + l.controller.le_links().count();
                text += &format!("  BT {links} link(s) {} ev", l.input_events);
            }
            Some(BtSlot::Parked(_)) => text += "  BT restarting",
            None => {}
        }
        if let Some(e) = self.errors.last() {
            text += &format!("  ({} failed: {e})", self.errors.len());
        }
        text
    }

    pub fn quiesce_bt(&mut self) {
        let faults_before = apple_hw::seam_faults();
        self.bt_input.clear();
        match self.bt.take() {
            Some(BtSlot::Live(mut live)) => {
                let ep = live.ep;
                live.irq.stop();
                live.controller.transport_mut().quiesce();
                let sid = live.controller.transport().dma().sid();
                let dart_ok = live.controller.transport_mut().dma_mut().dart_mut().disable_stream(sid).is_ok();
                drop(live);
                self.pcie.detach_endpoint(ep);
                self.quiesce_ok &= dart_ok;
            }
            Some(BtSlot::Pending(mut pend)) => {
                let ep = pend.ep;
                let sid = pend.dma.sid();
                self.pcie.detach_endpoint(ep);
                let dart_ok = pend.dma.dart_mut().disable_stream(sid).is_ok();
                self.quiesce_ok &= dart_ok;
            }
            // Stopped already.
            Some(BtSlot::Parked(_)) | None => {}
        }
        if apple_hw::seam_faults() != faults_before {
            self.quiesce_ok = false;
        }
    }

    pub fn quiesce_net(&mut self) {
        let faults_before = apple_hw::seam_faults();
        // A parked NIC is stopped and its stream is off.
        self.parked.clear();
        let net = self.net.get_or_insert_with(|| apple_jit::returned_eth().expect("Ethernet worker drained before teardown"));
        for mut nic in net.nics.drain(..) {
            let sid = nic.dma.dma.sid();
            let stop_ok = nic.stop().is_ok();
            self.pcie.detach_endpoint(nic.ep);
            let dart_ok = nic.dma.dma.dart_mut().disable_stream(sid).is_ok();
            self.quiesce_ok &= stop_ok && dart_ok;
        }
        if apple_hw::seam_faults() != faults_before {
            self.quiesce_ok = false;
        }
    }

    pub fn quiesce_usb(&mut self) {
        let faults_before = apple_hw::seam_faults();
        for (ep, host) in self.xhcis.drain(..) {
            let sid = host.dma.sid();
            let (mut dma, quiet) = host.stop();
            self.pcie.detach_endpoint(ep);
            let dart_ok = dma.dart_mut().disable_stream(sid).is_ok();
            self.quiesce_ok &= quiet && dart_ok;
        }
        if apple_hw::seam_faults() != faults_before {
            self.quiesce_ok = false;
        }
    }

    pub fn quiesce_ports(&mut self) {
        let faults_before = apple_hw::seam_faults();
        if self.is_gen4 {
            for &port in &self.probed_ports {
                self.pcie.quiesce_port(port, &mut self.platform);
            }
            if let Err(why) = self.platform.shutdown_gen4_phy() {
                let _ = writeln!(apple_hw::LogWriter, "[pcie] Gen4 PHY shutdown failed: {why}");
                self.quiesce_ok = false;
            }
        }
        if apple_hw::serror_pending() {
            apple_hw::mark_dma_owner(DMA_OWNER_SERROR);
            self.quiesce_ok = false;
        }
        self.quiesce_ok &= apple_hw::seam_faults() == faults_before && !self.platform.handoff_failed.get();
        if self.quiesce_ok {
            apple_hw::clear_dma_owner(DMA_OWNER_PCIE);
            self.dma_active = false;
        } else {
            apple_hw::mark_dma_owner(DMA_OWNER_PCIE);
        }
    }
}
