//! The Queue Meta Data a Blackwell compute class (`BLACKWELL_COMPUTE_A/B`, `0xCDC0`/`0xCEC0`)
//! launches a grid from: `QMDV05_00`, 256 bytes, 256-byte aligned, sent by address with
//! `SEND_PCAS_A`.
//!
//! The field positions are this driver's working layout of QMDV05_00 (the public class headers
//! stop at QMDV04); the Mock-Blackwell reads the same table and Layer B confirms it on GB202.
//! `from_desc` takes Slice 3A's `QmdKernelDesc` verbatim: `reg_count` already includes the
//! reserved registers, `shared_bytes_total` the reserved shared window.

use crate::{GpuPtr, NvError};
use makepad_os_nv_sass::QmdKernelDesc;

/// A field: `(lo, hi)` bit positions, inclusive, over the 2048 bits.
pub type QmdBits = (u32, u32);

pub const QMD_MINOR_VERSION: QmdBits = (0, 3);
pub const QMD_MAJOR_VERSION: QmdBits = (4, 7);
pub const QMD_TYPE: QmdBits = (8, 10);
pub const PROGRAM_ADDRESS_LOWER: QmdBits = (128, 159);
pub const PROGRAM_ADDRESS_UPPER: QmdBits = (160, 176);
pub const CTA_RASTER_WIDTH: QmdBits = (192, 223);
pub const CTA_RASTER_HEIGHT: QmdBits = (224, 239);
pub const CTA_RASTER_DEPTH: QmdBits = (240, 255);
pub const CTA_THREAD_DIMENSION0: QmdBits = (256, 271);
pub const CTA_THREAD_DIMENSION1: QmdBits = (272, 287);
pub const CTA_THREAD_DIMENSION2: QmdBits = (288, 303);
pub const REGISTER_COUNT_V: QmdBits = (304, 312);
pub const BARRIER_COUNT: QmdBits = (313, 317);
pub const SHARED_MEMORY_SIZE: QmdBits = (320, 337);
pub const SHADER_LOCAL_MEMORY_LOW_SIZE: QmdBits = (352, 375);
pub const SHADER_LOCAL_MEMORY_HIGH_SIZE: QmdBits = (384, 407);
pub const CONSTANT_BUFFER_VALID: QmdBits = (416, 423);
pub const RELEASE0_ENABLE: QmdBits = (448, 448);
/// 1: a 64-bit payload (a one-word release otherwise).
pub const RELEASE0_PAYLOAD64B: QmdBits = (449, 449);
pub const RELEASE0_ADDRESS_LOWER: QmdBits = (480, 511);
pub const RELEASE0_ADDRESS_UPPER: QmdBits = (512, 528);
pub const RELEASE0_PAYLOAD_LOWER: QmdBits = (544, 575);
pub const RELEASE0_PAYLOAD_UPPER: QmdBits = (576, 607);
pub const CONSTANT_BUFFERS: u32 = 8;

pub const fn constant_buffer_addr_lower(i: u32) -> QmdBits {
    (768 + 64 * i, 799 + 64 * i)
}
pub const fn constant_buffer_addr_upper(i: u32) -> QmdBits {
    (800 + 64 * i, 818 + 64 * i)
}
pub const fn constant_buffer_size_shifted4(i: u32) -> QmdBits {
    (819 + 64 * i, 831 + 64 * i)
}

pub const QMD_MAJOR_V5: u64 = 5;
pub const QMD_TYPE_GRID_CTA: u64 = 2;

