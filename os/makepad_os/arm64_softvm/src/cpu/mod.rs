pub mod decode;
mod exec_atomic;
mod exec_fp;
mod exec_int;
mod exec_simd_fp;
mod exec_simd_int;
mod exec_simd_int_wide;
mod exec_simd_mem;
mod exec_sys;
pub mod insn;
pub mod mmu;
pub mod softfloat;
pub mod softfloat_ext;
#[cfg(test)]
mod s3_tests;
#[cfg(test)]
mod s3_simd_tests;

use crate::{StepOutcome, RAM_BASE};

pub const REG_XZR: u8 = 31;
pub const REG_SP: u8 = 32;
pub const REG_SINK: u8 = 33;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExclusiveMonitor {
    pub active: bool,
    pub granule_addr: u64,
    pub size: u8,
}

#[derive(Clone, Debug)]
pub struct Cpu {
    pub regs: [u64; 64],
    pub v: [u128; 32],
    pub pc: u64,
    pub nzcv: u32,
    pub daif: u32,
    pub el: u8,
    pub sp_sel: u8,
    pub pstate_il: bool,
    pub sp_el0: u64,
    pub sp_el1: u64,
    pub sctlr_el1: u64,
    pub tcr_el1: u64,
    pub ttbr0_el1: u64,
    pub ttbr1_el1: u64,
    pub mair_el1: u64,
    pub vbar_el1: u64,
    pub elr_el1: u64,
    pub spsr_el1: u64,
    pub esr_el1: u64,
    pub far_el1: u64,
    pub par_el1: u64,
    pub tpidr_el0: u64,
    pub tpidr_el1: u64,
    pub tpidrro_el0: u64,
    pub cpacr_el1: u64,
    pub cntkctl_el1: u64,
    pub fpcr: u32,
    pub fpsr: u32,
    pub exclusive: ExclusiveMonitor,
    pub tlb_gen: u32,
    pub csselr_el1: u64,
    pub contextidr_el1: u64,
    pub cntv_ctl_el0: u64,
    pub cntv_cval_el0: u64,
    pub cntp_ctl_el0: u64,
    pub cntp_cval_el0: u64,
    pub cur_asid: u16,
    pub retired_insns: u64,
    pub virtual_ticks: u64,
    pub insn_tick_rem: u8,
    pub halted: bool,
    pub wfi: bool,
}

impl Cpu {
    pub fn new() -> Self {
        Self {
            regs: [0; 64],
            v: [0; 32],
            pc: RAM_BASE,
            nzcv: 0,
            daif: 0x3c0,
            el: 1,
            sp_sel: 1,
            pstate_il: false,
            sp_el0: 0,
            sp_el1: 0,
            sctlr_el1: makepad_os_core::arm64::SCTLR_EL1_MMU_OFF,
            tcr_el1: 0,
            ttbr0_el1: 0,
            ttbr1_el1: 0,
            mair_el1: 0,
            vbar_el1: 0,
            elr_el1: 0,
            spsr_el1: 0,
            esr_el1: 0,
            far_el1: 0,
            par_el1: 0,
            tpidr_el0: 0,
            tpidr_el1: 0,
            tpidrro_el0: 0,
            cpacr_el1: 0,
            cntkctl_el1: 0,
            fpcr: 0,
            fpsr: 0,
            exclusive: ExclusiveMonitor::default(),
            tlb_gen: 1,
            csselr_el1: 0,
            contextidr_el1: 0,
            cntv_ctl_el0: 0,
            cntv_cval_el0: 0,
            cntp_ctl_el0: 0,
            cntp_cval_el0: 0,
            cur_asid: 0,
            retired_insns: 0,
            virtual_ticks: 0,
            insn_tick_rem: 0,
            halted: false,
            wfi: false,
        }
    }

    #[inline]
    pub fn fp_trapped(&self) -> bool {
        let fpen = (self.cpacr_el1 >> 20) & 3;
        if self.el == 0 { fpen != 3 } else { (fpen & 1) == 0 }
    }

    pub fn bump_tlb_gen(&mut self) {
        self.tlb_gen = self.tlb_gen.wrapping_add(1).max(1);
    }

