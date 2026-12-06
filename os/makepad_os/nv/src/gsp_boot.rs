//! GSP-RM bring-up from its firmware image.
//!
//! Hopper and Blackwell (`GspBootMode::BlackwellFmc`) boot GSP-FMC straight from the GSP
//! RISC-V BootROM: the CPU lays the firmware's `.fwimage` out in coherent DMA pages, indexes
//! them with a 3-level Radix3 table, describes everything in a `GspFwWprMeta`, and hands its
//! address over in `NV_PGSP_FALCON_MAILBOX0/1` before starting the core. GSP-RM then asks for
//! CPU sequencer scripts (`GSP_RUN_CPU_SEQUENCER`) and posts `GSP_INIT_DONE`. Ampere and Ada
//! (`LegacySec2Booter`) first run a booter on the SEC2 falcon, which Slice 3B does not do.
//!
//! The libos regions (`LOGINIT`, `LOGINTR`, `LOGRM` and `RMARGS`, the queue arguments) are
//! described in one page whose address the meta carries. The meta's layout follows
//! `GspFwWprMeta` for its first words; where this driver puts the libos-args address and the
//! log format are its own ("Layer B confirms").

use crate::gsp_rpc::{le32, le64, put32, put64, GspRpcChannel};
use crate::regs::*;
use crate::transport::{DmaBuf, NvTransport};
use crate::{NvConfig, NvError};
use std::sync::atomic::{fence, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GspBootMode {
    BlackwellFmc,
    LegacySec2Booter,
}

pub const PAGE: usize = 4096;
/// 64-bit entries per Radix3 page.
pub const RADIX3_FANOUT: usize = PAGE / 8;

/// CRC-32 (IEEE, reflected), the check the mock's BootROM makes of the image.
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

// ---------------------------------------------------------------------------------------------
// The firmware file
// ---------------------------------------------------------------------------------------------

/// What the bring-up takes from `gsp_*.bin`.
#[derive(Clone, Copy, Debug)]
pub struct GspFirmware<'f> {
    pub image: &'f [u8],
    pub signature: &'f [u8],
    /// The `.fwversion` section's text (NULs and whitespace trimmed), when there is one.
    pub version_str: Option<&'f str>,
    /// Which ABI the image says it speaks.
    pub abi: FirmwareAbiKind,
}

/// `major.minor[.patch]`, each a decimal `u16`.
fn parse_version(v: &str) -> Option<(u16, u16, u16)> {
    let mut parts = v.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = match parts.next() {
        Some(p) => p.parse().ok()?,
        None => 0,
    };
    parts.next().is_none().then_some((major, minor, patch))
}

/// The ABI profile the firmware `fw` boots with, decided before any DMA is allocated or the
/// GSP is touched. The synthetic image boots only where `allow_mock` (the Mock-Blackwell); a
/// signed release boots only with a profile locked against that release's own headers. Every
/// other image is refused: guessing a release's RPC numbers or layouts could hang or corrupt
/// a real GPU.
pub fn resolve_abi_profile(fw: &GspFirmware<'_>, allow_mock: bool) -> Result<&'static GspAbiProfile, NvError> {
    match fw.abi {
        FirmwareAbiKind::MockBlackwell if allow_mock => Ok(&ABI_PROFILE_MOCK),
        FirmwareAbiKind::MockBlackwell => Err(NvError::FirmwareAbiMismatch {
            detected: "mock-synthetic".into(),
            detail: "synthetic mock firmware is refused under bare-metal NvConfig",
        }),
        kind => SUPPORTED_SILICON_PROFILES.iter().find(|p| p.kind == kind && p.silicon_headers_locked).ok_or_else(|| NvError::FirmwareAbiMismatch {
            detected: fw.version_str.unwrap_or("signed-unknown").into(),
            detail: "signed gsp_gb20x.bin release has no header-locked GspAbiProfile (lock GspFwWprMeta, GSP_ARGUMENTS_CACHED, rpc_headers.h, GspStaticConfigInfo, clcec0qmd.h)",
        }),
    }
}

/// What a firmware file is, read without touching any device: the HW-2 bring-up logs it before
/// it boots (or refuses) the image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GspFirmwareInfo {
    pub image_bytes: usize,
    pub signature_bytes: usize,
    pub version_str: Option<String>,
    pub abi: FirmwareAbiKind,
    pub section_count: usize,
    pub image_crc32: u32,
    /// A profile locked against this release's headers exists (`resolve_abi_profile` under a
    /// bare-metal config would boot it).
    pub bare_metal_supported: bool,
}

