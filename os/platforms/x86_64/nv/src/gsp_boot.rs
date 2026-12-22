//! GSP-RM firmware parsing and boot. GB202 uses the three-image FSP COT v2
//! path (nvidia.gb202-gsp r4). Direct CPUCTL startup, the abbreviated WPR
//! record and the synthetic log format belong exclusively to Mock-Blackwell.

use crate::gsp_rpc::{le32, le64, put32, put64, GspRpcChannel};
use crate::regs::*;
use crate::transport::{DmaBuf, NvTransport};
use crate::{NvConfig, NvError, R570StaticInfo};
use crate::gb202_copy::HostBuffers;
use crate::gsp_rpc::gb202::{startup::{gb202_baseline_registry, PlatformInfo}, SHARED_BYTES};
use gb202::boot::{resources, BootDma, ColdBoot, DmaRegion, Gb202PreCotProbe, SystemMemory, COT_REQUEST_BYTES};
use gb202::fsp;
use makepad_os_core::pci::{PciDeviceDesc, PCI_BAR_IO, PCI_CMD_BUS_MASTER, PCI_CMD_INTX_DISABLE, PCI_CMD_MEM_SPACE, PCI_COMMAND};
use std::sync::atomic::{fence, Ordering};

pub mod gb202;
mod gr_trial;
pub(crate) mod m1d;
mod m2;
pub(crate) mod nvenc_trial;
#[cfg(test)]
pub(crate) mod m1d_tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GspBootMode {
    BlackwellFmc,
    LegacySec2Booter,
}

pub const PAGE: usize = 4096;
/// 64-bit entries per Radix3 page.
pub const RADIX3_FANOUT: usize = PAGE / 8;

/// Reflected IEEE CRC-32 for the FMC sections and the mock BootROM.
pub use makepad_os_core::lz4_boot::crc32_ieee as crc32;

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

/// Complete bare-metal GB202 R570 firmware trio from one release.
#[derive(Clone, Copy)]
pub struct GspFirmwareBundle<'a> {
    pub rm: &'a [u8],
    pub fmc: &'a [u8],
    pub bootloader: &'a [u8],
}

pub struct ParsedGb202Bundle<'a> {
    pub rm: GspFirmware<'a>,
    pub fmc: gb202::Fmc<'a>,
    pub bootloader: gb202::Bootloader<'a>,
    pub abi: &'static GspAbiProfile,
}

/// Pure container and release preflight. Only the device authenticates the images.
pub fn parse_gb202_bundle(bundle: GspFirmwareBundle<'_>) -> Result<ParsedGb202Bundle<'_>, NvError> {
    let rm = parse_fw_elf(bundle.rm)?;
    let abi = resolve_abi_profile(&rm, false)?;
    let fmc = gb202::parse_fmc(bundle.fmc)?;
    let bootloader = gb202::parse_bootloader(bundle.bootloader)?;
    if rm.abi != ABI_PROFILE_R570_144.kind || !abi.silicon_headers_locked {
        return Err(NvError::FirmwareBad("GB202 requires release 570.144"));
    }

    ColdBoot::validate_images(&rm, &bootloader, &fmc)?;
    // Pin the measured release geometry, including the regular GB20x signature.
    // Check file ranges before trimming the version or admitting any DMA.
    let elf = bundle.rm;
    const TABLE: usize = 63_570_800;
    if elf.len() != TABLE + 14 * 64 || le16(elf, 16) != 1 || le16(elf, 18) != 243
        || le16(elf, 52) != 64 || le64(elf, 40) != TABLE as u64 || le16(elf, 60) != 14 || le16(elf, 62) != 13
        || elf[63_541_348..63_541_356] != *b"570.144\0"
    {
        return Err(NvError::FirmwareBad("unexpected 570.144 RM container geometry"));
    }
    let names = TABLE + 13 * 64;
    let start = le64(elf, names + 24);
    let end = start.checked_add(le64(elf, names + 32)).ok_or(NvError::FirmwareBad("RM name table overflow"))?;
    if le32(elf, names + 4) != 3 || start < 64 || end > TABLE as u64 {
        return Err(NvError::FirmwareBad("invalid 570.144 RM name table"));
    }
    let strings = &elf[start as usize..end as usize];
    for row in elf[TABLE + 64..].chunks_exact(64) {
        let expected = match elf_section_name(strings, le32(row, 0))? {
            b".fwimage" => 64..64 + rm.image.len() as u64,
            b".fwversion" => 63_541_348..63_541_356,
            b".fwsignature_gb20x" => 63_541_356..63_541_356 + rm.signature.len() as u64,
            _ => continue,
        };
        if le64(row, 24) != expected.start || le64(row, 32) != expected.end - expected.start
            || (start < expected.end && end > expected.start)
        {
            return Err(NvError::FirmwareBad("invalid 570.144 RM section placement"));
        }
    }
    if bootloader.tail.iter().any(|&v| v != 0) || bundle.bootloader[24 + 60..108].iter().any(|&v| v != 0) {
        return Err(NvError::FirmwareBad("unexpected 570.144 companion geometry"));
    }
    Ok(ParsedGb202Bundle { rm, fmc, bootloader, abi })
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
            detail: "signed GB20x release has no locked boot and RPC profile",
        }),
    }
}

/// What a firmware file is, read without touching any device: the HW-2 bring-up logs it before
/// it boots (or refuses) the image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GspFirmwareInfo {
    pub image_bytes: usize,
    pub signature_section: &'static str,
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
    let sections = elf64_sections(elf)?;
    let fw = parse_sections(&sections)?;
    Ok(GspFirmwareInfo {
        image_bytes: fw.image.len(),
        signature_section: GB20X_SIGNATURE,
        signature_bytes: fw.signature.len(),
        version_str: fw.version_str.map(str::to_string),
        abi: fw.abi,
        section_count: sections.len(),
        image_crc32: crc32(fw.image),
        bare_metal_supported: resolve_abi_profile(&fw, false).is_ok(),
    })
}

fn le16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn elf_section_name(strtab: &[u8], offset: u32) -> Result<&[u8], NvError> {
    let rest = strtab.get(offset as usize..).ok_or(NvError::FirmwareBad("an ELF section name past the string table"))?;
    let end = rest.iter().position(|&c| c == 0).ok_or(NvError::FirmwareBad("an unterminated ELF section name"))?;
    Ok(&rest[..end])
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
        out.push((elf_section_name(strtab, name)?, bytes));
    }
    Ok(out)
}

// A combined ELF can contain several families and separate confidential-computing
// signatures. This driver targets the regular GB20x image.
const GB20X_SIGNATURE: &str = ".fwsignature_gb20x";

/// Parse the regular GB20x sections. Identifying a release establishes neither
/// authenticity nor ABI support.
pub fn parse_fw_elf(elf: &[u8]) -> Result<GspFirmware<'_>, NvError> {
    parse_sections(&elf64_sections(elf)?)
}

