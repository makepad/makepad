//! One device bus for both native backends. Only VM workers touch the queues or
//! guest memory. The UI exchanges input events and completed framebuffer copies.

#![forbid(unsafe_code)]

use crate::{DisplaySurface, InputSink, SerialSink, VmArch, FB_BYTES, FB_PHYS};
use makepad_os_core::abi::{
    VirtioInputEvent, EV_ABS, EV_KEY, EV_REL, VIRTIO_BLK_GSI, VIRTIO_ID_INPUT, VIRTIO_INPUT_GSI,
    VIRTIO_MMIO_BLK_PHYS, VIRTIO_MMIO_SLOT_LEN, VIRTIO_NET_GSI,
};
use makepad_os_core::touchpad_gesture::{BTN_LEFT, REL_HWHEEL, REL_HWHEEL_HI_RES, REL_WHEEL, REL_WHEEL_HI_RES, REL_X, REL_Y};
use makepad_os_core::virtio::{INPUT_EVENT_LEN, INPUT_QUEUE_EVENT, INPUT_QUEUE_STATUS};
use makepad_os_vmm::{
    serial::{Uart16550, COM1_BASE, COM1_GSI},
    virtio_blk::{BlockBackend, VirtioBlkDevice, SECTOR},
    virtio_mmio::{config_bytes, reg, ChainWriter, MmioDevice, QueueError, VirtioDevice, VirtioMmio, Virtqueue},
    virtio_net::{default_net_config, NetPolicy, VirtioNetDevice},
    GuestMemory,
};
use std::fs::File;
use std::os::unix::fs::FileExt;

pub const UART_PHYS: u64 = 0x0900_0000;
pub const UART_IRQ: u32 = 36;
pub const VIRTIO_END: u64 = VIRTIO_MMIO_BLK_PHYS + 7 * VIRTIO_MMIO_SLOT_LEN;

struct Disk {
    file: File,
    len: u64,
}

impl Disk {
    fn new(file: File) -> Result<Self, String> {
        let len = file.metadata().map_err(|e| format!("disk size: {e}"))?.len();
        if len == 0 || len % SECTOR != 0 {
            return Err(format!("disk size {len} must be a positive multiple of {SECTOR} bytes"));
        }
        Ok(Self { file, len })
    }

    fn contains(&self, offset: u64, len: usize) -> bool {
        offset.checked_add(len as u64).is_some_and(|end| end <= self.len)
    }
}

impl BlockBackend for Disk {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool {
        self.contains(offset, buf.len()) && self.file.read_exact_at(buf, offset).is_ok()
    }

    fn write_at(&mut self, offset: u64, data: &[u8]) -> bool {
        self.contains(offset, data.len()) && self.file.write_all_at(data, offset).is_ok()
    }

    fn flush(&mut self) -> bool {
        self.file.sync_data().is_ok()
    }
}

/// One evdev record per buffer. Retain the current record until the guest
/// posts a writable chain, including across a transport reset.
struct Input {
    source: InputSink,
    pending: Option<VirtioInputEvent>,
    select: [u8; 2],
}

impl VirtioDevice for Input {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_INPUT
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_count(&self) -> usize {
        2
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // virtio_input_config: selector, subselector, size, padding, payload.
        const ID_NAME: u8 = 0x01;
        const EV_BITS: u8 = 0x11;
        const ABS_INFO: u8 = 0x12;
        let mut config = [0u8; 8 + 128];
        config[..2].copy_from_slice(&self.select);
        let out = &mut config[8..];
        let size = match (self.select[0], u16::from(self.select[1])) {
            (ID_NAME, 0) => {
                let name = b"MakepadOS keyboard and pointer";
                out[..name.len()].copy_from_slice(name);
                name.len()
            }
            (EV_BITS, EV_KEY) => {
                // Keyboard codes 1..255 and five pointer buttons.
                out[0] = 0xfe;
                out[1..32].fill(0xff);
                let buttons = BTN_LEFT as usize / 8;
                out[buttons] = 0x1f;
                buttons + 1
            }
            (EV_BITS, EV_REL) => {
                for code in [REL_X, REL_Y, REL_HWHEEL, REL_WHEEL, REL_WHEEL_HI_RES, REL_HWHEEL_HI_RES] {
                    out[code as usize / 8] |= 1 << (code % 8);
                }
                2
            }
            (EV_BITS, EV_ABS) => {
                out[0] = 3; // X and Y
                1
            }
            (ABS_INFO, 0 | 1) => {
                out[4..8].copy_from_slice(&65535u32.to_le_bytes());
                20
            }
            _ => 0,
        };
        config[2] = size as u8;
        config_bytes(&config, offset, data);
    }

