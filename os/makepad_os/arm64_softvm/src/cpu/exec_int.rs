use super::{
    add_with_carry_32, add_with_carry_64, cond_holds,
    decode::{ones, transfer_format, ALU_CONTROL, LITERAL, PAIR, POST, PRE, REG_OFF, SF},
    exec_atomic, exec_sys,
    insn::{DecodedInsn, Op::*, DECODE_LINE_COST, INSNS_PER_PAGE},
    set_nz_32, set_nz_64, Cpu,
};
use crate::{
    bus::{Bus, MmioBus},
    ram::decode_code_inval,
    EntropySource, GuestRam, SoftVm, SoftVmError, StepOutcome, VmAuditRing, RAM_BASE, SLICE_QUANTUM,
};
use core::sync::atomic::{AtomicBool, Ordering};

enum InnerExit {
    ContinuePage,
    JumpOut { target: u64, charge_fault: bool },
    LazyDecode,
    Outcome(StepOutcome),
}

impl SoftVm {
    pub fn run(&mut self, budget: u64, stop_flag: &AtomicBool) -> StepOutcome {
        let cpu = &mut self.cpu;
        if cpu.halted {
            return StepOutcome::Halted;
        }
        let start = cpu.retired_insns;
        let mut remaining = budget;
        loop {
            if stop_flag.load(Ordering::Relaxed) {
                return StepOutcome::Stopped;
            }
            if remaining == 0 {
                return StepOutcome::BudgetExhausted { retired: cpu.retired_insns.wrapping_sub(start) };
            }
            if cpu.wfi {
                return StepOutcome::WaitingForInterrupt { wake_in_ns: None };
            }
            for entry in self.ram.drain_pending_code_inval() {
                let (pfn, line) = decode_code_inval(entry);
                self.cache.invalidate_line(pfn, line);
            }
            let fetch = if cpu.pstate_il {
                Err((0x0e, 0, None))
            } else if cpu.pc & 3 != 0 {
                Err((0x22, 0, Some(cpu.pc)))
            } else {
                self.ram.pa_to_pfn(cpu.pc).ok_or((if cpu.el == 0 { 0x20 } else { 0x21 }, 0x10, Some(cpu.pc)))
            };
            let pfn = match fetch {
                Ok(pfn) => pfn,
                Err((ec, iss, far)) => match cpu.take_sync_exception(ec, iss, far, cpu.pc, cpu.pc) {
                    Ok(target) => {
                        cpu.pc = target;
                        remaining -= 1;
                        continue;
                    }
                    Err(outcome) => return outcome,
                },
            };
            let page_base = cpu.pc & !4095;
            let mut idx = ((cpu.pc & 4095) >> 2) as usize;
            let slot = self.cache.get_or_alloc_slot(pfn as u32, &mut self.ram);
            if self.cache.slot_insns(slot)[idx].op == LazyDecode {
                self.cache.decode_line(slot, idx / 16, &self.ram);
                remaining = remaining.saturating_sub(DECODE_LINE_COST);
            }
            let page = self.cache.slot_insns(slot);
            let limit = remaining.min(SLICE_QUANTUM);
            let mut retired = 0;
            let exit = loop {
                if self.ram.has_pending_code_inval() || idx >= INSNS_PER_PAGE || retired == limit {
                    break InnerExit::ContinuePage;
                }
                let d = page[idx];
                if d.op == LazyDecode {
                    break InnerExit::LazyDecode;
                }
                let pc = page_base + (idx as u64) * 4;
                let flow = step(cpu, &mut self.ram, &mut self.bus, &mut self.audit, &mut *self.entropy, d, pc, retired);
                match flow {
                    Flow::Next => {
                        retired += 1;
                        idx += 1;
                    }
                    Flow::Branch(target) => {
                        retired += 1;
                        if target & !4095 != page_base || target & 3 != 0 {
                            break InnerExit::JumpOut { target, charge_fault: false };
                        }
                        idx = ((target & 4095) >> 2) as usize;
                    }
                    Flow::JumpOut { target, retired_insn } => {
                        retired += u64::from(retired_insn);
                        break InnerExit::JumpOut { target, charge_fault: !retired_insn };
                    }
                    Flow::Resample => {
                        retired += 1;
                        idx += 1;
                        break InnerExit::ContinuePage;
                    }
                    Flow::Exit(outcome, completed) => {
                        retired += u64::from(completed);
                        break InnerExit::Outcome(outcome);
                    }
                }
            };
            remaining -= retired;
            cpu.retired_insns = cpu.retired_insns.wrapping_add(retired);
            let ticks = retired + u64::from(cpu.insn_tick_rem);
            cpu.virtual_ticks = cpu.virtual_ticks.wrapping_add(ticks / 8);
            cpu.insn_tick_rem = (ticks % 8) as u8;
            match exit {
                InnerExit::ContinuePage | InnerExit::LazyDecode => cpu.pc = page_base.wrapping_add((idx as u64) * 4),
                InnerExit::JumpOut { target, charge_fault } => {
                    remaining -= u64::from(charge_fault);
                    cpu.pc = target;
                }
                InnerExit::Outcome(outcome) => return outcome,
            }
        }
    }
}