/// Every field, by name (the overlap check's input).
pub fn qmd_fields() -> Vec<(String, QmdBits)> {
    let mut v: Vec<(String, QmdBits)> = [
        ("QMD_MINOR_VERSION", QMD_MINOR_VERSION),
        ("QMD_MAJOR_VERSION", QMD_MAJOR_VERSION),
        ("QMD_TYPE", QMD_TYPE),
        ("PROGRAM_ADDRESS_LOWER", PROGRAM_ADDRESS_LOWER),
        ("PROGRAM_ADDRESS_UPPER", PROGRAM_ADDRESS_UPPER),
        ("CTA_RASTER_WIDTH", CTA_RASTER_WIDTH),
        ("CTA_RASTER_HEIGHT", CTA_RASTER_HEIGHT),
        ("CTA_RASTER_DEPTH", CTA_RASTER_DEPTH),
        ("CTA_THREAD_DIMENSION0", CTA_THREAD_DIMENSION0),
        ("CTA_THREAD_DIMENSION1", CTA_THREAD_DIMENSION1),
        ("CTA_THREAD_DIMENSION2", CTA_THREAD_DIMENSION2),
        ("REGISTER_COUNT_V", REGISTER_COUNT_V),
        ("BARRIER_COUNT", BARRIER_COUNT),
        ("SHARED_MEMORY_SIZE", SHARED_MEMORY_SIZE),
        ("SHADER_LOCAL_MEMORY_LOW_SIZE", SHADER_LOCAL_MEMORY_LOW_SIZE),
        ("SHADER_LOCAL_MEMORY_HIGH_SIZE", SHADER_LOCAL_MEMORY_HIGH_SIZE),
        ("CONSTANT_BUFFER_VALID", CONSTANT_BUFFER_VALID),
        ("RELEASE0_ENABLE", RELEASE0_ENABLE),
        ("RELEASE0_PAYLOAD64B", RELEASE0_PAYLOAD64B),
        ("RELEASE0_ADDRESS_LOWER", RELEASE0_ADDRESS_LOWER),
        ("RELEASE0_ADDRESS_UPPER", RELEASE0_ADDRESS_UPPER),
        ("RELEASE0_PAYLOAD_LOWER", RELEASE0_PAYLOAD_LOWER),
        ("RELEASE0_PAYLOAD_UPPER", RELEASE0_PAYLOAD_UPPER),
    ]
    .into_iter()
    .map(|(n, b)| (n.to_string(), b))
    .collect();
    for i in 0..CONSTANT_BUFFERS {
        v.push((format!("CONSTANT_BUFFER_ADDR_LOWER({i})"), constant_buffer_addr_lower(i)));
        v.push((format!("CONSTANT_BUFFER_ADDR_UPPER({i})"), constant_buffer_addr_upper(i)));
        v.push((format!("CONSTANT_BUFFER_SIZE_SHIFTED4({i})"), constant_buffer_size_shifted4(i)));
    }
    v
}

/// The first two fields that share a bit, or one that leaves the 2048 bits.
pub fn qmd_layout_error() -> Option<String> {
    let f = qmd_fields();
    for (i, (a, (alo, ahi))) in f.iter().enumerate() {
        if alo > ahi || *ahi >= 2048 || ahi - alo >= 64 {
            return Some(format!("{a} [{alo}, {ahi}] is not a field of at most 64 of the 2048 bits"));
        }
        for (b, (blo, bhi)) in &f[i + 1..] {
            if alo <= bhi && blo <= ahi {
                return Some(format!("{a} [{alo}, {ahi}] overlaps {b} [{blo}, {bhi}]"));
            }
        }
    }
    None
}

#[repr(C, align(256))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QmdV5 {
    pub words: [u32; 64],
}

impl Default for QmdV5 {
    fn default() -> Self {
        QmdV5 { words: [0; 64] }
    }
}

fn mask(width: u32) -> u64 {
    if width >= 64 {
        u64::MAX
    } else {
        (1 << width) - 1
    }
}

