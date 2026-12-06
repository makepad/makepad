//! `MKPSASS1`: a kernel as raw SM120 SASS, with everything a launch needs, in one small
//! fail-closed container. No `.cubin`, no ELF, no loader: the instruction words go to VRAM as
//! they are, the `QmdKernelDesc` fills the QMD, and the named parameter slots let a caller that
//! never saw the compiler's `ComputeLayout` (a JIT domain loading a blob from `/store`) pack
//! the parameter block.
//!
//! ```text
//! 0   magic "MKPSASS1"            8  version u16, arch u16    12  CRC-32 (IEEE) of bytes[16..]
//! 16  total length u32           20  code bytes u32          24  slots u16, entry name len u16
//! 28  exit offsets u32           32..64 zero
//! 64  entry name, descriptor (64 bytes), exit offsets (u32 each),
//!     slots (name len u16, kind u8, 0 u8, offset u32, size u32, name), code
//! ```
//! Everything little-endian. `decode` refuses a wrong magic, version or architecture, a bad
//! CRC, a truncated or overlong file, nonzero reserved bytes, and any descriptor `validate`
//! refuses; what it returns can be launched as is.

use crate::gsp_boot::crc32;
use crate::launch::SM120_CBANK_MEM_DESC_OFFSET;
use crate::NvError;
use makepad_os_nv_sass::{CompiledSass, QmdKernelDesc, SassArch};
use makepad_shader::makepad_live_id::LiveId;
use makepad_shader::shader_ir_compute::ComputeSlotKind;

pub const MKPSASS_MAGIC: [u8; 8] = *b"MKPSASS1";
pub const MKPSASS_VERSION: u16 = 1;
pub const MKPSASS_ARCH_SM120: u16 = 120;
pub const MKPSASS_HEADER_LEN: usize = 64;
pub const MKPSASS_MAX_SLOTS: usize = 64;
pub const MKPSASS_MAX_CODE_BYTES: usize = 4 << 20;
pub const MKPSASS_MAX_EXITS: usize = 4096;
pub const MKPSASS_MAX_NAME: usize = 256;
const DESC_LEN: usize = 64;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParamSlotKind {
    BufferRo = 0,
    BufferRw = 1,
    ParamScalar = 2,
}

impl ParamSlotKind {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::BufferRo),
            1 => Some(Self::BufferRw),
            2 => Some(Self::ParamScalar),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParamSlotDesc {
    pub name: String,
    pub offset: u32,
    pub size: u32,
    pub kind: ParamSlotKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NvKernelBinary {
    pub arch: SassArch,
    pub entry_name: String,
    pub desc: QmdKernelDesc,
    pub slots: Vec<ParamSlotDesc>,
    pub code_bytes: Vec<u8>,
}

fn bad(why: &'static str) -> NvError {
    NvError::InvalidArg(why)
}

/// A bounds-checked little-endian reader.
struct Rd<'b> {
    b: &'b [u8],
    at: usize,
}

impl<'b> Rd<'b> {
    fn take(&mut self, n: usize) -> Result<&'b [u8], NvError> {
        let end = self.at.checked_add(n).filter(|&e| e <= self.b.len()).ok_or(bad("a truncated MKPSASS1 container"))?;
        let s = &self.b[self.at..end];
        self.at = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, NvError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, NvError> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32, NvError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn text(&mut self, n: usize) -> Result<String, NvError> {
        let s = core::str::from_utf8(self.take(n)?).map_err(|_| bad("an MKPSASS1 name that is not UTF-8"))?;
        Ok(s.to_string())
    }
}

impl NvKernelBinary {
    /// The container of a compiled kernel. Slots are named from `slot_names` by their
    /// `ComputeLayout` name (`slot_<offset>` when not listed).
    pub fn from_compiled_sass(sass: &CompiledSass, slot_names: &[(&str, LiveId)]) -> Result<Self, NvError> {
        let desc = sass.to_qmd_desc().map_err(NvError::SassCompile)?;
        let slots = sass
            .layout
            .slots
            .iter()
            .map(|s| ParamSlotDesc {
                name: slot_names.iter().find(|(_, id)| *id == s.name).map_or_else(|| format!("slot_{}", s.offset), |(n, _)| n.to_string()),
                offset: s.offset,
                size: s.size,
                kind: match s.kind {
                    ComputeSlotKind::Buffer { writable: true } => ParamSlotKind::BufferRw,
                    ComputeSlotKind::Buffer { writable: false } => ParamSlotKind::BufferRo,
                    ComputeSlotKind::Param { .. } => ParamSlotKind::ParamScalar,
                },
            })
            .collect();
        let bin = NvKernelBinary { arch: sass.arch, entry_name: sass.entry_name.clone(), desc, slots, code_bytes: sass.code_bytes() };
        bin.validate()?;
        Ok(bin)
    }