/// Read-only diagnostics of a GSP firmware ELF: sizes, version, ABI kind, section count and
/// the image's CRC-32. Allocates no DMA and touches no device.
pub fn inspect_fw_elf(elf: &[u8]) -> Result<GspFirmwareInfo, NvError> {
    let section_count = elf64_sections(elf)?.len();
    let fw = parse_fw_elf(elf)?;
    Ok(GspFirmwareInfo {
        image_bytes: fw.image.len(),
        signature_bytes: fw.signature.len(),
        version_str: fw.version_str.map(str::to_string),
        abi: fw.abi,
        section_count,
        image_crc32: crc32(fw.image),
        bare_metal_supported: resolve_abi_profile(&fw, false).is_ok(),
    })
}

fn le16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

/// The sections of a little-endian ELF64 file: `(name, bytes)`.
pub fn elf64_sections(elf: &[u8]) -> Result<Vec<(&[u8], &[u8])>, NvError> {
    let bad = NvError::FirmwareBad("not a little-endian ELF64 firmware file");
    if elf.len() < 64 || elf[..4] != [0x7F, b'E', b'L', b'F'] || elf[4] != 2 || elf[5] != 1 {
        return Err(bad);
    }
    let shoff = le64(elf, 0x28) as usize;
    let (shentsize, shnum, shstrndx) = (le16(elf, 0x3A) as usize, le16(elf, 0x3C) as usize, le16(elf, 0x3E) as usize);
    if shentsize != 64 || shstrndx >= shnum || shoff.checked_add(shnum * 64).is_none_or(|end| end > elf.len()) {
        return Err(NvError::FirmwareBad("an ELF section table past the file"));
    }
    let section = |i: usize| -> Result<(u32, &[u8]), NvError> {
        let h = shoff + i * 64;
        let (name, kind) = (le32(elf, h), le32(elf, h + 4));
        let (off, size) = (le64(elf, h + 0x18) as usize, le64(elf, h + 0x20) as usize);
        if kind == 8 {
            return Ok((name, &[])); // NOBITS
        }
        let bytes = off.checked_add(size).and_then(|end| elf.get(off..end)).ok_or(NvError::FirmwareBad("an ELF section past the file"))?;
        Ok((name, bytes))
    };
    let (_, strtab) = section(shstrndx)?;
    let mut out = Vec::new();
    for i in 1..shnum {
        let (name, bytes) = section(i)?;
        let start = name as usize;
        let rest = strtab.get(start..).ok_or(NvError::FirmwareBad("an ELF section name past the string table"))?;
        let end = rest.iter().position(|&c| c == 0).ok_or(NvError::FirmwareBad("an unterminated ELF section name"))?;
        out.push((&rest[..end], bytes));
    }
    Ok(out)
}

