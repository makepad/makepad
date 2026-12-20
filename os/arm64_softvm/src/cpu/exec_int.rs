use super::{
    add_with_carry_32, add_with_carry_64, cond_holds,
    decode::{ones, transfer_format, ALU_CONTROL, LITERAL, PAIR, POST, PRE, REG_OFF, SF},
    exec_atomic, exec_fp, exec_simd_fp, exec_simd_int, exec_simd_mem, exec_sys,
    insn::{DecodedInsn, Op::*, DECODE_LINE_COST, INSNS_PER_PAGE},
    mmu::{AccessKind, SoftTlb},
    set_nz_32, set_nz_64, Cpu, REG_SP,
};
use crate::{
    bus::{Bus, MmioBus},
    dev::psci,
    ram::decode_code_inval,
    EntropySource, GuestRam, SoftVm, StepOutcome, VmAuditRing, RAM_BASE, SLICE_QUANTUM,
};
use core::sync::atomic::{AtomicBool, Ordering};

enum InnerExit {
    ContinuePage,
    JumpOut { target: u64, charge_fault: bool },
    LazyDecode,
    Outcome(StepOutcome),
}

/// The memory side of one vCPU step: RAM, MMIO and the stage-1 TLB.
pub(super) struct Mem<'a> {
    pub ram: &'a mut GuestRam,
    pub bus: &'a mut MmioBus,
    pub mmu: &'a mut SoftTlb,
}

