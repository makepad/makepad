//! Register layouts and page-table entry formats of the three DART generations.
#![forbid(unsafe_code)]

/// 16 KiB pages and tables on every Apple Silicon DART.
pub const DART_PAGE_SHIFT: u32 = 14;
pub const DART_PAGE_SIZE: u64 = 1 << DART_PAGE_SHIFT;
/// Index bits per table level: 16 KiB / 8-byte entries = 2048 entries.
pub const LEVEL_BITS: u32 = 11;
pub const PTES_PER_TABLE: usize = 1 << LEVEL_BITS;

/// Common to all generations.
pub const PARAMS1: u32 = 0x00;
/// PARAMS1 bits 27:24: the page shift the DART was built for (14 = 16 KiB).
pub const PARAMS1_PAGE_SHIFT_SHIFT: u32 = 24;
pub const PARAMS2: u32 = 0x04;
/// PARAMS2 bit 0: streams may be put in bypass.
pub const PARAMS2_BYPASS_SUPPORT: u32 = 1 << 0;
/// PARAMS3 (T8110): bits 29:24 the physical-address width, bits 21:16 the IOVA width.
pub const PARAMS3: u32 = 0x08;
pub const PARAMS3_PA_WIDTH_SHIFT: u32 = 24;
pub const PARAMS3_VA_WIDTH_SHIFT: u32 = 16;
pub const PARAMS3_WIDTH_MASK: u32 = 0x3f;

/// T8020 / T6000 register map.
pub mod t8020 {
    pub const STREAM_COMMAND: u32 = 0x20;
    pub const STREAM_COMMAND_BUSY: u32 = 1 << 2;
    pub const STREAM_COMMAND_INVALIDATE: u32 = 1 << 20;
    pub const STREAM_SELECT: u32 = 0x34;
    pub const ERROR: u32 = 0x40;
    pub const ERROR_ADDR_LO: u32 = 0x50;
    pub const ERROR_ADDR_HI: u32 = 0x54;
    pub const CONFIG: u32 = 0x60;
    /// CONFIG bit 15: iBoot locked the configuration; TCR/TTBR writes are ignored.
    pub const CONFIG_LOCK: u32 = 1 << 15;
    pub const SID_ENABLE: u32 = 0xfc;
    pub const TCR_BASE: u32 = 0x100;
    pub const TCR_TRANSLATE_ENABLE: u32 = 1 << 7;
    pub const TCR_BYPASS_DART: u32 = 1 << 8;
    pub const TCR_BYPASS_DAPF: u32 = 1 << 12;
    pub const TTBR_BASE: u32 = 0x200;
    pub const TTBR_VALID: u32 = 1 << 31;
    /// The TTBR holds the table's physical address shifted right by 12.
    pub const TTBR_SHIFT: u32 = 12;
    pub const NUM_SIDS: u16 = 16;

    pub const ERROR_FLAG: u32 = 1 << 31;
    pub const ERROR_STREAM_SHIFT: u32 = 24;
    pub const ERROR_STREAM_MASK: u32 = 0xf;
    pub const ERROR_READ_FAULT: u32 = 1 << 4;
    pub const ERROR_WRITE_FAULT: u32 = 1 << 3;
    pub const ERROR_NO_PTE: u32 = 1 << 2;
    pub const ERROR_NO_PMD: u32 = 1 << 1;
    pub const ERROR_NO_TTBR: u32 = 1 << 0;
}

