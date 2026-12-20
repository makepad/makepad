// SPDX-License-Identifier: MIT OR Apache-2.0
//! Only the checked compute encoder may append or patch instructions here.
use super::compute_regalloc::{Reg, Registers};
use apple_agx::apple9::{
    compute_isa::{Access, ComputeCapability as Cap, ComputeId, ComputeInstruction as Op,
        DeviceAddress, DeviceFormat, FloatOp, FloatType, validate_apple9_compute_stage},
    isa::{Apple9Bitop as Bit, Apple9Float2Op as Float, Apple9PredCond as Pred},
};

pub(super) type Result<T> = std::result::Result<T, super::CompileError>;

// Even a single body cannot exceed the entire 16 MiB per-tier compute
// arena in hal_agx. Stop expanding a range once publication is impossible.
const ARENA_BYTES: usize = 0x100_0000;

pub(super) struct Emitter {
    code: Vec<u8>,
    regs: Registers,
    pub zero: Reg,
}

impl Emitter {
    pub fn new() -> Result<Self> {
        let mut regs = Registers::default();
        let zero = regs.one()?;
        let mut e = Self { code: Vec::new(), regs, zero };
        e.emit(Op::Literal { dst: e.zero.id(), value: 0 })?;
        Ok(e)
    }

    fn emit(&mut self, op: Op) -> Result<()> {
        op.push(&mut self.code)?;
        if self.code.len() > ARENA_BYTES {
            return Err("Apple9 kernel exceeds the compute arena".into())
        }
        Ok(())
    }

    pub fn check_range(&self, count: u32) -> Result<()> {
        // Two bytes is the shortest possible instruction.
        if count as usize > (ARENA_BYTES - self.code.len()) / 2 {
            return Err("Apple9 counted loop exceeds the compute arena".into())
        }
        Ok(())
    }

    pub fn finish(mut self, count: usize) -> Result<(Vec<u8>, u32)> {
        Cap::DeviceFence.require()?;
        self.emit(Op::DeviceFence { wait_mask: 0 })?;
        self.emit(Op::Stop)?;
        validate_apple9_compute_stage(&self.code, count)?;
        Ok((self.code, self.regs.count()))
    }

    pub fn literal(&mut self, value: u32) -> Result<Reg> {
        let dst = self.regs.one()?;
        self.set(&dst, value)?;
        Ok(dst)
    }

    pub fn set(&mut self, dst: &Reg, value: u32) -> Result<()> {
        self.emit(Op::Literal { dst: dst.id(), value })
    }

    pub fn copy(&mut self, dst: &Reg, src: &Reg) -> Result<()> {
        if dst.id() == src.id() { return Ok(()) }
        self.emit(Op::Iadd { subtract: false, dst: dst.id(), a: src.src(), b: self.zero.src(),
            shift: 0, wait_mask: 0 })
    }

    pub fn snapshot(&mut self, src: &Reg) -> Result<Reg> {
        let dst = self.regs.one()?;
        self.copy(&dst, src)?;
        Ok(dst)
    }

    // Consume every async result before handing it to the caller. No outstanding
    // slot can cross a branch, a register reuse, the device drain or STOP.
    pub fn read_id(&mut self, id: ComputeId) -> Result<Reg> {
        Cap::ReadId(id).require()?;
        let dst = self.regs.one()?;
        self.emit(Op::ReadId { dst: dst.id(), id, slot: 1 })?;
        self.emit(Op::Wait(1))?;
        Ok(dst)
    }

    pub fn load(&mut self, address: DeviceAddress, format: DeviceFormat) -> Result<Vec<Reg>> {
        Cap::UniformDevice(Access::Load, format).require()?;
        let words = self.regs.span(format.registers())?;
        self.emit(Op::Load { dst: words[0].id(), address, format, index_live: true,
            slot: 1, has_next: false, wait_mask: 0 })?;
        self.emit(Op::Wait(1))?;
        Ok(words)
    }

    pub fn store(&mut self, address: DeviceAddress, format: DeviceFormat, words: &[Reg]) -> Result<()> {
        Cap::UniformDevice(Access::Store, format).require()?;
        if words.len() != usize::from(format.registers()) {
            return Err("Apple9 store width mismatch".into())
        }
        let packed;
        let data = if words.windows(2).all(|p| p[0].id() + 1 == p[1].id()) {
            words[0].id()
        } else {
            packed = self.regs.span(format.registers())?;
            for (dst, src) in packed.iter().zip(words) { self.copy(dst, src)?; }
            packed[0].id()
        };
        self.emit(Op::Store { data, address, format, release_index: false, wait_mask: 0 })
    }