/// `.fwimage`, the first `.fwsignature*` and the optional `.fwversion` section of a GSP
/// firmware ELF, and the ABI kind they make: no version and a 16-byte signature that is the
/// image's CRC-32 is the synthetic image; a readable version a signed release.
pub fn parse_fw_elf(elf: &[u8]) -> Result<GspFirmware<'_>, NvError> {
    let sections = elf64_sections(elf)?;
    let image = sections.iter().find(|(n, _)| *n == b".fwimage").map(|s| s.1).ok_or(NvError::FirmwareBad("no .fwimage section"))?;
    let signature = sections.iter().find(|(n, _)| n.starts_with(b".fwsignature")).map(|s| s.1).ok_or(NvError::FirmwareBad("no .fwsignature section"))?;
    if image.is_empty() || signature.len() < 4 {
        return Err(NvError::FirmwareBad("an empty firmware image or signature"));
    }
    let version_str = match sections.iter().find(|(n, _)| *n == b".fwversion") {
        Some((_, bytes)) => {
            let text = core::str::from_utf8(bytes).map_err(|_| NvError::FirmwareBad("a .fwversion that is not text"))?;
            Some(text.trim_matches(|c: char| c == '\0' || c.is_whitespace())).filter(|v| !v.is_empty())
        }
        None => None,
    };
    let abi = match version_str {
        // The CRC is only worked out for an image that could be the synthetic one.
        None if signature.len() == 16 && le32(signature, 0) == crc32(image) => FirmwareAbiKind::MockBlackwell,
        Some(v) => match parse_version(v) {
            Some((major, minor, patch)) => FirmwareAbiKind::SignedRelease { major, minor, patch },
            None => FirmwareAbiKind::SignedUnknown,
        },
        None => FirmwareAbiKind::SignedUnknown,
    };
    Ok(GspFirmware { image, signature, version_str, abi })
}

/// A little-endian ELF64 relocatable for RISC-V holding `sections` (`(name, bytes)`, all
/// PROGBITS) and a section-name table.
fn firmware_elf(sections: &[(&str, &[u8])]) -> Vec<u8> {
    let mut strtab = vec![0u8];
    let mut names = Vec::new();
    for (name, _) in sections {
        names.push(strtab.len() as u32);
        strtab.extend_from_slice(name.as_bytes());
        strtab.push(0);
    }
    names.push(strtab.len() as u32);
    strtab.extend_from_slice(b".shstrtab\0");
    let mut elf = vec![0u8; 64];
    let mut offs = Vec::new();
    for s in sections.iter().map(|s| s.1).chain([&strtab[..]]) {
        elf.resize(elf.len().next_multiple_of(16), 0);
        offs.push((elf.len(), s.len()));
        elf.extend_from_slice(s);
    }
    elf.resize(elf.len().next_multiple_of(8), 0);
    let shoff = elf.len();
    elf.extend_from_slice(&[0u8; 64]); // the null section
    let last = offs.len() - 1;
    for (i, &(off, size)) in offs.iter().enumerate() {
        let mut h = Vec::new();
        put32(&mut h, names[i]);
        put32(&mut h, if i == last { 3 } else { 1 }); // STRTAB / PROGBITS
        put64(&mut h, 0);
        put64(&mut h, 0);
        put64(&mut h, off as u64);
        put64(&mut h, size as u64);
        put32(&mut h, 0);
        put32(&mut h, 0);
        put64(&mut h, 1);
        put64(&mut h, 0);
        elf.extend_from_slice(&h);
    }
    let shnum = offs.len() as u16 + 1;
    elf[..4].copy_from_slice(&[0x7F, b'E', b'L', b'F']);
    elf[4] = 2; // ELFCLASS64
    elf[5] = 1; // little-endian
    elf[6] = 1; // EV_CURRENT
    elf[0x10..0x12].copy_from_slice(&1u16.to_le_bytes()); // ET_REL
    elf[0x12..0x14].copy_from_slice(&0xF3u16.to_le_bytes()); // RISC-V
    elf[0x14..0x18].copy_from_slice(&1u32.to_le_bytes());
    elf[0x28..0x30].copy_from_slice(&(shoff as u64).to_le_bytes());
    elf[0x34..0x36].copy_from_slice(&64u16.to_le_bytes());
    elf[0x3A..0x3C].copy_from_slice(&64u16.to_le_bytes());
    elf[0x3C..0x3E].copy_from_slice(&shnum.to_le_bytes());
    elf[0x3E..0x40].copy_from_slice(&(shnum - 1).to_le_bytes());
    elf
}

/// A firmware ELF only the Mock-Blackwell accepts: `pages` pages of pseudo-random image (the
/// last one partial) and, as its "signature", the image's CRC-32.
pub fn synthetic_firmware(pages: usize) -> Vec<u8> {
    let len = (pages.max(1) * PAGE).saturating_sub(123).max(1);
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let image: Vec<u8> = (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 32) as u8
        })
        .collect();
    let mut sig = crc32(&image).to_le_bytes().to_vec();
    sig.resize(16, 0);
    firmware_elf(&[(".fwimage", &image), (".fwsignature_gb20x", &sig)])
}