/// T8110 register map (M2..M5).
pub mod t8110 {
    pub const PARAMS4: u32 = 0x0c;
    pub const PARAMS4_NUM_SIDS_MASK: u32 = 0x1ff;
    /// CONFIG bit 0: iBoot locked the configuration; TCR/TTBR writes are ignored.
    pub const CONFIG: u32 = 0x200;
    pub const CONFIG_LOCK: u32 = 1 << 0;
    pub const TLB_CMD: u32 = 0x80;
    pub const TLB_CMD_BUSY: u32 = 1 << 31;
    pub const TLB_CMD_OP_SHIFT: u32 = 8;
    pub const TLB_CMD_OP_FLUSH: u32 = 0;
    pub const TLB_CMD_OP_INVALIDATE_SID: u32 = 1;
    pub const TLB_CMD_STREAM_MASK: u32 = 0xff;
    pub const ERROR: u32 = 0x100;
    pub const ERROR_ADDR_LO: u32 = 0x170;
    pub const ERROR_ADDR_HI: u32 = 0x174;
    pub const ENABLE_STREAMS: u32 = 0xc00;
    pub const DISABLE_STREAMS: u32 = 0xc20;
    pub const TCR_BASE: u32 = 0x1000;
    pub const TCR_TRANSLATE_ENABLE: u32 = 1 << 0;
    pub const TCR_REMAP_ENABLE: u32 = 1 << 7;
    pub const TCR_REMAP_SID_SHIFT: u32 = 8;
    pub const TCR_REMAP_SID_MASK: u32 = 0xff;
    pub const TCR_BYPASS_DART: u32 = 1 << 1;
    pub const TCR_BYPASS_DAPF: u32 = 1 << 2;
    /// The walk starts one level higher: three in-memory tables for a 37..=47-bit IOVA space.
    pub const TCR_3LEVEL: u32 = 1 << 3;
    pub const TTBR_BASE: u32 = 0x1400;
    pub const TTBR_VALID: u32 = 1 << 0;
    /// The TTBR holds (table PA >> 14) in bits 29:2.
    pub const TTBR_ADDR_SHIFT: u32 = 14;
    pub const TTBR_ADDR_FIELD_SHIFT: u32 = 2;

    pub const ERROR_FLAG: u32 = 1 << 31;
    pub const ERROR_STREAM_SHIFT: u32 = 20;
    pub const ERROR_STREAM_MASK: u32 = 0xff;
    pub const ERROR_READ_FAULT: u32 = 1 << 5;
    pub const ERROR_WRITE_FAULT: u32 = 1 << 4;
    pub const ERROR_NO_PTE: u32 = 1 << 3;
    pub const ERROR_NO_PMD: u32 = 1 << 2;
    pub const ERROR_NO_PGD: u32 = 1 << 1;
    pub const ERROR_NO_TTBR: u32 = 1 << 0;
}

/// The page-table entry encodings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PteFormat {
    /// T8020: the physical address in place (bits 35:14), sub-page window in bits 63:40,
    /// NO_WRITE bit 7, NO_READ bit 8.
    V1,
    /// T6000/T8110: the physical address shifted right by 4 (bits 37:10, 42-bit PA),
    /// NO_WRITE bit 2, NO_READ bit 3.
    V2,
}

pub const PTE_VALID: u64 = 1 << 0;
const V1_PADDR_MASK: u64 = 0x0000_000f_ffff_c000;
const V1_SUBPAGE_START_SHIFT: u32 = 52;
const V1_SUBPAGE_END_SHIFT: u32 = 40;
const V1_SUBPAGE_FULL_END: u64 = 0xfff;
const V1_NO_WRITE: u64 = 1 << 7;
const V1_NO_READ: u64 = 1 << 8;
const V2_PADDR_MASK: u64 = 0x0000_003f_ffff_fc00;
const V2_PADDR_SHIFT: u32 = 4;
const V2_NO_WRITE: u64 = 1 << 2;
const V2_NO_READ: u64 = 1 << 3;
/// V2 leaves carry the same sub-page window as V1: without the end bits only the first four
/// bytes of each 16 KiB page are reachable.
pub const V2_SUBPAGE_FULL_END: u64 = 0xfff << 40;

impl PteFormat {
    /// The largest physical address (exclusive) an entry can name.
    pub const fn pa_limit(self) -> u64 {
        match self {
            PteFormat::V1 => 1 << 36,
            PteFormat::V2 => 1 << 42,
        }
    }

    /// A table descriptor pointing at the 16 KiB table at `pa`.
    pub const fn table(self, pa: u64) -> u64 {
        self.paddr_field(pa) | PTE_VALID
    }

