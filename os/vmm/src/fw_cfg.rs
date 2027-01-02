//! The firmware configuration device (`fw_cfg`): how a UEFI firmware for virtual machines learns
//! what machine it runs on.
//!
//! A 16-bit selector at port `0x510` picks an item, whose bytes come one by one from port
//! `0x511` or in one go through the DMA registers at `0x514`. Items are numbered; files are
//! numbered items that the directory names. The guest can write none of them.
//!
//! The directory, the DMA registers and the DMA record are big-endian, numbered items are
//! little-endian.

use crate::guest_mem::GuestMemory;
use crate::snapshot::{save_bytes, save_count, SaveState, SnapError, StateReader};

pub const SELECTOR_PORT: u16 = 0x510;
pub const DATA_PORT: u16 = 0x511;
pub const DMA_PORT: u16 = 0x514;

pub const SIGNATURE: u16 = 0x00;
pub const INTERFACE: u16 = 0x01;
pub const UUID: u16 = 0x02;
pub const RAM_SIZE: u16 = 0x03;
pub const CPU_COUNT: u16 = 0x05;
pub const MAX_CPUS: u16 = 0x0F;
pub const DIRECTORY: u16 = 0x19;
const FIRST_FILE: u16 = 0x20;

/// Selected ports and DMA both work.
const TRADITIONAL_AND_DMA: u32 = 0b11;

const DMA_ERROR: u32 = 1 << 0;
const DMA_READ: u32 = 1 << 1;
const DMA_SKIP: u32 = 1 << 2;
const DMA_SELECT: u32 = 1 << 3;
const DMA_WRITE: u32 = 1 << 4;

/// Limits on a saved device.
const MAX_ITEMS: usize = 256;
const MAX_ITEM: usize = 16 << 20;
const MAX_NAME: usize = 55;

#[derive(Debug, PartialEq, Eq)]
struct Item {
    key: u16,
    /// Empty for an item that is not a file.
    name: String,
    data: Vec<u8>,
}

pub struct FwCfg {
    items: Vec<Item>,
    /// The selected item's place in `items`. A key nobody has reads as zeros.
    selected: Option<usize>,
    offset: usize,
    /// The upper half of the DMA record's address, until the lower half starts the transfer.
    dma_high: u32,
    mem: GuestMemory,
}

impl Default for FwCfg {
    fn default() -> Self {
        Self::new()
    }
}

impl FwCfg {
    pub fn new() -> Self {
        let mut this = Self { items: Vec::new(), selected: None, offset: 0, dma_high: 0, mem: GuestMemory::new() };
        this.set(SIGNATURE, b"QEMU".to_vec());
        this.set(INTERFACE, TRADITIONAL_AND_DMA.to_le_bytes().to_vec());
        this.set(DIRECTORY, 0u32.to_be_bytes().to_vec());
        this.select(SIGNATURE);
        this
    }

    pub fn handles_port(port: u16) -> bool {
        matches!(port, SELECTOR_PORT | DATA_PORT) || (DMA_PORT..DMA_PORT + 8).contains(&port)
    }

    /// Gives DMA transfers the guest's RAM.
    pub fn connect(&mut self, mem: &mut GuestMemory) {
        self.mem = mem.shared_view();
    }

    /// Sets a numbered item.
    pub fn set(&mut self, key: u16, data: Vec<u8>) {
        match self.items.iter_mut().find(|item| item.key == key) {
            Some(item) => item.data = data,
            None => self.items.push(Item { key, name: String::new(), data }),
        }
    }

    /// Sets a file. It keeps its key when its contents change. Names have at most 55 bytes.
    pub fn set_file(&mut self, name: &str, data: Vec<u8>) {
        debug_assert!((1..=MAX_NAME).contains(&name.len()));
        match self.items.iter_mut().find(|item| item.name == name) {
            Some(item) => item.data = data,
            None => {
                let key = FIRST_FILE + self.files().count() as u16;
                self.items.push(Item { key, name: name.into(), data });
            }
        }
        let mut directory = (self.files().count() as u32).to_be_bytes().to_vec();
        for file in self.files() {
            directory.extend((file.data.len() as u32).to_be_bytes());
            directory.extend(file.key.to_be_bytes());
            directory.extend([0; 2]);
            directory.extend(file.name.bytes().chain(std::iter::repeat(0)).take(MAX_NAME + 1));
        }
        self.set(DIRECTORY, directory);
    }

    fn files(&self) -> impl Iterator<Item = &Item> {
        self.items.iter().filter(|item| !item.name.is_empty())
    }

    fn select(&mut self, key: u16) {
        self.selected = self.items.iter().position(|item| item.key == key);
        self.offset = 0;
    }

    /// The selected item's bytes from the read position on.
    fn rest(&self) -> &[u8] {
        self.selected.and_then(|at| self.items[at].data.get(self.offset..)).unwrap_or_default()
    }

