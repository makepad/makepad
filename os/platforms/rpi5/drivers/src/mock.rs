use core::cell::{Cell, RefCell};
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use makepad_os_core::hal::HalError;
use std::{collections::BTreeMap, rc::Rc, vec, vec::Vec};

#[derive(Default)]
pub(crate) struct Timer(pub Cell<u64>);

impl Clock for Timer {
    fn now_ns(&self) -> u64 { self.0.get() }
    fn wait(&self, ns: u64) { self.0.set(self.0.get() + ns) }
}

#[derive(Default)]
pub(crate) struct Regs {
    words: RefCell<BTreeMap<u32, u32>>,
    pub writes: RefCell<Vec<(u32, u32)>>,
    pub masks: RefCell<BTreeMap<u32, u32>>,
}

impl Regs {
    pub fn set(&self, off: u32, value: u32) {
        self.words.borrow_mut().insert(off, value);
    }
}

impl Mmio for Regs {
    fn r8(&self, off: u32) -> u8 { (self.r32(off & !3) >> (8 * (off & 3))) as u8 }
    fn r16(&self, off: u32) -> u16 { (self.r32(off & !3) >> (8 * (off & 2))) as u16 }
    fn r32(&self, off: u32) -> u32 {
        assert_eq!(off & 3, 0);
        *self.words.borrow().get(&off).unwrap_or(&0)
    }
    fn w8(&self, _: u32, _: u8) { panic!("unexpected byte write") }
    fn w16(&self, off: u32, v: u16) {
        let shift = (off & 2) * 8;
        self.w32(off & !3, (self.r32(off & !3) & !(0xffff << shift)) | u32::from(v) << shift);
    }
    fn w32(&self, off: u32, v: u32) {
        assert_eq!(off & 3, 0);
        self.writes.borrow_mut().push((off, v));
        let mask = self.masks.borrow().get(&off).copied().unwrap_or(u32::MAX);
        self.set(off, (self.r32(off) & !mask) | (v & mask));
    }
}

#[derive(Clone)]
pub(crate) struct Buffer {
    pa: u64,
    data: Rc<RefCell<Vec<u8>>>,
}

impl DmaMem for Buffer {
    fn bus(&self) -> u64 { self.pa }
    fn len(&self) -> usize { self.data.borrow().len() }
    fn read(&self, off: usize, dst: &mut [u8]) {
        dst.copy_from_slice(&self.data.borrow()[off..off + dst.len()]);
    }
    fn write(&self, off: usize, src: &[u8]) {
        self.data.borrow_mut()[off..off + src.len()].copy_from_slice(src);
    }
    fn r32(&self, off: usize) -> u32 {
        u32::from_le_bytes(self.data.borrow()[off..off + 4].try_into().unwrap())
    }
    fn r64(&self, off: usize) -> u64 {
        u64::from_le_bytes(self.data.borrow()[off..off + 8].try_into().unwrap())
    }
    fn w32(&self, off: usize, v: u32) { self.write(off, &v.to_le_bytes()); }
    fn w64(&self, off: usize, v: u64) { self.write(off, &v.to_le_bytes()); }
}

pub(crate) struct Pool {
    next: u64,
    pub buffers: Vec<Buffer>,
    pub freed: Vec<u64>,
}

impl Pool {
    pub fn new(start: u64) -> Self {
        Self { next: start, buffers: Vec::new(), freed: Vec::new() }
    }
}

impl DmaAlloc for Pool {
    type Buf = Buffer;
    fn alloc(&mut self, bytes: usize, below_4g: bool) -> Result<Buffer, HalError> {
        let len = bytes.next_multiple_of(4096);
        let end = self.next.checked_add(len as u64).ok_or(HalError::OutOfMemory)?;
        if below_4g && end > 1 << 32 {
            return Err(HalError::OutOfMemory);
        }
        let buf = Buffer { pa: self.next, data: Rc::new(RefCell::new(vec![0; len])) };
        self.next = end;
        self.buffers.push(buf.clone());
        Ok(buf)
    }

    fn free(&mut self, buf: Buffer) {
        assert!(!self.freed.contains(&buf.pa));
        self.freed.push(buf.pa);
    }
}
