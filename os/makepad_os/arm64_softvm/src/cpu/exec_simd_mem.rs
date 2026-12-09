use super::{
    exec_int::{extend, load_bytes, plan_range, store_bytes, Flow, Mem},
    insn::DecodedInsn,
    mmu::AccessKind,
    Cpu, REG_SP,
};

#[derive(Clone, Copy)]
enum Layout {
    Contiguous,
    Interleaved,
    Lane(usize),
    Replicate,
}

struct Transfer {
    regs: [usize; 4],
    count: usize,
    width: usize,
    elem: usize,
    layout: Layout,
    load: bool,
    addr: u64,
    writeback: Option<u64>,
}

impl Transfer {
    fn len(&self) -> usize {
        self.count
            * match self.layout {
                Layout::Lane(_) | Layout::Replicate => self.elem,
                _ => self.width,
            }
    }

    /// The decoder has checked every form. Register widths are 1..16 bytes,
    /// element sizes divide them, and all memory offsets lie inside len().
    fn move_regs(&self, cpu: &mut Cpu, bytes: &mut [u8]) {
        for (r, &reg) in self.regs[..self.count].iter().enumerate() {
            let mut vec =
                if !self.load || matches!(self.layout, Layout::Lane(_)) { cpu.v[reg].to_le_bytes() } else { [0; 16] };
            let mut element = |vpos: usize, mpos: usize, size: usize| {
                let v = &mut vec[vpos..vpos + size];
                let m = &mut bytes[mpos..mpos + size];
                if self.load {
                    v.copy_from_slice(m);
                } else {
                    m.copy_from_slice(v);
                }
            };
            match self.layout {
                Layout::Contiguous => element(0, r * self.width, self.width),
                Layout::Lane(lane) => element(lane * self.elem, r * self.elem, self.elem),
                Layout::Replicate | Layout::Interleaved => {
                    for lane in 0..self.width / self.elem {
                        let group = if matches!(self.layout, Layout::Replicate) { 0 } else { lane * self.count };
                        element(lane * self.elem, (group + r) * self.elem, self.elem);
                    }
                }
            }
            if self.load {
                cpu.v[reg] = u128::from_le_bytes(vec);
            }
        }
    }

    fn execute(self, cpu: &mut Cpu, mem: &mut Mem, rn: u8, pc: u64) -> Flow {
        if cpu.sctlr_el1 & 2 != 0 && self.addr & (self.elem as u64 - 1) != 0 {
            return cpu.data_abort(pc, self.addr, !self.load, 0x21);
        }
        let kind = if self.load { AccessKind::Read } else { AccessKind::Write };
        let plan = match plan_range(cpu, mem, self.addr, self.len(), kind, cpu.el) {
            Ok(plan) => plan,
            Err((va, fsc)) => return cpu.data_abort(pc, va, !self.load, fsc),
        };
        let mut bytes = [0; 64];
        let resample = if self.load {
            if let Err(va) = load_bytes(mem, &plan, self.elem, &mut bytes) {
                return cpu.memory_error(pc, va, false);
            }
            self.move_regs(cpu, &mut bytes);
            false
        } else {
            self.move_regs(cpu, &mut bytes);
            match store_bytes(mem, &plan, self.elem, &bytes) {
                Ok(wake) => wake,
                Err(va) => return cpu.memory_error(pc, va, true),
            }
        };
        if let Some(value) = self.writeback {
            if rn == REG_SP {
                cpu.set_active_sp(value);
            } else {
                cpu.set_x(rn, value);
            }
        }
        if resample {
            Flow::Resample
        } else {
            Flow::Next
        }
    }
}