pub(super) enum Flow {
    JumpOut { target: u64, retired_insn: bool },
    Next,
    Branch(u64),
    Resample,
    Exit(StepOutcome, bool),
}

impl Cpu {
    fn exception_flow(&mut self, pc: u64, ec: u8, iss: u32, far: Option<u64>, elr: u64, retired_insn: bool) -> Flow {
        match self.take_sync_exception(ec, iss, far, elr, pc) {
            Ok(target) => Flow::JumpOut { target, retired_insn },
            Err(outcome) => Flow::Exit(outcome, retired_insn),
        }
    }

    pub(super) fn fault(&mut self, pc: u64, ec: u8, iss: u32, far: Option<u64>) -> Flow {
        self.exception_flow(pc, ec, iss, far, pc, false)
    }

    pub(super) fn data_abort(&mut self, pc: u64, addr: u64, write: bool, dfsc: u32) -> Flow {
        let ec = if self.el == 0 { 0x24 } else { 0x25 };
        self.fault(pc, ec, (u32::from(write) << 6) | (dfsc & 63), Some(addr))
    }

    pub(super) fn memory_error(&mut self, pc: u64, addr: u64, write: bool, error: SoftVmError) -> Flow {
        let far = if let SoftVmError::BusFault { pa, .. } = error { pa } else { addr };
        self.data_abort(pc, far, write, 0x10)
    }
}