    pub fn add(&mut self, a: &Reg, b: &Reg, subtract: bool, shift: u8) -> Result<Reg> {
        let dst = self.regs.one()?;
        self.emit(Op::Iadd { dst: dst.id(), a: a.src(), b: b.src(), subtract, shift, wait_mask: 0 })?;
        Ok(dst)
    }

    pub fn imad(&mut self, a: &Reg, b: &Reg, c: &Reg) -> Result<Reg> {
        let dst = self.regs.one()?;
        self.emit(Op::Imad { dst: dst.id(), a: a.src(), b: b.src(), c: c.src(), wait_mask: 0 })?;
        Ok(dst)
    }

    pub fn shift(&mut self, a: &Reg, right: bool, shift: u8) -> Result<Reg> {
        let dst = self.regs.one()?;
        self.emit(Op::Shift { dst: dst.id(), src: a.src(), right, shift, width: 0, wait_mask: 0 })?;
        Ok(dst)
    }

    pub fn bit(&mut self, op: Bit, a: &Reg, b: &Reg) -> Result<Reg> {
        let a = if a.id() >= 64 { self.snapshot(a)? } else { a.clone() };
        let b = if b.id() >= 64 { self.snapshot(b)? } else { b.clone() };
        let dst = self.regs.one()?;
        if dst.id() >= 64 { return Err("Apple9 compact bit operation needs a free low GPR".into()) }
        self.emit(Op::Bitop { op, dst: dst.id(), a: a.src(), b: b.src() })?;
        Ok(dst)
    }

    pub fn float(&mut self, op: FloatOp, a: &Reg, b: &Reg, c: Option<&Reg>) -> Result<Reg> {
        Cap::ScalarF32(op).require()?;
        let dst = self.regs.one()?;
        let (a, b) = (a.src(), b.src());
        let op = match op {
            FloatOp::Add => Float::Fadd,
            FloatOp::Sub => Float::Fsub,
            FloatOp::Mul => Float::Fmul,
            FloatOp::Fma => {
                let c = c.ok_or("missing FMA addend")?.src();
                self.emit(Op::Fma { dst: dst.id(), a, b, c, wait_slot: 0 })?;
                return Ok(dst)
            }
        };
        self.emit(Op::Float { op, dst: dst.id(), a, b, wait_slot: 0 })?;
        Ok(dst)
    }

    pub fn half(&mut self, src: &Reg, widen: bool, high: bool) -> Result<Reg> {
        use FloatType::{F16, F32};
        let (from, to) = if widen { (F16, F32) } else { (F32, F16) };
        Cap::Convert { from, to }.require()?;
        let dst = self.regs.one()?;
        self.emit(Op::HalfConvert { dst: dst.id(), src: src.src(), widen, high, wait_slot: 0 })?;
        Ok(dst)
    }

    pub fn guard(&mut self, cond: Pred, a: &Reg, b: &Reg, invert: bool) -> Result<usize> {
        self.emit(Op::Compare { cond, bank: 0, invert, a: a.src(), b: b.src(), wait_slot: 0 })?;
        self.emit(Op::Push { bank: 0, invert: false, wait_mask: 0 })?;
        let at = self.code.len();
        self.emit(Op::JumpNone { displacement: 0, wait_mask: 0 })?;
        Ok(at)
    }

    pub fn when(&mut self, test: &Reg, invert: bool) -> Result<usize> {
        self.guard(Pred::Ugt, test, &self.zero.clone(), invert)
    }

    pub fn end(&mut self, at: usize) -> Result<()> {
        let displacement = (self.code.len() - at) as i64;
        let mut jump = Vec::new();
        Op::JumpNone { displacement, wait_mask: 0 }.push(&mut jump)?;
        self.code[at..at + jump.len()].copy_from_slice(&jump);
        self.emit(Op::Pop { wait_mask: 0 })
    }

    pub fn compare(&mut self, cond: Pred, a: &Reg, b: &Reg, invert: bool) -> Result<Reg> {
        let dst = self.literal(0)?;
        let at = self.guard(cond, a, b, invert)?;
        self.set(&dst, 1)?;
        self.end(at)?;
        Ok(dst)
    }
}