fn parse_sections<'a>(sections: &[(&[u8], &'a [u8])]) -> Result<GspFirmware<'a>, NvError> {
    let unique = |name: &[u8]| {
        let mut matches = sections.iter().filter(|(n, _)| *n == name);
        let first = matches.next().map(|s| s.1);
        if matches.next().is_some() {
            return Err(NvError::FirmwareBad("duplicate GSP firmware section"));
        }
        Ok(first)
    };
    let image = unique(b".fwimage")?.ok_or(NvError::FirmwareBad("no .fwimage section"))?;
    let signature = unique(GB20X_SIGNATURE.as_bytes())?.ok_or(NvError::FirmwareBad("no regular .fwsignature_gb20x section"))?;
    if image.is_empty() || signature.len() < 4 {
        return Err(NvError::FirmwareBad("an empty firmware image or signature"));
    }
    let version_str = match unique(b".fwversion")? {
        Some(bytes) => {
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
                    page.fill(0, PAGE, 0)?;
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
    if fw.abi != FirmwareAbiKind::MockBlackwell || abi.kind != FirmwareAbiKind::MockBlackwell || !cfg.allow_mock_firmware {
        return Err(NvError::FirmwareBad("direct GSP startup is mock-only"));
    }
    let (fw_bufs, radix) = map_rm_image(tx, fw.image)?;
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
        image_pages: fw.image.len().div_ceil(PAGE),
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

/// One contiguous chunk per leaf keeps the image below the PAL block limit.
fn map_rm_image<'a, T: NvTransport>(tx: &'a T, image: &[u8]) -> Result<(Vec<DmaBuf<'a, T>>, Radix3Tree<'a, T>), NvError> {
    let mut buffers = Vec::new();
    let mut pages = Vec::with_capacity(image.len().div_ceil(PAGE));
    for chunk in image.chunks(RADIX3_FANOUT * PAGE) {
        let buffer = DmaBuf::new(tx, chunk.len(), 0)?;
        buffer.dma().checked_add(buffer.len() as u64).ok_or(NvError::InvalidArg("RM DMA address overflow"))?;
        buffer.write(0, chunk)?;
        pages.extend((0..chunk.len().div_ceil(PAGE)).map(|p| buffer.dma() + (p * PAGE) as u64));
        buffers.push(buffer);
    }
    Ok((buffers, Radix3Tree::build(tx, &pages)?))
}

const LOG_BYTES: usize = 65536;

/// Keep the shared queue, log pages and every object reachable through COT in
/// one ownership unit. No address is published until the entire set is ready.
struct R570Boot<'a, T: NvTransport> {
    rpc: GspRpcChannel<'a, T>,
    copy: Option<HostBuffers<'a, T>>,
    m2_tables: Option<crate::gsp_rpc::gb202::mmu_v3::PageTables<'a, T>>,
    sparse_tables: Vec<crate::gsp_rpc::gb202::mmu_v3::SparsePageTables<'a, T>>,
    display: bool,
    logs: [DmaBuf<'a, T>; 3],
    pinned: Vec<DmaBuf<'a, T>>,
    fmc_args_dma: u64,
    request: [u8; COT_REQUEST_BYTES],
}

impl<T: NvTransport> R570Boot<'_, T> {
    fn has_post_boot_dma(&self) -> bool {
        self.copy.is_some() || self.display || !self.sparse_tables.is_empty()
    }
}

pub(super) fn dma_end(pci: &PciDeviceDesc, base: u64, len: usize) -> Result<u64, NvError> {
    if base == 0 || base % PAGE as u64 != 0 || len == 0 || len % PAGE != 0 {
        return Err(NvError::InvalidArg("unaligned GB202 DMA mapping"));
    }
    let end = base.checked_add(len as u64).ok_or(NvError::InvalidArg("GB202 DMA range wraps"))?;
    for bar in &pci.bars {
        if bar.size != 0 && bar.flags & PCI_BAR_IO == 0 && bar.phys < end && base < bar.phys.saturating_add(bar.size) {
            return Err(NvError::InvalidArg("GB202 DMA overlaps MMIO"));
        }
    }
    Ok(end)
}

pub(super) fn validate_dma<'a, 'tx: 'a, T: NvTransport + 'tx>(
    pci: &PciDeviceDesc, buffers: impl Iterator<Item = &'a DmaBuf<'tx, T>>,
) -> Result<usize, NvError> {
    let mut spans = Vec::new();
    let mut pages = 0;
    for buf in buffers {
        let base = buf.dma();
        let cpu = buf.cpu_address();
        let len = buf.len();
        if cpu % PAGE != 0 {
            return Err(NvError::InvalidArg("unaligned GB202 DMA mapping"));
        }
        let end = dma_end(pci, base, len)?;
        let limit = cpu.checked_add(len).ok_or(NvError::InvalidArg("GB202 CPU range wraps"))?;
        for &(pa, pa_end, va, va_end) in &spans {
            if (base < pa_end && pa < end) || (cpu < va_end && va < limit) {
                return Err(NvError::InvalidArg("overlapping GB202 DMA buffers"));
            }
        }
        spans.push((base, end, cpu, limit));
        pages += len / PAGE;
    }
    Ok(pages)
}