fn step(
    cpu: &mut Cpu,
    ram: &mut GuestRam,
    bus: &mut MmioBus,
    audit: &mut VmAuditRing,
    entropy: &mut dyn EntropySource,
    d: DecodedInsn,
    pc: u64,
    retired: u64,
) -> Flow {
    let relative = pc.wrapping_add(d.imm);
    match d.op {
        Nop => {}
        B | Bl => {
            if d.op == Bl {
                cpu.set_x(30, pc.wrapping_add(4));
            }
            return Flow::Branch(relative);
        }
        Br | Blr | Ret => {
            let target = cpu.x(d.rn);
            if d.op == Blr {
                cpu.set_x(30, pc.wrapping_add(4));
            }
            return Flow::Branch(target);
        }
        BCond => {
            if cond_holds(cpu.nzcv, d.rm) {
                return Flow::Branch(relative);
            }
        }
        Cbz32 | Cbnz32 | Cbz64 | Cbnz64 => {
            let zero = if matches!(d.op, Cbz32 | Cbnz32) { cpu.w(d.rn) == 0 } else { cpu.x(d.rn) == 0 };
            if zero == matches!(d.op, Cbz32 | Cbz64) {
                return Flow::Branch(relative);
            }
        }
        Tbz | Tbnz => {
            if (cpu.x(d.rn) & (1 << d.aux) == 0) == (d.op == Tbz) {
                return Flow::Branch(relative);
            }
        }
        Adr => cpu.set_x(d.rd, relative),
        Adrp => cpu.set_x(d.rd, (pc & !4095).wrapping_add(d.imm)),
        Hlt => {
            cpu.pc = pc.wrapping_add(4);
            cpu.halted = true;
            return Flow::Exit(StepOutcome::Halted, true);
        }
        Wfi if cpu.el == 0 && cpu.sctlr_el1 & (1 << 16) == 0 => return cpu.fault(pc, 1, 0, None),
        Wfi => {
            cpu.pc = pc.wrapping_add(4);
            cpu.wfi = true;
            return Flow::Exit(StepOutcome::WaitingForInterrupt { wake_in_ns: None }, true);
        }
        Svc => return cpu.exception_flow(pc, 0x15, d.imm as u32, None, pc.wrapping_add(4), true),
        Hvc if cpu.el == 1 => {
            cpu.exclusive.active = false;
            cpu.pc = pc.wrapping_add(4);
            return Flow::Exit(StepOutcome::Trapped { ec: 0x16, iss: d.imm as u32, pc }, true);
        }
        Brk => return cpu.fault(pc, 0x3c, d.imm as u32, None),
        Eret => return cpu.eret(pc),
        Ldadd64 | Cas64 | Swp64 => return exec_atomic::fast(cpu, ram, bus, d, pc),
        AtomicSlow => return exec_atomic::slow(cpu, ram, bus, d.aux, pc),
        MrsFast | MsrFast => return exec_sys::fast(cpu, d, pc, retired),
        SysSlow => return exec_sys::slow(cpu, ram, audit, entropy, d.aux, pc, retired),
        Ldr64 | Str64 | Ldr32 | Str32 | Ldrsw | Ldrh | Strh | Ldrsh64 | Ldrsh32 | Ldrb | Strb | Ldrsb64 | Ldrsb32
        | Ldp64 | Stp64 | LdpPre64 | StpPre64 | LdpPost64 | StpPost64 | Ldp32 | Stp32 | Ldur64 | Stur64 | Ldur32
        | Stur32 | LdrPrePost64 | StrPrePost64 | LdrReg64 | StrReg64 | LdrReg32 | StrReg32 => {
            return transfer(cpu, ram, bus, d, pc, d.aux);
        }
        LdrSlow | StrSlow | LdpStpSlow | LdrLitSlow => return transfer_slow(cpu, ram, bus, d, pc),
        Hvc | Undef | LazyDecode | SimdLd1 | SimdSt1 | SimdMovi | SimdCmeq | FpSlow | SimdIntSlow | SimdFpSlow => {
            return cpu.fault(pc, 0, 0, None);
        }
        _ => return alu(cpu, d, pc),
    }
    Flow::Next
}

#[inline(never)]
fn transfer_slow(cpu: &mut Cpu, ram: &mut GuestRam, bus: &mut MmioBus, d: DecodedInsn, pc: u64) -> Flow {
    transfer(cpu, ram, bus, d, pc, transfer_format(d.aux))
}

fn extend(value: u64, option: u32) -> u64 {
    match option {
        0 => value as u8 as u64,
        1 => value as u16 as u64,
        2 => value as u32 as u64,
        4 => value as i8 as u64,
        5 => value as i16 as u64,
        6 => value as i32 as u64,
        _ => value,
    }
}

/// One guest memory access. RAM pair writes validate the whole range before changing either element.
pub(super) struct Access {
    pub addr: u64,
    pub size: usize,
    pub pair: bool,
}

impl Access {
    pub fn len(&self) -> usize {
        if self.pair {
            self.size * 2
        } else {
            self.size
        }
    }

    pub fn read(&self, ram: &GuestRam, bus: &mut MmioBus, for_write: bool) -> Result<u128, SoftVmError> {
        let len = self.len();
        if self.addr < RAM_BASE {
            MmioBus::check_range(self.addr, len, for_write)?;
            let mask = ones(self.size as u32 * 8);
            let low = bus.read(self.addr, self.size)? & mask;
            let high = if self.pair { bus.read(self.addr + self.size as u64, self.size)? & mask } else { 0 };
            Ok(u128::from(low) | (u128::from(high) << (self.size * 8)))
        } else {
            let mut bytes = [0; 16];
            ram.read_bytes(self.addr, &mut bytes[..len])?;
            Ok(u128::from_le_bytes(bytes))
        }
    }

