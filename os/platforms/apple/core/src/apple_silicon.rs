//! Firmware-facing Apple Silicon platform information. All addresses returned here are physical.
use makepad_os_core::arm64::{PteFlags, DESC_ADDR_MASK};
use makepad_os_core::dtb::{DtbMemRegion, DtbNode, DtbRegionList, DtbView};
use makepad_os_core::rt::CoreClass;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppleGen {
    M1,
    M2,
    M3,
    M4,
    M5,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppleTier {
    Base,
    Pro,
    Max,
    Ultra,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AicGen {
    V1,
    V2,
    V3,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DartGen {
    T8020,
    T6000,
    T8110,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgxGen {
    G13,
    G14,
    G15,
    G16,
    G17,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SupportTier {
    BareMetalGa,
    BareMetalBringUp,
    VmRecommended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppleSocSpec {
    pub compatible: &'static str,
    pub gen: AppleGen,
    pub tier: AppleTier,
    pub aic: AicGen,
    pub dart: DartGen,
    pub agx: AgxGen,
    pub page_size: usize,
    pub p_core_compat: Option<&'static str>,
    pub e_core_compat: Option<&'static str>,
    /// Compatibility target of the port, independent of a particular boot's detected devices.
    pub support_tier: SupportTier,
}

use AppleGen::*;
use AppleTier::*;
const fn soc(compatible: &'static str, gen: AppleGen, tier: AppleTier) -> AppleSocSpec {
    use SupportTier::*;
    let (aic, dart, agx, p, e, support) = match (gen, tier) {
        (M1, Base) => (AicGen::V1, DartGen::T8020, AgxGen::G13, Some("apple,firestorm"), Some("apple,icestorm"), BareMetalGa),
        (M1, _) => (AicGen::V2, DartGen::T6000, AgxGen::G13, Some("apple,firestorm"), Some("apple,icestorm"), BareMetalGa),
        (M2, _) => (AicGen::V2, DartGen::T8110, AgxGen::G14, Some("apple,avalanche"), Some("apple,blizzard"), BareMetalGa),
        (M3, _) => (AicGen::V3, DartGen::T8110, AgxGen::G15, Some("apple,everest"), Some("apple,sawtooth"), BareMetalBringUp),
        (M4, Base) => (AicGen::V3, DartGen::T8110, AgxGen::G16, Some("apple,donan-p"), Some("apple,donan-e"), VmRecommended),
        (M4, _) => (AicGen::V3, DartGen::T8110, AgxGen::G16, Some("apple,brava-p"), Some("apple,brava-e"), VmRecommended),
        (M5, Base) => (AicGen::V3, DartGen::T8110, AgxGen::G17, Some("apple,hidra-p"), Some("apple,hidra-e"), VmRecommended),
        // The Pro/Max use performance and super cores. Classify DT-advertised fallback
        // compatibles when available; the base M5 E-core binding is specific to Hidra.
        (M5, _) => (AicGen::V3, DartGen::T8110, AgxGen::G17, None, None, VmRecommended),
    };
    AppleSocSpec {
        compatible,
        gen,
        tier,
        aic,
        dart,
        agx,
        page_size: PAGE_SIZE_16K,
        p_core_compat: p,
        e_core_compat: e,
        support_tier: support,
    }
}

pub static APPLE_SOC_TABLE: &[AppleSocSpec] = &[
    soc("apple,t8103", M1, Base),
    soc("apple,t6000", M1, Pro),
    soc("apple,t6001", M1, Max),
    soc("apple,t6002", M1, Ultra),
    soc("apple,t8112", M2, Base),
    soc("apple,t6020", M2, Pro),
    soc("apple,t6021", M2, Max),
    soc("apple,t6022", M2, Ultra),
    soc("apple,t8122", M3, Base),
    soc("apple,t6030", M3, Pro),
    soc("apple,t6031", M3, Max),
    soc("apple,t6034", M3, Max),
    soc("apple,t6032", M3, Ultra),
    soc("apple,t8132", M4, Base),
    soc("apple,t6040", M4, Pro),
    soc("apple,t6041", M4, Max),
    soc("apple,t8142", M5, Base),
    soc("apple,t6050", M5, Pro),
    soc("apple,t6051", M5, Max),
];

pub fn lookup_soc(compatible: &str) -> Option<&'static AppleSocSpec> {
    APPLE_SOC_TABLE.iter().find(|s| s.compatible == compatible)
}

pub fn is_apple_platform(dtb: &DtbView) -> bool {
    dtb.all_compatibles().any(|c| c == "apple,arm-platform" || c.starts_with("apple,t"))
}

pub const PAGE_SIZE_16K: usize = 1 << 14;
pub const ENTRIES_PER_16K_TABLE: usize = PAGE_SIZE_16K / 8;
pub const BLOCK_SIZE_32M: u64 = 1 << 25;
pub const TCR_TG0_16K: u64 = 2 << 14;
pub const TCR_TG1_16K: u64 = 1 << 30;
/// 47-bit input addresses on both halves. Inner-shareable, WBWA table walks.
pub const TCR_16K: u64 = TCR_TG0_16K | TCR_TG1_16K | 0x3511 | (0x3511 << 16);
pub const fn l1_index_16k(va: u64) -> usize {
    ((va >> 36) & 2047) as usize
}
pub const fn l2_index_16k(va: u64) -> usize {
    ((va >> 25) & 2047) as usize
}
pub const fn l3_index_16k(va: u64) -> usize {
    ((va >> 14) & 2047) as usize
}
pub const fn l2_block_desc_16k(pa: u64, flags: PteFlags) -> u64 {
    (pa & DESC_ADDR_MASK & !(BLOCK_SIZE_32M - 1)) | flags.attrs() | 1
}
pub const fn l3_page_desc_16k(pa: u64, flags: PteFlags) -> u64 {
    (pa & DESC_ADDR_MASK & !(PAGE_SIZE_16K as u64 - 1)) | flags.attrs() | 3
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FbFormat {
    X8R8G8B8,
    A8R8G8B8,
    X8B8G8R8,
    A8B8G8R8,
    X2R10G10B10,
    /// 16 bpp.
    R5G6B5,
    /// 64 bpp half floats, R in the low 16 bits, alpha 1.0.
    Rgba16F,
}
/// `v / 255` as an IEEE half float.
fn unorm8_to_f16(v: u8) -> u64 {
    if v == 0 {
        return 0;
    }
    let bits = (f32::from(v) / 255.0).to_bits();
    let exp = ((bits >> 23) & 0xff) as u64 + 15 - 127;
    exp << 10 | u64::from(bits >> 13 & 0x3ff)
}
impl FbFormat {
    pub fn bytes_per_pixel(self) -> u32 {
        match self {
            Self::R5G6B5 => 2,
            Self::Rgba16F => 8,
            _ => 4,
        }
    }
    /// One pixel as stored, low bytes first; [`Self::pack`] for the formats of 4 bytes or less.
    pub fn pack_u64(self, r: u8, g: u8, b: u8) -> u64 {
        match self {
            Self::Rgba16F => unorm8_to_f16(r) | unorm8_to_f16(g) << 16 | unorm8_to_f16(b) << 32 | 0x3c00 << 48,
            _ => u64::from(self.pack(r, g, b)),
        }
    }
    /// Sets full alpha for firmware display layers that blend the unused high bits.
    pub fn pack_opaque_u64(self, r: u8, g: u8, b: u8) -> u64 {
        let pixel = self.pack_u64(r, g, b);
        match self {
            Self::X8R8G8B8 | Self::X8B8G8R8 => pixel | 0xff00_0000,
            Self::X2R10G10B10 => pixel | 0xc000_0000,
            _ => pixel,
        }
    }
    /// The pixel value of a format of 4 bytes or less (`Rgba16F`: its low 32 bits).
    pub fn pack(self, r: u8, g: u8, b: u8) -> u32 {
        let (r, g, b) = (u32::from(r), u32::from(g), u32::from(b));
        match self {
            Self::R5G6B5 => (r >> 3) << 11 | (g >> 2) << 5 | b >> 3,
            Self::Rgba16F => self.pack_u64(r as u8, g as u8, b as u8) as u32,
            Self::X8R8G8B8 => r << 16 | g << 8 | b,
            Self::A8R8G8B8 => 0xff00_0000 | r << 16 | g << 8 | b,
            Self::X8B8G8R8 => b << 16 | g << 8 | r,
            Self::A8B8G8R8 => 0xff00_0000 | b << 16 | g << 8 | r,
            Self::X2R10G10B10 => {
                let expand = |v| v << 2 | v >> 6;
                expand(r) << 20 | expand(g) << 10 | expand(b)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SimpleFramebuffer {
    pub phys_base: u64,
    pub size: u64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: FbFormat,
}

impl SimpleFramebuffer {
    fn parse(node: &DtbNode, region: DtbMemRegion) -> Option<Self> {
        let width = node.prop("width")?.as_u32()?;
        let height = node.prop("height")?.as_u32()?;
        let stride = node.prop("stride")?.as_u32()?;
        let format = match node.prop("format")?.as_str()? {
            "x8r8g8b8" => FbFormat::X8R8G8B8,
            "a8r8g8b8" => FbFormat::A8R8G8B8,
            "x8b8g8r8" => FbFormat::X8B8G8R8,
            "a8b8g8r8" => FbFormat::A8B8G8R8,
            "x2r10g10b10" => FbFormat::X2R10G10B10,
            _ => return None,
        };
        if width == 0
            || height == 0
            || region.base % 4 != 0
            || stride % 4 != 0
            || width.checked_mul(4)? > stride
            || u64::from(stride) * u64::from(height) > region.size
        {
            return None;
        }
        Some(Self { phys_base: region.base, size: region.size, width, height, stride, format })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AicNode {
    pub gen: AicGen,
    pub registers: DtbMemRegion,
    /// For v2/v3 the AP event page is independently located by firmware.
    pub event: Option<DtbMemRegion>,
    /// Topology hint. INFO1 reports the active die count when the hardware is accessible.
    pub die_count: u32,
}

impl AicGen {
    pub(crate) fn from_compatible(c: &str) -> Option<Self> {
        match c {
            "apple,aic" | "aic,1" => Some(Self::V1),
            "apple,aic2" | "aic,2" => Some(Self::V2),
            "aic,3" | "apple,aic3" | "apple,t8122-aic" | "apple,t8132-aic" | "apple,t8142-aic" | "apple,t8122-aic3" | "apple,t8132-aic3"
            | "apple,t8142-aic3" | "apple,t6050-aic3" | "apple,t8140-aic3" | "apple,t8152-aic3" => Some(Self::V3),
            _ => None,
        }
    }
}

pub fn cpu_class(compatible: &str) -> Option<CoreClass> {
    match compatible.strip_prefix("apple,")? {
        "firestorm" | "avalanche" | "everest" => Some(CoreClass::Big),
        "icestorm" | "blizzard" | "sawtooth" => Some(CoreClass::Little),
        // Donan, Brava and Hidra CPU bindings carry the class explicitly.
        cpu if cpu.ends_with("-p") => Some(CoreClass::Big),
        cpu if cpu.ends_with("-e") => Some(CoreClass::Little),
        _ => None,
    }
}

/// Cell counts of address-bearing nodes in this port fit a physical u64.
fn cell_count(n: &DtbNode, key: &str, default: usize) -> Option<usize> {
    let count = n.prop(key).map_or(Some(default), |p| p.as_u32().map(|v| v as usize))?;
    (1..=2).contains(&count).then_some(count)
}

fn number(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0, |v, b| (v << 8) | u64::from(*b))
}

fn physical_reg(n: &DtbNode, buses: &[Option<DtbNode>], index: usize) -> Option<DtbMemRegion> {
    if !(1..=2).contains(&n.addr_cells) || !(1..=2).contains(&n.size_cells) {
        return None;
    }
    let (mut base, size) = n.reg(index)?;
    if size == 0 {
        return None;
    }
    for bus in buses.iter().rev().flatten() {
        let ranges = match bus.prop("ranges") {
            Some(p) => p.value,
            // /chosen describes firmware resources in the root address space.
            None if bus.depth == 1 && bus.name == "chosen" => continue,
            None => return None,
        };
        if ranges.is_empty() {
            continue;
        }
        let child = cell_count(bus, "#address-cells", 2)? * 4;
        let size_bytes = cell_count(bus, "#size-cells", 1)? * 4;
        if !(1..=2).contains(&bus.addr_cells) {
            return None;
        }
        let parent = bus.addr_cells as usize * 4;
        let mut entries = ranges.chunks_exact(child + parent + size_bytes);
        if !entries.remainder().is_empty() {
            return None;
        }
        base = entries.find_map(|entry| {
            let delta = base.checked_sub(number(&entry[..child]))?;
            let limit = number(&entry[child + parent..]);
            if delta.checked_add(size)? > limit {
                return None;
            }
            number(&entry[child..child + parent]).checked_add(delta)
        })?;
    }
    base.checked_add(size)?;
    Some(DtbMemRegion { base, size })
}

#[derive(Clone, Copy)]
enum CpuKind { Performance, Middle, Efficiency, Unknown }

impl CpuKind {
    fn from_node(n: &DtbNode, t6050: bool) -> Self {
        match n.prop("apple,cluster-type").and_then(|p| p.as_str()) {
            Some("P") => return Self::Performance,
            Some("M") => return Self::Middle,
            Some("E") => return Self::Efficiency,
            _ => {}
        }
        let Some(compat) = n.prop("compatible") else { return Self::Unknown };
        for s in compat.strings() {
            if s.strip_prefix("apple,").is_some_and(|cpu| cpu.ends_with("-m")) || (t6050 && s == "apple,sawtooth") {
                return Self::Middle;
            }
            match cpu_class(s) {
                Some(CoreClass::Big) => return Self::Performance,
                Some(CoreClass::Little) => return Self::Efficiency,
                _ => {}
            }
        }
        Self::Unknown
    }
}

pub struct ApplePlatformInfo<'a> {
    pub soc: Option<&'static AppleSocSpec>,
    pub simplefb: Option<SimpleFramebuffer>,
    pub uart: Option<DtbMemRegion>,
    pub aic: Option<AicNode>,
    pub p_cores: usize,
    pub e_cores: usize,
    pub m_cores: usize,
    pub other_cores: usize,
    pub memory: DtbRegionList,
    pub reserved_memory: DtbRegionList,
    dtb: DtbView<'a>,
}

impl<'a> ApplePlatformInfo<'a> {
    pub fn from_dtb(dtb: &DtbView<'a>) -> Option<Self> {
        if !is_apple_platform(dtb) {
            return None;
        }
        // The shared RAM/carve-out collector decodes at most a u64 per address or size.
        if dtb
            .find_node(|n| {
                let memory = n.prop("device_type").and_then(|p| p.as_str()) == Some("memory");
                let reserved = n.depth == 2 && n.parent_name() == "reserved-memory";
                (memory || reserved) && (!(1..=2).contains(&n.addr_cells) || !(1..=2).contains(&n.size_cells))
            })
            .is_some()
        {
            return None;
        }
        let soc = dtb.all_compatibles().find_map(lookup_soc);
        let mut info = Self {
            soc,
            simplefb: None,
            uart: None,
            aic: None,
            p_cores: 0,
            e_cores: 0,
            m_cores: 0,
            other_cores: 0,
            memory: dtb.memory_regions(),
            reserved_memory: dtb.reserved_regions(),
            dtb: *dtb,
        };
        // DtbView rejects trees deeper than 16 levels. Keep the active ancestor path only.
        let mut ancestors = [None; 16];
        let mut disabled_depth = None;
        dtb.find_node(|n| {
            ancestors[n.depth] = Some(*n);
            if disabled_depth.is_some_and(|d| d < n.depth) {
                return false;
            }
            disabled_depth = (!n.is_enabled()).then_some(n.depth);
            if disabled_depth.is_some() || n.depth == 0 {
                return false;
            }
            let reg = |i| physical_reg(n, &ancestors[1..n.depth], i);
            if info.simplefb.is_none() && n.is_compatible("simple-framebuffer") {
                info.simplefb = reg(0).and_then(|r| SimpleFramebuffer::parse(n, r));
            } else if info.uart.is_none() && n.is_compatible("apple,s5l-uart") {
                info.uart = reg(0);
            } else if info.aic.is_none() {
                if let Some(gen) = n.prop("compatible").and_then(|p| p.strings().find_map(AicGen::from_compatible)) {
                    let named = |name, fallback| match n.prop("reg-names") {
                        Some(names) => reg(names.strings().position(|s| s == name)?),
                        None => reg(fallback),
                    };
                    let dies = n
                        .prop("apple,die-count")
                        .and_then(|p| p.as_u32())
                        .unwrap_or(if soc.is_some_and(|s| s.tier == Ultra) { 2 } else { 1 });
                    let dies = if gen == AicGen::V1 { 1 } else { dies };
                    info.aic =
                        named("core", 0).map(|registers| AicNode { gen, registers, event: named("event", 1), die_count: dies });
                }
            }
            false
        });
        if soc.is_some_and(|s| s.compatible == "apple,t6050") && info.aic.is_some_and(|a| a.die_count == 2) {
            static T6050_ULTRA: AppleSocSpec = self::soc("apple,t6050", M5, Ultra);
            info.soc = Some(&T6050_ULTRA);
        }
        let (mut p, mut e, mut m, mut unknown) = (0, 0, 0, 0);
        info.visit_cpu_nodes(|_, kind| match kind {
            CpuKind::Performance => p += 1,
            CpuKind::Middle => m += 1,
            CpuKind::Efficiency => e += 1,
            CpuKind::Unknown => unknown += 1,
        });
        (info.p_cores, info.e_cores, info.m_cores, info.other_cores) = (p, e, m, unknown);
        Some(info)
    }

    /// Enumerate firmware CPU slots without imposing a topology size on multi-die machines.
    pub fn visit_cpus(&self, mut visit: impl FnMut(u64, CoreClass)) {
        self.visit_cpu_nodes(|id, kind| visit(id, match kind {
            CpuKind::Performance => CoreClass::Big,
            CpuKind::Efficiency => CoreClass::Little,
            CpuKind::Middle | CpuKind::Unknown => CoreClass::Any, // Scheduler ABI has no middle-core affinity.
        }));
    }

    fn visit_cpu_nodes(&self, mut visit: impl FnMut(u64, CpuKind)) {
        if !self.dtb.top_level("cpus").is_some_and(|node| node.is_enabled()) {
            return;
        }
        self.dtb.find_node(|n| {
            if n.depth == 2
                && n.parent_name() == "cpus"
                && n.name == "cpu"
                && n.is_enabled()
                && (1..=2).contains(&n.addr_cells)
                && n.size_cells == 0
            {
                if let Some((mpidr, _)) = n.reg(0) {
                    let t6050 = self.soc.is_some_and(|s| s.compatible == "apple,t6050");
                    visit(mpidr, CpuKind::from_node(n, t6050));
                }
            }
            false
        });
    }
}

/// Logical interrupt IDs keep the hardware die and line fields, independent of capacity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AicLayout {
    pub lines: u32,
    pub die_count: u32,
    pub die_stride: u64,
    pub mask_set: u64,
    pub mask_clear: u64,
}

impl AicLayout {
    pub fn from_info(gen: AicGen, info1: u32, info3: u32) -> Option<Self> {
        let lines = info1 & 0xffff;
        if lines == 0 {
            return None;
        }
        if gen == AicGen::V1 {
            return (lines <= 1024).then_some(Self { lines, die_count: 1, die_stride: 0, mask_set: 0x4100, mask_clear: 0x4180 });
        }
        let capacity = u64::from(info3 & 0xffff);
        if capacity < u64::from(lines) || capacity % 32 != 0 {
            return None;
        }
        let die_count = ((info1 >> 24) & 15) + 1;
        let bank = capacity / 8;
        let config = if gen == AicGen::V3 { 0x10000 } else { 0x2000 };
        let mask_set = config + capacity * 4 + 2 * bank;
        Some(Self { lines, die_count, die_stride: capacity * 4 + 5 * bank, mask_set, mask_clear: mask_set + bank })
    }

    pub fn mask_word(self, irq: u32, masked: bool) -> Option<(u64, u32)> {
        let die = irq >> 16;
        let line = irq & 0xffff;
        if die >= self.die_count || line >= self.lines {
            return None;
        }
        let bank = if masked { self.mask_set } else { self.mask_clear };
        Some((bank + self.die_stride * u64::from(die) + u64::from(line / 32) * 4, 1 << (line % 32)))
    }

    pub fn decode_event(self, event: u32) -> Option<u32> {
        if (event >> 16) & 0xff != 1 {
            return None;
        } // type 1 is an external IRQ
        let irq = (event >> 24) << 16 | (event & 0xffff);
        self.mask_word(irq, true).map(|_| irq)
    }
}

/// Fast IPI request register and immediate target, derived from MPIDR Aff2.Aff1.Aff0.
pub fn fast_ipi_target(current: u64, dest: u64) -> (bool, u64) {
    let local = (current ^ dest) & 0xff_ff00 == 0;
    let cluster = if local { 0 } else { (dest & 0xff_ff00) << 8 };
    (local, cluster | (dest & 0xff))
}

pub const fn timer_fiq_pending(ctl: u64) -> bool {
    ctl & 7 == 5
}

/// How a secondary CPU is started, from its `/cpus/cpu@N` node in the boot FDT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeMethod {
    /// A spin table: the entry point goes to `release_pa`, then `sev`.
    SpinTable { release_pa: u64 },
    /// Native: RVBAR (offset 0 of the CPU's implementation registers), then bit `bit` of the
    /// PMGR `CPU_START` register at `pmgr_start_pa`.
    ApplePmgr { impl_reg_pa: u64, pmgr_start_pa: u64, bit: u8 },
    None,
}

impl WakeMethod {
    /// A spin table (`cpu-release-addr`, with `enable-method` absent or `spin-table`) wins over
    /// the native registers (`apple,cpu-impl-reg` and `apple,pmgr-cpu-start = <hi lo bit>`);
    /// anything incomplete or misaligned is `None`, and the CPU stays where firmware left it.
    pub fn from_cpu_node(n: &DtbNode) -> Self {
        let spin = n.prop("enable-method").and_then(|p| p.as_str()).is_none_or(|m| m == "spin-table");
        if let Some(release_pa) = n.prop("cpu-release-addr").and_then(|p| p.as_u64()).filter(|&pa| spin && pa != 0 && pa % 8 == 0) {
            return Self::SpinTable { release_pa };
        }
        let be = |v: &[u8], i: usize| v.get(4 * i..4 * i + 4).map(|w| u32::from_be_bytes([w[0], w[1], w[2], w[3]]));
        let pair = |v: &[u8]| Some(u64::from(be(v, 0)?) << 32 | u64::from(be(v, 1)?));
        let impl_reg = n.prop("apple,cpu-impl-reg").and_then(|p| pair(p.value)).filter(|&pa| pa != 0 && pa % 8 == 0);
        let start = n.prop("apple,pmgr-cpu-start").filter(|p| p.value.len() == 12).and_then(|p| Some((pair(p.value)?, be(p.value, 2)?)));
        match (impl_reg, start) {
            (Some(impl_reg_pa), Some((pmgr_start_pa, bit))) if pmgr_start_pa % 4 == 0 && bit < 32 => Self::ApplePmgr { impl_reg_pa, pmgr_start_pa, bit: bit as u8 },
            _ => Self::None,
        }
    }
}

impl ApplePlatformInfo<'_> {
    /// Every enabled CPU but `boot_mpidr`, in FDT order (the kernel's slot order after slot 0),
    /// with how to wake it.
    pub fn visit_secondary_cpus(&self, boot_mpidr: u64, mut visit: impl FnMut(u64, WakeMethod)) {
        self.dtb.find_node(|n| {
            if n.depth == 2 && n.parent_name() == "cpus" && n.name == "cpu" && n.is_enabled() {
                if let Some((mpidr, _)) = n.reg(0).filter(|&(m, _)| m & 0xff_00ff_ffff != boot_mpidr) {
                    visit(mpidr & 0xff_00ff_ffff, WakeMethod::from_cpu_node(n));
                }
            }
            false
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{vec, vec::Vec};

    #[derive(Default)]
    struct Tree {
        structure: Vec<u8>,
        strings: Vec<u8>,
    }
    impl Tree {
        fn word(&mut self, w: u32) {
            self.structure.extend(w.to_be_bytes())
        }
        fn bytes(&mut self, b: &[u8]) {
            self.structure.extend(b);
            self.structure.resize(self.structure.len().next_multiple_of(4), 0);
        }
        fn node(&mut self, name: &str, body: impl FnOnce(&mut Tree)) {
            self.word(1);
            self.bytes(&[name.as_bytes(), &[0]].concat());
            body(self);
            self.word(2);
        }
        fn prop(&mut self, name: &str, b: &[u8]) {
            self.word(3);
            self.word(b.len() as u32);
            self.word(self.strings.len() as u32);
            self.strings.extend(name.bytes());
            self.strings.push(0);
            self.bytes(b);
        }
        fn cells(&mut self, name: &str, c: &[u32]) {
            self.prop(name, &c.iter().flat_map(|x| x.to_be_bytes()).collect::<Vec<_>>())
        }
        fn string(&mut self, name: &str, value: &str) {
            self.prop(name, &[value.as_bytes(), &[0]].concat());
        }
        fn finish(mut self) -> Vec<u8> {
            self.word(9);
            let s = self.structure.len() as u32;
            let n = self.strings.len() as u32;
            let hdr = [0xd00dfeed, 56 + s + n, 56, 56 + s, 40, 17, 16, 0, n, s];
            let mut out: Vec<_> = hdr.into_iter().flat_map(u32::to_be_bytes).collect();
            out.extend([0; 16]);
            out.extend(self.structure);
            out.extend(self.strings);
            out
        }
    }

    fn tree(soc: &str, p: &str, e: &str, aic: &str, format: &str, stride: u32) -> Vec<u8> {
        let mut t = Tree::default();
        t.node("", |t| {
            t.string("compatible", &std::format!("apple,j-test\0{soc}"));
            t.cells("#address-cells", &[2]);
            t.cells("#size-cells", &[2]);
            t.node("cpus", |t| {
                t.cells("#address-cells", &[1]);
                t.cells("#size-cells", &[0]);
                for (id, name, live) in [(0, e, true), (0x100, p, true), (0x101, p, false)] {
                    t.node(&std::format!("cpu@{id:x}"), |t| {
                        t.string("compatible", name);
                        t.cells("reg", &[id]);
                        if !live {
                            t.string("status", "disabled")
                        }
                    });
                }
            });
            t.node("memory@800000000", |t| {
                t.string("device_type", "memory");
                t.cells("reg", &[8, 0, 1, 0]);
            });
            t.node("reserved-memory", |t| {
                t.cells("#address-cells", &[2]);
                t.cells("#size-cells", &[2]);
                t.prop("ranges", &[]);
                t.node("firmware@800004000", |t| t.cells("reg", &[8, 0x4000, 0, 0x8000, 8, 0x10000, 0, 0x4000]));
            });
            t.node("chosen", |t| {
                t.cells("#address-cells", &[2]);
                t.cells("#size-cells", &[2]);
                t.node("framebuffer@900000000", |t| {
                    t.string("compatible", "simple-framebuffer");
                    t.cells("reg", &[9, 0, 0, 0x4000]);
                    t.string("format", format);
                    t.cells("width", &[12]);
                    t.cells("height", &[16]);
                    t.cells("stride", &[stride]);
                });
            });
            t.node("soc", |t| {
                t.cells("#address-cells", &[1]);
                t.cells("#size-cells", &[1]);
                t.cells("ranges", &[0, 2, 0, 0x200000]);
                t.node("serial@100", |t| {
                    t.string("compatible", "apple,s5l-uart");
                    t.string("status", "disabled");
                    t.cells("reg", &[0x100, 0x40]);
                });
                t.node("serial@200", |t| {
                    t.string("compatible", "apple,s5l-uart");
                    t.cells("reg", &[0x200, 0x40]);
                });
                t.node("interrupt-controller", |t| {
                    t.string("compatible", aic);
                    t.cells("apple,die-count", &[2]);
                    t.string("reg-names", "event\0core");
                    t.cells("reg", &[0x100000, 0x4000, 0x4000, 0x80000]);
                });
            });
        });
        t.finish()
    }

    #[test]
    fn registry_contains_each_listed_chip_and_tier() {
        let expected = [
            (M1, &["t8103", "t6000", "t6001", "t6002"][..]),
            (M2, &["t8112", "t6020", "t6021", "t6022"][..]),
            (M3, &["t8122", "t6030", "t6031", "t6034", "t6032"][..]),
            (M4, &["t8132", "t6040", "t6041"][..]),
            (M5, &["t8142", "t6050", "t6051"][..]),
        ];
        assert_eq!(APPLE_SOC_TABLE.len(), 19);
        for (gen, chips) in expected {
            for (i, chip) in chips.iter().enumerate() {
                let s = lookup_soc(&std::format!("apple,{chip}")).unwrap();
                let tier = match i {
                    0 => Base,
                    1 => Pro,
                    2 => Max,
                    3 if gen == M3 => Max,
                    _ => Ultra,
                };
                assert_eq!((s.gen, s.tier, s.page_size), (gen, tier, 16384));
                if gen == M5 && tier != Base {
                    assert_eq!((s.p_core_compat, s.e_core_compat), (None, None));
                } else {
                    assert_eq!(s.p_core_compat.and_then(cpu_class), Some(CoreClass::Big));
                    assert_eq!(s.e_core_compat.and_then(cpu_class), Some(CoreClass::Little));
                }
            }
        }
        assert!(lookup_soc("apple,t9999").is_none());
        for compatible in ["apple,t6050-aic3", "apple,t8140-aic3", "apple,t8152-aic3"] {
            assert_eq!(AicGen::from_compatible(compatible), Some(AicGen::V3));
        }
    }

    #[test]
    fn firmware_resources_and_topology_across_all_generations() {
        for (chip, p, e, aic, gen, fmt, parsed_fmt) in [
            ("t8103", "firestorm", "icestorm", "apple,aic", AicGen::V1, "x8r8g8b8", FbFormat::X8R8G8B8),
            ("t6022", "avalanche", "blizzard", "apple,aic2", AicGen::V2, "a8r8g8b8", FbFormat::A8R8G8B8),
            ("t8122", "everest", "sawtooth", "apple,t8122-aic", AicGen::V3, "x2r10g10b10", FbFormat::X2R10G10B10),
            ("t8132", "donan-p", "donan-e", "apple,t8132-aic", AicGen::V3, "x2r10g10b10", FbFormat::X2R10G10B10),
            ("t6041", "brava-p", "brava-e", "apple,t8132-aic3", AicGen::V3, "x2r10g10b10", FbFormat::X2R10G10B10),
            ("t8142", "hidra-p", "hidra-e", "apple,t8142-aic", AicGen::V3, "x2r10g10b10", FbFormat::X2R10G10B10),
            ("t8142", "hidra-p", "hidra-e", "apple,aic3", AicGen::V3, "x2r10g10b10", FbFormat::X2R10G10B10),
        ] {
            let compat = std::format!("apple,{chip}");
            let bytes = tree(&compat, &std::format!("apple,{p}"), &std::format!("apple,{e}"), aic, fmt, 64);
            let d = DtbView::parse(&bytes).unwrap();
            let info = ApplePlatformInfo::from_dtb(&d).unwrap();
            assert_eq!(info.soc.unwrap().compatible, compat);
            let a = info.aic.unwrap();
            assert_eq!(
                (a.gen, a.die_count, a.registers.base, a.event.unwrap().base),
                (gen, if gen == AicGen::V1 { 1 } else { 2 }, 0x2_0000_4000, 0x2_0010_0000)
            );
            assert_eq!(info.uart.unwrap(), DtbMemRegion { base: 0x2_0000_0200, size: 0x40 });
            assert_eq!(
                info.simplefb.unwrap(),
                SimpleFramebuffer { phys_base: 0x9_0000_0000, size: 0x4000, width: 12, height: 16, stride: 64, format: parsed_fmt }
            );
            assert_eq!((info.p_cores, info.e_cores, info.other_cores), (1, 1, 0));
            let mut topology = vec![];
            info.visit_cpus(|id, c| topology.push((id, c)));
            assert_eq!(topology, [(0, CoreClass::Little), (0x100, CoreClass::Big)]);
            assert_eq!(info.memory.total_bytes(), 1u64 << 32);
            assert_eq!(
                info.reserved_memory.as_slice(),
                [DtbMemRegion { base: 0x8_0000_4000, size: 0x8000 }, DtbMemRegion { base: 0x8_0001_0000, size: 0x4000 }]
            );
        }
    }

    #[test]
    fn generic_apple_and_invalid_framebuffer_modes() {
        for (compatible, format, stride) in
            [("apple,arm-platform", "r5g6b5", 64), ("apple,t9999", "x2r10g10b10", 47), ("apple,t9999", "x2r10g10b10", 2048)]
        {
            let bytes = tree(compatible, "unknown", "unknown", "apple,aic3", format, stride);
            let info = ApplePlatformInfo::from_dtb(&DtbView::parse(&bytes).unwrap()).unwrap();
            assert!(info.soc.is_none() && info.simplefb.is_none());
            assert_eq!(info.other_cores, 2);
        }
        let foreign = tree("rockchip,rk3399", "unknown", "unknown", "apple,aic", "x8r8g8b8", 48);
        assert!(ApplePlatformInfo::from_dtb(&DtbView::parse(&foreign).unwrap()).is_none());
    }

    #[test]
    fn sixteen_kib_walk_and_color_words() {
        assert_eq!(PAGE_SIZE_16K, 16384);
        assert_eq!(ENTRIES_PER_16K_TABLE, 2048);
        assert_eq!(TCR_16K & 63, 17);
        assert_eq!((TCR_16K >> 16) & 63, 17);
        assert_eq!((TCR_16K >> 14) & 3, 2);
        assert_eq!((TCR_16K >> 30) & 3, 1);
        let mut l1 = [0u64; 2048];
        let mut l2 = l1;
        let mut l3 = l1;
        let va = (0x5abu64 << 36) | (0x12 << 25) | (0x7ff << 14) | 0x1234;
        l1[0x5ab] = 0x4003;
        l2[0x12] = 0x8003;
        l3[0x7ff] = l3_page_desc_16k(0x9_8765_4321, PteFlags::KernelRw);
        assert_eq!(l1[l1_index_16k(va)], 0x4003);
        assert_eq!(l2[l2_index_16k(va)], 0x8003);
        let page = l3[l3_index_16k(va)];
        assert_eq!(page & 3, 3);
        assert_eq!((page & 0x0000_ffff_ffff_c000) | (va & 0x3fff), 0x9_8765_5234);
        l2[0x12] = l2_block_desc_16k(0x8_57ff_ffff, PteFlags::DeviceMmio);
        let block = l2[l2_index_16k(va)];
        assert_eq!(block & 3, 1);
        assert_eq!((block & 0x0000_ffff_fe00_0000) | (va & 0x1ff_ffff), 0x8_57ff_d234);
        assert_eq!(l3_index_16k(va + 0x4000), 0);
        assert_eq!(l1_index_16k(u64::MAX), 2047);
        assert_eq!(FbFormat::X8R8G8B8.pack(0x12, 0x34, 0x56), 0x0012_3456);
        assert_eq!(FbFormat::A8R8G8B8.pack(0x12, 0x34, 0x56), 0xff12_3456);
        assert_eq!(FbFormat::X2R10G10B10.pack(255, 128, 64), 0x3ff0_0000 | (514 << 10) | 257);
        assert_eq!(FbFormat::X2R10G10B10.pack(255, 255, 255), 0x3fff_ffff);
        assert_eq!((FbFormat::R5G6B5.pack(255, 128, 8), FbFormat::R5G6B5.bytes_per_pixel()), (0xfc01, 2));
        assert_eq!(FbFormat::Rgba16F.pack_u64(255, 0, 255), 0x3c00_3c00_0000_3c00, "1.0 = 0x3c00, alpha 1.0");
        assert_eq!((FbFormat::Rgba16F.pack_u64(51, 0, 0), FbFormat::Rgba16F.bytes_per_pixel()), (0x3c00 << 48 | 0x3266, 8), "0.2 rounds down to 0x3266");
    }

    #[test]
    fn pack_opaque_u64_sets_full_alpha_on_x8_and_x2r10g10b10() {
        use FbFormat::*;
        assert_eq!(X8R8G8B8.pack_opaque_u64(0, 0, 0), 0xff00_0000);
        assert_eq!(X8R8G8B8.pack_opaque_u64(0x12, 0x34, 0x56), 0xff12_3456);
        assert_eq!(X8B8G8R8.pack_opaque_u64(0x12, 0x34, 0x56), 0xff56_3412);
        assert_eq!(X2R10G10B10.pack_opaque_u64(0, 0, 0), 0xc000_0000);
        assert_eq!(X2R10G10B10.pack_opaque_u64(255, 0, 0), 0xfff0_0000);
        assert_eq!(R5G6B5.pack_opaque_u64(255, 128, 8), 0xfc01);
        assert_eq!(Rgba16F.pack_opaque_u64(0, 0, 0), 0x3c00 << 48);
    }

    #[test]
    fn aic_event_masks_die_stride_and_fiq_encoding() {
        let v1 = AicLayout::from_info(AicGen::V1, 896, 0).unwrap();
        assert_eq!(v1.mask_word(33, true), Some((0x4104, 2)));
        assert_eq!(v1.mask_word(33, false), Some((0x4184, 2)));
        assert_eq!(v1.decode_event(0x10021), Some(33));
        assert_eq!(v1.decode_event(0x20001), None);
        for (gen, start) in [(AicGen::V2, 0x2000), (AicGen::V3, 0x10000)] {
            // 900 active lines, space for 1024, two active dies. Die 1 line 33 is independent of die 0.
            let layout = AicLayout::from_info(gen, (1 << 24) | 900, 1024).unwrap();
            assert_eq!(layout.die_stride, 0x1280);
            assert_eq!(layout.mask_word(0x10021, true), Some((start + 0x1280 + 0x1104, 2)));
            assert_eq!(layout.mask_word(0x10021, false), Some((start + 0x1280 + 0x1184, 2)));
            assert_eq!(layout.decode_event(0x0101_0021), Some(0x10021));
            assert_eq!(layout.decode_event(0x0201_0021), None);
            assert_eq!(layout.decode_event(0x0101_0384), None);
            assert!(AicLayout::from_info(gen, 1024, 512).is_none());
        }
        assert_eq!(fast_ipi_target(0x302, 0x301), (true, 1));
        assert_eq!(fast_ipi_target(0x302, 0x1104), (false, 0x0011_0004));
        for ctl in 0..8 {
            assert_eq!(timer_fiq_pending(ctl), ctl == 5);
        }
    }
    #[test]
    fn ultra_fast_ipi_aff2_global_test() {
        assert_eq!(fast_ipi_target(0x0_0401, 0x1_0402), (false, 0x0104_0002));
        assert_eq!(fast_ipi_target(0x1_0402, 0x0_0401), (false, 0x0004_0001));
        assert_eq!(fast_ipi_target(0x1_0402, 0x1_0301), (false, 0x0103_0001));
        assert_eq!(fast_ipi_target(0x1_0402, 0x1_0401), (true, 1));
    }

    #[test]
    fn smp_wake_method_selection_and_fast_ipi_multi_die() {
        // CPU 0x1: spin table; 0x2: native registers; 0x3: native but no CPU_START; 0x4: a spin
        // table under another enable method falls through to native; 0x5 disabled.
        let mut t = Tree::default();
        t.node("", |t| {
            t.string("compatible", "apple,j773g\0apple,t8132");
            t.cells("#address-cells", &[2]);
            t.cells("#size-cells", &[2]);
            t.node("cpus", |t| {
                t.cells("#address-cells", &[1]);
                t.cells("#size-cells", &[0]);
                for id in 0..6u32 {
                    t.node(&std::format!("cpu@{id:x}"), |t| {
                        t.string("device_type", "cpu");
                        t.cells("reg", &[id]);
                        if matches!(id, 1 | 4) {
                            t.cells("cpu-release-addr", &[0x8, 0x0000_1000 + 8 * id]);
                        }
                        if id == 4 {
                            t.string("enable-method", "psci");
                        }
                        if matches!(id, 1..=4) {
                            t.cells("apple,cpu-impl-reg", &[0x2, 0x1000_0000 + 0x10_0000 * id, 0, 0x4_0000]);
                        }
                        if matches!(id, 2 | 4) {
                            t.cells("apple,pmgr-cpu-start", &[0x2, 0x2_8000, id]);
                        }
                        if id == 5 {
                            t.string("status", "disabled");
                        }
                    });
                }
            });
        });
        let bytes = t.finish();
        let dtb = DtbView::parse(&bytes).unwrap();
        let info = ApplePlatformInfo::from_dtb(&dtb).unwrap();
        let mut seen = Vec::new();
        info.visit_secondary_cpus(0, |m, w| seen.push((m, w)));
        assert_eq!(
            seen,
            [
                (1, WakeMethod::SpinTable { release_pa: 0x8_0000_1008 }),
                (2, WakeMethod::ApplePmgr { impl_reg_pa: 0x2_1020_0000, pmgr_start_pa: 0x2_0002_8000, bit: 2 }),
                (3, WakeMethod::None),
                (4, WakeMethod::ApplePmgr { impl_reg_pa: 0x2_1040_0000, pmgr_start_pa: 0x2_0002_8000, bit: 4 }),
            ],
            "the boot CPU and disabled CPUs are skipped; spin table first, then native, else None"
        );

        // M4: P cores in cluster 0 (Aff1 0), E cores in cluster 1. Same cluster: the local
        // register with the core number; another: the global one with the cluster in 23:16.
        assert_eq!(fast_ipi_target(0x000, 0x003), (true, 3));
        assert_eq!(fast_ipi_target(0x000, 0x105), (false, 0x01_0005));
        assert_eq!(fast_ipi_target(0x102, 0x000), (false, 0));
        // Two-die t6051: the die in Aff2; a core in cluster 4 of the second die.
        assert_eq!(fast_ipi_target(0x0_0001, 0x1_0402), (false, 0x0104_0002));
        assert_eq!(fast_ipi_target(0x1_0400, 0x1_0403), (true, 3));
    }
}