// ---------------------------------------------------------------------------------------------
// Radix3
// ---------------------------------------------------------------------------------------------

/// The three-level table of the image's pages: the root page lists level-1 pages, a level-1
/// page lists level-2 pages, a level-2 page lists data pages (512 entries each).
pub struct Radix3Tree<'a, T: NvTransport> {
    /// L0: one 4 KiB page (at most 512 L1 entries).
    pub root_dma: u64,
    pub l1_pages: usize,
    pub l2_pages: usize,
    _pages: Vec<DmaBuf<'a, T>>,
}

impl<'a, T: NvTransport> Radix3Tree<'a, T> {
    pub fn build(tx: &'a T, payload_dma_pages: &[u64]) -> Result<Self, NvError> {
        if payload_dma_pages.is_empty() || payload_dma_pages.len() > RADIX3_FANOUT.pow(3) {
            return Err(NvError::InvalidArg("a Radix3 table of no pages or of more than 512^3"));
        }
        let level = |tx: &'a T, entries: &[u64]| -> Result<Vec<DmaBuf<'a, T>>, NvError> {
            entries
                .chunks(RADIX3_FANOUT)
                .map(|chunk| {
                    let page = DmaBuf::new(tx, PAGE, 0)?;
                    for (i, &a) in chunk.iter().enumerate() {
                        page.write_u64(8 * i, a)?;
                    }
                    Ok(page)
                })
                .collect()
        };
        let l2 = level(tx, payload_dma_pages)?;
        let l1 = level(tx, &l2.iter().map(DmaBuf::dma).collect::<Vec<_>>())?;
        let mut l0 = level(tx, &l1.iter().map(DmaBuf::dma).collect::<Vec<_>>())?;
        debug_assert_eq!(l0.len(), 1);
        let root = l0.remove(0);
        let (l1_pages, l2_pages) = (l1.len(), l2.len());
        let mut pages = vec![root];
        pages.extend(l1);
        pages.extend(l2);
        Ok(Radix3Tree { root_dma: pages[0].dma(), l1_pages, l2_pages, _pages: pages })
    }

    /// Reads a word of the table by its bus address (the tests' walker input).
    pub fn read_u64(&self, dma: u64) -> Option<u64> {
        let p = self._pages.iter().find(|p| dma >= p.dma() && dma + 8 <= p.dma() + p.len() as u64)?;
        p.read_u64((dma - p.dma()) as usize).ok()
    }
}

/// The bus address of data page `index`, through the table at `root`.
pub fn walk_radix3(root: u64, index: usize, read_u64: impl Fn(u64) -> Option<u64>) -> Option<u64> {
    let f = RADIX3_FANOUT;
    if index >= f * f * f {
        return None;
    }
    let l1 = read_u64(root + 8 * (index / (f * f)) as u64)?;
    let l2 = read_u64(l1 + 8 * ((index / f) % f) as u64)?;
    read_u64(l2 + 8 * (index % f) as u64)
}

// ---------------------------------------------------------------------------------------------
// The meta, libos regions, queue arguments and logs
// ---------------------------------------------------------------------------------------------

pub const GSP_FW_WPR_META_MAGIC: u64 = 0xdc3a_ae21_371a_60b3;
pub const GSP_FW_WPR_META_REVISION: u64 = 1;

/// `GspFwWprMeta` as 32 little-endian words (256 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GspFwWprMeta {
    pub words: [u64; 32],
}

impl GspFwWprMeta {
    pub const MAGIC: usize = 0;
    pub const REVISION: usize = 1;
    pub const RADIX3_ADDR: usize = 2;
    pub const RADIX3_SIZE: usize = 3;
    pub const BOOTLOADER_ADDR: usize = 4;
    pub const BOOTLOADER_SIZE: usize = 5;
    pub const SIGNATURE_ADDR: usize = 9;
    pub const SIGNATURE_SIZE: usize = 10;
    pub const FB_SIZE: usize = 22;
    pub const BOOT_COUNT: usize = 25;
    /// This driver's libos-args page (Layer B confirms where GSP-FMC takes it from).
    pub const LIBOS_ARGS_ADDR: usize = 30;
    pub const VERIFIED: usize = 31;