    pub fn write(&self, ram: &mut GuestRam, bus: &mut MmioBus, value: u128) -> Result<bool, SoftVmError> {
        let len = self.len();
        if self.addr < RAM_BASE {
            MmioBus::check_range(self.addr, len, true)?;
            let mask = ones(self.size as u32 * 8);
            let mut resample = bus.write(self.addr, self.size, value as u64 & mask)?;
            if self.pair {
                resample |=
                    bus.write(self.addr + self.size as u64, self.size, (value >> (self.size * 8)) as u64 & mask)?;
            }
            Ok(resample)
        } else {
            ram.write_bytes(self.addr, &value.to_le_bytes()[..len])?;
            Ok(false)
        }
    }

    pub fn pack(&self, first: u64, second: u64) -> u128 {
        let bits = self.size as u32 * 8;
        let mask = ones(bits);
        u128::from(first & mask) | (u128::from(second & mask) << bits)
    }
}

fn transfer(cpu: &mut Cpu, ram: &mut GuestRam, bus: &mut MmioBus, d: DecodedInsn, pc: u64, format: u32) -> Flow {
    let size = 1 << (format & 3);
    let kind = (format >> 2) & 3;
    let mode = (format >> 4) & 7;
    let pair = format & PAIR != 0;
    let base = if mode == LITERAL { pc } else { cpu.x(d.rn) };
    let offset = if mode == REG_OFF { extend(cpu.x(d.rm), (d.imm >> 8) as u32) << (d.imm & 3) } else { d.imm };
    let updated = base.wrapping_add(offset);
    let addr = if mode == POST { base } else { updated };
    let access = Access { addr, size, pair };
    if cpu.sctlr_el1 & 2 != 0 && addr & (size as u64 - 1) != 0 {
        return cpu.data_abort(pc, addr, kind == 0, 0x21);
    }
    let mut resample = false;
    if kind == 0 {
        let second = if pair { cpu.x(d.rm) } else { 0 };
        let value = access.pack(cpu.x(d.rd), second);
        match access.write(ram, bus, value) {
            Ok(wake) => resample = wake,
            Err(error) => return cpu.memory_error(pc, addr, true, error),
        }
    } else {
        let value = match access.read(ram, bus, false) {
            Ok(value) => value,
            Err(error) => return cpu.memory_error(pc, addr, false, error),
        };
        let unpack = |element: u64| {
            let unsigned = element & ones(size as u32 * 8);
            let signed = extend(unsigned, 4 + (format & 3));
            match kind {
                2 => signed,
                3 => signed as u32 as u64,
                _ => unsigned,
            }
        };
        cpu.set_x(d.rd, unpack(value as u64));
        if pair {
            cpu.set_x(d.rm, unpack((value >> (size * 8)) as u64));
        }
    }
    if matches!(mode, PRE | POST) {
        cpu.set_x(d.rn, updated);
    }
    if resample {
        Flow::Resample
    } else {
        Flow::Next
    }
}

fn shift(value: u64, tag: u32, amount: u32, wide: bool) -> u64 {
    match tag {
        0 => value << amount,
        1 => value >> amount,
        2 if wide => ((value as i64) >> amount) as u64,
        2 => ((value as i32) >> amount) as u32 as u64,
        _ if wide => value.rotate_right(amount),
        _ => (value as u32).rotate_right(amount) as u64,
    }
}

fn arithmetic(cpu: &mut Cpu, x: u64, y: u64, carry: bool, flags: bool, wide: bool) -> u64 {
    if !flags {
        return x.wrapping_add(y).wrapping_add(u64::from(carry));
    }
    let (result, nzcv) = if wide {
        add_with_carry_64(x, y, carry)
    } else {
        let (w, f) = add_with_carry_32(x as u32, y as u32, carry);
        (u64::from(w), f)
    };
    cpu.nzcv = nzcv;
    result
}