impl<'a, T: NvTransport> R570Boot<'a, T> {
    fn prepare(
        tx: &'a T, fw: &ParsedGb202Bundle<'_>, probe: &Gb202PreCotProbe, cfg: &NvConfig,
        copy: Option<HostBuffers<'a, T>>, display: bool,
    ) -> Result<Self, NvError> {
        let pci = tx.pci_desc();
        let platform = PlatformInfo::gb202_cold_boot(&pci, probe.topology, probe.subsystem, probe.flr_supported, probe.link_caps);
        let registry = gb202_baseline_registry()?;
        let (mut pinned, radix) = map_rm_image(tx, fw.rm.image)?;
        let region = |b: &DmaBuf<'_, T>| DmaRegion {
            address: b.dma(), capacity: b.len() as u64, memory: SystemMemory::Coherent,
        };
        let alloc = |bytes| DmaBuf::new(tx, bytes, 0);
        let loader = alloc(fw.bootloader.image.len())?;
        let fmc = alloc(fw.fmc.image.len())?;
        let sig = alloc(fw.rm.signature.len())?;
        let wpr = alloc(PAGE)?;
        let args = alloc(PAGE)?;
        let fmc_args_dma = args.dma();
        let libos = alloc(PAGE)?;
        let rmargs = alloc(PAGE)?;
        let logs = [alloc(LOG_BYTES)?, alloc(LOG_BYTES)?, alloc(LOG_BYTES)?];
        let shared = alloc(SHARED_BYTES)?;
        let dma = BootDma {
            radix_root: region(&radix._pages[0]), bootloader: region(&loader), rm_signature: region(&sig),
            wpr: region(&wpr), libos: DmaRegion { memory: SystemMemory::Noncoherent, ..region(&libos) },
            fmc_image: region(&fmc), fmc_args: region(&args),
        };
        pinned.extend(radix._pages);
        let objects = [&loader, &fmc, &sig, &wpr, &args, &libos, &rmargs, &shared];
        let pages = validate_dma(&pci, pinned.iter().chain(objects).chain(&logs).chain(copy.iter().flat_map(HostBuffers::allocations)))?;
        let cold = ColdBoot {
            framebuffer_bytes: probe.fb_bytes, frts_distance: 0x1c00000, vga_workspace_size: probe.vga_workspace_size,
            init_flags: 0, wpr_flags: 0,
        };
        let records = cold.serialize(&dma, &fw.rm, &fw.bootloader, &fw.fmc)?;
        let rpc = GspRpcChannel::new_r570(tx, shared, &platform, &registry, cfg)?;
        if rpc.abi() != fw.abi { return Err(NvError::InvalidArg("GB202 queue ABI mismatch")); }
        loader.write(0, fw.bootloader.image)?;
        fmc.write(0, fw.fmc.image)?;
        sig.write(0, fw.rm.signature)?;
        wpr.write(0, &records.wpr)?;
        args.write(0, &records.fmc_args)?;
        rmargs.write(0, &rpc.r570_rmargs()?)?;
        libos.fill(0, PAGE, 0)?;
        for (i, (name, log)) in LOG_NAMES.iter().zip(&logs).enumerate() {
            log.fill(0, LOG_BYTES, 0)?;
            libos.write(i * LIBOS_REGION_LEN, &libos_region(name, log.dma(), LOG_BYTES as u64))?;
        }
        libos.write(logs.len() * LIBOS_REGION_LEN, &libos_region("RMARGS", rmargs.dma(), PAGE as u64))?;
        pinned.extend([loader, fmc, sig, wpr, args, libos, rmargs]);
        for buffer in pinned.iter().chain(&logs) {
            buffer.sync()?;
        }
        if let Some(log) = cfg.log_sink {
            log(&format!("GB202 synchronized {pages} DMA pages, FRTS distance={:#x} VGA={:#x}", cold.frts_distance, cold.vga_workspace_size));
        }
        Ok(Self { rpc, copy, m2_tables: None, sparse_tables: Vec::new(), display, logs, pinned, fmc_args_dma, request: records.cot_request })
    }

    fn dump_logs(&self, sink: fn(&str)) {
        // The firmware log format is opaque. Preserve offsets and nonzero data
        // without interpreting control bytes as terminal instructions.
        let mut bytes = vec![0; LOG_BYTES];
        for (name, log) in LOG_NAMES.iter().zip(&self.logs) {
            if let Err(e) = log.sync().and_then(|_| log.read(0, &mut bytes)) {
                sink(&format!("GB202 {name} unavailable: {e}"));
                continue;
            }
            sink(&format!("GB202 {name} crc32={:#010x}", crc32(&bytes)));
            let mut printed = 0usize;
            for (i, chunk) in bytes.chunks(128).enumerate() {
                if chunk.iter().any(|&b| b != 0) {
                    if printed < 4 {
                        let text: String = chunk.iter().map(|&b| if b.is_ascii_graphic() { b as char } else { ' ' }).collect();
                        sink(&format!("{name}+{:#06x} {} {chunk:02x?}", i * 128, text.trim_end()));
                    }
                    printed += 1;
                }
            }
            if printed > 4 {
                sink(&format!("GB202 {name} nonzero_chunks={printed} (tail omitted to preserve console ring)"));
            }
        }
    }
}

/// Armed for the entire interval in which hardware might own DMA, including
/// failure of the initial PCI Command readback.
pub(crate) struct R570GspGuard<'a, T: NvTransport> {
    tx: &'a T,
    probe: Gb202PreCotProbe,
    log: Option<fn(&str)>,
    state: Option<R570Boot<'a, T>>,
    initialized: bool,
}