    fn active_sp_bank(&mut self) -> &mut u64 {
        if self.el == 0 || self.sp_sel == 0 {
            &mut self.sp_el0
        } else {
            &mut self.sp_el1
        }
    }

    pub fn set_active_sp(&mut self, value: u64) {
        self.regs[REG_SP as usize] = value;
        *self.active_sp_bank() = value;
    }

    pub(crate) fn snapshot_registers(&self) -> Self {
        let mut state = self.clone();
        *state.active_sp_bank() = self.x(REG_SP);
        state.regs[REG_SINK as usize..].fill(0);
        if !state.exclusive.active {
            state.exclusive = ExclusiveMonitor::default();
        }
        state
    }

    pub fn switch_el_sp(&mut self, new_el: u8, new_sp_sel: u8) {
        *self.active_sp_bank() = self.regs[REG_SP as usize];
        self.el = new_el;
        self.sp_sel = if new_el == 0 { 0 } else { new_sp_sel & 1 };
        self.regs[REG_SP as usize] = *self.active_sp_bank();
    }

    fn take_sync_exception(
        &mut self,
        ec: u8,
        iss: u32,
        far: Option<u64>,
        elr: u64,
        faulting_pc: u64,
    ) -> Result<u64, StepOutcome> {
        let iss = iss & 0x01ff_ffff;
        self.exclusive.active = false;
        self.esr_el1 = (u64::from(ec & 63) << 26) | (1 << 25) | u64::from(iss);
        self.elr_el1 = elr;
        if let Some(addr) = far {
            self.far_el1 = addr;
        }
        if self.vbar_el1 == 0 {
            self.pc = elr;
            if ec == 0x0e {
                self.pstate_il = false;
            }
            return Err(StepOutcome::Trapped { ec, iss, pc: faulting_pc });
        }
        Ok(self.enter_el1h(0))
    }

    /// Saves PSTATE in SPSR_EL1, switches to EL1h with DAIF masked and
    /// returns the vector for the current mode plus `kind` (0 sync, 0x80 IRQ).
    fn enter_el1h(&mut self, kind: u64) -> u64 {
        let (mode, offset) = match (self.el, self.sp_sel) {
            (0, _) => (0, 0x400),
            (_, 0) => (4, 0),
            _ => (5, 0x200),
        };
        self.spsr_el1 = u64::from(self.nzcv & 0xf000_0000)
            | (u64::from(self.pstate_il) << 20)
            | u64::from(self.daif & 0x3c0)
            | mode;
        self.switch_el_sp(1, 1);
        self.daif = 0x3c0;
        self.pstate_il = false;
        self.branch_target((self.vbar_el1 & !0x7ff).wrapping_add(offset + kind))
    }

    /// Takes an IRQ exception at the current PC to a nonzero VBAR_EL1 and
    /// returns its vector. ESR_EL1 and FAR_EL1 are left unchanged.
    pub fn take_irq(&mut self) -> u64 {
        self.exclusive.active = false;
        self.elr_el1 = self.pc;
        self.enter_el1h(0x80)
    }

    fn eret(&mut self, pc: u64) -> exec_int::Flow {
        use exec_int::Flow;
        if self.el == 0 {
            return self.fault(pc, 0, 0, None);
        }
        self.exclusive.active = false;
        let spsr = self.spsr_el1;
        self.nzcv = spsr as u32 & 0xf000_0000;
        self.daif = spsr as u32 & 0x3c0;
        self.pstate_il = spsr & (1 << 20) != 0;
        match spsr & 31 {
            0 => self.switch_el_sp(0, 0),
            4 => self.switch_el_sp(1, 0),
            5 => self.switch_el_sp(1, 1),
            _ => self.pstate_il = true,
        }
        Flow::JumpOut { target: self.branch_target(self.elr_el1), retired_insn: true }
    }