impl SoftVm {
    pub fn run(&mut self, budget: u64, stop_flag: &AtomicBool) -> StepOutcome {
        if self.cpu.halted {
            return StepOutcome::Halted;
        }
        let start = self.cpu.retired_insns;
        let mut remaining = budget;
        loop {
            if stop_flag.load(Ordering::Relaxed) {
                return StepOutcome::Stopped;
            }
            remaining = remaining.saturating_sub(self.bus.take_virtio_cost());
            let virtio_cost = if self.has_pending_virtio() && remaining > 0 {
                self.service_notified_virtio(&mut remaining)
            } else {
                0
            };
            self.sync_irq_lines();
            if self.cpu.wfi {
                // A pending interrupt wakes WFI even while PSTATE.I masks it.
                if self.bus.gic.irq_pending() {
                    self.cpu.wfi = false;
                } else if self.has_pending_virtio() {
                    if virtio_cost == 0 {
                        return StepOutcome::BudgetExhausted { retired: self.cpu.retired_insns.wrapping_sub(start) };
                    }
                    continue;
                } else {
                    let wake_in_ns = self.timer.next_deliverable_wake_in_ns(&self.cpu, &self.bus.gic);
                    return StepOutcome::WaitingForInterrupt { wake_in_ns };
                }
            }
            if remaining == 0 {
                return StepOutcome::BudgetExhausted { retired: self.cpu.retired_insns.wrapping_sub(start) };
            }
            let cpu = &mut self.cpu;
            if cpu.daif & (1 << 7) == 0 && self.bus.gic.irq_pending() {
                if cpu.vbar_el1 == 0 {
                    cpu.exclusive.active = false;
                    cpu.elr_el1 = cpu.pc;
                    return StepOutcome::Trapped { ec: 0xff, iss: self.bus.gic.hppir(), pc: cpu.pc };
                }
                cpu.pc = cpu.take_irq();
                remaining -= 1;
                continue;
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
                let ec = if cpu.el == 0 { 0x20 } else { 0x21 };
                match self.mmu.translate_fetch(cpu, &self.ram, cpu.pc) {
                    Ok(pa) => self.ram.pa_to_pfn(pa).ok_or((ec, 0x10, Some(cpu.pc))),
                    Err(fsc) => Err((ec, fsc, Some(cpu.pc))),
                }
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
            // The virtual page, tag bits included: any branch off it re-translates.
            let page_base = cpu.pc & !4095;
            let mut idx = ((cpu.pc & 4095) >> 2) as usize;
            let slot = self.cache.get_or_alloc_slot(pfn as u32, &mut self.ram);
            if self.cache.slot_insns(slot)[idx].op == LazyDecode {
                self.cache.decode_line(slot, idx / 16, &self.ram);
                remaining = remaining.saturating_sub(DECODE_LINE_COST);
            }
            let mut limit = remaining.min(SLICE_QUANTUM);
            if let Some(deadline) = self.timer.insns_until_next_deadline(cpu) {
                limit = limit.min(deadline);
            }
            let page = self.cache.slot_insns(slot);
            let mut mem = Mem { ram: &mut self.ram, bus: &mut self.bus, mmu: &mut self.mmu };
            let mut retired = 0;
            let exit = loop {
                if mem.ram.has_pending_code_inval() || idx >= INSNS_PER_PAGE || retired == limit {
                    break InnerExit::ContinuePage;
                }
                let d = page[idx];
                if d.op == LazyDecode {
                    break InnerExit::LazyDecode;
                }
                let pc = page_base + (idx as u64) * 4;
                let flow = step(cpu, &mut mem, &mut self.audit, &mut *self.entropy, d, pc, retired);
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

    pub(super) fn fp_trap(&mut self, pc: u64) -> Flow {
        self.fault(pc, 0x07, 0x01e0_0000, None)
    }

    pub(super) fn data_abort(&mut self, pc: u64, addr: u64, write: bool, dfsc: u32) -> Flow {
        let ec = if self.el == 0 { 0x24 } else { 0x25 };
        self.fault(pc, ec, (u32::from(write) << 6) | (dfsc & 63), Some(addr))
    }

    /// A synchronous external abort after translation. FAR_EL1 holds the VA.
    pub(super) fn memory_error(&mut self, pc: u64, va: u64, write: bool) -> Flow {
        self.data_abort(pc, va, write, 0x10)
    }

    /// SCTLR_EL1.SA (EL1) or SA0 (EL0) and an SP base off 16 bytes.
    pub(super) fn sp_misaligned(&self, base: u64) -> bool {
        let check = if self.el == 0 { 1 << 4 } else { 1 << 3 };
        self.sctlr_el1 & check != 0 && base & 15 != 0
    }

    pub(super) fn sp_alignment_fault(&mut self, pc: u64) -> Flow {
        self.fault(pc, 0x26, 0, None)
    }
}

fn step(
    cpu: &mut Cpu,
    mem: &mut Mem,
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
            return Flow::Branch(cpu.branch_target(relative));
        }
        Br | Blr | Ret => {
            let target = cpu.branch_target(cpu.x(d.rn));
            if d.op == Blr {
                cpu.set_x(30, pc.wrapping_add(4));
            }
            return Flow::Branch(target);
        }
        BCond => {
            if cond_holds(cpu.nzcv, d.rm) {
                return Flow::Branch(cpu.branch_target(relative));
            }
        }
        Cbz32 | Cbnz32 | Cbz64 | Cbnz64 => {
            let zero = if matches!(d.op, Cbz32 | Cbnz32) { cpu.w(d.rn) == 0 } else { cpu.x(d.rn) == 0 };
            if zero == matches!(d.op, Cbz32 | Cbz64) {
                return Flow::Branch(cpu.branch_target(relative));
            }
        }
        Tbz | Tbnz => {
            if (cpu.x(d.rn) & (1 << d.aux) == 0) == (d.op == Tbz) {
                return Flow::Branch(cpu.branch_target(relative));
            }
        }
        Adr => cpu.set_x(d.rd, relative),
        Adrp => cpu.set_x(d.rd, (pc & !4095).wrapping_add(d.imm)),
        Hlt if cpu.el == 0 => return cpu.fault(pc, 0, 0, None),
        Hlt => {
            cpu.pc = pc.wrapping_add(4);
            cpu.halted = true;
            return Flow::Exit(StepOutcome::Halted, true);
        }
        Wfi if cpu.el == 0 && cpu.sctlr_el1 & (1 << 16) == 0 => return cpu.fault(pc, 1, 0, None),
        Wfi => {
            // The outer loop commits ticks, then sleeps unless an IRQ is pending.
            cpu.wfi = true;
            return Flow::Resample;
        }
        Svc => return cpu.exception_flow(pc, 0x15, d.imm as u32, None, pc.wrapping_add(4), true),
        Hvc if cpu.el == 1 && d.imm == 0 => {
            if let Some(outcome) = psci::dispatch(cpu, pc) {
                return Flow::Exit(outcome, true);
            }
        }
        Hvc if cpu.el == 1 => {
            cpu.exclusive.active = false;
            cpu.pc = pc.wrapping_add(4);
            return Flow::Exit(StepOutcome::Trapped { ec: 0x16, iss: d.imm as u32, pc }, true);
        }
        Brk => return cpu.fault(pc, 0x3c, d.imm as u32, None),
        Eret => return cpu.eret(pc),
        Ldadd64 | Cas64 | Swp64 => return exec_atomic::fast(cpu, mem, d, pc),
        AtomicSlow => return exec_atomic::slow(cpu, mem, d.aux, pc),
        MrsFast | MsrFast => return exec_sys::fast(cpu, d, pc, retired),
        SysSlow => return exec_sys::slow(cpu, mem, audit, entropy, d.aux, pc, retired),
        Ldr64 | Str64 | Ldr32 | Str32 | Ldrsw | Ldrh | Strh | Ldrsh64 | Ldrsh32 | Ldrb | Strb | Ldrsb64 | Ldrsb32
        | Ldp64 | Stp64 | LdpPre64 | StpPre64 | LdpPost64 | StpPost64 | Ldp32 | Stp32 | Ldur64 | Stur64 | Ldur32
        | Stur32 | LdrPrePost64 | StrPrePost64 | LdrReg64 | StrReg64 | LdrReg32 | StrReg32 => {
            return transfer(cpu, mem, d, pc, d.aux, false);
        }
        LdrSlow | StrSlow | LdpStpSlow | LdrLitSlow => return transfer_slow(cpu, mem, d, pc),
        SimdLd1 | SimdSt1 => return exec_simd_mem::fast_ld_st1(cpu, mem, d, pc),
        FpSlow => return exec_fp::slow(cpu, mem, d, pc),
        SimdMovi => return exec_simd_int::fast_movi(cpu, d, pc),
        SimdCmeq => return exec_simd_int::fast_cmeq(cpu, d, pc),
        SimdIntSlow => return exec_simd_int::slow(cpu, d.aux, pc),
        SimdFpSlow => return exec_simd_fp::slow(cpu, d.aux, pc),
        Hvc | Undef | LazyDecode => return cpu.fault(pc, 0, 0, None),
        _ => return alu(cpu, d, pc),
    }
    Flow::Next
}

#[inline(never)]
fn transfer_slow(cpu: &mut Cpu, mem: &mut Mem, d: DecodedInsn, pc: u64) -> Flow {
    // LDTR/STTR keep their raw word: unscaled, immediate, bits 11:10 = 0b10.
    let unprivileged = matches!(d.op, LdrSlow | StrSlow) && d.aux & 0x3b20_0c00 == 0x3800_0800;
    transfer(cpu, mem, d, pc, transfer_format(d.aux), unprivileged)
}

pub(super) fn extend(value: u64, option: u32) -> u64 {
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

/// One guest memory access of `size` bytes, or two consecutive elements.
pub(super) struct Access {
    pub addr: u64,
    pub size: usize,
    pub pair: bool,
}

/// A translated access: one chunk per 4 KiB page touched, each `(va, pa, len)`
/// already permission- and range-checked.
pub(super) struct Plan {
    chunks: [(u64, u64, usize); 2],
    count: usize,
}

impl Plan {
    pub fn pa(&self) -> u64 {
        self.chunks[0].1
    }
}

/// The next MMIO transfer size at `pos` bytes into an access: a whole
/// element when it is aligned and inside this page, else one byte.
fn mmio_piece(pa: u64, pos: usize, left: usize, elem: usize) -> usize {
    let elem = elem.min(8); // The bus moves a Q element as two D transactions.
    if pos % elem == 0 && left >= elem && pa % elem as u64 == 0 {
        elem
    } else {
        1
    }
}

impl Access {
    pub fn len(&self) -> usize {
        if self.pair {
            self.size * 2
        } else {
            self.size
        }
    }

    pub fn plan(&self, cpu: &Cpu, mem: &mut Mem, kind: AccessKind, el: u8) -> Result<Plan, (u64, u32)> {
        plan_range(cpu, mem, self.addr, self.len(), kind, el)
    }

    pub fn load(&self, mem: &mut Mem, plan: &Plan) -> Result<u128, u64> {
        let mut bytes = [0; 16];
        load_bytes(mem, plan, self.size, &mut bytes)?;
        Ok(u128::from_le_bytes(bytes))
    }

    pub fn store(&self, mem: &mut Mem, plan: &Plan, value: u128) -> Result<bool, u64> {
        store_bytes(mem, plan, self.size, &value.to_le_bytes())
    }

    pub fn pack(&self, first: u64, second: u64) -> u128 {
        let bits = self.size as u32 * 8;
        let mask = ones(bits);
        u128::from(first & mask) | (u128::from(second & mask) << bits)
    }
}

/// Translate the complete transfer (at most 64 bytes) before any guest side effect.
pub(super) fn plan_range(cpu: &Cpu, mem: &mut Mem, addr: u64, len: usize, kind: AccessKind, el: u8) -> Result<Plan, (u64, u32)> {
    let first = len.min(4096 - (addr & 4095) as usize);
    let pages = [(addr, first), ((addr & !4095).wrapping_add(4096), len - first)];
    let mut plan = Plan { chunks: [(0, 0, 0); 2], count: 0 };
    for (va, n) in pages {
        if n == 0 {
            break;
        }
        let pa = mem.mmu.translate(cpu, mem.ram, va, kind, el).map_err(|fsc| (va, fsc))?;
        let mapped = if pa < RAM_BASE {
            MmioBus::check_range(pa, n, kind == AccessKind::Write).is_ok()
        } else {
            mem.ram.contains_range(pa, n)
        };
        if !mapped {
            return Err((va, 0x10));
        }
        plan.chunks[plan.count] = (va, pa, n);
        plan.count += 1;
    }
    Ok(plan)
}

pub(super) fn load_bytes(mem: &mut Mem, plan: &Plan, elem_size: usize, bytes: &mut [u8]) -> Result<(), u64> {
    let mut pos = 0;
    for &(va, pa, n) in &plan.chunks[..plan.count] {
        if pa < RAM_BASE {
            let mut at = 0;
            while at < n {
                let size = mmio_piece(pa + at as u64, pos + at, n - at, elem_size);
                let value = mem.bus.read(pa + at as u64, size).map_err(|_| va)?;
                bytes[pos + at..pos + at + size].copy_from_slice(&value.to_le_bytes()[..size]);
                at += size;
            }
        } else {
            mem.ram.read_bytes(pa, &mut bytes[pos..pos + n]).map_err(|_| va)?;
        }
        pos += n;
    }
    Ok(())
}

/// Prepare all RAM pages and code invalidations before the first RAM or MMIO write.
pub(super) fn store_bytes(mem: &mut Mem, plan: &Plan, elem_size: usize, bytes: &[u8]) -> Result<bool, u64> {
    let chunks = &plan.chunks[..plan.count];
    for &(va, pa, n) in chunks {
        if pa >= RAM_BASE {
            let pfn = mem.ram.pa_to_pfn(pa).ok_or(va)?;
            #[cfg(test)]
            if mem.bus.fail_preflight_page == Some(pa & !4095) {
                return Err(va);
            }
            mem.ram.try_write_page_range_mut(pfn, (pa & 4095) as usize, n).map_err(|_| va)?;
        }
    }
    let mut resample = false;
    let mut pos = 0;
    for &(va, pa, n) in chunks {
        if pa < RAM_BASE {
            let mut at = 0;
            while at < n {
                let size = mmio_piece(pa + at as u64, pos + at, n - at, elem_size);
                let mut word = [0; 8];
                word[..size].copy_from_slice(&bytes[pos + at..pos + at + size]);
                resample |= mem.bus.write(pa + at as u64, size, u64::from_le_bytes(word)).map_err(|_| va)?;
                at += size;
            }
        } else {
            // Already private with its invalidations recorded: no allocation here.
            let pfn = mem.ram.pa_to_pfn(pa).ok_or(va)?;
            let page = mem.ram.try_write_page_range_mut(pfn, 0, 0).map_err(|_| va)?;
            let off = (pa & 4095) as usize;
            page[off..off + n].copy_from_slice(&bytes[pos..pos + n]);
        }
        pos += n;
    }
    Ok(resample)
}

fn transfer(cpu: &mut Cpu, mem: &mut Mem, d: DecodedInsn, pc: u64, format: u32, unprivileged: bool) -> Flow {
    let size = 1 << (format & 3);
    let kind = (format >> 2) & 3;
    let mode = (format >> 4) & 7;
    let pair = format & PAIR != 0;
    let base = if mode == LITERAL { pc } else { cpu.x(d.rn) };
    if mode != LITERAL && d.rn == REG_SP && cpu.sp_misaligned(base) {
        return cpu.sp_alignment_fault(pc);
    }
    let offset = if mode == REG_OFF { extend(cpu.x(d.rm), (d.imm >> 8) as u32) << (d.imm & 3) } else { d.imm };
    let updated = base.wrapping_add(offset);
    let addr = if mode == POST { base } else { updated };
    let access = Access { addr, size, pair };
    let write = kind == 0;
    if cpu.sctlr_el1 & 2 != 0 && addr & (size as u64 - 1) != 0 {
        return cpu.data_abort(pc, addr, write, 0x21);
    }
    let el = if unprivileged { 0 } else { cpu.el };
    let plan = match access.plan(cpu, mem, if write { AccessKind::Write } else { AccessKind::Read }, el) {
        Ok(plan) => plan,
        Err((far, fsc)) => return cpu.data_abort(pc, far, write, fsc),
    };
    let mut resample = false;
    if write {
        let second = if pair { cpu.x(d.rm) } else { 0 };
        let value = access.pack(cpu.x(d.rd), second);
        match access.store(mem, &plan, value) {
            Ok(wake) => resample = wake,
            Err(va) => return cpu.memory_error(pc, va, true),
        }
    } else {
        let value = match access.load(mem, &plan) {
            Ok(value) => value,
            Err(va) => return cpu.memory_error(pc, va, false),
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