    pub fn pio_read(&mut self, port: u16, size: u8) -> u32 {
        match (port, size) {
            (DATA_PORT, 1) => {
                let byte = self.rest().first().copied().unwrap_or(0);
                self.offset = self.offset.saturating_add(1);
                byte.into()
            }
            // The DMA registers read as a signature.
            (DMA_PORT, 4) => u32::from_le_bytes(*b"QEMU"),
            (p, 4) if p == DMA_PORT + 4 => u32::from_le_bytes(*b" CFG"),
            _ => u32::MAX,
        }
    }

    pub fn pio_write(&mut self, port: u16, size: u8, value: u32) {
        match (port, size) {
            (SELECTOR_PORT, 2) => self.select(value as u16),
            (DMA_PORT, 4) => self.dma_high = value.swap_bytes(),
            (p, 4) if p == DMA_PORT + 4 => {
                let record = u64::from(std::mem::take(&mut self.dma_high)) << 32 | u64::from(value.swap_bytes());
                self.transfer(record);
            }
            _ => {}
        }
    }

    /// Runs the DMA record at `record`: control, length and address. The control word then
    /// holds the outcome. A record outside RAM has no place for one.
    fn transfer(&mut self, record: u64) {
        let mut bytes = [0; 16];
        if self.mem.read_bytes(record, &mut bytes).is_err() {
            return;
        }
        let word = |at: usize| u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
        let (control, len) = (word(0), word(4));
        let address = u64::from(word(8)) << 32 | u64::from(word(12));
        if control & DMA_SELECT != 0 {
            self.select((control >> 16) as u16);
        }
        // Nothing can be written, not even as part of a read.
        let done = control & DMA_WRITE == 0 && (control & DMA_READ == 0 || self.copy_out(address, len));
        if done && control & (DMA_READ | DMA_SKIP) != 0 {
            self.offset = self.offset.saturating_add(len as usize);
        }
        let _ = self.mem.write_bytes(record, &if done { 0 } else { DMA_ERROR }.to_be_bytes());
    }

    /// Copies `len` bytes into guest RAM, zeros after the item's end. False if they do not fit
    /// in one RAM slot, so the guest can have no more than its own RAM cleared.
    fn copy_out(&mut self, address: u64, len: u32) -> bool {
        if len == 0 {
            return true;
        }
        if !self.mem.contains(address, len.into()) {
            return false;
        }
        let copied = self.rest().len().min(len as usize);
        let rest = self.selected.and_then(|at| self.items[at].data.get(self.offset..)).unwrap_or_default();
        self.mem.write_bytes(address, &rest[..copied]).is_ok()
            && self.mem.fill(address + copied as u64, u64::from(len) - copied as u64, 0).is_ok()
    }
}

impl SaveState for FwCfg {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        save_count(out, self.items.len())?;
        for item in &self.items {
            item.key.save(out)?;
            save_bytes(out, item.name.as_bytes())?;
            save_bytes(out, &item.data)?;
        }
        self.selected.map(|at| at as u32).save(out)?;
        (self.offset as u64).save(out)?;
        self.dma_high.save(out)
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        self.items.clear();
        for _ in 0..r.count(MAX_ITEMS)? {
            let key = r.read()?;
            let name = std::str::from_utf8(r.bytes(MAX_NAME)?).map_err(|_| SnapError::Invalid)?.to_string();
            self.items.push(Item { key, name, data: r.bytes(MAX_ITEM)?.to_vec() });
        }
        self.selected = r.read::<Option<u32>>()?.map(|at| at as usize);
        self.offset = usize::try_from(r.read::<u64>()?).map_err(|_| SnapError::Invalid)?;
        self.dma_high.load(r)?;
        if self.selected.is_some_and(|at| at >= self.items.len()) {
            return Err(SnapError::Invalid);
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A guest that has only the ports: `port(port, size, Some(value))` writes, `None` reads.
    pub fn read_item(port: &mut dyn FnMut(u16, u8, Option<u32>) -> u32, key: u16, len: usize) -> Vec<u8> {
        port(SELECTOR_PORT, 2, Some(key.into()));
        (0..len).map(|_| port(DATA_PORT, 1, None) as u8).collect()
    }

    /// The key and size of every file.
    pub fn directory(port: &mut dyn FnMut(u16, u8, Option<u32>) -> u32) -> Vec<(String, u16, usize)> {
        let count = u32::from_be_bytes(read_item(port, DIRECTORY, 4).try_into().unwrap());
        read_item(port, DIRECTORY, 4 + 64 * count as usize)[4..].chunks(64).map(|entry| {
            let name = std::str::from_utf8(&entry[8..]).unwrap().trim_end_matches('\0').to_string();
            (name, u16::from_be_bytes([entry[4], entry[5]]), u32::from_be_bytes(entry[..4].try_into().unwrap()) as usize)
        }).collect()
    }

    pub fn record(control: u32, len: u32, address: u64) -> Vec<u8> {
        [&control.to_be_bytes()[..], &len.to_be_bytes(), &address.to_be_bytes()].concat()
    }

    fn device() -> (FwCfg, GuestMemory) {
        let mut mem = GuestMemory::new();
        mem.add_slot(0, Box::new(vec![0xEE; 0x4000])).unwrap();
        let mut cfg = FwCfg::new();
        cfg.set(CPU_COUNT, 3u16.to_le_bytes().to_vec());
        cfg.set_file("etc/one", b"first".to_vec());
        cfg.set_file("etc/two", (0..=255).collect());
        cfg.connect(&mut mem);
        (cfg, mem)
    }

    fn port(cfg: &mut FwCfg) -> impl FnMut(u16, u8, Option<u32>) -> u32 + '_ {
        |port, size, value| match value {
            Some(value) => {
                cfg.pio_write(port, size, value);
                0
            }
            None => cfg.pio_read(port, size),
        }
    }