    pub fn to_bytes(&self) -> Vec<u8> {
        self.words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }
    pub fn from_bytes(b: &[u8]) -> GspFwWprMeta {
        let mut words = [0u64; 32];
        for (i, w) in words.iter_mut().enumerate() {
            *w = b.get(8 * i..8 * i + 8).map_or(0, |s| le64(s, 0));
        }
        GspFwWprMeta { words }
    }
}

pub const LIBOS_REGION_LEN: usize = 32;
pub const LIBOS_KIND_CONTIGUOUS: u8 = 1;
pub const LIBOS_LOC_SYSMEM: u8 = 1;

/// A libos region name as its `id8` (the ASCII bytes, first byte highest).
pub fn libos_id8(name: &str) -> u64 {
    name.bytes().fold(0u64, |a, c| (a << 8) | u64::from(c))
}

/// `LibosMemoryRegionInitArgument`: `{ id8, pa, size, kind, loc }`, 32 bytes.
pub fn libos_region(name: &str, pa: u64, size: u64) -> [u8; LIBOS_REGION_LEN] {
    let mut e = [0u8; LIBOS_REGION_LEN];
    e[0..8].copy_from_slice(&libos_id8(name).to_le_bytes());
    e[8..16].copy_from_slice(&pa.to_le_bytes());
    e[16..24].copy_from_slice(&size.to_le_bytes());
    e[24] = LIBOS_KIND_CONTIGUOUS;
    e[25] = LIBOS_LOC_SYSMEM;
    e
}

/// The region `name` of a libos-args page: `(pa, size)`.
pub fn find_libos_region(page: &[u8], name: &str) -> Option<(u64, u64)> {
    let id = libos_id8(name);
    page.chunks_exact(LIBOS_REGION_LEN).take_while(|e| le64(e, 0) != 0).find(|e| le64(e, 0) == id).map(|e| (le64(e, 8), le64(e, 16)))
}

/// `RMARGS`: where the two queues are (this driver's layout; Layer B confirms against
/// `GSP_ARGUMENTS_CACHED`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GspQueueArgs {
    pub cmdq_dma: u64,
    pub msgq_dma: u64,
    pub cmdq_ring_bytes: u32,
    pub msgq_ring_bytes: u32,
}

impl GspQueueArgs {
    pub const LEN: usize = 24;
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut v = Vec::new();
        put64(&mut v, self.cmdq_dma);
        put64(&mut v, self.msgq_dma);
        put32(&mut v, self.cmdq_ring_bytes);
        put32(&mut v, self.msgq_ring_bytes);
        v
    }
    pub fn from_bytes(b: &[u8]) -> Self {
        GspQueueArgs { cmdq_dma: le64(b, 0), msgq_dma: le64(b, 8), cmdq_ring_bytes: le32(b, 16), msgq_ring_bytes: le32(b, 20) }
    }
}

/// A log buffer: the text's byte count in the first word, the text after it.
pub const LOG_TEXT_OFFSET: usize = 8;
pub const LOG_NAMES: [&str; 3] = ["LOGINIT", "LOGINTR", "LOGRM"];

/// What a bring-up keeps alive until shutdown.
pub struct GspBootState<'a, T: NvTransport> {
    pub mode: GspBootMode,
    pub image_pages: usize,
    pub radix: Radix3Tree<'a, T>,
    _fw: Vec<DmaBuf<'a, T>>,
    _signature: DmaBuf<'a, T>,
    _meta: DmaBuf<'a, T>,
    _libos: DmaBuf<'a, T>,
    _rmargs: DmaBuf<'a, T>,
    logs: Vec<DmaBuf<'a, T>>,
}