impl QmdV5 {
    /// Writes `val` (truncated to the field) into bits `lo..=hi`.
    pub fn set_bits(&mut self, lo: u32, hi: u32, val: u64) {
        assert!(lo <= hi && hi < 2048 && hi - lo < 64, "QMD field [{lo}, {hi}]");
        let val = val & mask(hi - lo + 1);
        for bit in lo..=hi {
            let (w, b) = ((bit / 32) as usize, bit % 32);
            let v = (val >> (bit - lo)) & 1;
            self.words[w] = (self.words[w] & !(1 << b)) | ((v as u32) << b);
        }
    }

    pub fn get_bits(&self, lo: u32, hi: u32) -> u64 {
        assert!(lo <= hi && hi < 2048 && hi - lo < 64, "QMD field [{lo}, {hi}]");
        (lo..=hi).fold(0u64, |acc, bit| acc | u64::from((self.words[(bit / 32) as usize] >> (bit % 32)) & 1) << (bit - lo))
    }

    pub fn set(&mut self, f: QmdBits, val: u64) {
        self.set_bits(f.0, f.1, val)
    }

    pub fn get(&self, f: QmdBits) -> u64 {
        self.get_bits(f.0, f.1)
    }

    pub fn program_address(&self) -> u64 {
        self.get(PROGRAM_ADDRESS_LOWER) | self.get(PROGRAM_ADDRESS_UPPER) << 32
    }

    pub fn constant_buffer(&self, i: u32) -> (u64, u32) {
        let addr = self.get(constant_buffer_addr_lower(i)) | self.get(constant_buffer_addr_upper(i)) << 32;
        (addr, (self.get(constant_buffer_size_shifted4(i)) << 4) as u32)
    }

    pub fn release0(&self) -> Option<(u64, u64, bool)> {
        (self.get(RELEASE0_ENABLE) == 1).then(|| {
            let addr = self.get(RELEASE0_ADDRESS_LOWER) | self.get(RELEASE0_ADDRESS_UPPER) << 32;
            let payload = self.get(RELEASE0_PAYLOAD_LOWER) | self.get(RELEASE0_PAYLOAD_UPPER) << 32;
            (addr, payload, self.get(RELEASE0_PAYLOAD64B) == 1)
        })
    }

    pub fn to_bytes(&self) -> [u8; 256] {
        let mut b = [0u8; 256];
        for (i, w) in self.words.iter().enumerate() {
            b[4 * i..4 * i + 4].copy_from_slice(&w.to_le_bytes());
        }
        b
    }

    pub fn from_bytes(b: &[u8; 256]) -> QmdV5 {
        let mut q = QmdV5::default();
        for (i, w) in q.words.iter_mut().enumerate() {
            *w = u32::from_le_bytes(b[4 * i..4 * i + 4].try_into().unwrap());
        }
        q
    }