fn structure(cpu: &Cpu, d: DecodedInsn) -> Transfer {
    let w = d.aux;
    let q = ((w >> 30) & 1) as usize;
    let size = ((w >> 10) & 3) as usize;
    let opcode = ((w >> 12) & 15) as usize;
    let (layout, elem, count) = if w & (1 << 24) == 0 {
        let (layout, count) = match opcode {
            0 => (Layout::Interleaved, 4),
            4 => (Layout::Interleaved, 3),
            8 => (Layout::Interleaved, 2),
            2 => (Layout::Contiguous, 4),
            6 => (Layout::Contiguous, 3),
            10 => (Layout::Contiguous, 2),
            _ => (Layout::Contiguous, 1),
        };
        (layout, 1 << size, count)
    } else {
        let scale = opcode >> 2;
        let count = 1 + (opcode & 2) + ((w >> 21) & 1) as usize;
        if scale == 3 {
            (Layout::Replicate, 1 << size, count)
        } else {
            let scale = if scale == 2 && size == 1 { 3 } else { scale };
            let lane = ((q << 3) | ((opcode & 1) << 2) | size) >> scale;
            (Layout::Lane(lane), 1 << scale, count)
        }
    };
    let addr = cpu.x(d.rn);
    let mut op = Transfer {
        regs: core::array::from_fn(|i| (d.rd as usize + i) & 31),
        count,
        width: 8 << q,
        elem,
        layout,
        load: w & (1 << 22) != 0,
        addr,
        writeback: None,
    };
    if w & (1 << 23) != 0 {
        let offset = if d.rm == 31 { op.len() as u64 } else { cpu.x(d.rm) };
        op.writeback = Some(addr.wrapping_add(offset));
    }
    op
}

pub(super) fn fast_ld_st1(cpu: &mut Cpu, mem: &mut Mem, d: DecodedInsn, pc: u64) -> Flow {
    if cpu.fp_trapped() {
        return cpu.fp_trap(pc);
    }
    if d.rn == REG_SP && cpu.sp_misaligned(cpu.x(d.rn)) {
        return cpu.sp_alignment_fault(pc);
    }
    structure(cpu, d).execute(cpu, mem, d.rn, pc)
}

fn signed_field(w: u32, lsb: u32, bits: u32) -> u64 {
    (((w >> lsb << (32 - bits)) as i32) >> (32 - bits)) as u64
}

pub(super) fn slow_fp_mem(cpu: &mut Cpu, mem: &mut Mem, d: DecodedInsn, pc: u64) -> Flow {
    if cpu.fp_trapped() {
        return cpu.fp_trap(pc);
    }
    let w = d.aux;
    let literal = w & 0x3b00_0000 == 0x1800_0000;
    let base = if literal { pc } else { cpu.x(d.rn) };
    if !literal && d.rn == REG_SP && cpu.sp_misaligned(base) {
        return cpu.sp_alignment_fault(pc);
    }
    if w & 0x3e00_0000 == 0x0c00_0000 {
        return structure(cpu, d).execute(cpu, mem, d.rn, pc);
    }
    let pair = w & 0x3a00_0000 == 0x2800_0000;
    let size = w >> 30;
    let scale = if pair || literal {
        size + 2
    } else if w & (1 << 23) != 0 {
        4
    } else {
        size
    };
    let width = 1 << scale;
    let (offset, indexing) = if literal {
        (signed_field(w, 5, 19) << 2, 0)
    } else if pair {
        (signed_field(w, 15, 7) << scale, (w >> 23) & 3)
    } else if w & (1 << 24) != 0 {
        (u64::from((w >> 10) & 4095) << scale, 0)
    } else if w & (1 << 21) != 0 {
        let shift = if w & (1 << 12) != 0 { scale } else { 0 };
        (extend(cpu.x(d.rm), (w >> 13) & 7) << shift, 0)
    } else {
        (signed_field(w, 12, 9), (w >> 10) & 3)
    };
    let updated = base.wrapping_add(offset);
    Transfer {
        regs: [d.rd as usize, ((w >> 10) & 31) as usize, 0, 0],
        count: if pair { 2 } else { 1 },
        width,
        elem: width,
        layout: Layout::Contiguous,
        load: literal || w & (1 << 22) != 0,
        addr: if indexing == 1 { base } else { updated },
        writeback: (indexing & 1 != 0).then_some(updated),
    }
    .execute(cpu, mem, d.rn, pc)
}