impl<'a, T: NvTransport> R570GspGuard<'a, T> {
    pub(crate) fn rpc_mut(&mut self) -> &mut GspRpcChannel<'a, T> {
        &mut self.state.as_mut().expect("armed GB202 guard").rpc
    }

    pub(crate) fn rpc(&self) -> &GspRpcChannel<'a, T> {
        &self.state.as_ref().expect("armed GB202 guard").rpc
    }

    pub(crate) fn dump_logs_string(&self) -> String {
        let Some(state) = self.state.as_ref() else { return String::new() };
        let mut out = String::new();
        let mut bytes = vec![0u8; LOG_BYTES];
        for (name, log) in LOG_NAMES.iter().zip(&state.logs) {
            if log.sync().and_then(|_| log.read(0, &mut bytes)).is_ok() {
                out.push_str(&format!("{name}: crc32={:#010x}\n", crc32(&bytes)));
            }
        }
        out
    }

    /// Cooperative unload (`UNLOADING_GUEST_DRIVER`), WPR2 clear check, PCI
    /// Command restore, and release of boot DMA ownership.
    pub(crate) fn cooperative_shutdown(&mut self, recover: bool) -> Result<(), NvError> {
        self.shutdown_inner(recover)?;
        let _ = self.state.take();
        Ok(())
    }
    fn enable(tx: &'a T, probe: Gb202PreCotProbe, state: R570Boot<'a, T>, log: Option<fn(&str)>) -> Result<Self, NvError> {
        let command = tx.pci_cfg_read32(PCI_COMMAND)?;
        if command & 0xffff != probe.command & 0xffff || command & u32::from(PCI_CMD_BUS_MASTER) != 0 {
            return Err(NvError::InvalidArg("GB202 PCI command changed during DMA preparation"));
        }
        let want = (command & 0xffff) | u32::from(PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER | PCI_CMD_INTX_DISABLE);
        let guard = Self { tx, probe, log, state: Some(state), initialized: false };
        fence(Ordering::SeqCst);
        tx.pci_cfg_write32(PCI_COMMAND, want)?;
        let actual = tx.pci_cfg_read32(PCI_COMMAND)?;
        if actual == u32::MAX || actual & 0xffff != want {
            return Err(NvError::InvalidArg("GB202 BusMaster enable failed"));
        }
        if let Some(log) = log { log(&format!("GB202 PCI Command/Status enabled {actual:#010x}")); }
        Ok(guard)
    }

    fn launch(&mut self, timeout_ms: u32) -> Result<(), NvError> {
        let tx = self.tx;
        let state = self.state.as_mut().expect("armed GB202 guard");
        let ack = fsp::send_cot_and_wait_ack(tx, &state.request, 1000)?;
        if let Some(log) = self.log { log(&format!("GB202 FSP COT acknowledged task={}", ack.task_id())); }
        fsp::wait_fmc_complete(tx, ack, state.fmc_args_dma, 4000)?;
        if let Some(log) = self.log { log("GB202 FMC handshake complete"); }
        let deadline = tx.monotonic_ns().saturating_add(u64::from(timeout_ms) * 1_000_000);
        loop {
            let left = deadline.saturating_sub(tx.monotonic_ns()).div_ceil(1_000_000);
            if left == 0 { return Err(NvError::GspTimeout("R570 GSP_INIT_DONE")); }
            let Some((event, body)) = state.rpc.poll_event(left as u32)? else {
                return Err(NvError::GspTimeout("R570 GSP_INIT_DONE"));
            };
            if let Some(log) = self.log { log(&format!("GB202 startup event={event:#x} bytes={}", body.len())); }
            match event {
                NV_VGPU_MSG_EVENT_R570_GSP_RUN_CPU_SEQUENCER => state.rpc.run_cpu_sequencer(&body)?,
                NV_VGPU_MSG_EVENT_R570_GSP_INIT_DONE => break,
                _ => {}
            }
        }
        self.initialized = true;
        if let Some(log) = self.log {
            log(&format!("GB202 GSP_INIT_DONE bootloader OS={:#010x}", tx.bar0_read32(NV_PGSP_FALCON_OS)));
        }
        Ok(())
    }

    fn static_info(&mut self) -> Result<R570StaticInfo, NvError> {
        let state = self.state.as_mut().expect("armed GB202 guard");
        let reply = state.rpc.send_rpc(state.rpc.abi().rpc_fn_get_static_info, &vec![0; 2416])?;
        if let Some(log) = self.log { log(&format!("GB202 GET_GSP_STATIC_INFO reply bytes={}", reply.len())); }
        let info = R570StaticInfo::parse(&reply, self.probe.fb_bytes);
        for (name, lo, hi) in [
            ("WPR1", NV_PFB_PRI_MMU_WPR1_ADDR_LO, NV_PFB_PRI_MMU_WPR1_ADDR_HI),
            ("WPR2", NV_PFB_PRI_MMU_WPR2_ADDR_LO, NV_PFB_PRI_MMU_WPR2_ADDR_HI),
        ] {
            let (lo, hi) = (self.tx.bar0_read32(lo), self.tx.bar0_read32(hi));
            let bounds = resources::decode_wpr(lo, hi);
            if let Some(log) = self.log { log(&format!("GB202 live {name} LO={lo:#010x} HI={hi:#010x} {bounds:x?}")); }
            let wpr = bounds.map_err(NvError::InvalidArg)?;
            if state.has_post_boot_dma() && wpr.active {
                if let Some(fb) = info.as_ref().ok().and_then(|i| i.fb_regions.get(1)) {
                    if wpr.lo >= wpr.hi || (wpr.lo <= fb.limit && fb.base < wpr.hi) {
                        return Err(NvError::FirmwareBad("GB202 invalid WPR bounds or WPR intersects FB[1]"));
                    }
                }
            }
        }
        let info = info?;
        if let Some(log) = self.log { info.log(log); }
        Ok(info)
    }

    #[cfg(test)]
    fn shutdown(&mut self) -> Result<(), NvError> {
        self.shutdown_inner(false)
    }

    fn shutdown_inner(&mut self, recover: bool) -> Result<(), NvError> {
        if !self.initialized { return Err(NvError::InvalidArg("R570 not initialized")); }
        let state = self.state.as_mut().expect("armed GB202 guard");
        let tx = self.tx;
        let start = tx.monotonic_ns();
        let unload_fn = state.rpc.abi().rpc_fn_unloading_guest;
        if recover {
            state.rpc.send_unload_recover(unload_fn, &[0; 8])?;
        } else {
            state.rpc.send_rpc(unload_fn, &[0; 8])?;
        }
        let deadline = tx.monotonic_ns().saturating_add(4_000_000_000);
        loop {
            let ctl = tx.bar0_read32(NV_PGSP_RISCV_CPUCTL);
            if resources::is_pri_invalid(ctl) { return Err(NvError::InvalidArg("inaccessible R570 CPUCTL")); }
            if ctl & NV_PGSP_RISCV_CPUCTL_HALTED != 0 { break; }
            if tx.monotonic_ns() >= deadline {
                if let Some(log) = self.log {
                    let ms = tx.monotonic_ns().saturating_sub(start) / 1_000_000;
                    log(&format!("GB202 halt timeout after {ms} ms, CPUCTL={ctl:#010x}"));
                }
                return Err(NvError::GspTimeout("R570 HALTED"));
            }
            tx.delay_us(200);
        }
        let lo = tx.bar0_read32(NV_PFB_PRI_MMU_WPR2_ADDR_LO);
        let hi = tx.bar0_read32(NV_PFB_PRI_MMU_WPR2_ADDR_HI);
        if let Some(log) = self.log {
            let ms = tx.monotonic_ns().saturating_sub(start) / 1_000_000;
            log(&format!("GB202 HALTED after {ms} ms, WPR2 LO={lo:#010x} HI={hi:#010x}"));
        }
        if resources::decode_wpr(lo, hi).map_err(NvError::InvalidArg)?.active {
            return Err(NvError::InvalidArg("WPR2 still active after unload; SBR or cold power cycle required"));
        }
        state.rpc.confirm_idle()?;
        // Restore the pre-trial command, including INTx state. Never echo W1C status.
        let original = self.probe.command & 0xffff;
        tx.pci_cfg_write32(PCI_COMMAND, original)?;
        if tx.pci_cfg_read32(PCI_COMMAND)? & 0xffff != original {
            return Err(NvError::InvalidArg("GB202 PCI Command restore failed"));
        }
        if state.has_post_boot_dma() { self.transactions_drained()?; }
        if let Some(log) = self.log { log(&format!("GB202 PCI Command restored {original:#06x}")); }
        Ok(())
    }

    fn stop_dma(&self) -> Result<(), NvError> {
        let command = self.tx.pci_cfg_read32(PCI_COMMAND)?;
        if command == u32::MAX { return Err(NvError::InvalidArg("GB202 PCI Command inaccessible")); }
        self.tx.pci_cfg_write32(PCI_COMMAND, (command & 0xffff) & !u32::from(PCI_CMD_BUS_MASTER))?;
        if self.tx.pci_cfg_read32(PCI_COMMAND)? & u32::from(PCI_CMD_BUS_MASTER) != 0 {
            return Err(NvError::InvalidArg("GB202 BusMaster remained enabled"));
        }
        self.transactions_drained()
    }

    fn transactions_drained(&self) -> Result<(), NvError> {
        let deadline = self.tx.monotonic_ns().saturating_add(100_000_000);
        loop {
            let status = self.tx.pci_cfg_read32(self.probe.pcie_cap + 8)?;
            if status == u32::MAX { return Err(NvError::InvalidArg("GB202 PCIe Device Status inaccessible")); }
            if status & (1 << 21) == 0 { return Ok(()); }
            if self.tx.monotonic_ns() >= deadline { return Err(NvError::GspTimeout("GB202 Transactions Pending clear")); }
            self.tx.delay_us(100);
        }
    }
}