    /// A leaf mapping the 16 KiB page at `pa`.
    pub const fn leaf(self, pa: u64, read: bool, write: bool) -> u64 {
        let mut pte = self.paddr_field(pa) | PTE_VALID;
        match self {
            PteFormat::V1 => {
                // The whole page is accessible: sub-page window 0..=0xfff (4-byte units).
                pte |= V1_SUBPAGE_FULL_END << V1_SUBPAGE_END_SHIFT;
                if !write {
                    pte |= V1_NO_WRITE;
                }
                if !read {
                    pte |= V1_NO_READ;
                }
            }
            PteFormat::V2 => {
                pte |= V2_SUBPAGE_FULL_END;
                if !write {
                    pte |= V2_NO_WRITE;
                }
                if !read {
                    pte |= V2_NO_READ;
                }
            }
        }
        pte
    }

    const fn paddr_field(self, pa: u64) -> u64 {
        match self {
            PteFormat::V1 => pa & V1_PADDR_MASK,
            PteFormat::V2 => (pa >> V2_PADDR_SHIFT) & V2_PADDR_MASK,
        }
    }

    /// The physical address a valid entry names.
    pub const fn paddr(self, pte: u64) -> u64 {
        match self {
            PteFormat::V1 => pte & V1_PADDR_MASK,
            PteFormat::V2 => (pte & V2_PADDR_MASK) << V2_PADDR_SHIFT,
        }
    }

    /// (readable, writable) of a leaf.
    pub const fn prot(self, pte: u64) -> (bool, bool) {
        match self {
            PteFormat::V1 => (pte & V1_NO_READ == 0, pte & V1_NO_WRITE == 0),
            PteFormat::V2 => (pte & V2_NO_READ == 0, pte & V2_NO_WRITE == 0),
        }
    }

    /// A leaf's sub-page window, (start, end) in 4-byte units; both formats place it in bits 63:40.
    pub const fn subpage(self, pte: u64) -> Option<(u16, u16)> {
        Some(((pte >> V1_SUBPAGE_START_SHIFT) as u16 & 0xfff, (pte >> V1_SUBPAGE_END_SHIFT) as u16 & 0xfff))
    }
}

/// The bit shift of the table index at `level` (0 = the root) in a `levels`-deep tree.
pub const fn table_level_shift(levels: u32, level: u32) -> u32 {
    DART_PAGE_SHIFT + LEVEL_BITS * (levels - 1 - level)
}

/// The table index of `iova` at `level` in a `levels`-deep tree.
pub const fn table_index(levels: u32, iova: u64, level: u32) -> usize {
    ((iova >> table_level_shift(levels, level)) as usize) & (PTES_PER_TABLE - 1)
}

/// A DART register generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DartGen {
    /// `apple,t8020-dart`: M1.
    T8020,
    /// `apple,t6000-dart`: M1 Pro / Max / Ultra.
    T6000,
    /// `apple,t8110-dart`: M2, M3, M4, M5.
    T8110,
}

impl DartGen {
    pub const ALL: [DartGen; 3] = [DartGen::T8020, DartGen::T6000, DartGen::T8110];

    pub fn from_compatible(compatible: &str) -> Option<Self> {
        match compatible {
            "apple,t8020-dart" | "apple,t8103-dart" => Some(DartGen::T8020),
            "apple,t6000-dart" => Some(DartGen::T6000),
            "apple,t8110-dart" | "apple,t8112-dart" | "apple,t8122-dart" | "apple,t8132-dart" | "apple,t6020-dart" | "apple,t6030-dart" | "apple,t6040-dart" | "apple,t6050-dart" | "apple,t6051-dart" => Some(DartGen::T8110),
            _ => None,
        }
    }