    /// A QMDV05_00 for one launch of the kernel `desc` describes, its code at `program_va`,
    /// constant bank 0 at `cbuf0_va`. `inline_release_sem`: a 64-bit semaphore release the
    /// grid does when it finishes.
    pub fn from_desc(
        program_va: GpuPtr,
        desc: &QmdKernelDesc,
        grid: [u32; 3],
        cbuf0_va: GpuPtr,
        cbuf0_size: u32,
        inline_release_sem: Option<(GpuPtr, u64)>,
    ) -> Result<Self, NvError> {
        let wg = desc.workgroup;
        if grid.contains(&0) || grid[1] > 0xFFFF || grid[2] > 0xFFFF {
            return Err(NvError::InvalidArg("a grid of 0 CTAs on an axis, or more than 65535 in y or z"));
        }
        if wg.contains(&0) || wg.iter().any(|&w| w > 0xFFFF) || wg.iter().map(|&w| u64::from(w)).product::<u64>() > 1024 {
            return Err(NvError::InvalidArg("a workgroup of 0 or more than 1024 threads"));
        }
        if desc.reg_count == 0 {
            return Err(NvError::InvalidArg("a kernel declaring no registers"));
        }
        if program_va.0 % 256 != 0 || program_va.0 >> 49 != 0 {
            return Err(NvError::InvalidArg("program code not 256-byte aligned in 49 bits"));
        }
        if cbuf0_va.0 % 256 != 0 || cbuf0_va.0 >> 51 != 0 || cbuf0_size % 16 != 0 || cbuf0_size > 0x1_0000 || cbuf0_size < desc.cbuf0_size {
            return Err(NvError::InvalidArg("constant bank 0 unaligned, too large or smaller than the kernel's"));
        }
        if desc.shared_bytes_total >> 18 != 0 || desc.local_mem_bytes >> 24 != 0 || desc.barrier_count > 31 {
            return Err(NvError::InvalidArg("shared memory, local memory or barriers past their QMD fields"));
        }
        let mut q = QmdV5::default();
        q.set(QMD_MAJOR_VERSION, QMD_MAJOR_V5);
        q.set(QMD_MINOR_VERSION, 0);
        q.set(QMD_TYPE, QMD_TYPE_GRID_CTA);
        q.set(PROGRAM_ADDRESS_LOWER, program_va.0 & 0xFFFF_FFFF);
        q.set(PROGRAM_ADDRESS_UPPER, program_va.0 >> 32);
        q.set(CTA_RASTER_WIDTH, u64::from(grid[0]));
        q.set(CTA_RASTER_HEIGHT, u64::from(grid[1]));
        q.set(CTA_RASTER_DEPTH, u64::from(grid[2]));
        q.set(CTA_THREAD_DIMENSION0, u64::from(wg[0]));
        q.set(CTA_THREAD_DIMENSION1, u64::from(wg[1]));
        q.set(CTA_THREAD_DIMENSION2, u64::from(wg[2]));
        q.set(REGISTER_COUNT_V, u64::from(desc.reg_count));
        q.set(BARRIER_COUNT, u64::from(desc.barrier_count));
        q.set(SHARED_MEMORY_SIZE, u64::from(desc.shared_bytes_total));
        q.set(SHADER_LOCAL_MEMORY_LOW_SIZE, u64::from(desc.local_mem_bytes));
        q.set(CONSTANT_BUFFER_VALID, 1);
        q.set(constant_buffer_addr_lower(0), cbuf0_va.0 & 0xFFFF_FFFF);
        q.set(constant_buffer_addr_upper(0), cbuf0_va.0 >> 32);
        q.set(constant_buffer_size_shifted4(0), u64::from(cbuf0_size >> 4));
        if let Some((sem, payload)) = inline_release_sem {
            if sem.0 % 8 != 0 || sem.0 >> 49 != 0 {
                return Err(NvError::InvalidArg("a release semaphore not 8-byte aligned in 49 bits"));
            }
            q.set(RELEASE0_ENABLE, 1);
            q.set(RELEASE0_PAYLOAD64B, 1);
            q.set(RELEASE0_ADDRESS_LOWER, sem.0 & 0xFFFF_FFFF);
            q.set(RELEASE0_ADDRESS_UPPER, sem.0 >> 32);
            q.set(RELEASE0_PAYLOAD_LOWER, payload & 0xFFFF_FFFF);
            q.set(RELEASE0_PAYLOAD_UPPER, payload >> 32);
        }
        Ok(q)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qmdv5_bitfields_non_overlapping_and_matches_qmd_kernel_desc() {
        assert_eq!(qmd_layout_error(), None, "the field table");
        assert_eq!(core::mem::size_of::<QmdV5>(), 256);
        assert_eq!(core::mem::align_of::<QmdV5>(), 256);
        // Each field holds its widest value and leaves every other bit alone.
        for (name, (lo, hi)) in qmd_fields() {
            let mut q = QmdV5::default();
            let all = mask(hi - lo + 1);
            q.set_bits(lo, hi, u64::MAX);
            assert_eq!(q.get_bits(lo, hi), all, "{name} reads back");
            let ones: u32 = q.words.iter().map(|w| w.count_ones()).sum();
            assert_eq!(ones, hi - lo + 1, "{name} sets only its own bits");
            q.set_bits(lo, hi, 0x5A5A_5A5A_5A5A_5A5A);
            assert_eq!(q.get_bits(lo, hi), 0x5A5A_5A5A_5A5A_5A5A & all, "{name} truncates to its width");
        }

        // From a real kernel's descriptor (Slice 3A's canary), every field verbatim.
        let sass = crate::launch::canary_sass(0x1337_BEEF).expect("the canary compiles");
        let mut desc = sass.to_qmd_desc().unwrap();
        desc.workgroup = [32, 4, 2];
        desc.barrier_count = 1;
        desc.local_mem_bytes = 0x30;
        let (prog, cb, sem) = (GpuPtr(0x80_0001_2300), GpuPtr(0x1_0004_0400), GpuPtr(0x1_0002_0008));
        let q = QmdV5::from_desc(prog, &desc, [70_000, 3, 2], cb, desc.cbuf0_size, Some((sem, 0x1_0000_0007))).unwrap();
        for (f, want, what) in [
            (QMD_MAJOR_VERSION, 5, "major version"),
            (QMD_TYPE, QMD_TYPE_GRID_CTA, "QMD type"),
            (CTA_RASTER_WIDTH, 70_000, "grid x"),
            (CTA_RASTER_HEIGHT, 3, "grid y"),
            (CTA_RASTER_DEPTH, 2, "grid z"),
            (CTA_THREAD_DIMENSION0, 32, "workgroup x"),
            (CTA_THREAD_DIMENSION1, 4, "workgroup y"),
            (CTA_THREAD_DIMENSION2, 2, "workgroup z"),
            (REGISTER_COUNT_V, u64::from(desc.reg_count), "the register count, verbatim"),
            (BARRIER_COUNT, 1, "barriers"),
            (SHARED_MEMORY_SIZE, u64::from(desc.shared_bytes_total), "shared memory, verbatim"),
            (SHADER_LOCAL_MEMORY_LOW_SIZE, 0x30, "local memory"),
            (CONSTANT_BUFFER_VALID, 1, "bank 0 valid"),
        ] {
            assert_eq!(q.get(f), want, "{what}");
        }
        assert_eq!(desc.shared_bytes_total, 0x400, "the canary uses only the reserved window");
        assert_eq!(q.program_address(), prog.0);
        assert_eq!(q.constant_buffer(0), (cb.0, desc.cbuf0_size));
        assert_eq!(q.release0(), Some((sem.0, 0x1_0000_0007, true)));
        assert_eq!(QmdV5::from_bytes(&q.to_bytes()), q, "the byte image round-trips");
        let plain = QmdV5::from_desc(prog, &desc, [1, 1, 1], cb, desc.cbuf0_size, None).unwrap();
        assert_eq!(plain.release0(), None);

        // What a QMD cannot carry is refused, not truncated.
        for (prog, grid, cb, size) in [
            (prog, [0, 1, 1], cb, desc.cbuf0_size),
            (prog, [1, 0x1_0000, 1], cb, desc.cbuf0_size),
            (GpuPtr(prog.0 + 16), [1, 1, 1], cb, desc.cbuf0_size),
            (prog, [1, 1, 1], GpuPtr(cb.0 + 64), desc.cbuf0_size),
            (prog, [1, 1, 1], cb, desc.cbuf0_size - 16),
        ] {
            assert!(QmdV5::from_desc(prog, &desc, grid, cb, size, None).is_err(), "grid {grid:?} prog {:#x} cbuf {:#x}+{size:#x}", prog.0, cb.0);
        }
        let mut big = desc.clone();
        big.workgroup = [1024, 2, 1];
        assert!(QmdV5::from_desc(prog, &big, [1, 1, 1], cb, desc.cbuf0_size, None).is_err(), "2048 threads per CTA");
    }
}
