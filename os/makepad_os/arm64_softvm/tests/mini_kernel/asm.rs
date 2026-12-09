use alloc::vec::Vec;
use crate::test_asm::*;
use makepad_os_arm64_softvm::{boot::KERNEL_PA, RAM_BASE};

// Physical layout of the linked Image and the guest's initially zero BSS.
pub const VECTORS: u64 = KERNEL_PA + 0x10000;
pub const DATA: u64 = KERNEL_PA + 0x20000;
pub const L1: u64 = RAM_BASE + 0x100000;
pub const L2: u64 = L1 + 0x1000;
pub const L3: u64 = L2 + 0x1000;
pub const RO_PAGE: u64 = RAM_BASE + 0x400000;
pub const BLOCK: u64 = RAM_BASE + 0x600000;
pub const OTHER_BLOCK: u64 = RAM_BASE + 0x800000;
pub const RECORD: u64 = RAM_BASE + 0x110000;
pub const PAGE_FLAGS: u64 = 3 | (1 << 10) | (1 << 6) | (1 << 2);
pub const BLOCK_FLAGS: u64 = PAGE_FLAGS ^ 2;
pub const BANNER: &[u8] = b"S5 EL1\n";
pub const HVC0: &[u8] = b"hello hvc0\n";
pub const CONTENT: &[u8] = b"kernel wrote this\n";

pub struct Code {
    pub a: Asm,
    pub fail: Label,
}

impl Code {
    pub fn new() -> Self {
        let mut a = Asm::new();
        let fail = a.label();
        Self { a, fail }
    }
    pub fn emit(&mut self, w: u32) { self.a.emit(w); }
    pub fn label(&mut self) -> Label { self.a.label() }
    pub fn bind(&mut self, l: Label) { self.a.bind(l).unwrap(); }
    pub fn branch(&mut self, op: Relative, l: Label) { self.a.relative(op, l); }
    pub fn imm(&mut self, r: u8, value: u64) {
        self.emit(mov_wide(Width::X, MoveWide::Movz, r, value as u16, 0));
        for h in 1..4 {
            let part = (value >> (16 * h)) as u16;
            if part != 0 { self.emit(mov_wide(Width::X, MoveWide::Movk, r, part, h)); }
        }
    }
    pub fn add(&mut self, dst: u8, base: u8, n: u16) {
        self.emit(add_imm(Width::X, AddSub::Add, dst, base, n, false));
    }
    pub fn cmp(&mut self, a: u8, b: u8) {
        self.emit(add_shift(Width::X, AddSub::Subs, 31, a, b, Shift::Lsl, 0));
    }
    pub fn expect(&mut self, r: u8, expected: u64) {
        self.imm(11, expected);
        self.cmp(r, 11);
        self.branch(Relative::Cond(1), self.fail);
    }
    pub fn read(&mut self, addr: u64, op: Transfer, r: u8) {
        self.imm(10, addr);
        self.emit(scaled(op, r, 10, 0));
    }
    pub fn store(&mut self, addr: u64, op: Transfer, r: u8) {
        self.imm(10, addr);
        self.emit(scaled(op, r, 10, 0));
    }
    pub fn write(&mut self, addr: u64, op: Transfer, value: u64) {
        self.imm(9, value);
        self.store(addr, op, 9);
    }
    pub fn sysreg(&mut self, key: SysReg, value: u64) {
        self.imm(9, value);
        self.emit(msr(key, 9));
    }
    pub fn finish(mut self, address: u64) -> Vec<u8> {
        self.bind(self.fail);
        self.emit(0xd440_0000); // HLT: the host reports PC, ESR and FAR.
        self.a.finish(address).unwrap()
    }
}

// Statically linked request structs, control messages and byte strings. The
// guest owns all descriptor publication and fills runtime inode/handle fields.
#[derive(Default)]
pub struct Data(pub Vec<u8>);
impl Data {
    pub fn add(&mut self, bytes: &[u8]) -> u64 {
        self.0.resize(self.0.len().next_multiple_of(8), 0);
        let addr = DATA + self.0.len() as u64;
        self.0.extend_from_slice(bytes);
        addr
    }
}