impl<T: NvTransport> Drop for R570GspGuard<'_, T> {
    fn drop(&mut self) {
        let Some(state) = self.state.take() else { return };
        // Any panic in a transport or diagnostic callback must leave pages pinned.
        let state = core::mem::ManuallyDrop::new(state);
        let ctl = self.tx.bar0_read32(NV_PGSP_RISCV_CPUCTL);
        // Before INIT_DONE a halted core cannot exclude an outstanding FSP transfer.
        let halted = self.initialized && !resources::is_pri_invalid(ctl) && ctl & NV_PGSP_RISCV_CPUCTL_HALTED != 0;
        let stopped = self.stop_dma();
        if let Some(log) = self.log {
            let read = |reg| self.tx.bar0_read32(reg);
            log(&format!("GB202 abort CPUCTL={ctl:#010x} mailbox={:#010x}/{:#010x} HWCFG2={:#010x} WPR2={:#010x}/{:#010x} PCI stop={stopped:?}",
                read(NV_PGSP_FALCON_MAILBOX0), read(NV_PGSP_FALCON_MAILBOX1), read(NV_PGSP_FALCON_HWCFG2),
                read(NV_PFB_PRI_MMU_WPR2_ADDR_LO), read(NV_PFB_PRI_MMU_WPR2_ADDR_HI)));
            state.dump_logs(log);
        }
        // A halted GSP alone cannot exclude DMA from a separately scheduled
        // copy or display channel. Require BusMaster off and Transactions Pending clear.
        if (halted && !state.has_post_boot_dma()) || stopped.is_ok() {
            drop(core::mem::ManuallyDrop::into_inner(state));
        } else if let Some(log) = self.log {
            log(&format!("ERROR GB202 DMA quiescence unconfirmed, retaining {} boot allocations including queues and logs. Cold power cycle required",
                state.pinned.len() + state.logs.len() + 1
                    + state.copy.as_ref().map_or(0, |h| h.allocations().count())
                    + state.m2_tables.as_ref().map_or(0, |t| t.buffers().len())
                    + state.sparse_tables.iter().map(|t| t.buffers().len()).sum::<usize>()));
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Gb202Mode {
    M1a,
    M1d,
    M2,
    M3,
    M4a,
    M4b,
}

/// Boot GB202 GSP 570.144 persistently, returning the live guard (which owns
/// the FSP/GSP DMA + RPC queues and guarantees safe PCI BusMaster/DMA teardown
/// on drop or explicit `cooperative_shutdown`) and parsed `R570StaticInfo`.
pub(crate) fn boot_r570_persistent<'a, T: NvTransport>(
    tx: &'a T, bundle: GspFirmwareBundle<'_>, cfg: &NvConfig,
) -> Result<(R570GspGuard<'a, T>, R570StaticInfo), NvError> {
    let fw = parse_gb202_bundle(bundle)?;
    let probe = Gb202PreCotProbe::observe(tx, cfg.log_sink)?;
    let state = R570Boot::prepare(tx, &fw, &probe, cfg, None, true)?;
    let mut guard = R570GspGuard::enable(tx, probe, state, cfg.log_sink)?;
    guard.launch(cfg.boot_timeout_ms)?;
    match guard.static_info() {
        Ok(info) => Ok((guard, info)),
        Err(e) => {
            if let Some(log) = cfg.log_sink {
                log(&format!("GB202 persistent boot static info failed ({e}), unloading"));
            }
            let _ = guard.cooperative_shutdown(true);
            Err(e)
        }
    }
}

/// One exclusive, reversible R570 trial. No display, channel or engine setup.
pub fn run_gb202_m1a_trial<T: NvTransport>(
    tx: &T, bundle: GspFirmwareBundle<'_>, cfg: NvConfig,
) -> Result<R570StaticInfo, NvError> {
    run_gb202_trial(tx, bundle, cfg, Gb202Mode::M1a)
}

/// One reversible offscreen copy proof. The result is published only after
/// the same cooperative unload and PCI restoration used by M1-a.
pub fn run_gb202_m1d_trial<T: NvTransport>(
    tx: &T, bundle: GspFirmwareBundle<'_>, cfg: NvConfig,
) -> Result<R570StaticInfo, NvError> {
    run_gb202_trial(tx, bundle, cfg, Gb202Mode::M1d)
}

/// One reversible seamless NvDisplay 5.0 flip proof (Core + Window attach to
/// a non-destructive VRAM surface, then standalone Window flip back to UEFI GOP).
pub fn run_gb202_m2_trial<T: NvTransport>(
    tx: &T, bundle: GspFirmwareBundle<'_>, cfg: NvConfig,
) -> Result<R570StaticInfo, NvError> {
    run_gb202_trial(tx, bundle, cfg, Gb202Mode::M2)
}

/// One reversible 0xcfb7 NVENC 9.0 H.264 IDR+P hardware encode proof.
pub fn run_gb202_m3_trial<T: NvTransport>(
    tx: &T, bundle: GspFirmwareBundle<'_>, cfg: NvConfig,
) -> Result<R570StaticInfo, NvError> {
    run_gb202_trial(tx, bundle, cfg, Gb202Mode::M3)
}

/// One reversible 3440x1440@60 Level 5.2 multi-frame 0xcfb7 NVENC 9.0 streaming proof.
pub fn run_gb202_m4a_trial<T: NvTransport>(
    tx: &T, bundle: GspFirmwareBundle<'_>, cfg: NvConfig,
) -> Result<R570StaticInfo, NvError> {
    run_gb202_trial(tx, bundle, cfg, Gb202Mode::M4a)
}

/// One reversible GB202 GR0 compute (0xcec0) + 3D (0xce97) + BGRA->NV12->0xcfb7 proof.
pub fn run_gb202_m4b_trial<T: NvTransport>(
    tx: &T, bundle: GspFirmwareBundle<'_>, cfg: NvConfig,
) -> Result<R570StaticInfo, NvError> {
    run_gb202_trial(tx, bundle, cfg, Gb202Mode::M4b)
}

fn run_gb202_trial<T: NvTransport>(
    tx: &T, bundle: GspFirmwareBundle<'_>, cfg: NvConfig, mode: Gb202Mode,
) -> Result<R570StaticInfo, NvError> {
    let fw = parse_gb202_bundle(bundle)?;
    let probe = Gb202PreCotProbe::observe(tx, cfg.log_sink)?;
    let buffers = (mode == Gb202Mode::M1d).then(|| HostBuffers::prepare(tx)).transpose()?;
    let state = R570Boot::prepare(tx, &fw, &probe, &cfg, buffers, matches!(mode, Gb202Mode::M2 | Gb202Mode::M3 | Gb202Mode::M4a | Gb202Mode::M4b))?;
    let mut guard = R570GspGuard::enable(tx, probe, state, cfg.log_sink)?;
    guard.launch(cfg.boot_timeout_ms)?;
    // Keep every post-init error inside the guarded interval. No early
    // return from the RM path may bypass cooperative unload.
    let info = guard.static_info();
    if let Err(e) = &info {
        if let Some(log) = cfg.log_sink { log(&format!("GB202 static info failed: {e}")); }
    }
    let result = info.and_then(|info| {
        let state = guard.state.as_mut().expect("armed GB202 guard");
        match mode {
            Gb202Mode::M1a => {}
            Gb202Mode::M1d => {
                m1d::run(tx, state, &info, cfg.log_sink).inspect_err(|err| {
                    if let Some(log) = cfg.log_sink { log(&format!("[nv-m1d] trial failed ({err}), unloading")); }
                })?;
            }
            Gb202Mode::M2 => {
                m2::run(tx, state, &info, cfg.log_sink).inspect_err(|err| {
                    if let Some(log) = cfg.log_sink { log(&format!("[nv-m2] trial failed ({err}), unloading")); }
                })?;
            }
            Gb202Mode::M3 => {
                nvenc_trial::run(tx, state, &info, cfg.log_sink).inspect_err(|err| {
                    if let Some(log) = cfg.log_sink { log(&format!("[nv-enc] trial failed ({err}), unloading")); }
                })?;
            }
            Gb202Mode::M4a => {
                nvenc_trial::run_wide(tx, state, &info, cfg.log_sink).inspect_err(|err| {
                    if let Some(log) = cfg.log_sink { log(&format!("[nv-enc] wide trial failed ({err}), unloading")); }
                })?;
            }
            Gb202Mode::M4b => {
                gr_trial::run(tx, state, &info, cfg.log_sink).inspect_err(|err| {
                    if let Some(log) = cfg.log_sink { log(&format!("[nv-gr] trial failed ({err}), unloading")); }
                })?;
            }
        }
        Ok(info)
    });
    guard.shutdown_inner(result.is_err())?;
    if let Some(state) = guard.state.take() {
        if let (Err(_), Some(log)) = (&result, cfg.log_sink) { state.dump_logs(log); }
    }
    if result.is_ok() {
        match mode {
            Gb202Mode::M1a => {}
            Gb202Mode::M1d => if let Some(log) = cfg.log_sink { log("[nv-m1d] teardown ok"); },
            Gb202Mode::M2 => if let Some(log) = cfg.log_sink { log("[nv-m2] teardown ok"); },
            Gb202Mode::M3 | Gb202Mode::M4a => if let Some(log) = cfg.log_sink { log("[nv-enc] teardown ok"); },
            Gb202Mode::M4b => if let Some(log) = cfg.log_sink { log("[nv-gr] teardown ok"); },
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::SimNvTransport;
    use crate::gsp_boot::gb202::fsp::tests::Channel;
    use crate::mock_hw::MockMem;

    // Synthetic, zero-filled sections with the release's file boundaries.
    pub(super) fn release_containers() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        const TABLE: usize = 63_570_800;
        let mut rm = vec![0; TABLE + 14 * 64];
        rm[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        for (off, value) in [(16, 1u16), (18, 243), (52, 64), (58, 64), (60, 14), (62, 13)] {
            rm[off..off + 2].copy_from_slice(&value.to_le_bytes());
        }
        rm[40..48].copy_from_slice(&(TABLE as u64).to_le_bytes());
        let names = b"\0.fwimage\0.fwversion\0.fwsignature_gb20x\0";
        rm[TABLE - names.len()..TABLE].copy_from_slice(names);
        rm[63_541_348..63_541_356].copy_from_slice(b"570.144\0");
        for (idx, name, offset, size) in [
            (1, 1u32, 64, 63_541_248), (2, 10, 63_541_348, 8), (3, 21, 63_541_356, 4096),
            (13, 0, TABLE - names.len(), names.len()),
        ] {
            let row = &mut rm[TABLE + idx * 64..];
            row[..4].copy_from_slice(&name.to_le_bytes());
            row[4] = if idx == 13 { 3 } else { 1 };
            row[24..32].copy_from_slice(&(offset as u64).to_le_bytes());
            row[32..40].copy_from_slice(&(size as u64).to_le_bytes());
        }
        let mut fmc = gb202::tests::fmc_elf();
        fmc.resize(199_820, 0);
        let sum = crc32(&fmc[580..]);
        fmc[272..276].copy_from_slice(&199_240u32.to_le_bytes());
        fmc[280..284].copy_from_slice(&sum.to_le_bytes());
        (rm, fmc, gb202::tests::loader_file())
    }

    /// The simulated peer only publishes a status after a COT or RPC doorbell.
    fn reply(tx: &Channel, reg: u32, value: u32, shared: u64) {
        use crate::gsp_rpc::{element_checksum, VRPC_HEADER_VERSION_V3, VRPC_SIGNATURE};
        if reg != NV_FSP_QUEUE_HEAD0 && reg != NV_PGSP_QUEUE_HEAD0 { return; }
        assert_eq!(value, 0);
        assert_eq!(tx.pci_cfg_read32(PCI_COMMAND).unwrap() & 0xffff, 0x407);
        let cmd = shared + 4096;
        let status = shared + 0x41000;
        tx.dma.with_hw(|_, mem| {
            let mut header = [0; 32];
            assert!(mem.sys_read(cmd, &mut header));
            let next = le32(&header, 16);
            let mut frame = [0; PAGE];
            let (sequence, function, len) = match reg {
                NV_FSP_QUEUE_HEAD0 => {
                    let synced = tx.synced.lock().unwrap();
                    assert_eq!(synced.values().sum::<usize>() / PAGE, 15_826);
                    assert_eq!(synced.len(), tx.dma.live_dma_allocs() as usize);
                    // Follow the published COT pointer through FMC and LibOS,
                    // checking exactly what the device can see at launch.
                    let cot: Vec<u8> = tx.writes.lock().unwrap().iter()
                        .filter(|&&(reg, _)| reg == NV_FSP_EMEMD0)
                        .flat_map(|&(_, word)| word.to_le_bytes()).collect();
                    assert_eq!(cot.len(), COT_REQUEST_BYTES);
                    let mut args = [0; 80];
                    let mut regions = [0; PAGE];
                    assert!(mem.sys_read(le64(&cot, 860), &mut args));
                    assert!(mem.sys_read(le64(&args, 48), &mut regions));
                    let (rmargs, size) = find_libos_region(&regions, "RMARGS").unwrap();
                    assert_eq!(size, PAGE as u64);
                    assert!(mem.sys_read(rmargs, &mut args));
                    assert_eq!((le64(&args, 0), le32(&args, 44), args[48]), (shared, 0, 1));
                    assert_eq!(next, 2);
                    for i in 0..2 {
                        let mut startup = [0; PAGE];
                        assert!(mem.sys_read(cmd + (i + 1) * PAGE as u64, &mut startup));
                        assert_eq!(element_checksum(&startup), 0);
                        assert_eq!((le32(&startup, 60), le32(&startup, 72)), (72 + i as u32, 0));
                        assert_eq!(le32(&startup, 76), 0);
                    }
                    (0u32, 0x1001u32, 0)
                }
                _ => {
                    let mut request = [0; PAGE];
                    assert!(mem.sys_read(cmd + u64::from(next) * PAGE as u64, &mut request));
                    assert_eq!(element_checksum(&request), 0);
                    assert_eq!(le32(&request, 36), next - 1);
                    assert_eq!(le32(&request, 72), next - 2);
                    assert_eq!(le32(&request, 76), 0);
                    assert!(request[80..].iter().all(|&b| b == 0));
                    let function = le32(&request, 60);
                    match (next, function, le32(&request, 56)) {
                        (3, 65, 2448) => {
                            let f = 80 + 1216;
                            frame[f..f + 8].copy_from_slice(&(32u64 << 30).to_le_bytes());
                            frame[f + 36..f + 41].copy_from_slice(b"GB202");
                            (1, 65, 2416)
                        }
                        (4, 47, 40) => (2, 47, 8),
                        event => panic!("unexpected R570 request {event:?}"),
                    }
                }
            };
            for (off, word) in [(36, sequence), (40, 1), (48, VRPC_HEADER_VERSION_V3), (52, VRPC_SIGNATURE),
                (56, 32 + len), (60, function), (72, sequence)]
            {
                frame[off..off + 4].copy_from_slice(&word.to_le_bytes());
            }
            let checksum = element_checksum(&frame);
            frame[32..36].copy_from_slice(&checksum.to_le_bytes());
            assert!(mem.sys_write(status + u64::from(sequence + 1) * PAGE as u64, &frame));
            header[16..20].copy_from_slice(&(sequence + 1).to_le_bytes());
            assert!(mem.sys_write(status, &header));
            assert!(mem.sys_write(status + 32, &next.to_le_bytes()));
        });
    }

    pub(super) fn trial_peer() -> Channel {
        let mut tx = Channel::cold();
        tx.on_write = Some(reply);
        tx.response(0);
        for reg in [NV_PGSP_FALCON_MAILBOX0, NV_PGSP_FALCON_MAILBOX1, NV_PGSP_FALCON_HWCFG2, NV_PGSP_FALCON_OS] {
            tx.samples(reg, [0]);
        }
        tx.samples(NV_PGSP_RISCV_CPUCTL, [0, NV_PGSP_RISCV_CPUCTL_HALTED]);
        tx.samples(NV_PFB_PRI_MMU_WPR2_ADDR_HI, [0, 0x1234_5670, 0]);
        tx
    }

    #[test]
    fn trial_unloads_and_restores_pci_when_static_info_disagrees_with_capacity() {
        let (rm, fmc, loader) = release_containers();
        let tx = trial_peer();
        // The peer still reports 32 GiB in its static reply.
        tx.samples(NV_USABLE_FB_SIZE_IN_MB, [32_607]);
        tx.samples(NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE_LEGACY, [0xbadf_5040]);
        tx.samples(NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE_GB, [32_607 << 4]);
        let bundle = GspFirmwareBundle { rm: &rm, fmc: &fmc, bootloader: &loader };
        assert_eq!(run_gb202_m1a_trial(&tx, bundle, NvConfig::bare_metal()),
            Err(NvError::FirmwareBad("R570 static info FB/name anchor missing")));
        assert_eq!(tx.writes.lock().unwrap().iter().filter(|&&(reg, _)| reg == NV_PGSP_QUEUE_HEAD0).count(), 2);
        assert_eq!(*tx.pci_writes.lock().unwrap(), [(PCI_COMMAND, 0x407), (PCI_COMMAND, 3)]);
        assert_eq!(tx.dma.live_dma_allocs(), 0);
    }

    #[test]
    fn trial_preflights_before_pci_and_releases_only_after_cooperative_halt() {
        let (rm, fmc, mut loader) = release_containers();
        let tx = trial_peer();
        let cfg = NvConfig::bare_metal();
        loader[0] = 0;
        let invalid = GspFirmwareBundle { rm: &rm, fmc: &fmc, bootloader: &loader };
        assert!(run_gb202_m1a_trial(&Channel::default(), invalid, cfg).is_err());
        loader[0] = 0xde;
        let valid = GspFirmwareBundle { rm: &rm, fmc: &fmc, bootloader: &loader };
        let info = run_gb202_m1a_trial(&tx, valid, cfg).unwrap();
        assert_eq!((info.gpu_name.as_str(), info.anchor_f), ("GB202", 1216));
        assert_eq!(*tx.pci_writes.lock().unwrap(), [(PCI_COMMAND, 0x407), (PCI_COMMAND, 3)]);
        assert!(tx.writes.lock().unwrap().iter().all(|&(reg, _)| reg != NV_PGSP_RISCV_CPUCTL));
        assert_eq!(tx.dma.live_dma_allocs(), 0);
    }

    fn test_guard(tx: &Channel) -> R570GspGuard<'_, Channel> {
        let probe = Gb202PreCotProbe::observe(tx, None).unwrap();
        let platform = PlatformInfo::gb202_cold_boot(&tx.pci_desc(), Default::default(), 0, false, 0);
        let shared = DmaBuf::new(tx, SHARED_BYTES, 0).unwrap();
        let rpc = GspRpcChannel::new_r570(tx, shared, &platform, &gb202_baseline_registry().unwrap(), &NvConfig::bare_metal()).unwrap();
        let state = R570Boot {
            rpc, copy: None, m2_tables: None, sparse_tables: Vec::new(), display: false, logs: core::array::from_fn(|_| DmaBuf::new(tx, LOG_BYTES, 0).unwrap()),
            pinned: vec![DmaBuf::new(tx, PAGE, 0).unwrap()], request: [0; COT_REQUEST_BYTES], fmc_args_dma: 0,
        };
        let mut guard = R570GspGuard::enable(tx, probe, state, None).unwrap();
        guard.initialized = true;
        guard
    }

    #[test]
    fn abort_clears_master_never_echoes_status_and_retains_unsafe_pages() {
        for (ctl, pending, retained) in [(0, 0, 0), (u32::MAX, 1 << 21, 5), (0xbadf_0010, 1 << 21, 5), (0, 1 << 21, 5)] {
            let tx = Channel::cold();
            let guard = test_guard(&tx);
            tx.samples(NV_PGSP_RISCV_CPUCTL, [ctl]);
            tx.pci_samples(0x68, [1 << 21, pending]);
            drop(guard);
            assert_eq!(tx.dma.live_dma_allocs(), retained);
            assert_eq!(*tx.pci_writes.lock().unwrap(), [(4, 0x407), (4, 0x403)]);
            assert!(tx.writes.lock().unwrap().is_empty());
            assert!(tx.monotonic_ns() >= if retained == 0 { 100_000 } else { 100_000_000 });
        }
    }

    #[test]
    fn unload_requires_both_halt_and_wpr2_clear() {
        for (ctl, hi, expected) in [
            (0, 0, NvError::GspTimeout("R570 HALTED")),
            (0xffff_ffff, 0, NvError::InvalidArg("inaccessible R570 CPUCTL")),
            (NV_PGSP_RISCV_CPUCTL_HALTED, 16, NvError::InvalidArg("WPR2 still active after unload; SBR or cold power cycle required")),
        ] {
            let tx = Channel::cold();
            let mut guard = test_guard(&tx);
            tx.samples(NV_PGSP_RISCV_CPUCTL, [ctl]);
            tx.samples(NV_PFB_PRI_MMU_WPR2_ADDR_HI, [hi]);
            let (cmd, _, status, _) = guard.state.as_ref().unwrap().rpc.queue_geometry();
            tx.dma.with_hw(|_, mem| {
                let mut header = [0; 32];
                assert!(mem.sys_read(cmd, &mut header));
                header[16..20].copy_from_slice(&1u32.to_le_bytes());
                let mut page = [0; PAGE];
                for (offset, word) in [(40, 1u32), (48, 0x03000000), (52, 0x43505256), (56, 32), (60, 47), (72, 1)] {
                    page[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
                }
                let checksum = crate::gsp_rpc::element_checksum(&page);
                page[32..36].copy_from_slice(&checksum.to_le_bytes());
                assert!(mem.sys_write(status + PAGE as u64, &page));
                assert!(mem.sys_write(status, &header));
            });
            assert_eq!(guard.shutdown(), Err(expected));
            assert_eq!(tx.dma.live_dma_allocs(), 5);
            drop(guard);
            assert_eq!(tx.dma.live_dma_allocs(), 0);
            assert_eq!(*tx.writes.lock().unwrap(), [(NV_PGSP_QUEUE_HEAD0, 0)]);
        }
    }

    #[test]
    fn dma_aliases_and_aperture_overlap_are_refused() {
        let tx = Channel::cold();
        let page = DmaBuf::new(&tx, PAGE, 0).unwrap();
        let mut pci = PciDeviceDesc::default();
        assert!(validate_dma(&pci, [&page, &page].into_iter()).is_err());
        pci.bars[3].phys = page.dma();
        pci.bars[3].size = PAGE as u64;
        assert!(validate_dma(&pci, [&page].into_iter()).is_err());
    }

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
    fn r570_profile_needs_companions_and_cannot_enter_mock_boot() {
        let sim = SimNvTransport::default();
        let tx = crate::transport::tap::TapTransport::new(&sim, false);
        for version in [b"570.144\0".as_slice(), b"570.144.00", b"610.57.04", b"555.42.02"] {
            let elf = firmware_elf(&[(".fwimage", b"image"), (".fwsignature_gb20x", b"signature"), (".fwversion", version)]);
            let fw = parse_fw_elf(&elf).unwrap();
            let profile = resolve_abi_profile(&fw, false);
            if version.starts_with(b"570.") {
                assert_eq!(profile, Ok(&ABI_PROFILE_R570_144));
                assert!(profile.unwrap().display_confirmed());
            } else {
                assert!(matches!(profile, Err(NvError::FirmwareAbiMismatch { .. })));
            }
            assert!(crate::NvDevice::probe_and_boot(&tx, Some(&elf)).is_err());
            assert!(parse_gb202_bundle(GspFirmwareBundle { rm: &elf, fmc: &[], bootloader: &[] }).is_err());
            assert!(tx.take_events().is_empty());
        }
    }

    #[test]
    fn probe_rejects_unusable_firmware_before_device_changes() {
        let sim = SimNvTransport::default();
        let tx = crate::transport::tap::TapTransport::new(&sim, false);
        let signed = firmware_elf(&[
            (".fwimage", b"sample"),
            (".fwsignature_gb20x", b"signature"),
            (".fwversion", b"600.01.02"),
        ]);
        let mock = synthetic_firmware(1);
        for bytes in [None, Some(&signed[..]), Some(&mock[..]), Some(&signed[..32])] {
            let err = crate::NvDevice::probe_and_boot_with(&tx, bytes, NvConfig::bare_metal()).err();
            assert!(matches!(err, Some(NvError::FirmwareAbiMismatch { .. } | NvError::FirmwareBad(_))), "{err:?}");
            assert_eq!(tx.take_events(), vec![]);
            assert_eq!(sim.live_dma_allocs(), 0);
        }
    }

    #[test]
    fn combined_firmware_selects_only_the_regular_gb20x_signature() {
        let image = [0xAAu8; 128];
        let sig = [0x35; 32];
        let mut sections: Vec<(&str, &[u8])> = vec![
            (".fwimage", &image),
            (".fwversion", b"600.01.02\0"),
            (".fwsignature_cc_gr10x", b"other"),
            (".fwsignature_gr10x", b"other"),
            (".fwsignature_gb20y", b"other"),
            (".fwsignature_cc_gb20x", b"confidential"),
            (".fwsignature_gb20x_extra", b"other"),
        ];
        let missing = firmware_elf(&sections);
        assert!(parse_fw_elf(&missing).is_err());
        assert!(inspect_fw_elf(&missing).is_err());
        sections.push((".fwsignature_gb20x", &sig));
        for _ in 0..2 {
            let elf = firmware_elf(&sections);
            let fw = parse_fw_elf(&elf).unwrap();
            assert_eq!(fw.signature, sig);
            let info = inspect_fw_elf(&elf).unwrap();
            assert_eq!((info.signature_section, info.signature_bytes), (".fwsignature_gb20x", sig.len()));
            assert!(!info.bare_metal_supported);
            sections.reverse();
        }
        for duplicate in [".fwsignature_gb20x", ".fwimage", ".fwversion"] {
            sections.push((duplicate, b"duplicate"));
            let elf = firmware_elf(&sections);
            assert!(parse_fw_elf(&elf).is_err());
            assert!(inspect_fw_elf(&elf).is_err());
            sections.pop();
        }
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
                signature_section: ".fwsignature_gb20x",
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