    pub const fn compatible(self) -> &'static str {
        match self {
            DartGen::T8020 => "apple,t8020-dart",
            DartGen::T6000 => "apple,t6000-dart",
            DartGen::T8110 => "apple,t8110-dart",
        }
    }

    /// Translation-table levels this driver builds for the generation when the block does not
    /// report its IOVA width (T8110 with PARAMS3 == 0); see [`DartGen::table_shape`].
    pub const fn levels(self) -> u32 {
        match self {
            DartGen::T8020 => 2,
            DartGen::T6000 => 3,
            DartGen::T8110 => 4,
        }
    }

    /// IOVA bits: 14 page bits plus 11 per level, capped at 48.
    pub const fn ias_bits(self) -> u32 {
        let bits = DART_PAGE_SHIFT + LEVEL_BITS * self.levels();
        if bits > 48 {
            48
        } else {
            bits
        }
    }

    pub const fn pte_format(self) -> PteFormat {
        match self {
            DartGen::T8020 => PteFormat::V1,
            DartGen::T6000 | DartGen::T8110 => PteFormat::V2,
        }
    }

    /// The bit shift of the table index at `level` (0 = the root) for an IOVA.
    pub const fn level_shift(self, level: u32) -> u32 {
        table_level_shift(self.levels(), level)
    }

    pub const fn index(self, iova: u64, level: u32) -> usize {
        table_index(self.levels(), iova, level)
    }

    /// The tree an instance builds: (levels, IOVA bits, TCR translate value). T8110 reports
    /// its IOVA width in PARAMS3 (`va_bits`): up to 36 bits walk two in-memory tables with
    /// plain TRANSLATE_ENABLE, 37..=47 bits three tables with `TCR_3LEVEL` as well. A width of 0
    /// (a block that does not report it) keeps the generation's default tree. None: unsupported.
    pub const fn table_shape(self, va_bits: u32) -> Option<(u32, u32, u32)> {
        match (self, va_bits) {
            (DartGen::T8110, 1..=36) => Some((2, va_bits, t8110::TCR_TRANSLATE_ENABLE)),
            (DartGen::T8110, 37..=47) => Some((3, va_bits, t8110::TCR_TRANSLATE_ENABLE | t8110::TCR_3LEVEL)),
            (DartGen::T8110, 0) | (DartGen::T8020 | DartGen::T6000, _) => Some((self.levels(), self.ias_bits(), self.tcr_translate())),
            _ => None,
        }
    }

    pub const fn tcr(self, sid: u16) -> u32 {
        match self {
            DartGen::T8020 | DartGen::T6000 => t8020::TCR_BASE + 4 * sid as u32,
            DartGen::T8110 => t8110::TCR_BASE + 4 * sid as u32,
        }
    }

    /// The TTBR of `sid` (T8020/T6000 have four per stream; this driver uses the first).
    pub const fn ttbr(self, sid: u16) -> u32 {
        match self {
            DartGen::T8020 | DartGen::T6000 => t8020::TTBR_BASE + 16 * sid as u32,
            DartGen::T8110 => t8110::TTBR_BASE + 4 * sid as u32,
        }
    }

    pub const fn ttbr_value(self, table_pa: u64) -> u32 {
        match self {
            DartGen::T8020 | DartGen::T6000 => (table_pa >> t8020::TTBR_SHIFT) as u32 | t8020::TTBR_VALID,
            DartGen::T8110 => ((table_pa >> t8110::TTBR_ADDR_SHIFT) as u32) << t8110::TTBR_ADDR_FIELD_SHIFT | t8110::TTBR_VALID,
        }
    }

    pub const fn tcr_translate(self) -> u32 {
        match self {
            DartGen::T8020 | DartGen::T6000 => t8020::TCR_TRANSLATE_ENABLE,
            DartGen::T8110 => t8110::TCR_TRANSLATE_ENABLE,
        }
    }

    pub const fn tcr_bypass(self) -> u32 {
        match self {
            DartGen::T8020 | DartGen::T6000 => t8020::TCR_BYPASS_DART | t8020::TCR_BYPASS_DAPF,
            DartGen::T8110 => t8110::TCR_BYPASS_DART | t8110::TCR_BYPASS_DAPF,
        }
    }

    /// (error status, address low, address high).
    pub const fn error_regs(self) -> (u32, u32, u32) {
        match self {
            DartGen::T8020 | DartGen::T6000 => (t8020::ERROR, t8020::ERROR_ADDR_LO, t8020::ERROR_ADDR_HI),
            DartGen::T8110 => (t8110::ERROR, t8110::ERROR_ADDR_LO, t8110::ERROR_ADDR_HI),
        }
    }

    /// The stream-enable register holding `sid`'s bit, and the bit.
    pub const fn sid_enable(self, sid: u16) -> (u32, u32) {
        match self {
            DartGen::T8020 | DartGen::T6000 => (t8020::SID_ENABLE, 1 << sid),
            DartGen::T8110 => (t8110::ENABLE_STREAMS + 4 * (sid as u32 / 32), 1 << (sid % 32)),
        }
    }
}