    /// Every invariant a launch relies on; a container that fails one is never launched.
    pub fn validate(&self) -> Result<(), NvError> {
        let d = &self.desc;
        if self.arch != SassArch::Sm120 {
            return Err(bad("MKPSASS1 code for another architecture"));
        }
        let n = self.code_bytes.len();
        if n == 0 || n % 16 != 0 || n > MKPSASS_MAX_CODE_BYTES || n as u64 != u64::from(d.code_bytes_len) {
            return Err(bad("MKPSASS1 code empty, not whole instructions, too large or not its declared length"));
        }
        if self.entry_name.is_empty() || self.entry_name.len() > MKPSASS_MAX_NAME {
            return Err(bad("an MKPSASS1 entry name empty or too long"));
        }
        if d.reg_count == 0 {
            return Err(bad("an MKPSASS1 kernel declaring no registers"));
        }
        if d.workgroup.iter().any(|&w| w == 0 || w > 0xFFFF) || d.workgroup.iter().map(|&w| u64::from(w)).product::<u64>() > 1024 {
            return Err(bad("an MKPSASS1 workgroup of 0 or more than 1024 threads"));
        }
        if d.barrier_count > 31 {
            return Err(bad("an MKPSASS1 kernel with more than 31 barriers"));
        }
        let shared = d.reserved_shared_bytes.checked_add(d.static_shared_bytes).and_then(|v| v.checked_add(d.dynamic_shared_bytes));
        if shared != Some(d.shared_bytes_total) || d.shared_bytes_total >> 18 != 0 || d.local_mem_bytes >> 24 != 0 {
            return Err(bad("MKPSASS1 shared or local memory inconsistent or past its QMD field"));
        }
        let desc_end = (SM120_CBANK_MEM_DESC_OFFSET + 8) as u32;
        let params_end = u32::from(d.param_cbank_offset).checked_add(d.param_size);
        if u32::from(d.param_cbank_offset) < desc_end || d.cbuf0_size % 16 != 0 || d.cbuf0_size > 0x1_0000 || params_end.is_none_or(|e| e > d.cbuf0_size) {
            return Err(bad("an MKPSASS1 constant bank that overlaps the memory descriptor or misses its parameters"));
        }
        for &o in d.ntid_offsets.iter().chain(&d.nctaid_offsets) {
            let (lo, hi) = (u32::from(o), u32::from(o) + 4);
            let overlaps_desc = lo < desc_end && hi > SM120_CBANK_MEM_DESC_OFFSET as u32;
            if hi > d.cbuf0_size || o % 4 != 0 || overlaps_desc {
                return Err(bad("an MKPSASS1 grid word outside constant bank 0 or over the memory descriptor"));
            }
        }
        if d.exit_offsets.is_empty() || d.exit_offsets.len() > MKPSASS_MAX_EXITS || d.exit_offsets.iter().any(|&e| e >= d.code_bytes_len || e % 16 != 0) {
            return Err(bad("MKPSASS1 exit offsets missing or outside the code"));
        }
        if self.slots.len() > MKPSASS_MAX_SLOTS {
            return Err(bad("more than 64 MKPSASS1 parameter slots"));
        }
        for (i, s) in self.slots.iter().enumerate() {
            if s.name.is_empty() || s.name.len() > MKPSASS_MAX_NAME || self.slots[..i].iter().any(|t| t.name == s.name) {
                return Err(bad("an MKPSASS1 slot name empty, too long or repeated"));
            }
            let fits = s.offset.checked_add(s.size).is_some_and(|e| e <= d.param_size);
            let size_ok = match s.kind {
                ParamSlotKind::BufferRo | ParamSlotKind::BufferRw => s.size == 8,
                ParamSlotKind::ParamScalar => s.size == 4 || s.size == 8,
            };
            if !fits || !size_ok || s.offset % s.size != 0 {
                return Err(bad("an MKPSASS1 slot past the parameter block or of a size it cannot hold"));
            }
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>, NvError> {
        self.validate()?;
        let d = &self.desc;
        let mut b = vec![0u8; MKPSASS_HEADER_LEN];
        b.extend_from_slice(self.entry_name.as_bytes());
        let put32 = |b: &mut Vec<u8>, v: u32| b.extend_from_slice(&v.to_le_bytes());
        let put16 = |b: &mut Vec<u8>, v: u16| b.extend_from_slice(&v.to_le_bytes());
        put32(&mut b, d.code_bytes_len);
        b.extend_from_slice(&[d.reg_count, d.barrier_count, d.conv_barrier_count, 0]);
        for v in [d.shared_bytes_total, d.reserved_shared_bytes, d.static_shared_bytes, d.dynamic_shared_bytes, d.local_mem_bytes] {
            put32(&mut b, v);
        }
        for v in d.workgroup {
            put32(&mut b, v);
        }
        put16(&mut b, d.param_cbank_offset);
        put16(&mut b, 0);
        put32(&mut b, d.param_size);
        put32(&mut b, d.cbuf0_size);
        for v in d.ntid_offsets.iter().chain(&d.nctaid_offsets) {
            put16(&mut b, *v);
        }
        for &e in &d.exit_offsets {
            put32(&mut b, e);
        }
        for s in &self.slots {
            put16(&mut b, s.name.len() as u16);
            b.extend_from_slice(&[s.kind as u8, 0]);
            put32(&mut b, s.offset);
            put32(&mut b, s.size);
            b.extend_from_slice(s.name.as_bytes());
        }
        b.extend_from_slice(&self.code_bytes);
        let total = u32::try_from(b.len()).map_err(|_| bad("an MKPSASS1 container past 4 GiB"))?;
        b[0..8].copy_from_slice(&MKPSASS_MAGIC);
        b[8..10].copy_from_slice(&MKPSASS_VERSION.to_le_bytes());
        b[10..12].copy_from_slice(&MKPSASS_ARCH_SM120.to_le_bytes());
        b[16..20].copy_from_slice(&total.to_le_bytes());
        b[20..24].copy_from_slice(&(self.code_bytes.len() as u32).to_le_bytes());
        b[24..26].copy_from_slice(&(self.slots.len() as u16).to_le_bytes());
        b[26..28].copy_from_slice(&(self.entry_name.len() as u16).to_le_bytes());
        b[28..32].copy_from_slice(&(d.exit_offsets.len() as u32).to_le_bytes());
        let crc = crc32(&b[16..]);
        b[12..16].copy_from_slice(&crc.to_le_bytes());
        Ok(b)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, NvError> {
        if bytes.len() < MKPSASS_HEADER_LEN {
            return Err(bad("a truncated MKPSASS1 container"));
        }
        let mut h = Rd { b: &bytes[..MKPSASS_HEADER_LEN], at: 0 };
        if h.take(8)? != MKPSASS_MAGIC {
            return Err(bad("not an MKPSASS1 container"));
        }
        if h.u16()? != MKPSASS_VERSION {
            return Err(bad("an MKPSASS1 version this driver does not read"));
        }
        if h.u16()? != MKPSASS_ARCH_SM120 {
            return Err(bad("MKPSASS1 code for another architecture"));
        }
        let crc = h.u32()?;
        let total = h.u32()? as usize;
        if total != bytes.len() {
            return Err(bad("an MKPSASS1 container truncated or with trailing bytes"));
        }
        if crc != crc32(&bytes[16..]) {
            return Err(bad("an MKPSASS1 container that fails its CRC-32"));
        }
        let code_len = h.u32()? as usize;
        let slot_count = h.u16()? as usize;
        let name_len = h.u16()? as usize;
        let exit_count = h.u32()? as usize;
        if h.take(32)?.iter().any(|&b| b != 0) {
            return Err(bad("nonzero reserved MKPSASS1 header bytes"));
        }
        if code_len > MKPSASS_MAX_CODE_BYTES || slot_count > MKPSASS_MAX_SLOTS || name_len > MKPSASS_MAX_NAME || exit_count > MKPSASS_MAX_EXITS {
            return Err(bad("an MKPSASS1 container past its limits"));
        }
        let mut r = Rd { b: bytes, at: MKPSASS_HEADER_LEN };
        let entry_name = r.text(name_len)?;
        let mut dr = Rd { b: r.take(DESC_LEN)?, at: 0 };
        let code_bytes_len = dr.u32()?;
        let (reg_count, barrier_count, conv_barrier_count) = (dr.u8()?, dr.u8()?, dr.u8()?);
        if dr.u8()? != 0 {
            return Err(bad("nonzero reserved MKPSASS1 descriptor bytes"));
        }
        let mut w5 = [0u32; 5];
        for v in &mut w5 {
            *v = dr.u32()?;
        }
        let workgroup = [dr.u32()?, dr.u32()?, dr.u32()?];
        let param_cbank_offset = dr.u16()?;
        if dr.u16()? != 0 {
            return Err(bad("nonzero reserved MKPSASS1 descriptor bytes"));
        }
        let (param_size, cbuf0_size) = (dr.u32()?, dr.u32()?);
        let ntid_offsets = [dr.u16()?, dr.u16()?, dr.u16()?];
        let nctaid_offsets = [dr.u16()?, dr.u16()?, dr.u16()?];
        let mut exit_offsets = Vec::with_capacity(exit_count);
        for _ in 0..exit_count {
            exit_offsets.push(r.u32()?);
        }
        let mut slots = Vec::with_capacity(slot_count);
        for _ in 0..slot_count {
            let n = r.u16()? as usize;
            if n > MKPSASS_MAX_NAME {
                return Err(bad("an MKPSASS1 slot name too long"));
            }
            let kind = ParamSlotKind::from_u8(r.u8()?).ok_or(bad("an unknown MKPSASS1 slot kind"))?;
            if r.u8()? != 0 {
                return Err(bad("nonzero reserved MKPSASS1 slot bytes"));
            }
            let (offset, size) = (r.u32()?, r.u32()?);
            slots.push(ParamSlotDesc { name: r.text(n)?, offset, size, kind });
        }
        let code_bytes = r.take(code_len)?.to_vec();
        if r.at != bytes.len() {
            return Err(bad("an MKPSASS1 container truncated or with trailing bytes"));
        }
        let [shared_bytes_total, reserved_shared_bytes, static_shared_bytes, dynamic_shared_bytes, local_mem_bytes] = w5;
        let desc = QmdKernelDesc {
            code_bytes_len,
            reg_count,
            barrier_count,
            conv_barrier_count,
            shared_bytes_total,
            reserved_shared_bytes,
            static_shared_bytes,
            dynamic_shared_bytes,
            local_mem_bytes,
            workgroup,
            param_cbank_offset,
            param_size,
            cbuf0_size,
            ntid_offsets,
            nctaid_offsets,
            exit_offsets,
        };
        let bin = NvKernelBinary { arch: SassArch::Sm120, entry_name, desc, slots, code_bytes };
        bin.validate()?;
        Ok(bin)
    }

    pub fn slot(&self, name: &str) -> Option<&ParamSlotDesc> {
        self.slots.iter().find(|s| s.name == name)
    }

    /// The parameter block from named values: a buffer's GPU address or a scalar's bits (the
    /// low 4 bytes for a 4-byte slot). Unnamed slots stay zero; an unknown name is refused.
    pub fn pack_params(&self, bindings: &[(&str, u64)]) -> Result<Vec<u8>, NvError> {
        let mut p = vec![0u8; self.desc.param_size as usize];
        for &(name, value) in bindings {
            let s = self.slot(name).ok_or(bad("a parameter the kernel does not have"))?;
            let at = s.offset as usize;
            let dst = p.get_mut(at..at + s.size as usize).ok_or(bad("a parameter slot past its block"))?;
            match s.size {
                8 => dst.copy_from_slice(&value.to_le_bytes()),
                4 => dst.copy_from_slice(&(value as u32).to_le_bytes()),
                _ => return Err(bad("a parameter slot of a size it cannot hold")),
            }
        }
        Ok(p)
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch::{rms_norm_sass, vec_add_ir, vec_add_params, vec_add_sass};
    use crate::GpuPtr;

    fn vec_add_bin() -> NvKernelBinary {
        let names = ["a", "b", "c", "n"].map(|n| (n, LiveId::from_str(n)));
        NvKernelBinary::from_compiled_sass(&vec_add_sass().unwrap(), &names).unwrap()
    }

    #[test]
    fn mkpsass1_encode_decode_crc_and_fail_closed_validation() {
        // Round trips, byte for byte, for vec_add and rms_norm (shared memory and a barrier).
        let va = vec_add_bin();
        let sass = vec_add_sass().unwrap();
        assert_eq!(va.code_bytes, sass.code_bytes());
        assert_eq!(va.desc, sass.to_qmd_desc().unwrap());
        let (rn, _) = rms_norm_sass().unwrap();
        let rn_bin = NvKernelBinary::from_compiled_sass(&rn, &[]).unwrap();
        assert!(rn_bin.desc.static_shared_bytes >= 256 && rn_bin.desc.barrier_count == 1, "rms_norm keeps its shared memory and barrier");
        for bin in [&va, &rn_bin] {
            let bytes = bin.encode().unwrap();
            assert_eq!(&bytes[..8], b"MKPSASS1");
            let back = NvKernelBinary::decode(&bytes).unwrap();
            assert_eq!(&back, bin);
            assert_eq!(back.encode().unwrap(), bytes, "re-encoding is byte-identical");
        }
        assert!(rn_bin.slots.iter().all(|s| s.name.starts_with("slot_")), "unnamed slots are named by offset");

        // Named packing matches the layout's own packer.
        let (_, _, layout) = vec_add_ir().unwrap();
        let (c, a, b) = (GpuPtr(0x80_0000_3000), GpuPtr(0x80_0000_1000), GpuPtr(0x80_0000_2000));
        let packed = va.pack_params(&[("c", c.0), ("a", a.0), ("b", b.0), ("n", 1025)]).unwrap();
        assert_eq!(packed, vec_add_params(&layout, c, a, b, 1025).unwrap());
        assert!(va.pack_params(&[("d", 1)]).is_err(), "an unknown slot name is refused");
        assert_eq!(va.slot("c").map(|s| s.kind), Some(ParamSlotKind::BufferRw));
        assert_eq!(va.slot("a").map(|s| s.kind), Some(ParamSlotKind::BufferRo));
        assert_eq!(va.slot("n").map(|s| s.kind), Some(ParamSlotKind::ParamScalar));

        // Any flipped bit, in the header or the body, is caught.
        let bytes = va.encode().unwrap();
        for at in [0usize, 9, 11, 13, 17, 30, 40, 64, 70, 100, bytes.len() / 2, bytes.len() - 1] {
            let mut bad = bytes.clone();
            bad[at] ^= 0x04;
            assert!(NvKernelBinary::decode(&bad).is_err(), "a flipped bit at {at} decoded");
        }
        // Wrong magic, version or arch with a fixed-up CRC; a trailing byte; a truncation.
        let refix = |mut b: Vec<u8>| {
            let crc = crc32(&b[16..]);
            b[12..16].copy_from_slice(&crc.to_le_bytes());
            b
        };
        for (at, v) in [(7usize, b'2'), (8, 2), (10, 100)] {
            let mut b = bytes.clone();
            b[at] = v;
            assert!(NvKernelBinary::decode(&refix(b)).is_err(), "header byte {at} = {v} decoded");
        }
        let mut long = bytes.clone();
        long.push(0);
        assert!(NvKernelBinary::decode(&long).is_err(), "a trailing byte");
        let mut long = bytes.clone();
        long.push(0);
        let n = long.len() as u32;
        long[16..20].copy_from_slice(&n.to_le_bytes());
        assert!(NvKernelBinary::decode(&refix(long)).is_err(), "a trailing byte under a matching length and CRC");
        assert!(NvKernelBinary::decode(&bytes[..bytes.len() - 16]).is_err(), "a truncation");

        // What validate refuses: parameters over the memory descriptor, a bank too small, an
        // overflowing parameter end, a grid word on the descriptor, code not as declared.
        let mutated: Vec<(&str, Box<dyn Fn(&mut NvKernelBinary)>)> = vec![
            ("params below 0x360", Box::new(|b| b.desc.param_cbank_offset = 0x350)),
            ("bank smaller than its params", Box::new(|b| b.desc.cbuf0_size = 0x380)),
            ("param end overflows", Box::new(|b| b.desc.param_size = u32::MAX)),
            ("ntid on the descriptor", Box::new(|b| b.desc.ntid_offsets[0] = 0x35C)),
            ("nctaid past the bank", Box::new(|b| b.desc.nctaid_offsets[2] = 0xFFFC)),
            ("code length", Box::new(|b| b.desc.code_bytes_len += 16)),
            ("shared total", Box::new(|b| b.desc.shared_bytes_total += 16)),
            ("shared overflow", Box::new(|b| b.desc.dynamic_shared_bytes = u32::MAX)),
            ("exit past code", Box::new(|b| b.desc.exit_offsets.push(b.desc.code_bytes_len))),
            ("no registers", Box::new(|b| b.desc.reg_count = 0)),
            ("2048 threads", Box::new(|b| b.desc.workgroup = [1024, 2, 1])),
            ("repeated slot", Box::new(|b| b.slots[1].name = b.slots[0].name.clone())),
            ("slot past block", Box::new(|b| b.slots[0].offset = b.desc.param_size)),
            ("arch", Box::new(|b| b.arch = SassArch::Sm90)),
        ];
        for (what, f) in mutated {
            let mut b = va.clone();
            f(&mut b);
            assert!(b.validate().is_err() && b.encode().is_err(), "{what} passed validation");
        }
    }
}
