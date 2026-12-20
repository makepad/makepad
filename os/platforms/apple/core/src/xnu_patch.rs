//! Clean-room Mach-O 64-bit `MH_FILESET` kernelcache parser, locked-M4 `genter`/IMPDEF-sysreg
//! binary patcher, automatic `pt_attr[6]` discovery, and `MKXN` EL2 guest bundle format.
//!
//! Pure `#![no_std]`, allocation-free, `#![forbid(unsafe_code)]`, shared between the host loader
//! (`apple-img`) and the bare-metal EL2 hypervisor (`apple_hv`).
//!
//! Architectural reference: `docs/hw-specs/apple-m4-el2-gxf-sptm.md` §5.2–§5.5.
#![forbid(unsafe_code)]

pub const XNU_BUNDLE_MAGIC: [u8; 4] = *b"MKXN";
pub const XNU_BUNDLE_VERSION: u32 = 1;
pub const XNU_BUNDLE_HDR_LEN: usize = 4096;
pub const XNU_MAX_SEGS: usize = 16;
pub const XNU_CMDLINE_MAX: usize = 256;

const MH_MAGIC_64: u32 = 0xfeed_facf;
const LC_UNIXTHREAD: u32 = 0x05;
const LC_SEGMENT_64: u32 = 0x19;
const LC_FILESET_ENTRY: u32 = 0x8000_0035;

pub mod xnu_stage_flags {
    /// Stage 0: prune `/arm-io/ans` and `/arm-io/sart-ans` from guest ADT (zero storage exposure).
    pub const PRUNE_ANS: u32 = 1 << 0;
    /// Always prune `/arm-io/sep` from guest ADT (Prime Safety Directive).
    pub const PRUNE_SEP: u32 = 1 << 1;
    /// Always prune `/arm-io/qspi` from guest ADT (Prime Safety Directive).
    pub const PRUNE_QSPI: u32 = 1 << 2;
    /// Stage 1: enforce hard EL2 NVMe WRITE-BLOCK on SPTM table=6.
    pub const NVME_WRITE_BLOCK: u32 = 1 << 3;
    /// Stage 0: expose single boot CPU only (`cpus=1`).
    pub const SINGLE_CORE: u32 = 1 << 4;
}

pub mod vm_prot {
    pub const READ: u32 = 1;
    pub const WRITE: u32 = 2;
    pub const EXEC: u32 = 4;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct XnuSeg {
    pub name: [u8; 16],
    pub vmaddr: u64,
    pub vmsize: u64,
    pub fileoff: u64,
    pub filesize: u64,
    pub initprot: u32,
    pub maxprot: u32,
}

impl XnuSeg {
    pub const WIRE_LEN: usize = 56;

    pub fn name_str(&self) -> &str {
        let len = self.name.iter().position(|&b| b == 0).unwrap_or(self.name.len());
        core::str::from_utf8(&self.name[..len]).unwrap_or("")
    }

    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        if out.len() < Self::WIRE_LEN {
            return None;
        }
        out[0..16].copy_from_slice(&self.name);
        out[16..24].copy_from_slice(&self.vmaddr.to_le_bytes());
        out[24..32].copy_from_slice(&self.vmsize.to_le_bytes());
        out[32..40].copy_from_slice(&self.fileoff.to_le_bytes());
        out[40..48].copy_from_slice(&self.filesize.to_le_bytes());
        out[48..52].copy_from_slice(&self.initprot.to_le_bytes());
        out[52..56].copy_from_slice(&self.maxprot.to_le_bytes());
        Some(Self::WIRE_LEN)
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < Self::WIRE_LEN {
            return None;
        }
        let mut name = [0u8; 16];
        name.copy_from_slice(&bytes[0..16]);
        Some(Self {
            name,
            vmaddr: u64::from_le_bytes(bytes[16..24].try_into().ok()?),
            vmsize: u64::from_le_bytes(bytes[24..32].try_into().ok()?),
            fileoff: u64::from_le_bytes(bytes[32..40].try_into().ok()?),
            filesize: u64::from_le_bytes(bytes[40..48].try_into().ok()?),
            initprot: u32::from_le_bytes(bytes[48..52].try_into().ok()?),
            maxprot: u32::from_le_bytes(bytes[52..56].try_into().ok()?),
        })
    }
}

/// 4 KiB header prepended to a flat, already-patched XNU kernelcache uploaded via
/// `PushKind::GuestBlob` into `apple_hv`'s guest DRAM arena.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct XnuBundleHeader {
    pub stage_flags: u32,
    pub seg_count: u32,
    pub kernel_vmin: u64,
    pub kernel_vmax: u64,
    pub kernel_entry: u64,
    pub flat_len: u64,
    pub pt_attrs: [u64; 6],
    pub segs: [XnuSeg; XNU_MAX_SEGS],
    pub cmdline: [u8; XNU_CMDLINE_MAX],
}

impl Default for XnuBundleHeader {
    fn default() -> Self {
        Self {
            stage_flags: xnu_stage_flags::PRUNE_ANS
                | xnu_stage_flags::PRUNE_SEP
                | xnu_stage_flags::PRUNE_QSPI
                | xnu_stage_flags::NVME_WRITE_BLOCK
                | xnu_stage_flags::SINGLE_CORE,
            seg_count: 0,
            kernel_vmin: 0,
            kernel_vmax: 0,
            kernel_entry: 0,
            flat_len: 0,
            pt_attrs: [0; 6],
            segs: [XnuSeg::default(); XNU_MAX_SEGS],
            cmdline: [0; XNU_CMDLINE_MAX],
        }
    }
}

impl XnuBundleHeader {
    pub fn set_cmdline(&mut self, s: &str) {
        self.cmdline.fill(0);
        let n = s.len().min(XNU_CMDLINE_MAX - 1);
        self.cmdline[..n].copy_from_slice(&s.as_bytes()[..n]);
    }