    fn process(&mut self, queues: &mut [Virtqueue], mem: &mut GuestMemory) -> Result<bool, QueueError> {
        let mut used = false;
        let events = &mut queues[INPUT_QUEUE_EVENT as usize];
        while let Some(event) = self.pending.or_else(|| self.source.pop()) {
            self.pending = Some(event);
            let Some(chain) = events.pop(mem)? else { break };
            let mut writer = ChainWriter::new(&chain.writable);
            if !chain.readable.is_empty() || writer.remaining() < INPUT_EVENT_LEN as u64 {
                return Err(QueueError::BadChain);
            }
            writer.write(mem, &event.to_le_bytes())?;
            events.push_used(mem, chain.head, writer.written())?;
            self.pending = None;
            used = true;
        }
        // Acknowledge guest LED status reports even without physical LEDs.
        let status = &mut queues[INPUT_QUEUE_STATUS as usize];
        while let Some(chain) = status.pop(mem)? {
            status.push_used(mem, chain.head, 0)?;
            used = true;
        }
        Ok(used)
    }

    fn reset(&mut self) {
        self.select = [0; 2];
    }
}

pub struct DeviceBus {
    arch: VmArch,
    mem: GuestMemory,
    disk: Option<VirtioMmio<VirtioBlkDevice<Disk>>>,
    net: VirtioMmio<VirtioNetDevice>,
    input: VirtioMmio<Input>,
    uart: Uart16550,
    irqs: u64,
    display: DisplaySurface,
    pixels: Vec<u8>,
}

impl DeviceBus {
    pub fn new(arch: VmArch, mem: GuestMemory, disk: Option<File>, serial: SerialSink, input: InputSink, display: DisplaySurface) -> Result<Self, String> {
        let disk = disk.map(Disk::new).transpose()?.map(|disk| VirtioMmio::new(VirtioBlkDevice::new(disk, false, "MAKEPADOS")));
        let mut uart = Uart16550::new();
        uart.set_tx_sink(Box::new(move |bytes| serial.push(bytes)));
        Ok(Self {
            arch, mem, disk, uart, display,
            input: VirtioMmio::new(Input { source: input, pending: None, select: [0; 2] }),
            net: VirtioMmio::new(VirtioNetDevice::new(default_net_config(), NetPolicy::default())),
            irqs: 0,
            pixels: Vec::new(),
        })
    }

    /// ARP and ping to the gateway are answered locally. A bridge can drain
    /// `take_egress` and return frames via `push_frame` before the next service.
    pub fn network(&mut self) -> &mut VirtioNetDevice {
        self.net.device_mut()
    }

    fn pulse(&mut self, gsi: u32) {
        let irq = match self.arch {
            VmArch::X86_64 => gsi,
            VmArch::Aarch64 => UART_IRQ + (gsi - COM1_GSI),
        };
        self.irqs |= 1 << irq;
    }

    /// Bit numbers are x86 GSIs or ARM interrupt IDs, ready for injection.
    pub fn take_irqs(&mut self) -> u64 {
        std::mem::take(&mut self.irqs)
    }

    /// Returns how many bytes fit. The caller retains the suffix for retry.
    pub fn push_serial(&mut self, bytes: &[u8]) -> usize {
        let was_pending = self.uart.irq_level();
        let n = self.uart.push_rx(bytes);
        if !was_pending && self.uart.irq_level() {
            self.pulse(COM1_GSI);
        }
        n
    }

    fn serial_access(&mut self, reg: u16, write: Option<u64>) -> u64 {
        let was_pending = self.uart.irq_level();
        let value = match write {
            Some(byte) => {
                self.uart.write(reg, byte as u8);
                0
            }
            None => u64::from(self.uart.read(reg)),
        };
        if !was_pending && self.uart.irq_level() {
            self.pulse(COM1_GSI);
        }
        value
    }