impl<T: NvTransport> GspBootState<'_, T> {
    /// Every log buffer's text, each line prefixed by its buffer's name.
    pub fn dump_logs(&self) -> String {
        let mut out = String::new();
        for (name, buf) in LOG_NAMES.iter().zip(&self.logs) {
            let n = (buf.read_u64(0).unwrap_or(0) as usize).min(buf.len() - LOG_TEXT_OFFSET);
            let mut text = vec![0u8; n];
            let _ = buf.read(LOG_TEXT_OFFSET, &mut text);
            for line in String::from_utf8_lossy(&text).lines() {
                out.push_str(&format!("{name}: {line}\n"));
            }
        }
        out
    }
}

/// Lays the firmware out, starts GSP-FMC and serves its sequencer requests until
/// `GSP_INIT_DONE`, with the meta revision and event numbers of `abi` (the profile
/// `resolve_abi_profile` chose for `fw`).
pub fn boot_gsp<'a, T: NvTransport>(tx: &'a T, rpc: &mut GspRpcChannel<'a, T>, fw: &GspFirmware, abi: &'static GspAbiProfile, cfg: &NvConfig) -> Result<GspBootState<'a, T>, NvError> {
    let mut fw_bufs = Vec::new();
    let mut pages = Vec::new();
    for chunk in fw.image.chunks(2 << 20) {
        let b = DmaBuf::new(tx, chunk.len(), 0)?;
        b.write(0, chunk)?;
        pages.extend((0..chunk.len().div_ceil(PAGE)).map(|p| b.dma() + (p * PAGE) as u64));
        fw_bufs.push(b);
    }
    let radix = Radix3Tree::build(tx, &pages)?;
    let signature = DmaBuf::new(tx, fw.signature.len(), 0)?;
    signature.write(0, fw.signature)?;

    let mut logs = Vec::new();
    for _ in LOG_NAMES {
        logs.push(DmaBuf::new(tx, cfg.log_bytes.max(PAGE), 0)?);
    }
    let (cmdq, cmdq_ring, msgq, msgq_ring) = rpc.queue_geometry();
    let rmargs = DmaBuf::new(tx, PAGE, 0)?;
    rmargs.write(0, &GspQueueArgs { cmdq_dma: cmdq, msgq_dma: msgq, cmdq_ring_bytes: cmdq_ring, msgq_ring_bytes: msgq_ring }.to_bytes())?;
    let libos = DmaBuf::new(tx, PAGE, 0)?;
    for (i, (name, buf)) in LOG_NAMES.iter().zip(&logs).enumerate() {
        libos.write(LIBOS_REGION_LEN * i, &libos_region(name, buf.dma(), buf.len() as u64))?;
    }
    libos.write(LIBOS_REGION_LEN * 3, &libos_region("RMARGS", rmargs.dma(), PAGE as u64))?;

    let mut meta = GspFwWprMeta { words: [0; 32] };
    meta.words[GspFwWprMeta::MAGIC] = GSP_FW_WPR_META_MAGIC;
    meta.words[GspFwWprMeta::REVISION] = abi.wpr_meta_revision;
    meta.words[GspFwWprMeta::RADIX3_ADDR] = radix.root_dma;
    meta.words[GspFwWprMeta::RADIX3_SIZE] = fw.image.len() as u64;
    meta.words[GspFwWprMeta::SIGNATURE_ADDR] = signature.dma();
    meta.words[GspFwWprMeta::SIGNATURE_SIZE] = fw.signature.len() as u64;
    meta.words[GspFwWprMeta::LIBOS_ARGS_ADDR] = libos.dma();
    let meta_buf = DmaBuf::new(tx, PAGE, 0)?;
    meta_buf.write(0, &meta.to_bytes())?;

    let state = GspBootState {
        mode: GspBootMode::BlackwellFmc,
        image_pages: pages.len(),
        radix,
        _fw: fw_bufs,
        _signature: signature,
        _meta: meta_buf,
        _libos: libos,
        _rmargs: rmargs,
        logs,
    };
    let meta_dma = state._meta.dma();
    // The image, its tables, the signature, the libos page, the queue arguments and the meta
    // are all in memory before the registers point the BootROM at them.
    fence(Ordering::Release);
    tx.bar0_write32(NV_PGSP_RISCV_BCR_CTRL, NV_PGSP_RISCV_BCR_CTRL_FMC);
    tx.bar0_write32(NV_PGSP_FALCON_MAILBOX0, meta_dma as u32);
    tx.bar0_write32(NV_PGSP_FALCON_MAILBOX1, (meta_dma >> 32) as u32);
    // And everything, the mailboxes included, before the core starts.
    fence(Ordering::SeqCst);
    tx.bar0_write32(NV_PGSP_RISCV_CPUCTL, NV_PGSP_RISCV_CPUCTL_STARTCPU);

    let r = (|| {
        let deadline = tx.monotonic_ns() + u64::from(cfg.boot_timeout_ms) * 1_000_000;
        loop {
            let left = (deadline.saturating_sub(tx.monotonic_ns()) / 1_000_000) as u32;
            match rpc.poll_event(left)? {
                Some((ev, body)) if ev == abi.rpc_ev_run_cpu_sequencer => rpc.run_cpu_sequencer(&body)?,
                Some((ev, _)) if ev == abi.rpc_ev_gsp_init_done => return Ok(()),
                Some(_) => {}
                None => return Err(NvError::GspTimeout("GSP_INIT_DONE")),
            }
        }
    })();
    if let Err(e) = r {
        if let Some(sink) = cfg.log_sink {
            sink(&state.dump_logs());
        }
        tx.bar0_write32(NV_PGSP_RISCV_CPUCTL, NV_PGSP_RISCV_CPUCTL_HALT);
        return Err(e);
    }
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::SimNvTransport;

    #[test]
    fn radix3_3level_walk_and_elf_fw_parse() {
        let tx = SimNvTransport::default();
        // 300 pages fit one L2 page; 1030 need three, under one L1 page.
        for (n, l2) in [(300usize, 1usize), (1030, 3)] {
            let pages: Vec<u64> = (0..n as u64).map(|i| 0x40_0000_0000 + i * 0x3000 + (i % 7) * PAGE as u64).collect();
            let tree = Radix3Tree::build(&tx, &pages).expect("the table builds");
            assert_eq!((tree.l1_pages, tree.l2_pages), (1, l2), "{n} pages: L1 and L2 page counts");
            for (i, &p) in pages.iter().enumerate() {
                assert_eq!(walk_radix3(tree.root_dma, i, |a| tree.read_u64(a)), Some(p), "{n} pages: page {i} resolves through 3 levels");
            }
            assert_eq!(walk_radix3(tree.root_dma, n, |a| tree.read_u64(a)), Some(0), "past the end reads an empty entry");
        }
        assert_eq!(tx.live_dma_allocs(), 0, "the tables went back with their trees");

        // The firmware file: sections found, the signature is the image's CRC-32.
        let elf = synthetic_firmware(300);
        let fw = parse_fw_elf(&elf).expect("the synthetic firmware parses");
        assert_eq!(fw.image.len(), 300 * PAGE - 123);
        assert_eq!(le32(fw.signature, 0), crc32(fw.image));
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926, "the IEEE CRC-32 check value");
        let mut bad = elf.clone();
        bad[0] = 0;
        assert!(parse_fw_elf(&bad).is_err(), "a broken magic is refused");
        assert!(parse_fw_elf(&elf[..elf.len() - 70]).is_err(), "a cut section table is refused");
        let mut renamed = elf.clone();
        let at = renamed.windows(8).position(|w| w == b".fwimage").unwrap();
        renamed[at + 1] = b'X';
        assert_eq!(parse_fw_elf(&renamed).err(), Some(NvError::FirmwareBad("no .fwimage section")));
    }

    #[test]
    fn firmware_abi_profile_fail_closed_on_unlocked_signed_and_mock_on_bare_metal() {
        let mismatch = |r: Result<&GspAbiProfile, NvError>| match r {
            Err(NvError::FirmwareAbiMismatch { detected, .. }) => Some(detected),
            _ => None,
        };
        // The synthetic image: the mock's profile where mock firmware is allowed, refused on
        // bare metal.
        let elf = synthetic_firmware(4);
        let fw = parse_fw_elf(&elf).unwrap();
        assert_eq!((fw.abi, fw.version_str), (FirmwareAbiKind::MockBlackwell, None));
        assert_eq!(resolve_abi_profile(&fw, true), Ok(&ABI_PROFILE_MOCK));
        assert!(!ABI_PROFILE_MOCK.silicon_headers_locked, "the mock's numbers are never real silicon's");
        assert_eq!(mismatch(resolve_abi_profile(&fw, false)).as_deref(), Some("mock-synthetic"));

        // A signed release with a version: parsed, and refused while no profile is locked for it,
        // whatever the config says.
        let image = vec![0xA5u8; 3 * PAGE];
        let sig = vec![0x11u8; 384];
        let elf = firmware_elf(&[(".fwimage", &image), (".fwsignature_gb20x", &sig), (".fwversion", b"570.124.06\0")]);
        let fw = parse_fw_elf(&elf).unwrap();
        assert_eq!(fw.version_str, Some("570.124.06"));
        assert_eq!(fw.abi, FirmwareAbiKind::SignedRelease { major: 570, minor: 124, patch: 6 });
        for allow_mock in [false, true] {
            assert_eq!(mismatch(resolve_abi_profile(&fw, allow_mock)).as_deref(), Some("570.124.06"), "allow_mock {allow_mock}");
        }
        // A version that does not parse, and a signed image without one, are signed-unknown.
        let elf = firmware_elf(&[(".fwimage", &image), (".fwsignature_gb20x", &sig), (".fwversion", b" r570-beta \0\0")]);
        let fw = parse_fw_elf(&elf).unwrap();
        assert_eq!((fw.abi, fw.version_str), (FirmwareAbiKind::SignedUnknown, Some("r570-beta")));
        assert_eq!(mismatch(resolve_abi_profile(&fw, true)).as_deref(), Some("r570-beta"));
        let elf = firmware_elf(&[(".fwimage", &image), (".fwsignature_gb20x", &sig)]);
        let fw = parse_fw_elf(&elf).unwrap();
        assert_eq!(fw.abi, FirmwareAbiKind::SignedUnknown);
        assert_eq!(mismatch(resolve_abi_profile(&fw, true)).as_deref(), Some("signed-unknown"));
        assert_eq!(parse_version("1.2.3.4"), None);
        assert_eq!(parse_version("570.124"), Some((570, 124, 0)));
    }

    #[test]
    fn inspect_fw_elf_reports_mock_and_signed_metadata() {
        let elf = synthetic_firmware(4);
        let fw = parse_fw_elf(&elf).unwrap();
        let info = inspect_fw_elf(&elf).expect("the synthetic image inspects");
        assert_eq!(
            info,
            GspFirmwareInfo {
                image_bytes: fw.image.len(),
                signature_bytes: 16,
                version_str: None,
                abi: FirmwareAbiKind::MockBlackwell,
                section_count: elf64_sections(&elf).unwrap().len(),
                image_crc32: crc32(fw.image),
                bare_metal_supported: false,
            }
        );
        assert_eq!(info.image_crc32, le32(fw.signature, 0), "the mock's signature is its CRC");

        let image = vec![0x5Au8; 2 * PAGE + 100];
        let sig = vec![0x22u8; 384];
        let elf = firmware_elf(&[(".fwimage", &image), (".fwsignature_gb20x", &sig), (".fwversion", b"570.124.06\0"), (".note", b"x")]);
        let info = inspect_fw_elf(&elf).expect("a signed release inspects without a locked profile");
        assert_eq!((info.image_bytes, info.signature_bytes, info.section_count), (image.len(), 384, 5), "4 named sections and the name table");
        assert_eq!(info.version_str.as_deref(), Some("570.124.06"));
        assert_eq!(info.abi, FirmwareAbiKind::SignedRelease { major: 570, minor: 124, patch: 6 });
        assert_eq!(info.image_crc32, crc32(&image));
        assert!(!info.bare_metal_supported, "no profile is locked for an unlocked release");
        assert!(inspect_fw_elf(&elf[..40]).is_err(), "a truncated file is refused");
    }
}