    /// Every architectural PC write (branches, `ERET`, exception vectors)
    /// with the MMU on: when TBI applies to the target's half, bits 63:56
    /// become copies of bit 55, so the committed PC (and any later ELR) carries
    /// no tag. A canonical target, the usual case, costs one compare.
    #[inline]
    pub fn branch_target(&self, target: u64) -> u64 {
        let canonical = (((target << 8) as i64) >> 8) as u64;
        let tbi = if target & (1 << 55) == 0 { 1 << 37 } else { 1 << 38 };
        if canonical != target && self.sctlr_el1 & 1 != 0 && self.tcr_el1 & tbi != 0 {
            canonical
        } else {
            target
        }
    }

    pub fn recompute_asid(&mut self) {
        let a1 = (self.tcr_el1 >> 22) & 1 != 0;
        let as16 = (self.tcr_el1 >> 36) & 1 != 0;
        let raw = if a1 { self.ttbr1_el1 >> 48 } else { self.ttbr0_el1 >> 48 };
        self.cur_asid = if as16 { (raw & 0xFFFF) as u16 } else { (raw & 0xFF) as u16 };
    }

    #[inline]
    pub fn x(&self, r: u8) -> u64 {
        self.regs[(r & 63) as usize]
    }
    #[inline]
    pub fn set_x(&mut self, r: u8, v: u64) {
        let r = r & 63;
        self.regs[if r == REG_XZR { REG_SINK } else { r } as usize] = v;
    }
    #[inline]
    pub fn w(&self, r: u8) -> u32 {
        self.x(r) as u32
    }
    #[inline]
    pub fn set_w(&mut self, r: u8, v: u32) {
        self.set_x(r, u64::from(v));
    }
}

impl Default for Cpu {
    fn default() -> Self {
        Self::new()
    }
}

const fn build_cond_table() -> [u16; 16] {
    let mut t = [0u16; 16];
    let mut i = 0usize;
    while i < 16 {
        let (n, z, c, v) = ((i >> 3) & 1 != 0, (i >> 2) & 1 != 0, (i >> 1) & 1 != 0, (i & 1) != 0);
        let mut m = 0u16;
        if z {
            m |= 1 << 0;
        } else {
            m |= 1 << 1;
        }
        if c {
            m |= 1 << 2;
        } else {
            m |= 1 << 3;
        }
        if n {
            m |= 1 << 4;
        } else {
            m |= 1 << 5;
        }
        if v {
            m |= 1 << 6;
        } else {
            m |= 1 << 7;
        }
        if c && !z {
            m |= 1 << 8;
        } else {
            m |= 1 << 9;
        }
        if n == v {
            m |= 1 << 10;
        } else {
            m |= 1 << 11;
        }
        if !z && n == v {
            m |= 1 << 12;
        } else {
            m |= 1 << 13;
        }
        m |= (1 << 14) | (1 << 15);
        t[i] = m;
        i += 1;
    }
    t
}

pub const COND_TABLE: [u16; 16] = build_cond_table();
#[inline(always)]
pub const fn cond_holds(nzcv: u32, cond: u8) -> bool {
    ((COND_TABLE[((nzcv >> 28) & 0xF) as usize] >> (cond & 0xF)) & 1) != 0
}

pub fn set_nz_64(value: u64) -> u32 {
    ((value >> 32) as u32 & (1 << 31)) | (u32::from(value == 0) << 30)
}
pub fn set_nz_32(value: u32) -> u32 {
    (value & (1 << 31)) | (u32::from(value == 0) << 30)
}

pub fn add_with_carry_64(x: u64, y: u64, carry: bool) -> (u64, u32) {
    let sum = u128::from(x) + u128::from(y) + u128::from(carry);
    let signed = i128::from(x as i64) + i128::from(y as i64) + i128::from(carry);
    let result = sum as u64;
    let flags =
        set_nz_64(result) | (((sum >> 64) as u32) << 29) | (u32::from(signed != i128::from(result as i64)) << 28);
    (result, flags)
}
pub fn add_with_carry_32(x: u32, y: u32, carry: bool) -> (u32, u32) {
    let sum = u64::from(x) + u64::from(y) + u64::from(carry);
    let signed = i64::from(x as i32) + i64::from(y as i32) + i64::from(carry);
    let result = sum as u32;
    let flags =
        set_nz_32(result) | (((sum >> 32) as u32) << 29) | (u32::from(signed != i64::from(result as i32)) << 28);
    (result, flags)
}