    /// Handles one little-endian port or MMIO exit. Reads of unpopulated
    /// VirtIO slots return zero so probing finds no device there.
    pub fn access(&mut self, addr: u64, size: usize, write: Option<u64>) -> Result<u64, String> {
        if !matches!(size, 1 | 2 | 4 | 8) {
            return Err(format!("invalid device access width {size}"));
        }
        if (VIRTIO_MMIO_BLK_PHYS..VIRTIO_END).contains(&addr) {
            let at = addr - VIRTIO_MMIO_BLK_PHYS;
            let offset = at % VIRTIO_MMIO_SLOT_LEN;
            if offset + size as u64 > VIRTIO_MMIO_SLOT_LEN {
                return Err(format!("access at {addr:#x} crosses a VirtIO slot"));
            }
            let (dev, gsi): (&mut dyn MmioDevice, _) = match at / VIRTIO_MMIO_SLOT_LEN {
                0 => match &mut self.disk {
                    Some(disk) => (disk, VIRTIO_BLK_GSI),
                    None => return Ok(0),
                },
                1 => (&mut self.net, VIRTIO_NET_GSI),
                2 => {
                    // The shared transport's ordinary configuration space is
                    // read-only. Only virtio-input has writable selectors.
                    if let Some(value) = write.filter(|_| (reg::CONFIG..reg::CONFIG + 2).contains(&offset)) {
                        let at = (offset - reg::CONFIG) as usize;
                        let n = size.min(2 - at);
                        self.input.device_mut().select[at..at + n].copy_from_slice(&value.to_le_bytes()[..n]);
                        return Ok(0);
                    }
                    (&mut self.input, VIRTIO_INPUT_GSI)
                }
                _ => return Ok(0),
            };
            let Some(value) = write else { return Ok(dev.mmio_read(offset, size as u8)) };
            if dev.mmio_write(offset, size as u8, value, &mut self.mem) {
                self.pulse(gsi);
            }
            return Ok(0);
        }
        match self.arch {
            VmArch::X86_64 => {
                if (u64::from(COM1_BASE)..u64::from(COM1_BASE) + 8).contains(&addr) {
                    return Ok(self.serial_access(addr as u16 - COM1_BASE, write));
                }
                // Empty I/O ports and the optional TPM locality window float high.
                if addr <= u16::MAX as u64 || (0xfed4_0000..0xfed4_5000).contains(&addr) {
                    return Ok(u64::MAX >> (64 - 8 * size));
                }
            }
            VmArch::Aarch64 => {
                if (UART_PHYS..UART_PHYS + 32).contains(&addr) && addr % 4 == 0 {
                    return Ok(self.serial_access(((addr - UART_PHYS) / 4) as u16, write));
                }
                // The shared DesignWare 8250 console also probes USR.TFNF.
                if addr == UART_PHYS + 0x7c {
                    return Ok(1 << 1);
                }
            }
        }
        Err(format!("unmapped device address {addr:#x}"))
    }

    pub fn service(&mut self, refresh_display: bool) -> Result<(), String> {
        if self.input.poll(&mut self.mem) {
            self.pulse(VIRTIO_INPUT_GSI);
        }
        if self.net.poll(&mut self.mem) {
            self.pulse(VIRTIO_NET_GSI);
        }
        if refresh_display {
            self.pixels.resize(FB_BYTES, 0);
            self.mem.read_bytes(FB_PHYS, &mut self.pixels).map_err(|e| format!("framebuffer: {e:?}"))?;
            self.display.publish(&self.pixels);
        }
        Ok(())
    }

