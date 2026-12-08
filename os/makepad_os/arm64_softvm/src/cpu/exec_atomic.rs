use super::{
    decode::ones,
    exec_int::{Access, Flow},
    insn::{DecodedInsn, Op},
    Cpu, ExclusiveMonitor, REG_SP,
};
use crate::{GuestRam, MmioBus};

impl Access {
    fn aligned(&self) -> bool {
        self.addr & (self.len() as u64 - 1) == 0
    }

    fn set_result(&self, cpu: &mut Cpu, rt: u8, rt2: u8, value: u128) {
        cpu.set_x(rt, value as u64 & ones(self.size as u32 * 8));
        if self.pair {
            cpu.set_x(rt2, (value >> (self.size * 8)) as u64);
        }
    }

    // A single vCPU owns RAM and MMIO for the entire read/compare/write.
    // None leaves a shared page and its cached instructions untouched.
    #[inline]
    fn modify(
        &self,
        cpu: &mut Cpu,
        ram: &mut GuestRam,
        bus: &mut MmioBus,
        pc: u64,
        dest: u8,
        update: impl FnOnce(u128) -> Option<u128>,
    ) -> Flow {
        if !self.aligned() {
            return cpu.data_abort(pc, self.addr, true, 0x21);
        }
        let old = match self.read(ram, bus, true) {
            Ok(value) => value,
            Err(error) => return cpu.memory_error(pc, self.addr, true, error),
        };
        let resample = if let Some(new) = update(old) {
            match self.write(ram, bus, new) {
                Ok(wake) => wake,
                Err(error) => return cpu.memory_error(pc, self.addr, true, error),
            }
        } else {
            false
        };
        self.set_result(cpu, dest, dest + 1, old);
        if resample {
            Flow::Resample
        } else {
            Flow::Next
        }
    }
}

pub(super) fn fast(cpu: &mut Cpu, ram: &mut GuestRam, bus: &mut MmioBus, d: DecodedInsn, pc: u64) -> Flow {
    let access = Access { addr: cpu.x(d.rn), size: 8, pair: false };
    let arg = cpu.x(d.rm);
    match d.op {
        Op::Cas64 => {
            let new = u128::from(cpu.x(d.rd));
            access.modify(cpu, ram, bus, pc, d.rm, |old| (old == u128::from(arg)).then_some(new))
        }
        Op::Ldadd64 => access.modify(cpu, ram, bus, pc, d.rd, |old| Some(u128::from((old as u64).wrapping_add(arg)))),
        Op::Swp64 => access.modify(cpu, ram, bus, pc, d.rd, |_| Some(u128::from(arg))),
        _ => cpu.fault(pc, 0, 0, None),
    }
}

#[inline(never)]
pub(super) fn slow(cpu: &mut Cpu, ram: &mut GuestRam, bus: &mut MmioBus, w: u32, pc: u64) -> Flow {
    if w & 0xffff_f0ff == 0xd503_305f {
        cpu.exclusive.active = false;
        return Flow::Next;
    }
    let rt = (w & 31) as u8;
    let rn = ((w >> 5) & 31) as u8;
    let rt2 = ((w >> 10) & 31) as u8;
    let rs = ((w >> 16) & 31) as u8;
    if w & 0x7fe0_e000 == 0x1ac0_4000 {
        let poly = if w & (1 << 12) == 0 { 0xedb8_8320 } else { 0x82f6_3b78 };
        let mut acc = cpu.w(rn);
        let mut data = cpu.x(rs);
        for _ in 0..(1 << ((w >> 10) & 3)) {
            acc ^= u32::from(data as u8);
            for _ in 0..8 {
                acc = (acc >> 1) ^ (poly & (acc & 1).wrapping_neg());
            }
            data >>= 8;
        }
        cpu.set_w(rt, acc);
        return Flow::Next;
    }

    let addr = cpu.x(if rn == 31 { REG_SP } else { rn });
    let size = 1 << (w >> 30);
    let mut access = Access { addr, size, pair: false };
    if w & 0x3f20_0c00 == 0x3820_0000 {
        let op = (w >> 12) & 15;
        let bits = size as u32 * 8;
        let arg = cpu.x(rs) & ones(bits);
        // Flipping the sign bit maps signed order to unsigned order at this width.
        let sign = 1 << (bits - 1);
        return access.modify(cpu, ram, bus, pc, rt, |old| {
            let old = old as u64;
            let new = match op {
                0 => old.wrapping_add(arg),
                1 => old & !arg,
                2 => old ^ arg,
                3 => old | arg,
                4 => (old ^ sign).max(arg ^ sign) ^ sign,
                5 => (old ^ sign).min(arg ^ sign) ^ sign,
                6 => old.max(arg),
                7 => old.min(arg),
                _ => arg, // SWP (decoder rejects op > 8)
            };
            Some(u128::from(new))
        });
    }

    let ordered = w & (1 << 23) != 0;
    let pair_bit = w & (1 << 21) != 0;
    if pair_bit && (ordered || size < 4) {
        // CAS uses the ordinary size field; CASP encodes 4 or 8 byte elements as 0 or 1.
        access.pair = !ordered;
        if access.pair {
            access.size *= 4;
        }
        let expected = access.pack(cpu.x(rs), if access.pair { cpu.x(rs + 1) } else { 0 });
        let new = access.pack(cpu.x(rt), if access.pair { cpu.x(rt + 1) } else { 0 });
        return access.modify(cpu, ram, bus, pc, rs, |old| (old == expected).then_some(new));
    }

    access.pair = pair_bit;
    let load = w & (1 << 22) != 0;
    if !access.aligned() {
        return cpu.data_abort(pc, addr, !load, 0x21);
    }
    let reservation = ExclusiveMonitor { active: true, granule_addr: addr & !63, size: access.len() as u8 };
    if load {
        let value = match access.read(ram, bus, false) {
            Ok(value) => value,
            Err(error) => return cpu.memory_error(pc, addr, false, error),
        };
        access.set_result(cpu, rt, rt2, value);
        if !ordered {
            cpu.exclusive = reservation;
        }
    } else {
        let value = access.pack(cpu.x(rt), if access.pair { cpu.x(rt2) } else { 0 });
        if !ordered && cpu.exclusive != reservation {
            cpu.exclusive.active = false;
            cpu.set_w(rs, 1);
            return Flow::Next;
        }
        let resample = match access.write(ram, bus, value) {
            Ok(wake) => wake,
            Err(error) => return cpu.memory_error(pc, addr, true, error),
        };
        if !ordered {
            cpu.exclusive.active = false;
            cpu.set_w(rs, 0);
        }
        if resample {
            return Flow::Resample;
        }
    }
    Flow::Next
}
