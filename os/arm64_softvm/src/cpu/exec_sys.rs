use super::{
    exec_int::{Flow, Mem},
    insn::{DecodedInsn, Op},
    mmu::{address_translate, AccessKind},
    Cpu,
};
use crate::{
    audit::AuditEvent,
    dev::timer::{CNTFRQ_HZ, INSNS_PER_TICK_SHIFT},
    EntropySource, VmAuditRing,
};

type Key = (u8, u8, u8, u8, u8);

#[inline]
pub fn sysreg_iss(op0: u8, op1: u8, crn: u8, crm: u8, op2: u8, rt: u8, is_read: bool) -> u32 {
    (u32::from(op0 & 3) << 20)
        | (u32::from(op2 & 7) << 17)
        | (u32::from(op1 & 7) << 14)
        | (u32::from(crn & 15) << 10)
        | (u32::from(rt & 31) << 5)
        | (u32::from(crm & 15) << 1)
        | u32::from(is_read)
}

fn access_trap(cpu: &mut Cpu, pc: u64, (op0, op1, crn, crm, op2): Key, rt: u8, read: bool) -> Flow {
    cpu.fault(pc, 0x18, sysreg_iss(op0, op1, crn, crm, op2, rt, read), None)
}

// The outer loop commits ticks in batches. Include earlier retired instructions
// on this page so counter reads in a tight guest loop see time advance.
fn ticks(cpu: &Cpu, retired: u64) -> u64 {
    cpu.virtual_ticks.wrapping_add((retired + u64::from(cpu.insn_tick_rem)) >> INSNS_PER_TICK_SHIFT)
}

/// The ASID operand of a TLBI, 8 or 16 bits as TCR_EL1.AS says.
fn tlbi_asid(cpu: &Cpu, value: u64) -> u16 {
    let raw = (value >> 48) as u16;
    if (cpu.tcr_el1 >> 36) & 1 != 0 {
        raw
    } else {
        raw & 0xff
    }
}

pub(super) fn fast(cpu: &mut Cpu, d: DecodedInsn, pc: u64, retired: u64) -> Flow {
    let rt = (d.aux & 31) as u8;
    let read = d.op == Op::MrsFast;
    let value = cpu.x(rt);
    let result = match d.rm {
        0 if cpu.el == 0 || cpu.sp_sel == 0 => return cpu.fault(pc, 0, 0, None),
        0 => rw(&mut cpu.sp_el0, read, value),
        1 => rw(&mut cpu.tpidr_el0, read, value),
        2 => {
            if !read {
                cpu.nzcv = value as u32 & 0xf000_0000;
            }
            u64::from(cpu.nzcv & 0xf000_0000)
        }
        3 if cpu.el == 0 && cpu.cntkctl_el1 & 2 == 0 => return access_trap(cpu, pc, (3, 3, 14, 0, 2), rt, true),
        3 => ticks(cpu, retired),
        _ => return cpu.fault(pc, 0, 0, None),
    };
    if read {
        cpu.set_x(rt, result);
    }
    Flow::Next
}

fn rw(register: &mut u64, read: bool, value: u64) -> u64 {
    if !read {
        *register = value;
    }
    *register
}

fn id_register(key: Key) -> Option<u64> {
    Some(match key {
        (3, 0, 0, 0, 0) => 0x0000_0000_000f_0000, // MIDR
        (3, 0, 0, 0, 5) => 0x0000_0000_8000_0000, // MPIDR
        (3, 0, 0, 0, 6) => 0,                     // REVIDR
        (3, 0, 0, 4, 0) => 0x1100_0000_0000_0011, // PFR0
        (3, 0, 0, 5, 0) => 6,                     // DFR0
        (3, 0, 0, 6, 0) => 0x1000_0000_0021_0000, // ISAR0
        (3, 0, 0, 7, 0) => 0x0000_0000_0f00_0022, // MMFR0
        (3, 0, 0, 1..=7, _) => 0,
        (3, 1, 0, 0, 0) => 0x700f_e01a, // CCSIDR
        (3, 1, 0, 0, 1) => 0x0a20_0023, // CLIDR
        (3, 1, 0, 0, 7) => 0,           // AIDR
        _ => return None,
    })
}

fn debug_register(key: Key) -> Option<u64> {
    Some(match key {
        (2, 0, 1, 1, 4) => 8, // OSLSR
        (2, 0, 0, 2, 0 | 2)
        | (2, 0, 0, 6, 2)
        | (2, 0, 0, _, 4..=7)
        | (2, 0, 1, 0, 0 | 4)
        | (2, 0, 1, 3 | 4, 4)
        | (2, 0, 7, 8 | 9 | 14, 6) => 0,
        _ => return None,
    })
}