    pub fn flush(&mut self) -> Result<(), String> {
        if let Some(disk) = &self.disk {
            disk.device().backend().file.sync_data().map_err(|e| format!("disk flush: {e}"))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::{
        abi::{VIRTIO_ID_BLK, VIRTIO_ID_NET, VIRTIO_MMIO_INPUT_PHYS, VIRTIO_MMIO_NET_PHYS},
        net_proto::{build_arp, parse_frame, Endpoint, Packet, ARP_OP_REPLY, ARP_OP_REQUEST, ETH_MAX_FRAME},
        virtio::{
            blk_req_header, driver_ack_interrupt, driver_negotiate, driver_set_queue, driver_start, MmioBus,
            NET_HDR_LEN, QUEUE_AVAIL_OFFSET, QUEUE_SIZE, QUEUE_USED_OFFSET, VIRTIO_BLK_F_FLUSH, VIRTIO_BLK_S_IOERR,
            VIRTIO_BLK_S_OK, VIRTIO_BLK_T_FLUSH, VIRTIO_BLK_T_IN, VIRTIO_BLK_T_OUT, VIRTIO_F_VERSION_1,
            VIRTIO_NET_F_MAC, VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE,
        },
    };
    use makepad_os_vmm::virtio_mmio::status;
    use std::cell::RefCell;

    const Q0: u64 = 0x1000;
    const Q1: u64 = 0x2000;
    const HDR: u64 = 0x3000;
    const DATA: u64 = 0x4000;
    const STATUS: u64 = 0x5000;

    // Exercise the same negotiation and queue setup as the kernel.
    struct Driver {
        base: u64,
        bus: RefCell<DeviceBus>,
        mem: GuestMemory,
    }

    impl MmioBus for Driver {
        fn read32(&self, offset: u64) -> u32 {
            self.bus.borrow_mut().access(self.base + offset, 4, None).unwrap() as u32
        }

        fn write32(&self, offset: u64, value: u32) {
            self.bus.borrow_mut().access(self.base + offset, 4, Some(value.into())).unwrap();
        }

        fn read_config8(&self, offset: u64) -> u8 {
            self.bus.borrow_mut().access(self.base + reg::CONFIG + offset, 1, None).unwrap() as u8
        }
    }

    impl Driver {
        fn new(base: u64, arch: VmArch, disk: Option<File>, input: InputSink) -> Self {
            let mut mem = GuestMemory::new();
            mem.add_slot(0, Box::new(vec![0u8; 0x6000])).unwrap();
            let bus = DeviceBus::new(arch, mem.shared_view(), disk, SerialSink::default(), input, DisplaySurface::default()).unwrap();
            Self { base, bus: RefCell::new(bus), mem }
        }

        fn start(&self, device: u32, wanted: u64) {
            assert_eq!(driver_negotiate(self, device, wanted), Ok(wanted | VIRTIO_F_VERSION_1));
            driver_set_queue(self, 0, Q0).unwrap();
            if device != VIRTIO_ID_BLK {
                driver_set_queue(self, 1, Q1).unwrap();
            }
            assert_eq!(self.read32(reg::QUEUE_READY), 1);
            driver_start(self);
        }

        // One chain in flight per queue. The buffers are (GPA, length, device writes).
        fn post(&mut self, queue: u64, bufs: &[(u64, u32, bool)]) {
            for (i, &(addr, len, writable)) in bufs.iter().enumerate() {
                let desc = queue + 16 * i as u64;
                let mut flags = if writable { VIRTQ_DESC_F_WRITE } else { 0 };
                if i + 1 < bufs.len() {
                    flags |= VIRTQ_DESC_F_NEXT;
                }
                self.mem.write_u64(desc, addr).unwrap();
                self.mem.write_u32(desc + 8, len).unwrap();
                self.mem.write_u16(desc + 12, flags).unwrap();
                self.mem.write_u16(desc + 14, i as u16 + 1).unwrap();
            }
            let avail = queue + QUEUE_AVAIL_OFFSET as u64;
            let index = self.mem.read_u16(avail + 2).unwrap();
            self.mem.write_u16(avail + 4 + 2 * u64::from(index % QUEUE_SIZE as u16), 0).unwrap();
            self.mem.write_u16(avail + 2, index.wrapping_add(1)).unwrap();
        }

        fn request(&mut self, kind: u32, sector: u64, expected: u8) {
            let header = blk_req_header(kind, sector);
            self.mem.write_bytes(HDR, &header).unwrap();
            self.mem.write_u8(STATUS, 0xff).unwrap();
            let mut chain = vec![(HDR, header.len() as u32, false)];
            if kind != VIRTIO_BLK_T_FLUSH {
                chain.push((DATA, SECTOR as u32, kind == VIRTIO_BLK_T_IN));
            }
            chain.push((STATUS, 1, true));
            self.post(Q0, &chain);
            let used = Q0 + QUEUE_USED_OFFSET as u64;
            let index = self.mem.read_u16(used + 2).unwrap();
            self.write32(reg::QUEUE_NOTIFY, 0);
            assert_eq!(self.bus.borrow_mut().take_irqs(), 1 << VIRTIO_BLK_GSI);
            assert_eq!(driver_ack_interrupt(self), 1);
            assert_eq!(self.read32(reg::INTERRUPT_STATUS), 0);
            assert_eq!(self.mem.read_u16(used + 2).unwrap(), index + 1);
            let len = if kind == VIRTIO_BLK_T_IN && expected == VIRTIO_BLK_S_OK { SECTOR as u32 + 1 } else { 1 };
            assert_eq!(self.mem.read_u32(used + 8 + u64::from(index) * 8).unwrap(), len);
            assert_eq!(self.mem.read_u8(STATUS).unwrap(), expected);
        }
    }

    #[test]
    fn block_queue_writes_flushes_reads_and_rejects_bad_sectors() {
        let path = std::env::temp_dir().join(format!("makepad-vm-blk-{}", std::process::id()));
        let file = File::create_new(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        file.set_len(8 * SECTOR).unwrap();
        let mut d = Driver::new(VIRTIO_MMIO_BLK_PHYS, VmArch::X86_64, Some(file.try_clone().unwrap()), InputSink::default());
        d.start(VIRTIO_ID_BLK, VIRTIO_BLK_F_FLUSH);
        assert_eq!(d.read_config8(0), 8);
        d.mem.fill(DATA, SECTOR, 0x5a).unwrap();
        d.request(VIRTIO_BLK_T_OUT, 7, VIRTIO_BLK_S_OK);
        d.request(VIRTIO_BLK_T_FLUSH, 0, VIRTIO_BLK_S_OK);
        let mut bytes = [0; SECTOR as usize];
        file.read_exact_at(&mut bytes, 7 * SECTOR).unwrap();
        assert_eq!(bytes, [0x5a; SECTOR as usize]);
        d.mem.fill(DATA, SECTOR, 0).unwrap();
        d.request(VIRTIO_BLK_T_IN, 7, VIRTIO_BLK_S_OK);
        let mut read = [0; SECTOR as usize];
        d.mem.read_bytes(DATA, &mut read).unwrap();
        assert_eq!(read, bytes);
        d.request(VIRTIO_BLK_T_OUT, 8, VIRTIO_BLK_S_IOERR);
        d.request(VIRTIO_BLK_T_IN, u64::MAX, VIRTIO_BLK_S_IOERR);
        assert_eq!(file.metadata().unwrap().len(), 8 * SECTOR);
        d.bus.get_mut().flush().unwrap();
    }

    #[test]
    fn input_waits_for_a_valid_buffer_and_signals_arm_spi() {
        let input = InputSink::default();
        let mut d = Driver::new(VIRTIO_MMIO_INPUT_PHYS, VmArch::Aarch64, None, input.clone());
        assert_eq!(d.bus.get_mut().access(VIRTIO_MMIO_BLK_PHYS, 4, None), Ok(0));
        assert_eq!(d.bus.get_mut().access(VIRTIO_END - 4, 4, None), Ok(0));
        assert!(d.bus.get_mut().access(VIRTIO_END, 4, None).is_err());
        d.start(VIRTIO_ID_INPUT, 0);
        d.write32(reg::CONFIG, 0x11 | u32::from(EV_REL) << 8);
        assert_eq!(d.read_config8(2), 2);
        assert_eq!(d.read_config8(9) & 1, 1);
        let scroll = VirtioInputEvent::new(EV_REL, REL_WHEEL, -3);
        input.try_push(scroll).unwrap();
        d.bus.get_mut().service(false).unwrap();
        assert_eq!(d.bus.get_mut().take_irqs(), 0);
        d.post(Q0, &[(DATA, 4, true)]);
        d.write32(reg::QUEUE_NOTIFY, 0);
        assert_ne!(d.read32(reg::STATUS) & status::NEEDS_RESET, 0);
        assert_eq!(d.bus.get_mut().take_irqs(), 1 << 39);
        d.mem.fill(Q0, 0x1000, 0).unwrap();
        d.start(VIRTIO_ID_INPUT, 0);
        d.post(Q0, &[(DATA, INPUT_EVENT_LEN as u32, true)]);
        d.write32(reg::QUEUE_NOTIFY, 0);
        assert_eq!(d.bus.get_mut().take_irqs(), 1 << 39);
        assert_eq!(driver_ack_interrupt(&d), 1);
        assert_eq!(d.mem.read_u64(DATA).unwrap().to_le_bytes(), scroll.to_le_bytes());
    }

    #[test]
    fn net_gateway_replies_to_arp_locally() {
        let mut d = Driver::new(VIRTIO_MMIO_NET_PHYS, VmArch::X86_64, None, InputSink::default());
        d.start(VIRTIO_ID_NET, VIRTIO_NET_F_MAC);
        let config = default_net_config();
        let guest = Endpoint::new(config.local_mac, config.local_ip, 0);
        let host = Endpoint::new(config.gateway_mac, config.gateway_ip, 0);
        let mut frame = [0u8; ETH_MAX_FRAME];
        let n = build_arp(&mut frame, ARP_OP_REQUEST, &guest, &host).unwrap();
        d.mem.write_bytes(HDR + NET_HDR_LEN as u64, &frame[..n]).unwrap();
        d.post(Q0, &[(DATA, (NET_HDR_LEN + ETH_MAX_FRAME) as u32, true)]);
        d.post(Q1, &[(HDR, (NET_HDR_LEN + n) as u32, false)]);
        d.write32(reg::QUEUE_NOTIFY, 1);
        assert_eq!(d.bus.get_mut().take_irqs(), 1 << VIRTIO_NET_GSI);
        assert!(d.bus.get_mut().network().take_egress().is_empty());
        assert_eq!(d.mem.read_u16(DATA + 10).unwrap(), 1);
        d.mem.read_bytes(DATA + NET_HDR_LEN as u64, &mut frame[..n]).unwrap();
        assert_eq!(parse_frame(&frame[..n]), Ok(Packet::Arp { op: ARP_OP_REPLY, sender_ip: host.ip, sender_mac: host.mac, target_ip: guest.ip }));
    }

    #[test]
    fn uart_tx_rx_and_irq_at_both_strides() {
        for (arch, base, stride, irq) in [(VmArch::X86_64, u64::from(COM1_BASE), 1, COM1_GSI), (VmArch::Aarch64, UART_PHYS, 4, UART_IRQ)] {
            let serial = SerialSink::default();
            let mut bus = DeviceBus::new(arch, GuestMemory::new(), None, serial.clone(), InputSink::default(), DisplaySurface::default()).unwrap();
            let width = stride as usize;
            let lsr = base + 5 * stride;
            assert_eq!(bus.access(lsr, width, None).unwrap() & 0x60, 0x60);
            bus.access(base, width, Some(b'!' as u64)).unwrap();
            assert_eq!(serial.bytes(), b"!");
            bus.access(base + stride, width, Some(1)).unwrap();
            assert_eq!(bus.push_serial(b"ok"), 2);
            assert_eq!(bus.take_irqs(), 1 << irq);
            assert_eq!(bus.access(lsr, width, None).unwrap() & 1, 1);
            assert_eq!(bus.access(base, width, None), Ok(b'o' as u64));
            assert_eq!(bus.access(base, width, None), Ok(b'k' as u64));
            assert_eq!(bus.access(lsr, width, None).unwrap() & 1, 0);
        }
    }

    #[test]
    fn scanout_publishes_only_the_visible_bgra_bytes_on_refresh() {
        let display = DisplaySurface::new();
        let mut mem = GuestMemory::new();
        mem.add_slot(FB_PHYS, Box::new(vec![0u8; crate::FB_SLOT])).unwrap();
        let mut bus = DeviceBus::new(VmArch::Aarch64, mem.shared_view(), None, SerialSink::default(), InputSink::default(), display.clone()).unwrap();
        mem.write_bytes(FB_PHYS, &[3, 2, 1, 255]).unwrap();
        mem.write_bytes(FB_PHYS + FB_BYTES as u64 - 4, &[4, 5, 6, 255]).unwrap();
        bus.service(false).unwrap();
        assert_eq!(display.generation(), 0);
        bus.service(true).unwrap();
        let mut pixels = vec![0; FB_BYTES];
        assert_eq!(display.copy_if_changed(0, &mut pixels), Some(1));
        assert_eq!(&pixels[..4], &[3, 2, 1, 255]);
        assert_eq!(&pixels[FB_BYTES - 4..], &[4, 5, 6, 255]);
        bus.service(true).unwrap();
        assert_eq!(display.copy_if_changed(1, &mut pixels), None);
        mem.write_bytes(FB_PHYS + FB_BYTES as u64 - 1, &[64]).unwrap();
        bus.service(true).unwrap();
        assert_eq!(display.copy_if_changed(1, &mut pixels), Some(2));
        assert_eq!(pixels[FB_BYTES - 1], 64);
    }
}