fn alu(cpu: &mut Cpu, d: DecodedInsn, pc: u64) -> Flow {
    let wide = d.aux & SF != 0;
    let aux = d.aux & !ALU_CONTROL;
    let bits = if wide { 64 } else { 32 };
    let mask = ones(bits);
    let x = cpu.x(d.rn) & mask;
    let y = cpu.x(d.rm) & mask;
    let old = cpu.x(d.rd) & mask;
    let carry = cpu.nzcv & (1 << 29) != 0;
    let result = match d.op {
        AddImm32 | AddImm64 | AddsImm32 | AddsImm64 | SubImm32 | SubImm64 | SubsImm32 | SubsImm64 | AddShift32
        | AddShift64 | AddsShift32 | AddsShift64 | SubShift32 | SubShift64 | SubsShift32 | SubsShift64 | AddExt32
        | AddExt64 | AddsExt32 | AddsExt64 | SubExt32 | SubExt64 | SubsExt32 | SubsExt64 | Adc32 | Adc64 | Adcs32
        | Adcs64 | Sbc32 | Sbc64 | Sbcs32 | Sbcs64 => {
            let rhs = match d.op {
                AddImm32 | AddImm64 | AddsImm32 | AddsImm64 | SubImm32 | SubImm64 | SubsImm32 | SubsImm64 => d.imm,
                AddShift32 | AddShift64 | AddsShift32 | AddsShift64 | SubShift32 | SubShift64 | SubsShift32
                | SubsShift64 => shift(y, aux >> 8, aux & 63, wide),
                AddExt32 | AddExt64 | AddsExt32 | AddsExt64 | SubExt32 | SubExt64 | SubsExt32 | SubsExt64 => {
                    extend(y, aux >> 8) << (aux & 7)
                }
                _ => y,
            };
            let sub = d.aux & (1 << 30) != 0;
            let flags = d.aux & (1 << 29) != 0;
            let cin = if matches!(d.op, Adc32 | Adc64 | Adcs32 | Adcs64 | Sbc32 | Sbc64 | Sbcs32 | Sbcs64) {
                carry
            } else {
                sub
            };
            arithmetic(cpu, x, if sub { !rhs } else { rhs }, cin, flags, wide)
        }
        AndImm32 | AndImm64 | OrrImm32 | OrrImm64 | EorImm32 | EorImm64 | AndsImm32 | AndsImm64 | AndShift32
        | AndShift64 | BicShift32 | BicShift64 | OrrShift32 | OrrShift64 | OrnShift32 | OrnShift64 | EorShift32
        | EorShift64 | EonShift32 | EonShift64 | AndsShift32 | AndsShift64 | BicsShift32 | BicsShift64 => {
            let rhs = match d.op {
                AndImm32 | AndImm64 | OrrImm32 | OrrImm64 | EorImm32 | EorImm64 | AndsImm32 | AndsImm64 => d.imm,
                _ => shift(y, aux >> 8, aux & 63, wide),
            };
            match d.op {
                OrrImm32 | OrrImm64 | OrrShift32 | OrrShift64 => x | rhs,
                OrnShift32 | OrnShift64 => x | !rhs,
                EorImm32 | EorImm64 | EorShift32 | EorShift64 => x ^ rhs,
                EonShift32 | EonShift64 => x ^ !rhs,
                BicShift32 | BicShift64 => x & !rhs,
                AndImm32 | AndImm64 | AndShift32 | AndShift64 => x & rhs,
                _ => {
                    let v = x & if matches!(d.op, BicsShift32 | BicsShift64) { !rhs } else { rhs };
                    cpu.nzcv = if wide { set_nz_64(v) } else { set_nz_32(v as u32) };
                    v
                }
            }
        }
        Movz32 | Movz64 => d.imm,
        Movn32 | Movn64 => !d.imm,
        Movk32 | Movk64 => (old & !(0xffffu64 << aux)) | d.imm,
        Sbfm32 | Sbfm64 | Bfm32 | Bfm64 | Ubfm32 | Ubfm64 => {
            let top = ones((aux >> 12) + 1);
            let field = top & d.imm;
            let bot = shift(x, 3, aux & 63, wide) & field;
            match d.op {
                Bfm32 | Bfm64 => (old & !field) | bot,
                Sbfm32 | Sbfm64 if (x >> ((aux >> 6) & 63)) & 1 != 0 => !top | bot,
                _ => bot,
            }
        }
        Extr32 | Extr64 => {
            if d.imm == 0 {
                y
            } else {
                (x << (bits as u64 - d.imm)) | (y >> d.imm)
            }
        }
        CcmpReg32 | CcmpReg64 | CcmpImm32 | CcmpImm64 | CcmnReg32 | CcmnReg64 | CcmnImm32 | CcmnImm64 => {
            if cond_holds(cpu.nzcv, aux as u8) {
                let rhs =
                    if matches!(d.op, CcmpImm32 | CcmpImm64 | CcmnImm32 | CcmnImm64) { u64::from(d.rm) } else { y };
                let sub = matches!(d.op, CcmpImm32 | CcmpImm64 | CcmpReg32 | CcmpReg64);
                arithmetic(cpu, x, if sub { !rhs } else { rhs }, sub, true, wide);
            } else {
                cpu.nzcv = d.imm as u32;
            }
            return Flow::Next;
        }
        Csel32 | Csel64 | Csinc32 | Csinc64 | Csinv32 | Csinv64 | Csneg32 | Csneg64 => {
            if cond_holds(cpu.nzcv, aux as u8) {
                x
            } else {
                match d.op {
                    Csinc32 | Csinc64 => y.wrapping_add(1),
                    Csinv32 | Csinv64 => !y,
                    Csneg32 | Csneg64 => y.wrapping_neg(),
                    _ => y,
                }
            }
        }
        Udiv32 | Udiv64 => x.checked_div(y).unwrap_or(0),
        Sdiv64 => {
            if y == 0 {
                0
            } else {
                (x as i64).wrapping_div(y as i64) as u64
            }
        }
        Sdiv32 => {
            if y == 0 {
                0
            } else {
                (x as i32).wrapping_div(y as i32) as u64
            }
        }
        Lslv32 | Lslv64 => x << (y & (bits - 1) as u64),
        Lsrv32 | Lsrv64 => x >> (y & (bits - 1) as u64),
        Asrv32 | Asrv64 => shift(x, 2, y as u32 & (bits - 1), wide),
        Rorv32 | Rorv64 => shift(x, 3, y as u32 & (bits - 1), wide),
        Rbit64 => x.reverse_bits(),
        Rbit32 => (x as u32).reverse_bits() as u64,
        Rev16In32 | Rev16In64 => ((x & 0x00ff00ff00ff00ff) << 8) | ((x >> 8) & 0x00ff00ff00ff00ff),
        Rev32 => (x as u32).swap_bytes() as u64,
        Rev32In64 => x.swap_bytes().rotate_left(32),
        Rev64 => x.swap_bytes(),
        Clz64 => x.leading_zeros() as u64,
        Clz32 => (x as u32).leading_zeros() as u64,
        Cls64 => ((if (x as i64) < 0 { !x } else { x }).leading_zeros() - 1) as u64,
        Cls32 => ((if (x as i32) < 0 { !(x as u32) } else { x as u32 }).leading_zeros() - 1) as u64,
        Smulh => ((i128::from(x as i64) * i128::from(y as i64)) >> 64) as u64,
        Umulh => ((u128::from(x) * u128::from(y)) >> 64) as u64,
        Madd32 | Madd64 | Msub32 | Msub64 | Smaddl | Smsubl | Umaddl | Umsubl => {
            let product = match d.op {
                Smaddl | Smsubl => (i64::from(x as i32) * i64::from(y as i32)) as u64,
                Umaddl | Umsubl => u64::from(x as u32) * u64::from(y as u32),
                _ => x.wrapping_mul(y),
            };
            let a = cpu.x(aux as u8);
            if matches!(d.op, Msub32 | Msub64 | Smsubl | Umsubl) {
                a.wrapping_sub(product)
            } else {
                a.wrapping_add(product)
            }
        }
        _ => return cpu.fault(pc, 0, 0, None),
    };
    cpu.set_x(d.rd, result & mask);
    Flow::Next
}
