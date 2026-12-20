//! Read-only by default USB SCSI disks in the Makepad store's 4 KiB block units.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
extern crate alloc;

mod bot;
mod scsi;

use bot::{Bot, Data};
use makepad_os_core::{
    hal::HalError,
    safe_hw::UsbDeviceCap,
    store::{BlockDevice, STORE_BLOCK_SIZE},
};

const MAX_XFER_BYTES: usize = 65536;

pub struct UsbMscDevice<D: UsbDeviceCap> {
    bot: Bot<D>,
    sector_size: u32,
    blocks: u64,
    writable: bool,
    hw_write_protected: bool,
}

/// Bind the first SCSI/BOT interface and expose its default logical unit.
pub fn usb_msc_probe<D: UsbDeviceCap>(dev: D) -> Result<UsbMscDevice<D>, HalError> {
    UsbMscDevice::probe_lun(dev, 0)
}

impl<D: UsbDeviceCap> UsbMscDevice<D> {
    pub fn probe_lun(dev: D, lun: u8) -> Result<Self, HalError> {
        let mut bot = Bot::bind(dev, lun).map_err(|e| e.into_hal_error())?;
        let (sectors, sector_size, hw_write_protected) = bot.probe_disk()?;
        let blocks = sectors / (STORE_BLOCK_SIZE as u64 / u64::from(sector_size));
        Ok(Self { bot, sector_size, blocks, writable: false, hw_write_protected })
    }

    pub fn sector_size(&self) -> u32 {
        self.sector_size
    }
    pub fn max_lun(&self) -> u8 {
        self.bot.max_lun
    }
    pub fn hw_write_protected(&self) -> bool {
        self.hw_write_protected
    }
    pub fn set_writable(&mut self, writable: bool) {
        self.writable = writable;
    }
    pub fn into_inner(self) -> D {
        self.bot.dev
    }

    fn start_lba(&self, block: u64, bytes: usize) -> Result<u64, HalError> {
        let count = (bytes / STORE_BLOCK_SIZE) as u64;
        if bytes % STORE_BLOCK_SIZE != 0 || block > self.blocks || count > self.blocks - block {
            return Err(HalError::InvalidArg);
        }
        Ok(block * (STORE_BLOCK_SIZE as u64 / u64::from(self.sector_size)))
    }
}

impl<D: UsbDeviceCap> BlockDevice for UsbMscDevice<D> {
    fn block_count(&self) -> u64 {
        self.blocks
    }

    fn read_blocks(&mut self, block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        let mut lba = self.start_lba(block, buf.len())?;
        for chunk in buf.chunks_mut(MAX_XFER_BYTES) {
            let sectors = chunk.len() as u32 / self.sector_size;
            self.bot.transfer(lba, sectors, Data::In(chunk))?;
            lba += u64::from(sectors);
        }
        Ok(())
    }