    pub fn cmdline_str(&self) -> &str {
        let len = self.cmdline.iter().position(|&b| b == 0).unwrap_or(self.cmdline.len());
        core::str::from_utf8(&self.cmdline[..len]).unwrap_or("")
    }

    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        if out.len() < XNU_BUNDLE_HDR_LEN {
            return None;
        }
        out[..XNU_BUNDLE_HDR_LEN].fill(0);
        out[0..4].copy_from_slice(&XNU_BUNDLE_MAGIC);
        out[4..8].copy_from_slice(&XNU_BUNDLE_VERSION.to_le_bytes());
        out[8..12].copy_from_slice(&self.stage_flags.to_le_bytes());
        out[12..16].copy_from_slice(&self.seg_count.to_le_bytes());
        out[16..24].copy_from_slice(&self.kernel_vmin.to_le_bytes());
        out[24..32].copy_from_slice(&self.kernel_vmax.to_le_bytes());
        out[32..40].copy_from_slice(&self.kernel_entry.to_le_bytes());
        out[40..48].copy_from_slice(&self.flat_len.to_le_bytes());
        for (i, &va) in self.pt_attrs.iter().enumerate() {
            let off = 48 + i * 8;
            out[off..off + 8].copy_from_slice(&va.to_le_bytes());
        }
        let mut pos = 96;
        for seg in &self.segs {
            pos += seg.encode(&mut out[pos..])?;
        }
        out[pos..pos + XNU_CMDLINE_MAX].copy_from_slice(&self.cmdline);
        Some(XNU_BUNDLE_HDR_LEN)
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < XNU_BUNDLE_HDR_LEN {
            return None;
        }
        if bytes[0..4] != XNU_BUNDLE_MAGIC {
            return None;
        }
        let version = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
        if version != XNU_BUNDLE_VERSION {
            return None;
        }
        let stage_flags = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
        let seg_count = u32::from_le_bytes(bytes[12..16].try_into().ok()?);
        if seg_count as usize > XNU_MAX_SEGS {
            return None;
        }
        let kernel_vmin = u64::from_le_bytes(bytes[16..24].try_into().ok()?);
        let kernel_vmax = u64::from_le_bytes(bytes[24..32].try_into().ok()?);
        let kernel_entry = u64::from_le_bytes(bytes[32..40].try_into().ok()?);
        let flat_len = u64::from_le_bytes(bytes[40..48].try_into().ok()?);
        let mut pt_attrs = [0u64; 6];
        for (i, slot) in pt_attrs.iter_mut().enumerate() {
            let off = 48 + i * 8;
            *slot = u64::from_le_bytes(bytes[off..off + 8].try_into().ok()?);
        }
        let mut segs = [XnuSeg::default(); XNU_MAX_SEGS];
        let mut pos = 96;
        for seg in &mut segs {
            *seg = XnuSeg::decode(&bytes[pos..])?;
            pos += XnuSeg::WIRE_LEN;
        }
        let mut cmdline = [0u8; XNU_CMDLINE_MAX];
        cmdline.copy_from_slice(&bytes[pos..pos + XNU_CMDLINE_MAX]);
        Some(Self {
            stage_flags,
            seg_count,
            kernel_vmin,
            kernel_vmax,
            kernel_entry,
            flat_len,
            pt_attrs,
            segs,
            cmdline,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XnuMachoError {
    Truncated,
    BadMagic,
    TooManySegments,
    MissingEntry,
    InvalidSegment,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParsedXnuMacho {
    pub filetype: u32,
    pub kernel_vmin: u64,
    pub kernel_vmax: u64,
    pub kernel_entry: u64,
    pub seg_count: usize,
    pub segs: [XnuSeg; XNU_MAX_SEGS],
}

fn rd_u32(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

fn rd_u64(b: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(off..off + 8)?.try_into().ok()?))
}

/// Parses an arm64 64-bit Mach-O kernelcache (`MH_FILESET` or `MH_EXECUTE`) load commands.
pub fn parse_xnu_macho(bytes: &[u8]) -> Result<ParsedXnuMacho, XnuMachoError> {
    if bytes.len() < 32 {
        return Err(XnuMachoError::Truncated);
    }
    if rd_u32(bytes, 0) != Some(MH_MAGIC_64) {
        return Err(XnuMachoError::BadMagic);
    }
    let filetype = rd_u32(bytes, 12).ok_or(XnuMachoError::Truncated)?;
    let ncmds = rd_u32(bytes, 16).ok_or(XnuMachoError::Truncated)? as usize;
    let sizeofcmds = rd_u32(bytes, 20).ok_or(XnuMachoError::Truncated)? as usize;
    if 32usize.checked_add(sizeofcmds).is_none_or(|e| e > bytes.len()) {
        return Err(XnuMachoError::Truncated);
    }

    let mut segs = [XnuSeg::default(); XNU_MAX_SEGS];
    let mut seg_count = 0usize;
    let mut vmin = u64::MAX;
    let mut vmax = 0u64;
    let mut entry = 0u64;
    let mut off = 32usize;

    for _ in 0..ncmds {
        let cmd = rd_u32(bytes, off).ok_or(XnuMachoError::Truncated)?;
        let cmdsize = rd_u32(bytes, off + 4).ok_or(XnuMachoError::Truncated)? as usize;
        if cmdsize < 8 || off.checked_add(cmdsize).is_none_or(|e| e > bytes.len()) {
            return Err(XnuMachoError::Truncated);
        }
        if cmd == LC_SEGMENT_64 && cmdsize >= 72 {
            if seg_count >= XNU_MAX_SEGS {
                return Err(XnuMachoError::TooManySegments);
            }
            let mut name = [0u8; 16];
            name.copy_from_slice(&bytes[off + 8..off + 24]);
            let vmaddr = rd_u64(bytes, off + 24).ok_or(XnuMachoError::Truncated)?;
            let vmsize = rd_u64(bytes, off + 32).ok_or(XnuMachoError::Truncated)?;
            let fileoff = rd_u64(bytes, off + 40).ok_or(XnuMachoError::Truncated)?;
            let filesize = rd_u64(bytes, off + 48).ok_or(XnuMachoError::Truncated)?;
            let maxprot = rd_u32(bytes, off + 56).ok_or(XnuMachoError::Truncated)?;
            let initprot = rd_u32(bytes, off + 60).ok_or(XnuMachoError::Truncated)?;
            if vmsize != 0 {
                let end = vmaddr.checked_add(vmsize).ok_or(XnuMachoError::InvalidSegment)?;
                if fileoff.checked_add(filesize).is_none_or(|fe| fe > bytes.len() as u64) {
                    return Err(XnuMachoError::InvalidSegment);
                }
                vmin = vmin.min(vmaddr);
                vmax = vmax.max(end);
                segs[seg_count] = XnuSeg { name, vmaddr, vmsize, fileoff, filesize, initprot, maxprot };
                seg_count += 1;
            }
        } else if cmd == LC_UNIXTHREAD && cmdsize >= 16 + 33 * 8 {
            // ARM_THREAD_STATE64: x0..x28, fp, lr, sp, pc (32nd u64 after flavor/count)
            entry = rd_u64(bytes, off + 16 + 32 * 8).ok_or(XnuMachoError::Truncated)?;
        }
        off += cmdsize;
    }

    if entry == 0 || seg_count == 0 || vmin >= vmax {
        return Err(XnuMachoError::MissingEntry);
    }

    Ok(ParsedXnuMacho {
        filetype,
        kernel_vmin: vmin & !0x3fff,
        kernel_vmax: (vmax + 0x3fff) & !0x3fff,
        kernel_entry: entry,
        seg_count,
        segs,
    })
}

/// Locates the embedded `"com.apple.kernel"` `MH_EXECUTE` header VA inside an outer `MH_FILESET`
/// kernelcache via its `LC_FILESET_ENTRY` (`0x8000_0035`) load commands (`§9.6.7`).
///
/// The SPTM `DEBG` header must reference this inner kernel header VA (never the outer `MH_FILESET`
/// header VA) so `OSKext` does not build a `NULL`-site range covering every kext in the fileset.
pub fn find_fileset_kernel_vmaddr(bytes: &[u8]) -> Option<u64> {
    if bytes.len() < 32 || rd_u32(bytes, 0) != Some(MH_MAGIC_64) {
        return None;
    }
    let ncmds = rd_u32(bytes, 16)? as usize;
    let sizeofcmds = rd_u32(bytes, 20)? as usize;
    if 32usize.checked_add(sizeofcmds).is_none_or(|e| e > bytes.len()) {
        return None;
    }
    let mut off = 32usize;
    for _ in 0..ncmds {
        let cmd = rd_u32(bytes, off)?;
        let cmdsize = rd_u32(bytes, off + 4)? as usize;
        if cmdsize < 8 || off.checked_add(cmdsize).is_none_or(|e| e > bytes.len()) {
            return None;
        }
        if cmd == LC_FILESET_ENTRY && cmdsize >= 32 {
            let vmaddr = rd_u64(bytes, off + 8)?;
            let str_off = rd_u32(bytes, off + 24)? as usize;
            if str_off >= 32 && str_off < cmdsize {
                let raw = &bytes[off + str_off..off + cmdsize];
                let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
                if &raw[..end] == b"com.apple.kernel" {
                    return Some(vmaddr);
                }
            }
        }
        off += cmdsize;
    }
    None
}

/// Automatically locates all six `pt_attr_t` globals (`id = 0..5`) in `__DATA_CONST` by their
/// invariant `(page_size, page_shift, id, max_va)` footer (`+0x58..+0x78` of each 120-byte struct).
/// Avoids fragile version-specific symbol offsets across macOS releases.
pub fn find_pt_attrs(data_const_va: u64, data_const: &[u8]) -> Option<[u64; 6]> {
    const EXPECTED: [(u64, u64, u64); 6] = [
        (0x4000, 14, 0), // 16K user
        (0x1000, 12, 1), // 4K user
        (0x4000, 14, 2), // 16K kernel
        (0x4000, 14, 3), // 16K Stage-2 (42-bit)
        (0x4000, 14, 4), // 16K Stage-2 (36-bit)
        (0x1000, 12, 5), // 4K Stage-2
    ];
    let mut found = [0u64; 6];
    let mut mask = 0u8;
    // Each pt_attr_t is 0x78 bytes; (pg_size, pg_shift, id, max_va) sit at +0x58, +0x60, +0x68, +0x70.
    if data_const.len() < 0x78 {
        return None;
    }
    let limit = data_const.len() - 0x20;
    let mut off = 0x58usize;
    while off <= limit {
        let pg = rd_u64(data_const, off)?;
        if pg == 0x4000 || pg == 0x1000 {
            let shift = rd_u64(data_const, off + 8)?;
            let id = rd_u64(data_const, off + 16)?;
            let max_va = rd_u64(data_const, off + 24)?;
            let tcr = rd_u64(data_const, off - 8)?;
            if id < 6
                && tcr != 0
                && max_va >= 0x000f_ffff_ffff
                && (pg, shift, id) == EXPECTED[id as usize]
                && (mask & (1 << id)) == 0
            {
                let struct_start = off - 0x58;
                found[id as usize] = data_const_va.wrapping_add(struct_start as u64);
                mask |= 1 << id;
                if mask == 0x3f {
                    return Some(found);
                }
            }
        }
        off += 8;
    }
    if mask == 0x3f { Some(found) } else { None }
}

/// Encodes `hvc #imm16` (`0xd400_0002 | (imm16 << 5)`).
#[inline]
pub const fn encode_hvc(imm16: u16) -> u32 {
    0xd400_0002 | ((imm16 as u32) << 5)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct XnuPatchStats {
    pub genter_patched: u32,
    pub sprr_patched: u32,
    pub pmcr0_patched: u32,
    pub clpc_patched: u32,
    pub s36_c15_c0_patched: u32,
}

impl XnuPatchStats {
    pub const fn total(&self) -> u32 {
        self.genter_patched
            + self.sprr_patched
            + self.pmcr0_patched
            + self.clpc_patched
            + self.s36_c15_c0_patched
    }
}

/// Classifies and patches one AArch64 instruction word for locked-M4 EL2 execution per
/// `docs/hw-specs/apple-m4-el2-gxf-sptm.md` §5.3. Returns `Some(new_insn)` when patched.
pub fn patch_xnu_instruction(insn: u32, stats: &mut XnuPatchStats) -> Option<u32> {
    // 1. GXF `genter #imm5` (`0x0020_1420..0x0020_143f`) -> `hvc #imm5`
    //    `genter #0` -> `hvc #0` (SPTM/TXM dispatch); `genter #4` -> `hvc #4` (XNU_PANIC_BEGIN).
    if (insn & 0xffff_ffe0) == 0x0020_1420 {
        let imm = (insn & 0x1f) as u16;
        stats.genter_patched += 1;
        return Some(encode_hvc(imm));
    }

    // 1b. M4+ XNU `arm_init` / `arm_init_cpu` unconditionally executes `msr SMPRIMAP_EL2, xzr`
    //     (`0xd51c_12a0 | rt`) assuming VHE EL2 execution; EL2 already sets `SMPRIMAP_EL2 = 0`
    //     at `_start`, so NOP it for EL1 guest execution.
    if (insn & 0xffff_ffe0) == 0xd51c_12a0 {
        stats.s36_c15_c0_patched += 1;
        return Some(0xd503_201f); // nop
    }

    // 2. Locked Apple IMPDEF `MRS`/`MSR` (`S3_*`, bit 19 = o0 = 1).
    if (insn & 0xffd8_0000) != 0xd518_0000 {
        return None;
    }
    let is_read = (insn >> 21) & 1;
    let op1 = (insn >> 16) & 7;
    let crn = (insn >> 12) & 15;
    let crm = (insn >> 8) & 15;
    let op2 = (insn >> 5) & 7;
    let rt = insn & 0x1f;
    if crn != 15 {
        return None;
    }

    // SPRR shadows: `0x01c0..0x027f` (`op = (idx << 1) | is_write`, `rt = imm & 0x1f`).
    if op1 == 6 {
        let sprr_idx = match (crm, op2) {
            (1, 5) => Some(0u32), // SPRR_PERM_EL0
            (1, 6) => Some(1u32), // SPRR_PERM_EL1
            (3, 0) => Some(2u32), // SPRR_UMPRR_EL1
            _ => None,
        };
        if let Some(idx) = sprr_idx {
            let is_write = 1 - is_read;
            let op = (idx << 1) | is_write;
            let imm = (0x01c0 + (op << 5) + rt) as u16;
            stats.sprr_patched += 1;
            return Some(encode_hvc(imm));
        }
        // S3_6_C15_C0_4 (`op 0..1`) / S3_6_C15_C0_5 (`op 2..3`): `0x0a40..0x0abf`.
        if crm == 0 && (op2 == 4 || op2 == 5) {
            let op = ((op2 - 4) << 1) | is_read;
            let imm = (0x0a40 + (op << 5) + rt) as u16;
            stats.s36_c15_c0_patched += 1;
            return Some(encode_hvc(imm));
        }
    }

    // PMCR0 (`S3_1_C15_C0_0`): write `0x0380+rt`, read `0x03c0+rt`.
    if op1 == 1 && crm == 0 && op2 == 0 {
        let imm = ((if is_read != 0 { 0x03c0 } else { 0x0380 }) + rt) as u16;
        stats.pmcr0_patched += 1;
        return Some(encode_hvc(imm));
    }

    // CLPC shadows/counters (spec §2.4 & §5.3): `0x0400..0x0a3f` (`op = (reg << 1) | is_read`).
    // - `CLPC_CORE_PERF0..7`:        `S3_7_C15_C{0,2,4,6,8,10,12,14}_3` -> even regs `0,2..14`
    // - `CLPC_CORE_PERF_ENABLE0..7`: `S3_7_C15_C{1,3,5,7,9,11,13,15}_3` -> odd regs `1,3..15`
    // - `CLPC_CORE_PERF_CTRL2`:      `S3_7_C15_C5_0`                    -> reg `16`
    // - `CLPC_CORE_ACC0..4`:         `S3_1_C15_C{8..12}_3`              -> regs `17..21`
    // - `CLPC_MEM_STALL_CFG0..2`:    `S3_1_C15_C{0..2}_3`               -> regs `22..24`
    let clpc_reg = match (op1, crm, op2) {
        (7, c, 3) => Some(c),                    // PERF0..7 (even) & ENABLE0..7 (odd) -> 0..15
        (7, 5, 0) => Some(16),                   // CLPC_CORE_PERF_CTRL2
        (1, c @ 8..=12, 3) => Some(17 + (c - 8)), // CLPC_CORE_ACC0..4
        (1, c @ 0..=2, 3) => Some(22 + c),       // CLPC_MEM_STALL_CFG0..2
        _ => None,
    };
    if let Some(r) = clpc_reg {
        let op = (r << 1) | is_read;
        let imm = (0x0400 + (op << 5) + rt) as u16;
        stats.clpc_patched += 1;
        return Some(encode_hvc(imm));
    }

    None
}

/// Patches all 4-byte-aligned AArch64 instructions in an executable segment slice in place.
pub fn patch_xnu_exec_slice(bytes: &mut [u8], stats: &mut XnuPatchStats) {
    for chunk in bytes.chunks_exact_mut(4) {
        let insn = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        if let Some(patched) = patch_xnu_instruction(insn, stats) {
            chunk.copy_from_slice(&patched.to_le_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patches_genter_and_locked_sysregs_per_spec() {
        let mut st = XnuPatchStats::default();
        // genter #0 -> hvc #0; genter #4 -> hvc #4
        assert_eq!(patch_xnu_instruction(0x0020_1420, &mut st), Some(encode_hvc(0)));
        assert_eq!(patch_xnu_instruction(0x0020_1424, &mut st), Some(encode_hvc(4)));
        assert_eq!(st.genter_patched, 2);

        // MRS x8, S3_6_C15_C1_6 (SPRR_PERM_EL1 read, idx=1, is_write=0 -> op=2 -> 0x01c0 + 0x40 + 8 = 0x208)
        let mrs_sprr1 = 0xd538_0000 | (6 << 16) | (15 << 12) | (1 << 8) | (6 << 5) | 8;
        assert_eq!(patch_xnu_instruction(mrs_sprr1, &mut st), Some(encode_hvc(0x0208)));
        // MSR S3_6_C15_C1_5, x3 (SPRR_PERM_EL0 write, idx=0, is_write=1 -> op=1 -> 0x01c0 + 0x20 + 3 = 0x1e3)
        let msr_sprr0 = 0xd518_0000 | (6 << 16) | (15 << 12) | (1 << 8) | (5 << 5) | 3;
        assert_eq!(patch_xnu_instruction(msr_sprr0, &mut st), Some(encode_hvc(0x01e3)));
        assert_eq!(st.sprr_patched, 2);

        // MSR S3_1_C15_C0_0, x5 (PMCR0 write -> 0x0385) and MRS x9 (read -> 0x03c9)
        let msr_pmcr0 = 0xd518_0000 | (1 << 16) | (15 << 12) | 5;
        let mrs_pmcr0 = 0xd538_0000 | (1 << 16) | (15 << 12) | 9;
        assert_eq!(patch_xnu_instruction(msr_pmcr0, &mut st), Some(encode_hvc(0x0385)));
        assert_eq!(patch_xnu_instruction(mrs_pmcr0, &mut st), Some(encode_hvc(0x03c9)));
        assert_eq!(st.pmcr0_patched, 2);

        // Normal NOP untouched
        assert_eq!(patch_xnu_instruction(0xd503_201f, &mut st), None);
    }

    #[test]
    fn bundle_header_roundtrip() {
        let mut h = XnuBundleHeader::default();
        h.kernel_vmin = 0xffff_fe00_0700_4000;
        h.kernel_vmax = 0xffff_fe00_0e2f_8000;
        h.kernel_entry = 0xffff_fe00_0c0b_4000;
        h.flat_len = 0x72f_4000;
        h.seg_count = 1;
        h.pt_attrs = [1, 2, 3, 4, 5, 6];
        h.segs[0].vmaddr = h.kernel_vmin;
        h.segs[0].vmsize = 0x8000;
        h.set_cmdline("-v serial=3 debug=0x144");
        let mut buf = [0u8; XNU_BUNDLE_HDR_LEN];
        assert_eq!(h.encode(&mut buf), Some(XNU_BUNDLE_HDR_LEN));
        let dec = XnuBundleHeader::decode(&buf).unwrap();
        assert_eq!(dec, h);
        assert_eq!(dec.cmdline_str(), "-v serial=3 debug=0x144");
    }

    #[test]
    fn finds_six_pt_attrs_by_signature() {
        let mut buf = [0u8; 0x600];
        let specs = [
            (0x000usize, 0x1080_0336_511a_511u64, 0x4000u64, 14u64, 0u64, 0x7fff_ffff_ffffu64),
            (0x078, 0x1080_0336_5112_511, 0x1000, 12, 1, 0x7fff_ffff_ffff),
            (0x0f0, 0x1080_0336_511a_511, 0x4000, 14, 2, 0x7fff_ffff_ffff),
            (0x168, 0xe003_a596, 0x4000, 14, 3, 0x3ff_ffff_ffff),
            (0x1e0, 0xe003_a55c, 0x4000, 14, 4, 0xf_ffff_ffff),
            (0x258, 0xe003_2558, 0x1000, 12, 5, 0xff_ffff_ffff),
        ];
        for (off, tcr, pg, sh, id, maxv) in specs {
            buf[off + 0x50..off + 0x58].copy_from_slice(&tcr.to_le_bytes());
            buf[off + 0x58..off + 0x60].copy_from_slice(&pg.to_le_bytes());
            buf[off + 0x60..off + 0x68].copy_from_slice(&sh.to_le_bytes());
            buf[off + 0x68..off + 0x70].copy_from_slice(&id.to_le_bytes());
            buf[off + 0x70..off + 0x78].copy_from_slice(&maxv.to_le_bytes());
        }
        let base = 0xffff_fe00_07d6_4000u64;
        let found = find_pt_attrs(base, &buf).unwrap();
        assert_eq!(found, [base, base + 0x78, base + 0xf0, base + 0x168, base + 0x1e0, base + 0x258]);
    }
}

/// Airtight Stage 1 hardware Read-Only NVMe (`ANS3`) allowlist and zero-desync in-place SQE
/// defanging (`docs/hw-specs/apple-m4-el2-gxf-sptm.md` §9.8).
pub mod nvme_ro {
    pub const ANS3_LEGACY_ASQ_DB_OFF: u64 = 0x1000;
    pub const ANS3_LEGACY_ACQ_HEAD_OFF: u64 = 0x1004;
    pub const ANS3_LEGACY_IOSQ_DB_OFF: u64 = 0x1008;
    pub const ANS3_LEGACY_IOCQ_HEAD_OFF: u64 = 0x100c;
    pub const ANS3_LINEAR_SQ_CTRL_OFF: u64 = 0x24908;
    pub const ANS3_LINEAR_ASQ_DB_OFF: u64 = 0x2490c;
    pub const ANS3_LINEAR_IOSQ_DB_OFF: u64 = 0x24910;
    pub const ANS3_MAX_CID: u64 = 64;
    pub const ADMIN_TUNNEL: u8 = 0xd8;
    pub const TUNNEL_SUBCMD_OFF: u64 = 0x0c;
    pub const TUNNEL_STATUS_OFF: u64 = 0x4c;
    pub const IDENTIFY_CTRL_ONCS_OFF: u64 = 0x208;
    pub const IDENTIFY_ONCS_DSM_BIT: u16 = 1 << 2;
    pub const TCB_DMA_FROM_DEVICE: u8 = 1 << 0;
    pub const TCB_DMA_TO_DEVICE: u8 = 1 << 1;

    const IO_READ: u8 = 0x02;
    const ADMIN_IDENTIFY: u8 = 0x06;
    const ADMIN_GET_FEATURES: u8 = 0x0a;
    const ADMIN_SET_FEATURES: u8 = 0x09;
    const SET_FEATURES_SAVE_BIT: u32 = 1 << 31;
    const INVALID_FEATURE_ID: u32 = 0xfe;
    const NUMBER_OF_QUEUES_FID: u32 = 0x07;

    /// Returns `true` when an Admin SQE is NVMe `Identify Controller` (`op=0x06`, `nsid=0`, `CNS=1`).
    pub const fn is_identify_controller_sqe(sqe: &[u8; 64]) -> bool {
        let nsid = u32::from_le_bytes([sqe[4], sqe[5], sqe[6], sqe[7]]);
        let cdw10 = u32::from_le_bytes([sqe[40], sqe[41], sqe[42], sqe[43]]);
        sqe[0] == ADMIN_IDENTIFY && nsid == 0 && (cdw10 & 0xff) == 0x01
    }

    /// Clears `ONCS` bit 2 (`Dataset Management / TRIM`) in an Identify Controller `ONCS` word
    /// (`buf + 0x208`, `§9.8.8`) so `IONVMeFamily` publishes `"Unmap" = false` and APFS emits
    /// zero `op=0x9` TRIM commands under hardware Read-Only mode.
    pub const fn mask_identify_controller_oncs(oncs: u16) -> u16 {
        oncs & !IDENTIFY_ONCS_DSM_BIT
    }

    /// Strict I/O SQ allowlist: permits ONLY `0x02` (`Read`) across all NAND namespaces
    /// (`nsid = 1` APFS, `nsid = 2` NVRAM/EAN, `nsid = 3` FW shadow).
    pub const fn is_allowed_io_sqe(sqe: &[u8; 64]) -> bool {
        sqe[0] == IO_READ
    }

    /// Extracts the 64-bit guest DRAM PA of the 4 KiB SART parameter block (`buf1_pa`)
    /// carried in Apple ANS3 Admin `0xd8` (`Tunnel`) `cdw11`/`cdw12` (`§9.8.3`).
    pub const fn tunnel_buf1_pa(sqe: &[u8; 64]) -> u64 {
        let cdw11 = u32::from_le_bytes([sqe[44], sqe[45], sqe[46], sqe[47]]);
        let cdw12 = u32::from_le_bytes([sqe[48], sqe[49], sqe[50], sqe[51]]);
        ((cdw12 as u64) << 32) | (cdw11 as u64)
    }

    /// Returns `true` when an ANS3 Admin `0xd8` (`Tunnel`) SQE carries no secondary buffer (`buf2 == NULL`).
    pub const fn tunnel_has_no_buf2(sqe: &[u8; 64]) -> bool {
        let cdw13 = u32::from_le_bytes([sqe[52], sqe[53], sqe[54], sqe[55]]);
        let cdw14 = u32::from_le_bytes([sqe[56], sqe[57], sqe[58], sqe[59]]);
        let cdw15 = u32::from_le_bytes([sqe[60], sqe[61], sqe[62], sqe[63]]);
        cdw13 == 0 && cdw14 == 0 && cdw15 == 0
    }

    /// Strict allowlist for Apple ANS3 Admin `0xd8` (`Tunnel`) subcommands at `*(u32*)(buf1_pa + 0x0c)`.
    /// Permits ONLY verified read-only NAND identification & geometry queries (`0x38 GET_NAND_ID`,
    /// `0x37 GET_NAND_GEOM`, `0xba` geometry v2).
    pub const fn is_allowed_tunnel_subcmd(subcmd: u32) -> bool {
        matches!(subcmd, 0x37 | 0x38 | 0xba)
    }

    /// Returns `true` for write-only ANS3 boot telemetry/clock tunnel subcommands (`0x06 SET_TIME`,
    /// `0x120 SET_OS_BUILD_STR`, `0x121`) that `IONVMeFamily` asserts `kIOReturnSuccess` on with
    /// `buf2 == NULL` (`§9.8.3`). Instead of forwarding them to NAND firmware, EL2 rewrites the
    /// SQE to zero-DMA read-only `Get Features (0x0a) fid=0x07` (`Success`) and zeros `buf1[+0x4c]`.
    pub const fn is_virtual_success_tunnel_subcmd(subcmd: u32) -> bool {
        matches!(subcmd, 0x06 | 0x120 | 0x121)
    }

    /// Strict Admin SQ allowlist (`§9.8.2`): permits only read-only / queue-setup commands and
    /// volatile (`CDW10.SV == 0`) `Set Features`, plus verified non-mutating Apple vendor queries.
    /// Admin `0xd8` (`Tunnel`) returns `false` here and MUST be checked separately via
    /// [`is_allowed_tunnel_subcmd`] on `buf1_pa + 0x0c` before allowing.
    /// Blocks all firmware/format/sanitize/erase/namespace/NVRAM-mutating commands.
    pub const fn is_allowed_admin_sqe(sqe: &[u8; 64]) -> bool {
        let op = sqe[0];
        let cdw10 = u32::from_le_bytes([sqe[40], sqe[41], sqe[42], sqe[43]]);
        match op {
            // Standard NVMe read-only & queue-setup Admin commands
            0x00 | 0x01 | 0x02 | 0x04 | 0x05 | 0x06 | 0x08 | 0x0a | 0x0c => true,
            // Set Features: allow ONLY volatile (SV == 0) configuration
            ADMIN_SET_FEATURES => (cdw10 & SET_FEATURES_SAVE_BIT) == 0,
            // Verified non-mutating Apple ANS3 boot vendor queries (`§9.8.2`)
            0xc0 | 0xc4 | 0xc5 | 0xc8 | 0xe0 => true,
            _ => false,
        }
    }

    pub const fn is_allowed_sqe(is_io: bool, sqe: &[u8; 64]) -> bool {
        if is_io {
            is_allowed_io_sqe(sqe)
        } else {
            is_allowed_admin_sqe(sqe)
        }
    }

    /// Defense-in-depth opcode + DMA-direction check inside `SPTM table=6 ep=1 (MAP_PAGES)` before
    /// programming NVMMU TCB PRPs (`§9.3.3`, `§9.8.2`, `§9.8.3`):
    /// - I/O queue: ONLY `0x02` (`Read`) where `DMA_FROM_DEVICE` (`bit 0`) is set (or zero-DMA `0`),
    ///   rejecting pure `DMA_TO_DEVICE` (`0x02`). APFS reusable cache pools allocate bidirectional
    ///   `kIODirectionOutIn` (`0x03`) descriptors for `Read`; [`sanitize_ro_tcb_dma_flags`] strips
    ///   `DMA_TO_DEVICE` (`bit 1`) so hardware NVMMU physically forbids H2F writes on every slot!
    /// - Admin queue: allowlisted Admin opcodes, PLUS zero-DMA (`dma_flags == 0 && count == 0`)
    ///   `0xd8` (`Tunnel`) whose `buf1_pa + 0x0c` subcommand is then strictly gated at the Stage-2
    ///   `LINEAR_ASQ_DB` doorbell before hardware ever executes `cid`!
    pub const fn is_allowed_tcb_map(is_io: bool, opcode: u8, dma_flags: u8, page_count: usize) -> bool {
        if is_io {
            opcode == IO_READ && (dma_flags == 0 || (dma_flags & TCB_DMA_FROM_DEVICE) != 0)
        } else if opcode == ADMIN_TUNNEL {
            dma_flags == 0 && page_count == 0
        } else {
            matches!(
                opcode,
                0x00 | 0x01 | 0x02 | 0x04 | 0x05 | 0x06 | 0x08 | 0x09 | 0x0a | 0x0c
                    | 0xc0 | 0xc4 | 0xc5 | 0xc8 | 0xe0
            )
        }
    }

    /// Strips `TCB_DMA_TO_DEVICE` (`bit 1`) from I/O `Read` TCB `dma_flags` (e.g. APFS bidirectional
    /// `0x03` -> `0x01`) so ANS3 NVMMU hardware enforces read-only F2H DMA on every I/O slot.
    pub const fn sanitize_ro_tcb_dma_flags(is_io: bool, dma_flags: u8) -> u8 {
        if is_io {
            dma_flags & !TCB_DMA_TO_DEVICE
        } else {
            dma_flags
        }
    }

    /// Backwards-compatible opcode-only check helper.
    pub const fn is_allowed_tcb_opcode(is_io: bool, opcode: u8) -> bool {
        is_allowed_tcb_map(is_io, opcode, 0, 1)
    }

    /// Rewrites a disallowed 128-byte ANS3 NVMMU `TCB[cid]` slot in-place into a strictly zero-DMA
    /// TCB header matching the rewritten SQE (`§9.8.3`).
    ///
    /// Preserving `tcb[0x02..0x04] = cid` is mandatory on ANS3 CoastGuard v2: leaving `TCB[cid]`
    /// all-zero wipes `cid` to `0`, causing hardware to post a CQE with `cid = 0x0`
    /// (`IONVMeController::ProcessCompletionQueue: Illegal CID/index`).
    pub fn defang_tcb_in_place(tcb: &mut [u8; 128], is_io: bool, cid: u16) {
        *tcb = [0u8; 128];
        tcb[0] = if is_io { IO_READ } else { ADMIN_GET_FEATURES };
        tcb[1] = 0; // Zero DMA: both DMA_FROM_DEVICE (bit 0) and DMA_TO_DEVICE (bit 1) clear.
        tcb[2..4].copy_from_slice(&cid.to_le_bytes());
    }

    /// Rewrites an Admin SQE in-place to standard mandatory zero-DMA read-only
    /// `Get Features (0x0a) fid=0x07 (Number of Queues)` preserving `cid`, so ANS3 hardware
    /// returns a genuine `Success (0x00)` CQE with zero NAND/FTL mutation and zero CQ desync
    /// (`§9.8.3`, used strictly for `buf2 == NULL` write-only boot telemetry subcommands).
    pub fn defang_admin_sqe_to_success(sqe: &mut [u8; 64]) {
        let cid_lo = sqe[2];
        let cid_hi = sqe[3];
        *sqe = [0u8; 64];
        sqe[0] = ADMIN_GET_FEATURES;
        sqe[2] = cid_lo;
        sqe[3] = cid_hi;
        sqe[40..44].copy_from_slice(&NUMBER_OF_QUEUES_FID.to_le_bytes());
    }

    /// Rewrites a disallowed 64-byte SQE in-place into a zero-DMA, non-mutating rejected command
    /// preserving `cdw0[31:16]` (`cid`) so ANS3 hardware posts a genuine error CQE at its own
    /// `cq_tail`/`cq_phase` with zero NAND mutation and zero CQ ring desynchronization (`§9.8.3`).
    pub fn defang_sqe_in_place(sqe: &mut [u8; 64], is_io: bool) {
        let cid_lo = sqe[2];
        let cid_hi = sqe[3];
        *sqe = [0u8; 64];
        sqe[2] = cid_lo;
        sqe[3] = cid_hi;
        if is_io {
            // `Read (0x02)` targeting invalid `nsid = 0` with zero PRPs -> hardware returns
            // `Invalid Namespace or Format (0x000b, DNR=1)`.
            sqe[0] = IO_READ;
        } else {
            // `Get Features (0x0a)` with invalid `fid = 0xfe` -> hardware returns
            // `Invalid Field in Command (0x0002, DNR=1)`.
            sqe[0] = ADMIN_GET_FEATURES;
            sqe[40..44].copy_from_slice(&INVALID_FEATURE_ID.to_le_bytes());
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn sqe_with(op: u8, cid: u16, nsid: u32, cdw10: u32) -> [u8; 64] {
            let mut s = [0u8; 64];
            s[0] = op;
            s[2..4].copy_from_slice(&cid.to_le_bytes());
            s[4..8].copy_from_slice(&nsid.to_le_bytes());
            s[24..32].copy_from_slice(&0x100_1234_0000u64.to_le_bytes());
            s[40..44].copy_from_slice(&cdw10.to_le_bytes());
            s
        }

        #[test]
        fn io_allowlist_permits_only_read_and_defangs_all_mutators() {
            assert!(is_allowed_io_sqe(&sqe_with(0x02, 7, 1, 0)));
            assert!(is_allowed_tcb_map(true, 0x02, TCB_DMA_FROM_DEVICE, 1));
            assert!(is_allowed_tcb_map(true, 0x02, TCB_DMA_FROM_DEVICE | TCB_DMA_TO_DEVICE, 1));
            assert_eq!(sanitize_ro_tcb_dma_flags(true, TCB_DMA_FROM_DEVICE | TCB_DMA_TO_DEVICE), TCB_DMA_FROM_DEVICE);
            assert!(!is_allowed_tcb_map(true, 0x02, TCB_DMA_TO_DEVICE, 1), "pure I/O DMA_TO_DEVICE must fail closed");
            for bad_op in [0x00u8, 0x01, 0x04, 0x05, 0x08, 0x09, 0x80, 0x81, 0xfe, 0xff] {
                for nsid in [1u32, 2, 3] {
                    let mut sqe = sqe_with(bad_op, 0x2a, nsid, 0x1234);
                    assert!(!is_allowed_io_sqe(&sqe), "I/O op {bad_op:#x} nsid={nsid} must be blocked");
                    assert!(!is_allowed_tcb_opcode(true, bad_op));
                    defang_sqe_in_place(&mut sqe, true);
                    assert_eq!(sqe[0], 0x02, "defanged I/O SQE becomes Read");
                    assert_eq!(u16::from_le_bytes([sqe[2], sqe[3]]), 0x2a, "cid preserved");
                    assert_eq!(u32::from_le_bytes(sqe[4..8].try_into().unwrap()), 0, "nsid zeroed");
                    assert_eq!(u64::from_le_bytes(sqe[24..32].try_into().unwrap()), 0, "prp1 zeroed");

                    let mut tcb = [0xaau8; 128];
                    defang_tcb_in_place(&mut tcb, true, 0x2a);
                    assert_eq!(tcb[0], 0x02);
                    assert_eq!(tcb[1], 0x00, "zero DMA flags");
                    assert_eq!(u16::from_le_bytes([tcb[2], tcb[3]]), 0x2a, "TCB cid preserved");
                    assert!(tcb[4..].iter().all(|&b| b == 0), "TCB payload/PRPs strictly zeroed");
                }
            }
        }

        #[test]
        fn admin_allowlist_enforces_sv_zero_and_blocks_apple_destructive_ops() {
            for ok_op in [0x00u8, 0x01, 0x02, 0x04, 0x05, 0x06, 0x08, 0x0a, 0x0c, 0xc0, 0xc4, 0xc5, 0xc8, 0xe0] {
                assert!(is_allowed_admin_sqe(&sqe_with(ok_op, 3, 1, 0)), "Admin op {ok_op:#x} allowed");
                assert!(is_allowed_tcb_opcode(false, ok_op));
            }
            assert!(is_identify_controller_sqe(&sqe_with(0x06, 2, 0, 0x01)));
            assert!(!is_identify_controller_sqe(&sqe_with(0x06, 2, 1, 0x00)));
            assert!(!is_identify_controller_sqe(&sqe_with(0x06, 2, 1, 0x01)));
            assert_eq!(mask_identify_controller_oncs(0x0057), 0x0053);
            assert_eq!(mask_identify_controller_oncs(0x0004), 0x0000);
            // Set Features: volatile allowed, persistent (SV=1) blocked!
            assert!(is_allowed_admin_sqe(&sqe_with(0x09, 5, 0, 0x07)));
            let mut persistent_sf = sqe_with(0x09, 5, 0, (1 << 31) | 0x07);
            assert!(!is_allowed_admin_sqe(&persistent_sf));
            defang_sqe_in_place(&mut persistent_sf, false);
            assert_eq!(persistent_sf[0], 0x0a);
            assert_eq!(u16::from_le_bytes([persistent_sf[2], persistent_sf[3]]), 5);
            assert_eq!(u32::from_le_bytes(persistent_sf[40..44].try_into().unwrap()), 0xfe);

            let mut admin_tcb = [0x55u8; 128];
            defang_tcb_in_place(&mut admin_tcb, false, 8);
            assert_eq!(admin_tcb[0], 0x0a);
            assert_eq!(admin_tcb[1], 0x00);
            assert_eq!(u16::from_le_bytes([admin_tcb[2], admin_tcb[3]]), 8);
            assert!(admin_tcb[4..].iter().all(|&b| b == 0));

            // Admin 0xd8 Tunnel: zero-DMA TCB permitted for doorbell inspection; DMA-bearing 0xd8 blocked;
            // only read-only subcommands 0x37 / 0x38 / 0xba allowed.
            assert!(is_allowed_tcb_map(false, ADMIN_TUNNEL, 0, 0));
            assert!(!is_allowed_tcb_map(false, ADMIN_TUNNEL, TCB_DMA_TO_DEVICE, 0));
            assert!(!is_allowed_tcb_map(false, ADMIN_TUNNEL, 0, 1));
            assert!(is_allowed_tunnel_subcmd(0x37));
            assert!(is_allowed_tunnel_subcmd(0x38));
            assert!(is_allowed_tunnel_subcmd(0xba));
            for vsub in [0x06u32, 0x120, 0x121] {
                assert!(is_virtual_success_tunnel_subcmd(vsub));
                assert!(!is_allowed_tunnel_subcmd(vsub));
            }
            for bad_sub in [0x00u32, 0x22, 0x97, 0xffff_ffff] {
                assert!(!is_allowed_tunnel_subcmd(bad_sub));
                assert!(!is_virtual_success_tunnel_subcmd(bad_sub));
            }
            let mut tun_sqe = sqe_with(ADMIN_TUNNEL, 10, 0, 1);
            tun_sqe[44..48].copy_from_slice(&0x1950_4000u32.to_le_bytes());
            tun_sqe[48..52].copy_from_slice(&0x101u32.to_le_bytes());
            assert_eq!(tunnel_buf1_pa(&tun_sqe), 0x101_1950_4000);
            assert!(tunnel_has_no_buf2(&tun_sqe));
            defang_admin_sqe_to_success(&mut tun_sqe);
            assert_eq!(tun_sqe[0], 0x0a);
            assert_eq!(u16::from_le_bytes([tun_sqe[2], tun_sqe[3]]), 10);
            assert_eq!(u32::from_le_bytes(tun_sqe[40..44].try_into().unwrap()), 0x07);
            assert_eq!(u64::from_le_bytes(tun_sqe[24..32].try_into().unwrap()), 0);

            for bad_op in [
                0x10u8, 0x11, 0x80, 0x81, 0x84, 0xc1, 0xc2, 0xc3, 0xc6, 0xc7,
                0xc9, 0xca, 0xcb, 0xcc, 0xcd, 0xce, 0xd0, 0xd1, 0xd8, 0xe1, 0xe2, 0xff,
            ] {
                assert!(!is_allowed_admin_sqe(&sqe_with(bad_op, 11, 1, 0)), "Admin op {bad_op:#x} must be blocked");
                assert!(!is_allowed_tcb_opcode(false, bad_op));
            }
        }
    }
}

/// Extracts a 36-character canonical ASCII UUID from a `boot-uuid=<UUID>` token inside XNU
/// `boot-args` so EL2 can override in-RAM `/chosen/boot-uuid` and `/chosen/apfs-preboot-uuid`
/// cleanly for Stage 1 read-only SSV booting without hardcoding any machine UUID (`§9.8.4`).
pub fn extract_cmdline_boot_uuid(cmdline: &str) -> Option<&str> {
    for tok in cmdline.split_whitespace() {
        if let Some(uuid) = tok.strip_prefix("boot-uuid=") {
            let b = uuid.as_bytes();
            if b.len() == 36
                && b[8] == b'-'
                && b[13] == b'-'
                && b[18] == b'-'
                && b[23] == b'-'
                && b.iter().enumerate().all(|(i, &c)| {
                    matches!(i, 8 | 13 | 18 | 23) || c.is_ascii_hexdigit()
                })
            {
                return Some(uuid);
            }
        }
    }
    None
}

#[cfg(test)]
mod fileset_tests {
    use super::*;

    #[test]
    fn extract_cmdline_boot_uuid_parses_valid_uuid_only() {
        assert_eq!(
            extract_cmdline_boot_uuid("-v -s boot-uuid=11111111-2222-3333-4444-555555555555 cpus=2"),
            Some("11111111-2222-3333-4444-555555555555")
        );
        assert_eq!(extract_cmdline_boot_uuid("-v -s serial=3"), None);
        assert_eq!(extract_cmdline_boot_uuid("boot-uuid=not-a-uuid"), None);
    }

    #[test]
    fn fileset_kernel_vmaddr_finds_com_apple_kernel() {
        let mut buf = [0u8; 256];
        buf[0..4].copy_from_slice(&MH_MAGIC_64.to_le_bytes());
        buf[12..16].copy_from_slice(&12u32.to_le_bytes()); // MH_FILESET
        buf[16..20].copy_from_slice(&2u32.to_le_bytes()); // ncmds = 2
        buf[20..24].copy_from_slice(&112u32.to_le_bytes()); // sizeofcmds = 56 + 56
        // Command 0: unrelated kext
        let off0 = 32usize;
        buf[off0..off0 + 4].copy_from_slice(&LC_FILESET_ENTRY.to_le_bytes());
        buf[off0 + 4..off0 + 8].copy_from_slice(&56u32.to_le_bytes());
        buf[off0 + 8..off0 + 16].copy_from_slice(&0xffff_fe00_0894_a880u64.to_le_bytes());
        buf[off0 + 24..off0 + 28].copy_from_slice(&32u32.to_le_bytes());
        buf[off0 + 32..off0 + 48].copy_from_slice(b"com.apple.other\0");
        // Command 1: com.apple.kernel
        let off1 = off0 + 56;
        buf[off1..off1 + 4].copy_from_slice(&LC_FILESET_ENTRY.to_le_bytes());
        buf[off1 + 4..off1 + 8].copy_from_slice(&56u32.to_le_bytes());
        buf[off1 + 8..off1 + 16].copy_from_slice(&0xffff_fe00_0700_c000u64.to_le_bytes());
        buf[off1 + 24..off1 + 28].copy_from_slice(&32u32.to_le_bytes());
        buf[off1 + 32..off1 + 49].copy_from_slice(b"com.apple.kernel\0");

        assert_eq!(find_fileset_kernel_vmaddr(&buf), Some(0xffff_fe00_0700_c000));
        assert_eq!(find_fileset_kernel_vmaddr(&buf[..16]), None);
    }
}