#[inline(never)]
pub(super) fn slow(
    cpu: &mut Cpu,
    mem: &mut Mem,
    audit: &mut VmAuditRing,
    entropy: &mut dyn EntropySource,
    w: u32,
    pc: u64,
    retired: u64,
) -> Flow {
    let rt = (w & 31) as u8;
    let read = w & (1 << 21) != 0;
    let key @ (op0, op1, crn, crm, op2) = (
        ((w >> 19) & 3) as u8,
        ((w >> 16) & 7) as u8,
        ((w >> 12) & 15) as u8,
        ((w >> 8) & 15) as u8,
        ((w >> 5) & 7) as u8,
    );
    let el0 = cpu.el == 0;
    let value = cpu.x(rt);
    let undef = |cpu: &mut Cpu, audit: &mut VmAuditRing| {
        if !el0 {
            audit.push(AuditEvent::SysregUndef { op0, op1, crn, crm, op2, is_write: !read, pc });
        }
        cpu.fault(pc, 0, 0, None)
    };
    if el0 && (op0 == 2 || (op0 == 3 && op1 != 3)) {
        return cpu.fault(pc, 0, 0, None);
    }
    let uma = cpu.sctlr_el1 & (1 << 9) != 0;
    if op0 == 0 && !read {
        return match w & 0xffff_f0ff {
            0xd500_40bf if !el0 => {
                cpu.switch_el_sp(1, crm & 1);
                Flow::Next
            }
            0xd503_40df if !el0 || uma => {
                cpu.daif |= u32::from(crm) << 6;
                Flow::Next
            }
            0xd503_40ff if !el0 || uma => {
                cpu.daif &= !(u32::from(crm) << 6);
                Flow::Resample
            }
            _ => cpu.fault(pc, 0, 0, None),
        };
    }
    if op0 == 1 && !read {
        return match key {
            (1, 3, 7, 4, 1) if el0 && cpu.sctlr_el1 & (1 << 14) == 0 => access_trap(cpu, pc, key, rt, false),
            (1, 3, 7, 4, 1) => {
                // DC ZVA: FAR_EL1 reports the operand as given, not the trimmed block.
                match mem.mmu.translate(cpu, mem.ram, value & !63, AccessKind::Write, cpu.el) {
                    Err(fsc) => cpu.data_abort(pc, value, true, fsc),
                    Ok(pa) if mem.ram.zero_range(pa, 64).is_err() => cpu.data_abort(pc, value, true, 0x10),
                    Ok(_) => Flow::Next,
                }
            }
            (1, 3, 7, 5 | 10 | 11 | 14, 1) => {
                if el0 && cpu.sctlr_el1 & (1 << 26) == 0 {
                    access_trap(cpu, pc, key, rt, false)
                } else {
                    Flow::Next
                }
            }
            _ if el0 => cpu.fault(pc, 0, 0, None),
            (1, 0, 7, 1 | 5, 0) | (1, 0, 7, 6, 1) | (1, 0, 7, 6 | 10 | 14, 2) => Flow::Next,
            (1, 0, 8, 3 | 7, 0..=3 | 5 | 7) => {
                match op2 {
                    0 => mem.mmu.flush_all(cpu),
                    2 => mem.mmu.flush_asid(tlbi_asid(cpu, value), cpu.tlb_gen),
                    1 | 5 => mem.mmu.flush_va(value, Some(tlbi_asid(cpu, value)), cpu.tlb_gen),
                    _ => mem.mmu.flush_va(value, None, cpu.tlb_gen),
                }
                Flow::Resample
            }
            (1, 0, 7, 8, 0..=3) => {
                cpu.par_el1 = address_translate(cpu, mem.ram, value, u8::from(op2 < 2), op2 & 1 != 0);
                Flow::Next
            }
            _ => undef(cpu, audit),
        };
    }

    let result = match key {
        (3, 0, 4, 2, 0) => {
            if !read {
                cpu.switch_el_sp(1, (value & 1) as u8);
            }
            u64::from(cpu.sp_sel & 1)
        }
        (3, 0, 4, 2, 2) if read => u64::from(cpu.el) << 2,
        (3, 0, 1, 0, 1) | (3, 0, 10, 3, 0) => 0, // ACTLR and AMAIR
        (3, 2, 0, 0, 0) => rw(&mut cpu.csselr_el1, read, value & 15),
        (3, 3, 0, 0, 1) if read => {
            if el0 && cpu.sctlr_el1 & (1 << 15) == 0 {
                return access_trap(cpu, pc, key, rt, true);
            }
            0xb444_c004
        }
        (3, 3, 0, 0, 7) if read => 4,
        (3, 3, 2, 4, 0 | 1) if read => {
            let random = entropy.next_u64();
            cpu.nzcv = if random.is_some() { 0 } else { 1 << 30 };
            random.unwrap_or(0)
        }
        (3, 3, 4, 2, 1) => {
            if el0 && !uma {
                return cpu.fault(pc, 0, 0, None);
            }
            if !read {
                cpu.daif = value as u32 & 0x3c0;
                return Flow::Resample;
            }
            u64::from(cpu.daif & 0x3c0)
        }
        (3, 3, 4, 4, 0 | 1) if cpu.fp_trapped() => return cpu.fp_trap(pc),
        (3, 3, 4, 4, 0 | 1) => {
            let (reg, mask) = if op2 == 0 { (&mut cpu.fpcr, 0x07c0_0000) } else { (&mut cpu.fpsr, 0x0800_009f) };
            if !read {
                *reg = value as u32 & mask;
            }
            u64::from(*reg)
        }
        (3, 3, 13, 0, 3) if read || !el0 => rw(&mut cpu.tpidrro_el0, read, value),
        (3, 3, 14, 0, 0..=2) if read => {
            let enable = [3, 1, 2][op2 as usize];
            if el0 && cpu.cntkctl_el1 & enable == 0 {
                return access_trap(cpu, pc, key, rt, true);
            }
            if op2 == 0 {
                CNTFRQ_HZ
            } else {
                ticks(cpu, retired)
            }
        }
        (3, 3, 14, 2 | 3, 0..=2) => {
            let physical = crm == 2;
            let enable = if physical { 1 << 9 } else { 1 << 8 };
            if el0 && cpu.cntkctl_el1 & enable == 0 {
                return access_trap(cpu, pc, key, rt, read);
            }
            let now = ticks(cpu, retired);
            let (ctl, cval) = if physical {
                (&mut cpu.cntp_ctl_el0, &mut cpu.cntp_cval_el0)
            } else {
                (&mut cpu.cntv_ctl_el0, &mut cpu.cntv_cval_el0)
            };
            if !read {
                match op2 {
                    0 => *cval = now.wrapping_add(value as i32 as i64 as u64),
                    1 => *ctl = value & 3,
                    _ => *cval = value,
                }
                return Flow::Resample;
            }
            match op2 {
                0 => u64::from(cval.wrapping_sub(now) as u32),
                1 => (*ctl & 3) | (u64::from(*ctl & 1 != 0 && now >= *cval) << 2),
                _ => *cval,
            }
        }
        (3, 0, 0, _, _) | (3, 1, 0, 0, _) if read => match id_register(key) {
            Some(id) => id,
            None => return undef(cpu, audit),
        },
        (2, 0, _, _, _) => match debug_register(key) {
            Some(value) => value,
            None => return undef(cpu, audit),
        },
        (3, 0, 1, 0, 0) => {
            if !read {
                cpu.sctlr_el1 = value;
                mem.mmu.flush_all(cpu);
                return Flow::Resample;
            }
            cpu.sctlr_el1
        }
        (3, 0, 2, 0, 0..=2) => {
            let register = match op2 {
                0 => &mut cpu.ttbr0_el1,
                1 => &mut cpu.ttbr1_el1,
                _ => &mut cpu.tcr_el1,
            };
            let result = rw(register, read, value);
            if !read {
                // TTBR writes keep the TLB: entries are tagged with their ASID.
                cpu.recompute_asid();
                if op2 == 2 {
                    mem.mmu.flush_all(cpu);
                }
                return Flow::Resample;
            }
            result
        }
        (3, 0, 1, 0, 2) => rw(&mut cpu.cpacr_el1, read, value),
        (3, 0, 4, 0, 0) => rw(&mut cpu.spsr_el1, read, value),
        (3, 0, 4, 0, 1) => rw(&mut cpu.elr_el1, read, value),
        (3, 0, 5, 2, 0) => rw(&mut cpu.esr_el1, read, value),
        (3, 0, 6, 0, 0) => rw(&mut cpu.far_el1, read, value),
        (3, 0, 7, 4, 0) => rw(&mut cpu.par_el1, read, value),
        (3, 0, 10, 2, 0) => rw(&mut cpu.mair_el1, read, value),
        (3, 0, 12, 0, 0) => rw(&mut cpu.vbar_el1, read, value & !0x7ff),
        (3, 0, 13, 0, 1) => rw(&mut cpu.contextidr_el1, read, value & 0xffff_ffff),
        (3, 0, 13, 0, 4) => rw(&mut cpu.tpidr_el1, read, value),
        (3, 0, 14, 1, 0) => rw(&mut cpu.cntkctl_el1, read, value),
        _ => return undef(cpu, audit),
    };
    if read {
        cpu.set_x(rt, result);
    }
    Flow::Next
}