    fn write_blocks(&mut self, block: u64, buf: &[u8]) -> Result<(), HalError> {
        if !self.writable || self.hw_write_protected {
            return Err(HalError::Unsupported);
        }
        let mut lba = self.start_lba(block, buf.len())?;
        for chunk in buf.chunks(MAX_XFER_BYTES) {
            let sectors = chunk.len() as u32 / self.sector_size;
            self.bot.transfer(lba, sectors, Data::Out(chunk))?;
            lba += u64::from(sectors);
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), HalError> {
        self.bot.flush_disk()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use makepad_os_core::{
        safe_hw::UsbError,
        store::{workspace_len, Store},
        usb::{DeviceDesc, EndpointDesc, SetupPacket, SsEpCompanionDesc, UsbSpeed},
    };

    const INPUT: u8 = 0x83;
    const OUTPUT: u8 = 2;
    const CONFIG: &[u8] = &[
        9, 2, 32, 0, 1, 1, 0, 0x80, 50, 9, 4, 4, 0, 2, 8, 6, 0x50, 0, 7, 5, INPUT, 2, 0, 2, 0, 7, 5, OUTPUT, 2, 0, 2, 0,
    ];

    #[derive(Debug, PartialEq, Eq)]
    enum Event {
        Command(u8),
        Status(u8),
        Halt(u8),
        Clear(u8),
        Reset,
    }
    use Event::*;
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Fault {
        None,
        Cbw,
        Data,
        CswStalls(u8),
        Tag,
        Signature,
        Phase,
        Residue,
        Short,
    }
    #[derive(Default)]
    struct Request {
        cdb: [u8; 16],
        tag: u32,
        length: usize,
        residue: usize,
        status: u8,
        data_pending: bool,
    }

    struct Disk {
        sector: u32,
        sectors: u64,
        storage: BTreeMap<u64, Vec<u8>>,
        wp: bool,
        max_lun: Option<u8>,
        configured: bool,
        pending: Option<Request>,
        attention: Option<u8>,
        sense: u8,
        fault: Fault,
        fail_clear: Option<u8>,
        events: Vec<Event>,
        ranges: Vec<(u8, u64, usize)>,
        last_tag: Option<u32>,
    }

    impl Disk {
        fn new(sector: u32, sectors: u64) -> Self {
            Self {
                sector,
                sectors,
                wp: false,
                max_lun: None,
                configured: false,
                storage: BTreeMap::new(),
                pending: None,
                attention: Some(0),
                sense: 0,
                fault: Fault::None,
                fail_clear: None,
                events: Vec::new(),
                ranges: Vec::new(),
                last_tag: None,
            }
        }

        fn cbw(&mut self, b: &[u8]) -> Result<usize, UsbError> {
            assert!(self.configured);
            assert_eq!(b.len(), 31);
            assert_eq!(&b[..4], b"USBC");
            if self.fault == Fault::Cbw {
                self.fault = Fault::None;
                self.events.push(Halt(OUTPUT));
                return Err(UsbError::Stall);
            }
            let tag = u32::from_le_bytes(b[4..8].try_into().unwrap());
            if let Some(last) = self.last_tag {
                assert_eq!(tag, last.wrapping_add(1));
            }
            self.last_tag = Some(tag);
            let length = u32::from_le_bytes(b[8..12].try_into().unwrap()) as usize;
            let cdb: [u8; 16] = b[15..].try_into().unwrap();
            let op = cdb[0];
            let (len, dir) = match op {
                0 | 0x35 => (if op == 0 { 6 } else { 10 }, 0),
                3 | 0x12 | 0x1a => (6, 0x80),
                0x25 | 0x28 => (10, 0x80),
                0x2a => (10, 0),
                0x9e | 0x88 => (16, 0x80),
                0x8a => (16, 0),
                _ => panic!("unexpected SCSI opcode {op:x}"),
            };
            assert_eq!(b[12], dir);
            assert_eq!(b[13], 0);
            assert_eq!(b[14] as usize, len);
            assert!(cdb[len..].iter().all(|&n| n == 0));
            self.events.push(Command(op));
            let mut r = Request { tag, cdb, length, data_pending: length > 0, ..Request::default() };
            if self.attention == Some(op) {
                self.attention = None;
                self.sense = 6;
                r.status = 1;
                r.residue = length;
            } else if op == 0x35 {
                self.sense = 5;
                r.status = 1;
            }
            self.pending = Some(r);
            Ok(31)
        }

        fn address(&mut self, r: &Request) -> u64 {
            let c = r.cdb;
            let (lba, sectors) = match c[0] {
                0x28 | 0x2a => (
                    u32::from_be_bytes(c[2..6].try_into().unwrap()) as u64,
                    u16::from_be_bytes(c[7..9].try_into().unwrap()) as u32,
                ),
                0x88 | 0x8a => (
                    u64::from_be_bytes(c[2..10].try_into().unwrap()),
                    u32::from_be_bytes(c[10..14].try_into().unwrap()),
                ),
                _ => panic!("not block I/O"),
            };
            assert_eq!(r.length, (sectors * self.sector) as usize);
            assert!(lba + u64::from(sectors) <= self.sectors);
            self.ranges.push((c[0], lba, r.length));
            lba
        }

        fn data_stage(&mut self, ep: u8) -> Result<Request, UsbError> {
            let mut r = self.pending.take().unwrap();
            assert!(r.data_pending);
            r.data_pending = false;
            if self.fault == Fault::Data {
                self.fault = Fault::None;
                self.events.push(Halt(ep));
                self.sense = 3;
                r.status = 1;
                r.residue = r.length;
                self.pending = Some(r);
                return Err(UsbError::Stall);
            }
            Ok(r)
        }

        fn csw(&mut self, b: &mut [u8]) -> Result<usize, UsbError> {
            assert_eq!(b.len(), 13);
            if let Fault::CswStalls(n) = self.fault {
                self.fault = if n > 1 { Fault::CswStalls(n - 1) } else { Fault::None };
                self.events.push(Halt(INPUT));
                return Err(UsbError::Stall);
            }
            let r = self.pending.take().unwrap();
            b[..4].copy_from_slice(b"USBS");
            b[4..8].copy_from_slice(&r.tag.to_le_bytes());
            b[8..12].copy_from_slice(&(r.residue as u32).to_le_bytes());
            b[12] = r.status;
            let mut n = 13;
            match self.fault {
                Fault::Tag => b[4] ^= 1,
                Fault::Signature => b[0] ^= 1,
                Fault::Phase => b[12] = 2,
                Fault::Residue => b[8..12].copy_from_slice(&(r.length as u32 + 1).to_le_bytes()),
                Fault::Short => n = 12,
                _ => {}
            }
            self.fault = Fault::None;
            self.events.push(Status(b[12]));
            Ok(n)
        }
    }

    impl UsbDeviceCap for Disk {
        fn device_desc(&self) -> DeviceDesc {
            DeviceDesc { usb_bcd: 0x0200, class: 0, max_packet0: 64, vendor: 0, product: 0, configs: 1 }
        }
        fn speed(&self) -> UsbSpeed {
            UsbSpeed::High
        }
        fn config_desc(&self) -> &[u8] {
            CONFIG
        }
        fn configure_endpoints(&mut self, eps: &[(EndpointDesc, Option<SsEpCompanionDesc>)]) -> Result<(), UsbError> {
            assert_eq!(eps.len(), 2);
            assert_eq!((eps[0].0.address, eps[1].0.address), (INPUT, OUTPUT));
            self.configured = true;
            Ok(())
        }
        fn control_transfer(&mut self, setup: SetupPacket, b: &mut [u8], _: u32) -> Result<usize, UsbError> {
            assert_eq!(setup.index, 4);
            assert_eq!(setup.value, 0);
            assert_eq!(b.len(), setup.length as usize);
            match (setup.request_type, setup.request, setup.length) {
                (0xa1, 0xfe, 1) => {
                    self.last_tag = None;
                    b[0] = self.max_lun.ok_or(UsbError::Stall)?;
                    Ok(1)
                }
                (0x21, 0xff, 0) => {
                    self.events.push(Reset);
                    self.pending = None;
                    self.last_tag = None;
                    Ok(0)
                }
                _ => panic!("unexpected setup {setup:?}"),
            }
        }
        fn bulk_out(&mut self, ep: u8, data: &[u8], _: u32) -> Result<usize, UsbError> {
            assert_eq!(ep, OUTPUT);
            if self.pending.is_none() {
                return self.cbw(data);
            }
            let r = self.data_stage(ep)?;
            assert!(!self.wp);
            assert_eq!(r.length, data.len());
            let start = self.address(&r);
            if r.status == 0 {
                for (i, chunk) in data.chunks_exact(self.sector as usize).enumerate() {
                    self.storage.insert(start + i as u64, chunk.to_vec());
                }
            }
            self.pending = Some(r);
            Ok(data.len())
        }
        fn bulk_in(&mut self, ep: u8, b: &mut [u8], _: u32) -> Result<usize, UsbError> {
            assert_eq!(ep, INPUT);
            if !self.pending.as_ref().unwrap().data_pending {
                return self.csw(b);
            }
            let r = self.data_stage(ep)?;
            assert_eq!(r.length, b.len());
            b.fill(0);
            if r.status == 0 {
                match r.cdb[0] {
                    0x12 => {
                        assert_eq!(r.cdb[4], 36);
                        b[4] = 31;
                    }
                    0x03 => {
                        b[0] = 0x70;
                        b[2] = self.sense;
                        b[7] = 10;
                    }
                    0x1a => {
                        b[0] = 3;
                        b[2] = u8::from(self.wp) << 7;
                    }
                    0x25 => {
                        b[..4].copy_from_slice(&((self.sectors - 1).min(u64::from(u32::MAX)) as u32).to_be_bytes());
                        b[4..].copy_from_slice(&self.sector.to_be_bytes());
                    }
                    0x9e => {
                        assert_eq!(r.cdb[1], 0x10);
                        assert_eq!(&r.cdb[10..14], &32u32.to_be_bytes());
                        b[..8].copy_from_slice(&(self.sectors - 1).to_be_bytes());
                        b[8..12].copy_from_slice(&self.sector.to_be_bytes());
                    }
                    0x28 | 0x88 => {
                        let start = self.address(&r);
                        for (i, chunk) in b.chunks_exact_mut(self.sector as usize).enumerate() {
                            if let Some(src) = self.storage.get(&(start + i as u64)) {
                                chunk.copy_from_slice(src);
                            }
                        }
                    }
                    op => panic!("unexpected IN {op:x}"),
                }
            }
            let n = r.length - r.residue;
            self.pending = Some(r);
            Ok(n)
        }
        fn interrupt_in(&mut self, _: u8, _: &mut [u8], _: u32) -> Result<usize, UsbError> {
            panic!("MSC interrupt")
        }
        fn reset_endpoint(&mut self, ep: u8) -> Result<(), UsbError> {
            self.events.push(Clear(ep));
            if self.fail_clear == Some(ep) {
                self.fail_clear = None;
                return Err(UsbError::Timeout);
            }
            Ok(())
        }
    }

    #[test]
    fn msc_bot_cbw_csw_probe_read_write_readonly_default_and_flush() {
        for sector in [512, 4096] {
            let large = sector == 4096;
            let sectors = if large { (1u64 << 32) + 32 } else { 512 };
            let mut disk = Disk::new(sector, sectors);
            if large {
                disk.max_lun = Some(0xff);
            }
            let mut dev = usb_msc_probe(disk).unwrap();
            let per_block = (STORE_BLOCK_SIZE as u32 / sector) as u64;
            assert_eq!(dev.block_count(), sectors / per_block);
            assert_eq!(dev.sector_size(), sector);
            assert_eq!(dev.max_lun(), if large { 15 } else { 0 });
            let ops: Vec<_> =
                dev.bot.dev.events.iter().filter_map(|e| if let Command(op) = e { Some(*op) } else { None }).collect();
            let mut expected = vec![0x12, 0, 3, 0, 0x1a, 0x25];
            if large {
                expected.push(0x9e);
            }
            assert_eq!(ops, expected);
            let bytes: Vec<_> = (0..17 * STORE_BLOCK_SIZE).map(|i| (i ^ (i >> 12)) as u8).collect();
            let block = if large { 1 << 32 } else { 2 };
            let before = dev.bot.dev.events.len();
            assert_eq!(dev.write_blocks(block, &bytes), Err(HalError::Unsupported));
            assert_eq!(dev.bot.dev.events.len(), before, "read-only check precedes the CBW");
            dev.set_writable(true);
            dev.write_blocks(block, &bytes).unwrap();
            let mut back = vec![0; bytes.len()];
            let read = if large { 0x88 } else { 0x28 };
            let write = if large { 0x8a } else { 0x2a };
            dev.bot.dev.attention = Some(read);
            dev.read_blocks(block, &mut back).unwrap();
            assert_eq!(bytes, back);
            assert_eq!(
                dev.bot.dev.ranges,
                [
                    (write, block * per_block, 65536),
                    (write, (block + 16) * per_block, 4096),
                    (read, block * per_block, 65536),
                    (read, (block + 16) * per_block, 4096),
                ]
            );
            assert_eq!(dev.read_blocks(dev.block_count(), &mut back), Err(HalError::InvalidArg));
            assert_eq!(dev.read_blocks(0, &mut back[..7]), Err(HalError::InvalidArg));
            dev.flush().unwrap();
            assert!(dev.bot.dev.events.ends_with(&[Command(0x35), Status(1), Command(3), Status(0)]));
            let mut disk = dev.into_inner();
            disk.wp = true;
            let mut dev = usb_msc_probe(disk).unwrap();
            assert!(dev.hw_write_protected());
            dev.set_writable(true);
            assert_eq!(dev.write_blocks(0, &bytes), Err(HalError::Unsupported));
        }
        for sector in [0, 511, 768, 8192] {
            assert!(matches!(usb_msc_probe(Disk::new(sector, 512)), Err(HalError::Unsupported)));
        }
    }

    #[test]
    fn msc_bot_stall_check_condition_and_phase_error_reset_recovery() {
        let mut dev = usb_msc_probe(Disk::new(512, 128)).unwrap();
        dev.set_writable(true);
        let mut block = [0; STORE_BLOCK_SIZE];
        for (ep, op) in [(INPUT, 0x28), (OUTPUT, 0x2a)] {
            dev.bot.dev.events.clear();
            dev.bot.dev.fault = Fault::Data;
            let result = if ep == INPUT { dev.read_blocks(0, &mut block) } else { dev.write_blocks(0, &block) };
            assert_eq!(result, Err(HalError::Io));
            assert_eq!(dev.bot.dev.events, [Command(op), Halt(ep), Clear(ep), Status(1), Command(3), Status(0)]);
        }
        dev.bot.dev.events.clear();
        dev.bot.dev.fault = Fault::CswStalls(1);
        dev.read_blocks(0, &mut block).unwrap();
        assert_eq!(dev.bot.dev.events, [Command(0x28), Halt(INPUT), Clear(INPUT), Status(0)]);
        for fault in
            [Fault::Cbw, Fault::CswStalls(2), Fault::Tag, Fault::Signature, Fault::Phase, Fault::Residue, Fault::Short]
        {
            dev.bot.dev.events.clear();
            dev.bot.dev.fault = fault;
            assert_eq!(dev.read_blocks(0, &mut block), Err(HalError::Io));
            assert!(dev.bot.dev.events.ends_with(&[Reset, Clear(INPUT), Clear(OUTPUT)]));
            dev.read_blocks(0, &mut block).unwrap();
        }
        dev.bot.dev.fault = Fault::Phase;
        dev.bot.dev.fail_clear = Some(OUTPUT);
        assert_eq!(dev.read_blocks(0, &mut block), Err(HalError::Io));
        dev.bot.dev.events.clear();
        dev.read_blocks(0, &mut block).unwrap();
        assert_eq!(dev.bot.dev.events, [Reset, Clear(INPUT), Clear(OUTPUT), Command(0x28), Status(0)]);
    }

    #[test]
    fn msc_mounts_makepad_store_read_only_over_usb_block_device() {
        let mut dev = usb_msc_probe(Disk::new(512, 512)).unwrap();
        dev.set_writable(true);
        let mut work = vec![0; workspace_len(dev.block_count())];
        let payload_block = {
            let mut store = Store::format(&mut dev, &mut work).unwrap();
            store.put_kv(b"/boot", b"workstation").unwrap();
            store.put_kv(b"/type", b"usb").unwrap();
            store.commit().unwrap();
            store.stat_kv(b"/boot").unwrap().unwrap().start_block
        };
        let mut dev = usb_msc_probe(dev.into_inner()).unwrap();
        dev.bot.dev.events.clear();
        {
            let mut store = Store::mount(&mut dev, &mut work).unwrap();
            let mut out = [0; 16];
            for (key, value) in [(b"/boot", &b"workstation"[..]), (b"/type", &b"usb"[..])] {
                let n = store.get_kv(key, &mut out).unwrap();
                assert_eq!(&out[..n], value);
            }
            assert_eq!(store.put_kv(b"/new", b"x"), Err(HalError::Unsupported));
        }
        assert!(!dev.bot.dev.events.iter().any(|e| matches!(e, Command(0x2a | 0x8a))));
        dev.bot.dev.storage.get_mut(&(payload_block * 8)).unwrap()[0] ^= 1;
        let mut store = Store::mount(&mut dev, &mut work).unwrap();
        assert_eq!(store.get_kv(b"/boot", &mut [0; 16]), Err(HalError::Corrupt));
    }
}