    #[test]
    fn ports_select_items_and_name_files() {
        let (mut cfg, _) = device();
        let mut port = port(&mut cfg);
        assert_eq!(read_item(&mut port, SIGNATURE, 6), *b"QEMU\0\0", "zeros after the end");
        assert_eq!(read_item(&mut port, INTERFACE, 4), [3, 0, 0, 0]);
        assert_eq!(read_item(&mut port, CPU_COUNT, 2), [3, 0]);
        assert_eq!(read_item(&mut port, 0x7FFF, 2), [0, 0]);
        assert_eq!(directory(&mut port), [("etc/one".into(), 0x20, 5), ("etc/two".into(), 0x21, 256)]);
        assert_eq!(read_item(&mut port, 0x20, 5), *b"first");
        assert_eq!([port(DMA_PORT, 4, None), port(DMA_PORT + 4, 4, None)].map(u32::to_le_bytes).concat(), *b"QEMU CFG");
        drop(port);
        cfg.set_file("etc/one", b"changed".to_vec());
        assert_eq!(directory(&mut self::port(&mut cfg))[0], ("etc/one".into(), 0x20, 7));
    }

    #[test]
    fn dma_copies_skips_and_reports_errors() {
        let (mut cfg, mut mem) = device();
        let mut run = |cfg: &mut FwCfg, control, len, address| {
            mem.write_bytes(0x100, &record(control, len, address)).unwrap();
            cfg.pio_write(DMA_PORT, 4, 0);
            cfg.pio_write(DMA_PORT + 4, 4, 0x100u32.swap_bytes());
            let mut out = [0; 8];
            mem.read_bytes(0x1000, &mut out).unwrap();
            (mem.read_u32(0x100).unwrap().swap_bytes(), out)
        };
        assert_eq!(run(&mut cfg, 0x21 << 16 | DMA_SELECT | DMA_SKIP, 252, 0), (0, [0xEE; 8]));
        assert_eq!(run(&mut cfg, DMA_READ, 6, 0x1000), (0, [252, 253, 254, 255, 0, 0, 0xEE, 0xEE]));
        assert_eq!(run(&mut cfg, 0x20 << 16 | DMA_SELECT, 0, 0).0, 0);
        assert_eq!(run(&mut cfg, DMA_READ, 5, 0x1000).1[..5], *b"first");

        assert_eq!(run(&mut cfg, 0x20 << 16 | DMA_SELECT | DMA_WRITE, 4, 0x1000).0, DMA_ERROR);
        assert_eq!(run(&mut cfg, DMA_READ | DMA_WRITE, 2, 0x1000), (DMA_ERROR, *b"first\0\xEE\xEE"), "both ways at once");
        for (len, address) in [(8, 0x3FFC), (u32::MAX, 0), (8, u64::MAX - 3)] {
            assert_eq!(run(&mut cfg, DMA_READ, len, address).0, DMA_ERROR, "{address:#x}");
        }
        assert_eq!(cfg.pio_read(DATA_PORT, 1), b'f'.into(), "a failed read does not move on");
        cfg.pio_write(DMA_PORT + 4, 4, u32::MAX); // a record outside RAM
        assert_eq!(cfg.pio_read(DATA_PORT, 1), b'i'.into());
    }

    #[test]
    fn a_saved_device_continues_in_the_middle_of_a_file() {
        let (mut cfg, _) = device();
        cfg.pio_write(SELECTOR_PORT, 2, 0x20);
        cfg.pio_read(DATA_PORT, 1);
        cfg.pio_write(DMA_PORT, 4, 1);
        let mut copy = FwCfg::new();
        crate::snapshot::round_trip(&cfg, &mut copy);
        assert_eq!((copy.pio_read(DATA_PORT, 1), copy.dma_high), (b'i'.into(), 1 << 24));
        assert_eq!(copy.items, cfg.items);
        let mut saved = Vec::new();
        cfg.selected = Some(99);
        cfg.save(&mut saved).unwrap();
        assert_eq!(copy.load(&mut StateReader::new(&saved)), Err(SnapError::Invalid));
    }
}
