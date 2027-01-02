//! `MKPSLB01`: a prelinked slab, page-aligned code and data an app maps instead of linking.
//!
//! A slab is derived from the pool and disposable: losing one costs a rebuild. The Base slab holds
//! the immutable crates every app shares, an App slab one app's own code. Like every pool file it
//! is trusted by where it came from; the checks here refuse damage and mistakes, not an attacker.
//!
//! The file is its own memory image: one mapping of it at `preferred_va` is a loaded slab. In order,
//! each on a page boundary: the header page (RO), [`SlabSegment::Code`] (RX), `Rodata` (RO),
//! `IatGot` (RW), `RwData` (the template of the slab's statics, copied into each domain's block)
//! and `Metadata` (RO). A fixup lists the 8-byte words that hold an address: those naming a slab
//! already hold it for that slab's preferred address, and are written only when it is elsewhere.
//!
//! No page of a Base slab depends on a domain. Statics are offsets from the running thread's
//! domain base. A thread-local's offset is a constant in code, so the slab owns fixed windows of
//! every thread's storage ([`SlabTls`]): a loader reserves them before anything else places a
//! thread-local, and refuses the slab when it cannot, or when its thread-block key differs.

use crate::codec::{align_up, checked_mul, checked_range, crc32_ieee, to_usize, SliceWriter, WireError, WireReader, WireWriter};
use crate::frame::Sha256;
use crate::index::sha256;
use crate::types::Digest32;
use crate::NeverCancel;
use core::fmt;

pub const SLAB_MAGIC: [u8; 8] = *b"MKPSLB01";
/// Bumped with any change of the format or of what the linker emits into it.
pub const SLAB_FORMAT_EPOCH: u32 = 1;
/// [`SlabView::entry_off`] of a slab without an entry point.
pub const NO_ENTRY: u32 = u32::MAX;
/// The header's bytes; zeros fill the rest of its page.
pub const SLAB_HEAD_LEN: usize = 404;

const SEGMENTS: usize = 5;
const TABLES: usize = 9;

fn invalid(field: &'static str) -> WireError {
    WireError::Invalid { field }
}

fn require(ok: bool, field: &'static str) -> Result<(), WireError> {
    if ok { Ok(()) } else { Err(invalid(field)) }
}

fn narrow(v: u64, field: &'static str) -> Result<u32, WireError> {
    u32::try_from(v).map_err(|_| WireError::Overflow { field })
}

macro_rules! tags {
    ($(#[$doc:meta])* $name:ident: $repr:ident, $field:literal { $($(#[$item_doc:meta])* $item:ident = $tag:literal),+ $(,)? }) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[repr($repr)]
        pub enum $name { $($(#[$item_doc])* $item = $tag),+ }

        impl $name {
            fn read(tag: $repr) -> Result<Self, WireError> {
                match tag {
                    $($tag => Ok(Self::$item),)+
                    _ => Err(WireError::UnknownTag { field: $field, tag: tag.into() }),
                }
            }
        }
    };
}

tags!(SlabArch: u16, "slab arch" { X64 = 1, Arm64 = 2 });
tags!(SlabKind: u16, "slab kind" { Base = 1, App = 2 });
tags!(
    /// What an IAT word holds once the slab is loaded.
    IatKind: u32, "iat kind" {
        /// A host or C function, by name.
        HostFn = 1,
        /// A host or C variable's address, by name.
        HostData = 2,
        /// An entry of the runtime itself, by name.
        Runtime = 3,
        /// The Base slab's address plus `sym_hash` (App only).
        BaseAddr = 4,
        /// This slab's address plus `sym_hash`.
        SelfAddr = 5,
    }
);
tags!(
    /// What an 8-byte word is relative to.
    FixupKind: u32, "fixup kind" {
        /// This slab's address.
        SelfAddr = 1,
        /// The Base slab's address (App only).
        BaseAddr = 2,
        /// The domain's static block (writable data only).
        Domain = 3,
        /// A copy of IAT word `target_off` (writable data only).
        Import = 4,
    }
);

impl IatKind {
    /// Whether the loader finds the word's value by name.
    pub fn named(self) -> bool {
        matches!(self, Self::HostFn | Self::HostData | Self::Runtime)
    }
}

/// The file's segments, in file and address order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlabSegment {
    Code = 0,
    Rodata = 1,
    IatGot = 2,
    RwData = 3,
    Metadata = 4,
}

impl SlabSegment {
    pub const READ: u32 = 1;
    pub const WRITE: u32 = 2;
    pub const EXEC: u32 = 4;

    pub const fn flags(self) -> u32 {
        match self {
            Self::Code => Self::READ | Self::EXEC,
            Self::IatGot => Self::READ | Self::WRITE,
            Self::Rodata | Self::RwData | Self::Metadata => Self::READ,
        }
    }
}

const SEGMENT_FLAGS: [u32; SEGMENTS] = [SlabSegment::Code.flags(), SlabSegment::Rodata.flags(), SlabSegment::IatGot.flags(),
    SlabSegment::RwData.flags(), SlabSegment::Metadata.flags()];

/// Where a segment is: `off` in the file is also its offset from the slab's address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct SegmentRange {
    pub off: u64,
    pub len: u64,
}

impl SegmentRange {
    /// Whether `off` is in the segment, or right after it, where a pointer past an object's end may be.
    pub fn addressable(&self, off: u64) -> bool {
        (self.off..=self.off + self.len).contains(&off)
    }
}

/// A fixed-width table row.
pub trait SlabRow: Copy {
    const LEN: usize;
    fn put(&self, w: &mut impl WireWriter) -> Result<(), WireError>;
    fn get(r: &mut WireReader<'_>) -> Result<Self, WireError>;
}

macro_rules! rows {
    ($($(#[$doc:meta])* $name:ident[$len:literal] { $($(#[$field_doc:meta])* $field:ident: $ty:ident as $wire:ident / $put:ident),+ $(,)? })+) => { $(
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct $name { $($(#[$field_doc])* pub $field: $ty),+ }

        impl SlabRow for $name {
            const LEN: usize = $len;

            fn put(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
                $(w.$put(self.$field as $wire)?;)+
                Ok(())
            }

            fn get(r: &mut WireReader<'_>) -> Result<Self, WireError> {
                Ok(Self { $($field: rows!(@read $ty, r.$wire()?)),+ })
            }
        }
    )+ };
    (@read u32, $v:expr) => { $v };
    (@read u64, $v:expr) => { $v };
    (@read $ty:ident, $v:expr) => { $ty::read($v)? };
}

rows! {
    /// A body: the `len` bytes of CODE at `code_off` are slot `slot_id`'s.
    PcMapEntry[12] { code_off: u32 as u32 / put_u32, len: u32 as u32 / put_u32, slot_id: u32 as u32 / put_u32 }
    /// The meaning of IAT word `iat_idx`; every word has one, in order.
    IatImport[24] {
        iat_idx: u32 as u32 / put_u32,
        kind: IatKind as u32 / put_u32,
        /// [`sym_hash`] of the name, or the offset of an address kind.
        sym_hash: u64 as u64 / put_u64,
        name_off: u32 as u32 / put_u32,
        name_len: u32 as u32 / put_u32,
    }
    /// The word at `off` of the table's segment holds the address `kind` names plus `target_off`.
    SlabFixup[12] { off: u32 as u32 / put_u32, kind: FixupKind as u32 / put_u32, target_off: u32 as u32 / put_u32 }
    /// A slot an edit can redirect: its entry pad, its body, and its thunk's index.
    PatchEntry[16] {
        slot_id: u32 as u32 / put_u32,
        pad_off: u32 as u32 / put_u32,
        body_off: u32 as u32 / put_u32,
        thunk_idx: u32 as u32 / put_u32,
    }
    /// A Base function whose address is a value: its one canonical entry.
    AddrTakenEntry[8] { canonical_idx: u32 as u32 / put_u32, code_off: u32 as u32 / put_u32 }
}

/// Rows a caller made, or a slab's own bytes read in place. Equal by value, whichever form.
#[derive(Clone, Copy)]
pub enum SlabRows<'a, T> {
    Items(&'a [T]),
    /// Whole rows, each one checked by [`SlabView::parse`].
    Wire(&'a [u8]),
}

impl<'a, T: SlabRow> SlabRows<'a, T> {
    pub fn len(&self) -> usize {
        match self {
            Self::Items(s) => s.len(),
            Self::Wire(b) => b.len() / T::LEN,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, i: usize) -> Option<T> {
        self.try_get(i).ok()
    }

    pub fn iter(&self) -> impl Iterator<Item = T> + 'a {
        let rows = *self;
        (0..rows.len()).map_while(move |i| rows.get(i))
    }

    fn try_get(&self, i: usize) -> Result<T, WireError> {
        let missing = WireError::OutOfBounds { field: "slab row" };
        match self {
            Self::Items(s) => s.get(i).copied().ok_or(missing),
            Self::Wire(b) => {
                let bytes = i.checked_mul(T::LEN).and_then(|at| b.get(at..)?.get(..T::LEN)).ok_or(missing)?;
                T::get(&mut WireReader::new(bytes))
            }
        }
    }

    fn try_each(&self, mut f: impl FnMut(usize, T) -> Result<(), WireError>) -> Result<(), WireError> {
        (0..self.len()).try_for_each(|i| f(i, self.try_get(i)?))
    }

    /// Whether the bytes hold nothing but whole rows.
    fn whole(&self) -> bool {
        match self {
            Self::Items(_) => true,
            Self::Wire(b) => b.len() % T::LEN == 0,
        }
    }

    fn wire_len(&self) -> Result<u64, WireError> {
        require(self.whole(), "slab table length")?;
        checked_mul(self.len() as u64, T::LEN as u64, "slab table")
    }

    fn write(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        match self {
            Self::Items(s) => s.iter().try_for_each(|x| x.put(w)),
            Self::Wire(b) => w.put(b),
        }
    }

    fn read(bytes: &'a [u8]) -> Result<Self, WireError> {
        let rows = Self::Wire(bytes);
        require(rows.whole(), "slab table length")?;
        Ok(rows)
    }
}

impl SlabRows<'_, PcMapEntry> {
    /// [`SlabView::lookup_pc`] of the slab whose bodies these are.
    pub fn lookup_pc(&self, code_off: u32) -> Option<PcMapEntry> {
        let (mut lo, mut hi) = (0, self.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.get(mid)?.code_off <= code_off { lo = mid + 1 } else { hi = mid }
        }
        self.get(lo.checked_sub(1)?).filter(|e| code_off - e.code_off < e.len)
    }
}

impl<T> Default for SlabRows<'_, T> {
    fn default() -> Self {
        Self::Items(&[])
    }
}

impl<T: SlabRow + PartialEq> PartialEq for SlabRows<'_, T> {
    fn eq(&self, other: &Self) -> bool {
        self.whole() && other.whole() && self.len() == other.len() && (0..self.len()).all(|i| self.try_get(i) == other.try_get(i))
    }
}

impl<T: SlabRow + fmt::Debug> fmt::Debug for SlabRows<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

/// The thread storage a slab's code names by constants: the key that finds a thread's block, the
/// window `block_off..+block_len` of every block, and the window `fixed_off..+fixed_len` from the
/// thread pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct SlabTls {
    pub key: u64,
    pub block_off: u32,
    pub block_len: u32,
    pub fixed_off: i32,
    pub fixed_len: u32,
}

impl SlabTls {
    pub const LEN: usize = 24;

    fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        w.put_u64(self.key)?;
        w.put_u32(self.block_off)?;
        w.put_u32(self.block_len)?;
        w.put_u32(self.fixed_off as u32)?;
        w.put_u32(self.fixed_len)
    }

    fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        Ok(Self { key: r.u64()?, block_off: r.u32()?, block_len: r.u32()?, fixed_off: r.u32()? as i32, fixed_len: r.u32()? })
    }

    fn check(&self) -> Result<(), WireError> {
        checked_range(self.block_off.into(), self.block_len.into(), u32::MAX.into(), "slab tls block")?;
        require(i64::from(self.fixed_off) + i64::from(self.fixed_len) <= i64::from(i32::MAX), "slab tls window")
    }
}

/// A slab: what a builder fills in to [`encode`](Self::encode), and what [`parse`](Self::parse)
/// reads in place. Both run the same checks. Offsets named `code_off`, `pad_off`, `body_off` and
/// `entry_off` count from CODE, a fixup's `off` from its segment, a `target_off` from the address
/// its kind names.
#[derive(Clone, Debug, PartialEq)]
pub struct SlabView<'a> {
    pub arch: SlabArch,
    pub kind: SlabKind,
    /// 4096 or 16384.
    pub page_size: u32,
    pub slab_key: Digest32,
    /// The Base slab an App slab was linked against, and its preferred address. Zero for Base.
    pub base_slab_key: Digest32,
    pub base_preferred_va: u64,
    pub preferred_va: u64,
    pub entry_off: u32,
    /// The constructors, in order: little-endian u32 code offsets in RODATA.
    pub init_array_off: u32,
    pub init_array_len: u32,
    pub tls: SlabTls,
    pub code: &'a [u8],
    pub rodata: &'a [u8],
    pub iat_got: &'a [u8],
    pub rwdata: &'a [u8],
    /// Zero bytes that follow `rwdata` in a domain's block.
    pub bss_len: u64,
    /// `MKPUNW01` bytes, or empty.
    pub unwind: &'a [u8],
    pub pc_map: SlabRows<'a, PcMapEntry>,
    pub iat: SlabRows<'a, IatImport>,
    /// The names of `iat`, UTF-8.
    pub iat_names: &'a [u8],
    /// Address words of RODATA.
    pub vtable_fixups: SlabRows<'a, SlabFixup>,
    /// Address words of the statics, written in each domain's copy.
    pub rwdata_fixups: SlabRows<'a, SlabFixup>,
    /// Address words in CODE: the literals of bodies that were not compiled position-independent.
    pub base_relocs: SlabRows<'a, SlabFixup>,
    /// App only.
    pub patch_dir: SlabRows<'a, PatchEntry>,
    /// Base only.
    pub addr_taken: SlabRows<'a, AddrTakenEntry>,
}

struct Layout {
    segments: [SegmentRange; SEGMENTS],
    /// (offset from METADATA, length)
    tables: [(u32, u32); TABLES],
    span: u64,
}

impl Layout {
    fn file_len(&self) -> u64 {
        let last = self.segments[SEGMENTS - 1];
        last.off + last.len
    }

    /// Whether a loader gives `off` from the slab's address a place.
    fn loads(&self, off: u64) -> bool {
        self.segments[..=SlabSegment::IatGot as usize].iter().any(|s| s.addressable(off))
    }
}

impl<'a> SlabView<'a> {
    /// An empty slab to fill in.
    pub fn new(arch: SlabArch, kind: SlabKind, page_size: u32) -> Self {
        SlabView {
            arch, kind, page_size,
            slab_key: Digest32::ZERO, base_slab_key: Digest32::ZERO, base_preferred_va: 0, preferred_va: 0,
            entry_off: NO_ENTRY, init_array_off: 0, init_array_len: 0, tls: SlabTls::default(),
            code: &[], rodata: &[], iat_got: &[], rwdata: &[], bss_len: 0, unwind: &[], pc_map: Default::default(),
            iat: Default::default(), iat_names: &[], vtable_fixups: Default::default(), rwdata_fixups: Default::default(),
            base_relocs: Default::default(), patch_dir: Default::default(), addr_taken: Default::default(),
        }
    }

    /// Where a segment is in the file and from the slab's address.
    pub fn segment(&self, s: SlabSegment) -> Result<SegmentRange, WireError> {
        Ok(self.layout()?.segments[s as usize])
    }

    /// The address range the slab maps, in whole pages.
    pub fn total_va_span(&self) -> Result<u64, WireError> {
        Ok(self.layout()?.span)
    }

    pub fn encoded_len(&self) -> Result<u64, WireError> {
        Ok(self.layout()?.file_len())
    }

    fn layout(&self) -> Result<Layout, WireError> {
        require(matches!(self.page_size, 4096 | 16384), "slab page size")?;
        let page = u64::from(self.page_size);
        let mut tables = [(0, 0); TABLES];
        let mut at = 0;
        for (row, len) in tables.iter_mut().zip([self.unwind.len() as u64, self.pc_map.wire_len()?, self.iat.wire_len()?,
            self.iat_names.len() as u64, self.vtable_fixups.wire_len()?, self.rwdata_fixups.wire_len()?, self.base_relocs.wire_len()?,
            self.patch_dir.wire_len()?, self.addr_taken.wire_len()?])
        {
            at = align_up(at, 8, "slab table")?;
            *row = (narrow(at, "slab table")?, narrow(len, "slab table")?);
            at += len;
        }
        let mut segments = [SegmentRange::default(); SEGMENTS];
        let mut end = page;
        for (row, len) in segments.iter_mut().zip([self.code.len() as u64, self.rodata.len() as u64, self.iat_got.len() as u64,
            self.rwdata.len() as u64, at])
        {
            *row = SegmentRange { off: end, len };
            end = align_up(end.checked_add(len).ok_or(WireError::Overflow { field: "slab segment" })?, page, "slab segment")?;
        }
        narrow(end, "slab span")?;
        Ok(Layout { segments, tables, span: end })
    }

    /// Whether `off` can start an instruction.
    fn code_at(&self, off: u32) -> bool {
        (off as usize) < self.code.len() && (self.arch == SlabArch::X64 || off % 4 == 0)
    }

    fn check(&self, layout: &Layout) -> Result<(), WireError> {
        let page = u64::from(self.page_size);
        let base = self.kind == SlabKind::Base;
        require(!self.slab_key.is_zero(), "slab key")?;
        require(self.base_slab_key.is_zero() == base && !(base && self.base_preferred_va != 0), "base slab key")?;
        if self.preferred_va % page != 0 || self.base_preferred_va % page != 0 {
            return Err(WireError::Misaligned { field: "slab address" });
        }
        self.preferred_va.checked_add(layout.span).ok_or(WireError::Overflow { field: "slab address" })?;
        self.tls.check()?;
        require(self.arch == SlabArch::X64 || self.code.len() % 4 == 0, "slab code length")?;
        require(self.iat_got.len() % 8 == 0, "iat length")?;
        // Code reaches its constants and its IAT with one pc-relative field; ADRP spans every u32.
        let own = |at: u64| layout.loads(at);
        let got = layout.segments[SlabSegment::IatGot as usize];
        let reach = if self.arch == SlabArch::X64 { i32::MAX as u64 } else { u32::MAX as u64 };
        checked_range(got.off, got.len, reach, "slab code reach")?;
        checked_range(self.rwdata.len() as u64, self.bss_len, u32::MAX.into(), "slab statics")?;
        require(self.entry_off == NO_ENTRY || self.code_at(self.entry_off), "slab entry")?;
        checked_range(self.init_array_off.into(), self.init_array_len.into(), self.rodata.len() as u64, "init array")?;
        if self.init_array_off % 4 != 0 || self.init_array_len % 4 != 0 {
            return Err(WireError::Misaligned { field: "init array" });
        }
        require(self.init_array().all(|off| self.code_at(off)), "init array")?;
        require(self.unwind.is_empty() || self.unwind.starts_with(b"MKPUNW01"), "slab unwind")?;

        let mut end = 0;
        self.pc_map.try_each(|_, e| {
            require(e.len != 0 && u64::from(e.code_off) >= end && self.code_at(e.code_off), "pc map order")?;
            end = checked_range(e.code_off.into(), e.len.into(), self.code.len() as u64, "pc map")?;
            Ok(())
        })?;
        require(self.iat.len() == self.iat_got.len() / 8, "iat count")?;
        core::str::from_utf8(self.iat_names).map_err(|_| invalid("iat names"))?;
        self.iat.try_each(|i, e| {
            require(e.iat_idx as usize == i, "iat order")?;
            if e.kind.named() {
                return require(self.import_name(&e).is_some_and(|n| !n.is_empty() && sym_hash(n) == e.sym_hash), "iat name");
            }
            require(e.name_off == 0 && e.name_len == 0, "iat name")?;
            require(!(base && e.kind == IatKind::BaseAddr), "base slab import")?;
            // (only a loader has the Base slab that a `BaseAddr` names)
            require(if e.kind == IatKind::SelfAddr { own(e.sym_hash) } else { e.sym_hash <= u32::MAX.into() }, "iat address")
        })?;
        for (rows, segment, writable) in [(&self.vtable_fixups, self.rodata, false), (&self.rwdata_fixups, self.rwdata, true),
            (&self.base_relocs, self.code, false)]
        {
            let mut end = 0;
            rows.try_each(|_, f| {
                require(u64::from(f.off) >= end, "fixup order")?;
                end = checked_range(f.off.into(), 8, segment.len() as u64, "fixup")?;
                match f.kind {
                    FixupKind::SelfAddr => require(own(f.target_off.into()), "fixup target"),
                    FixupKind::BaseAddr => require(!base, "base slab fixup"),
                    FixupKind::Domain => require(writable, "domain fixup"),
                    FixupKind::Import => require(writable && self.iat.get(f.target_off as usize).is_some_and(|e| e.kind.named()), "import fixup"),
                }
            })?;
        }
        require(!base || self.patch_dir.is_empty(), "base slab patch directory")?;
        let mut next = 0;
        self.patch_dir.try_each(|_, e| {
            require(u64::from(e.slot_id) >= next, "patch directory order")?;
            next = u64::from(e.slot_id) + 1;
            require(e.pad_off < e.body_off && self.code_at(e.pad_off) && self.code_at(e.body_off), "patch directory")
        })?;
        require(base || self.addr_taken.is_empty(), "app slab address table")?;
        let mut next = 0;
        self.addr_taken.try_each(|_, e| {
            require(u64::from(e.canonical_idx) >= next, "address table order")?;
            next = u64::from(e.canonical_idx) + 1;
            require(self.code_at(e.code_off), "address table")
        })
    }

    fn head(&self, layout: &Layout) -> Result<[u8; SLAB_HEAD_LEN], WireError> {
        let mut bytes = [0; SLAB_HEAD_LEN];
        let mut w = SliceWriter::new(&mut bytes);
        w.put(&SLAB_MAGIC)?;
        w.put_u32(SLAB_FORMAT_EPOCH)?;
        w.put_u16(self.arch as u16)?;
        w.put_u16(self.kind as u16)?;
        w.put_u32(self.page_size)?;
        w.put_u32(0)?;
        w.put(&self.slab_key.0)?;
        w.put(&self.base_slab_key.0)?;
        for v in [self.preferred_va, self.base_preferred_va, layout.span, layout.file_len(), self.bss_len] {
            w.put_u64(v)?;
        }
        for v in [self.entry_off, self.init_array_off, self.init_array_len, 0] {
            w.put_u32(v)?;
        }
        self.tls.encode(&mut w)?;
        for (s, flags) in layout.segments.iter().zip(SEGMENT_FLAGS) {
            for v in [s.off, s.len, s.off] {
                w.put_u64(v)?;
            }
            w.put_u32(self.page_size)?;
            w.put_u32(flags)?;
        }
        for (off, len) in layout.tables {
            w.put_u32(off)?;
            w.put_u32(len)?;
        }
        let crc = crc32_ieee(w.written());
        w.put_u32(crc)?;
        w.finish()?;
        Ok(bytes)
    }

    /// Writes the whole file. Equal slabs give equal bytes.
    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        let layout = self.layout()?;
        self.check(&layout)?;
        w.put(&self.head(&layout)?)?;
        let mut at = SLAB_HEAD_LEN as u64;
        for (s, bytes) in layout.segments.iter().zip([self.code, self.rodata, self.iat_got, self.rwdata, &[]]) {
            w.put_zeros(to_usize(s.off - at, "slab padding")?)?;
            w.put(bytes)?;
            at = s.off + bytes.len() as u64;
        }
        let mut done = 0;
        for (i, (off, len)) in layout.tables.into_iter().enumerate() {
            w.put_zeros((off - done) as usize)?;
            match i {
                0 => w.put(self.unwind)?,
                1 => self.pc_map.write(w)?,
                2 => self.iat.write(w)?,
                3 => w.put(self.iat_names)?,
                4 => self.vtable_fixups.write(w)?,
                5 => self.rwdata_fixups.write(w)?,
                6 => self.base_relocs.write(w)?,
                7 => self.patch_dir.write(w)?,
                _ => self.addr_taken.write(w)?,
            }
            done = off + len;
        }
        Ok(())
    }

    /// The slab in `bytes`, a whole file, read in place. Checks everything but the contents of
    /// CODE, RODATA and the templates: O(rows), no allocation.
    pub fn parse(bytes: &'a [u8]) -> Result<SlabView<'a>, WireError> {
        let mut r = WireReader::new(bytes);
        let magic = r.array()?;
        if magic != SLAB_MAGIC {
            return Err(WireError::BadMagic { found: magic });
        }
        let epoch = r.u32()?;
        if epoch != SLAB_FORMAT_EPOCH {
            return Err(WireError::BadVersion { found: epoch });
        }
        let head = WireReader::new(bytes).take(SLAB_HEAD_LEN)?;
        let (head, crc) = head.split_at(SLAB_HEAD_LEN - 4);
        let (stored, computed) = (WireReader::new(crc).u32()?, crc32_ieee(head));
        if stored != computed {
            return Err(WireError::BadChecksum { stored, computed });
        }
        let (arch, kind) = (SlabArch::read(r.u16()?)?, SlabKind::read(r.u16()?)?);
        let mut v = SlabView::new(arch, kind, r.u32()?);
        r.zeros(4, "slab flags")?;
        (v.slab_key, v.base_slab_key) = (Digest32(r.array()?), Digest32(r.array()?));
        (v.preferred_va, v.base_preferred_va) = (r.u64()?, r.u64()?);
        let (span, file_len) = (r.u64()?, r.u64()?);
        v.bss_len = r.u64()?;
        (v.entry_off, v.init_array_off, v.init_array_len) = (r.u32()?, r.u32()?, r.u32()?);
        r.zeros(4, "slab header")?;
        v.tls = SlabTls::decode(&mut r)?;
        require(matches!(v.page_size, 4096 | 16384), "slab page size")?;
        let page = u64::from(v.page_size);
        if file_len > bytes.len() as u64 {
            return Err(WireError::Truncated { at: bytes.len(), need: to_usize(file_len - bytes.len() as u64, "slab length")? });
        }
        if file_len < bytes.len() as u64 {
            return Err(WireError::Trailing { at: to_usize(file_len, "slab length")?, left: to_usize(bytes.len() as u64 - file_len, "slab length")? });
        }

        let mut segments = [&bytes[..0]; SEGMENTS];
        let mut end = SLAB_HEAD_LEN as u64;
        for (i, (out, flags)) in segments.iter_mut().zip(SEGMENT_FLAGS).enumerate() {
            let (off, len, va_off) = (r.u64()?, r.u64()?, r.u64()?);
            if off % page != 0 || va_off % page != 0 || u64::from(r.u32()?) != page {
                return Err(WireError::Misaligned { field: "slab segment" });
            }
            require(r.u32()? == flags, "slab segment flags")?;
            require(va_off == off, "slab segment address")?;
            if off < end {
                return Err(WireError::Overlap { first: (i as u64).saturating_sub(1), second: i as u64 });
            }
            let stop = checked_range(off, len, file_len, "slab segment")?;
            // Only alignment separates segments, and only zeros fill it.
            require(off == align_up(end, page, "slab segment")?, "slab segment gap")?;
            require(bytes[to_usize(end, "slab segment")?..to_usize(off, "slab segment")?].iter().all(|&b| b == 0), "slab padding")?;
            *out = &bytes[to_usize(off, "slab segment")?..to_usize(stop, "slab segment")?];
            end = stop;
        }
        require(end == file_len, "slab length")?;
        let metadata;
        [v.code, v.rodata, v.iat_got, v.rwdata, metadata] = segments;
        let mut tables = [&bytes[..0]; TABLES];
        let mut end = 0;
        for (i, out) in tables.iter_mut().enumerate() {
            let (off, len) = (u64::from(r.u32()?), u64::from(r.u32()?));
            if off % 8 != 0 {
                return Err(WireError::Misaligned { field: "slab table" });
            }
            if off < end {
                return Err(WireError::Overlap { first: (i as u64).saturating_sub(1), second: i as u64 });
            }
            let stop = checked_range(off, len, metadata.len() as u64, "slab table")?;
            require(off == align_up(end, 8, "slab table")?, "slab table gap")?;
            require(metadata[end as usize..off as usize].iter().all(|&b| b == 0), "slab padding")?;
            *out = &metadata[off as usize..stop as usize];
            end = stop;
        }
        require(end == metadata.len() as u64, "slab table length")?;
        let [unwind, pc_map, iat, iat_names, vtable_fixups, rwdata_fixups, base_relocs, patch_dir, addr_taken] = tables;
        (v.unwind, v.iat_names) = (unwind, iat_names);
        v.pc_map = SlabRows::read(pc_map)?;
        v.iat = SlabRows::read(iat)?;
        v.vtable_fixups = SlabRows::read(vtable_fixups)?;
        v.rwdata_fixups = SlabRows::read(rwdata_fixups)?;
        v.base_relocs = SlabRows::read(base_relocs)?;
        v.patch_dir = SlabRows::read(patch_dir)?;
        v.addr_taken = SlabRows::read(addr_taken)?;
        let layout = v.layout()?;
        require(layout.span == span, "slab span")?;
        v.check(&layout)?;
        Ok(v)
    }

    /// The body that holds byte `code_off` of CODE. O(log n).
    pub fn lookup_pc(&self, code_off: u32) -> Option<PcMapEntry> {
        self.pc_map.lookup_pc(code_off)
    }

    /// The constructors' code offsets, in the order they run.
    pub fn init_array(&self) -> impl Iterator<Item = u32> + 'a {
        let bytes = self.rodata.get(self.init_array_off as usize..).and_then(|b| b.get(..self.init_array_len as usize)).unwrap_or(&[]);
        bytes.as_chunks::<4>().0.iter().map(|b| u32::from_le_bytes(*b))
    }

    /// The name of an import the loader resolves by name.
    pub fn import_name(&self, import: &IatImport) -> Option<&'a str> {
        let name = self.iat_names.get(import.name_off as usize..)?.get(..import.name_len as usize)?;
        import.kind.named().then_some(())?;
        core::str::from_utf8(name).ok()
    }
}

/// The hash of an import's name in the IAT (FNV-1a, 64 bits). A lookup confirms the name.
pub fn sym_hash(name: &str) -> u64 {
    name.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3))
}

/// The bytes a [`slab_file_digest`] hashes at a time.
pub const SLAB_PIECE: usize = 1 << 20;

/// The digest of a slab's file that a launch record states: of the digests of its [`SLAB_PIECE`]s,
/// in order, so that several threads can check one file.
#[cfg(any(test, feature = "alloc"))]
pub fn slab_file_digest(bytes: &[u8], sha: &impl Sha256) -> Digest32 {
    sha.sha256(&bytes.chunks(SLAB_PIECE).flat_map(|p| sha.sha256(p).0).collect::<alloc::vec::Vec<u8>>())
}

/// The head of an app's launch record, which binds an image to its slabs: what an installer checks.
/// The sections after it are the loader's (`Launch` in the Relax compiler's `slab_build`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlabLaunchHead {
    /// The app's seal and its image.
    pub seal: Digest32,
    pub image: Digest32,
    /// The slabs, Base's first.
    pub keys: [Digest32; 2],
    /// [`slab_file_digest`] of their files. Zero in a pool, whose epoch vouches for its slabs.
    pub files: [Digest32; 2],
    /// Where the slabs' statics end in the domain's block.
    pub statics_end: u32,
}

impl SlabLaunchHead {
    pub const MAGIC: [u8; 8] = *b"MKPSLL04";
    /// The row lengths of the sections: slots, the owners, imports and thread-local keys of both
    /// slabs, statics, thread-locals, files, objects, sites and text.
    pub const ROWS: [usize; 13] = [4, 4, 4, 36, 36, 4, 4, 36, 36, 36, 4, 20, 1];
    pub const LEN: usize = 8 + 6 * Digest32::LEN + 4 + 4 * Self::ROWS.len();

    /// Writes a whole record.
    #[cfg(any(test, feature = "alloc"))]
    pub fn encode(&self, sections: [&[u8]; 13], sha: &impl Sha256) -> Result<alloc::vec::Vec<u8>, WireError> {
        let mut out = alloc::vec::Vec::with_capacity(Self::LEN + sections.iter().map(|s| s.len()).sum::<usize>() + Digest32::LEN);
        out.extend(Self::MAGIC);
        for id in [&self.seal, &self.image, &self.keys[0], &self.keys[1], &self.files[0], &self.files[1]] {
            out.extend(id.0);
        }
        out.extend(self.statics_end.to_le_bytes());
        for (s, row) in sections.iter().zip(Self::ROWS) {
            require(s.len() % row == 0, "slab launch rows")?;
            out.extend(narrow(s.len() as u64, "slab launch section")?.to_le_bytes());
        }
        for s in sections {
            out.extend(s);
        }
        let digest = sha.sha256(&out);
        out.extend(digest.0);
        Ok(out)
    }

    /// The head and the sections of the record in `bytes`, a whole file whose last 32 bytes digest
    /// the others.
    pub fn parse<'a>(bytes: &'a [u8], sha: &impl Sha256) -> Result<(Self, [&'a [u8]; 13]), WireError> {
        let (body, digest) = bytes.split_at_checked(bytes.len().saturating_sub(Digest32::LEN)).ok_or(invalid("slab launch length"))?;
        let mut r = WireReader::new(body);
        let magic = r.array()?;
        if magic != Self::MAGIC {
            return Err(WireError::BadMagic { found: magic });
        }
        require(sha.sha256(body).0[..] == *digest, "slab launch digest")?;
        let mut ids = [Digest32::ZERO; 6];
        for id in &mut ids {
            *id = Digest32(r.array()?);
        }
        let [seal, image, base, app, base_file, app_file] = ids;
        let statics_end = r.u32()?;
        let mut lens = [0; 13];
        for (len, row) in lens.iter_mut().zip(Self::ROWS) {
            *len = r.u32()? as usize;
            require(*len % row == 0, "slab launch rows")?;
        }
        let mut sections = [&body[..0]; 13];
        for (s, len) in sections.iter_mut().zip(lens) {
            *s = r.take(len)?;
        }
        require(r.remaining() == 0, "slab launch length")?;
        Ok((Self { seal, image, keys: [base, app], files: [base_file, app_file], statics_end }, sections))
    }
}

/// What every slab of one target and runtime shares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlabAbi {
    pub arch: SlabArch,
    pub page_size: u32,
    /// The target, its CPU features and the dispatch ABI the bodies were built for.
    pub target: Digest32,
    /// The runtime and host import ABI.
    pub runtime: Digest32,
    pub preferred_va: u64,
    pub tls: SlabTls,
}

/// One body or data object of a slab: its identity in the pool, and the object elected for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SlabMember {
    pub id: Digest32,
    pub object: Digest32,
}

/// The key of a Base slab. `members` are strictly ascending by `id`: a caller that collected them
/// in a hash map sorts them first, and one that forgot is refused, not given an unstable key.
pub fn compute_base_slab_key(abi: &SlabAbi, members: &[SlabMember]) -> Result<Digest32, WireError> {
    slab_key(SlabKind::Base, abi, &Digest32::ZERO, &Digest32::ZERO, members, |b| sha256(b, &NeverCancel))
}

/// [`compute_base_slab_key`] with the caller's SHA-256.
pub fn compute_base_slab_key_with(abi: &SlabAbi, members: &[SlabMember], sha: &impl Sha256) -> Result<Digest32, WireError> {
    slab_key(SlabKind::Base, abi, &Digest32::ZERO, &Digest32::ZERO, members, |b| Ok(sha.sha256(b)))
}

/// The key of an App slab linked against Base slab `base`. `app_seal` is the app's own seal: its
/// roots, constructor order and launch mode.
pub fn compute_app_slab_key(abi: &SlabAbi, base: &Digest32, app_seal: &Digest32, members: &[SlabMember]) -> Result<Digest32, WireError> {
    slab_key(SlabKind::App, abi, base, app_seal, members, |b| sha256(b, &NeverCancel))
}

/// [`compute_app_slab_key`] with the caller's SHA-256.
pub fn compute_app_slab_key_with(abi: &SlabAbi, base: &Digest32, app_seal: &Digest32, members: &[SlabMember], sha: &impl Sha256)
    -> Result<Digest32, WireError> {
    slab_key(SlabKind::App, abi, base, app_seal, members, |b| Ok(sha.sha256(b)))
}

fn slab_key(kind: SlabKind, abi: &SlabAbi, base: &Digest32, seal: &Digest32, members: &[SlabMember],
    hash: impl Fn(&[u8]) -> Result<Digest32, WireError>) -> Result<Digest32, WireError> {
    require(base.is_zero() == (kind == SlabKind::Base), "base slab key")?;
    const HEAD: usize = 8 + 4 + 2 + 2 + 4 + 8 + SlabTls::LEN + 4 * Digest32::LEN + 8;
    let mut head = [0; HEAD];
    let mut w = SliceWriter::new(&mut head);
    w.put(&SLAB_MAGIC)?;
    w.put_u32(SLAB_FORMAT_EPOCH)?;
    w.put_u16(kind as u16)?;
    w.put_u16(abi.arch as u16)?;
    w.put_u32(abi.page_size)?;
    w.put_u64(abi.preferred_va)?;
    abi.tls.encode(&mut w)?;
    for d in [&abi.target, &abi.runtime, base, seal] {
        w.put(&d.0)?;
    }
    w.put_u64(members.len() as u64)?;
    w.finish()?;
    let mut key = hash(&head)?;
    let mut last = None;
    for m in members {
        require(last.is_none_or(|l| l < m.id), "slab member order")?;
        last = Some(m.id);
        let mut link = [0; 3 * Digest32::LEN];
        for (out, d) in link.as_chunks_mut::<{ Digest32::LEN }>().0.iter_mut().zip([key, m.id, m.object]) {
            *out = d.0;
        }
        key = hash(&link)?;
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{vec, vec::Vec};

    const KEY: Digest32 = Digest32([7; 32]);
    const NAMES: &str = "mallocenviron";
    const PC: [PcMapEntry; 3] = [PcMapEntry { code_off: 16, len: 32, slot_id: 9 }, PcMapEntry { code_off: 48, len: 4, slot_id: 2 },
        PcMapEntry { code_off: 64, len: 64, slot_id: 5 }];

    fn import(iat_idx: u32, kind: IatKind, sym_hash: u64, name_off: u32, name_len: u32) -> IatImport {
        IatImport { iat_idx, kind, sym_hash, name_off, name_len }
    }

    fn fixup(off: u32, kind: FixupKind, target_off: u32) -> SlabFixup {
        SlabFixup { off, kind, target_off }
    }

    /// Encodes a slab with something in every table its kind may have, after `edit`.
    fn encode(kind: SlabKind, arch: SlabArch, page_size: u32, edit: impl FnOnce(&mut SlabView<'_>)) -> Result<Vec<u8>, WireError> {
        let app = kind == SlabKind::App;
        let code: Vec<u8> = (0..128).collect();
        let mut rodata = vec![0x5a; 40];
        rodata[32..36].copy_from_slice(&64u32.to_le_bytes());
        rodata[36..].copy_from_slice(&16u32.to_le_bytes());
        let mut iat = vec![import(0, IatKind::HostFn, sym_hash("malloc"), 0, 6), import(1, IatKind::HostData, sym_hash("environ"), 6, 7),
            import(2, IatKind::SelfAddr, u64::from(page_size) + 16, 0, 0)];
        if app { iat.push(import(3, IatKind::BaseAddr, 0, 0, 0)); }
        let got = vec![0; iat.len() * 8];
        let vtables = [fixup(0, FixupKind::SelfAddr, page_size + 16), fixup(8, if app { FixupKind::BaseAddr } else { FixupKind::SelfAddr }, page_size + 32)];
        let statics = [fixup(0, FixupKind::Domain, 64), fixup(9, FixupKind::Import, 1)];
        let patch = [PatchEntry { slot_id: 2, pad_off: 40, body_off: 48, thunk_idx: 1 }, PatchEntry { slot_id: 5, pad_off: 56, body_off: 64, thunk_idx: 0 }];
        let taken = [AddrTakenEntry { canonical_idx: 0, code_off: 64 }, AddrTakenEntry { canonical_idx: 3, code_off: 16 }];
        let mut s = SlabView {
            slab_key: KEY, preferred_va: 0x10_0000_0000, entry_off: 16, init_array_off: 32, init_array_len: 8,
            tls: SlabTls { key: 0x68, block_off: 40, block_len: 512, fixed_off: -4096, fixed_len: 64 },
            code: &code, rodata: &rodata, iat_got: &got, rwdata: &[1; 20], bss_len: 1 << 20, unwind: b"MKPUNW01\x01",
            pc_map: SlabRows::Items(&PC), iat: SlabRows::Items(&iat), iat_names: NAMES.as_bytes(), vtable_fixups: SlabRows::Items(&vtables),
            rwdata_fixups: SlabRows::Items(&statics), base_relocs: SlabRows::Items(&vtables[..1]), ..SlabView::new(arch, kind, page_size)
        };
        if app {
            (s.base_slab_key, s.base_preferred_va, s.patch_dir) = (Digest32([8; 32]), 0x8_0000_0000, SlabRows::Items(&patch));
        } else {
            s.addr_taken = SlabRows::Items(&taken);
        }
        edit(&mut s);
        let mut out = Vec::new();
        s.encode(&mut out)?;
        assert_eq!(SlabView::parse(&out).as_ref(), Ok(&s));
        assert_eq!(s.encoded_len(), Ok(out.len() as u64));
        Ok(out)
    }

    /// The wire form of `rows`, for a test's life.
    fn leak(rows: &[SlabFixup]) -> &'static [u8] {
        let mut out = Vec::new();
        SlabRows::Items(rows).write(&mut out).unwrap();
        out.leak()
    }

    fn refused(edit: impl FnOnce(&mut SlabView<'_>)) -> WireError {
        encode(SlabKind::App, SlabArch::Arm64, 4096, edit).unwrap_err()
    }

    /// `bytes` with `edit` made and the header's checksum right again.
    fn resealed(bytes: &[u8], edit: impl FnOnce(&mut [u8])) -> WireError {
        let mut b = bytes.to_vec();
        edit(&mut b);
        let crc = crc32_ieee(&b[..SLAB_HEAD_LEN - 4]);
        b[SLAB_HEAD_LEN - 4..SLAB_HEAD_LEN].copy_from_slice(&crc.to_le_bytes());
        SlabView::parse(&b).unwrap_err()
    }

    #[test]
    fn every_kind_page_and_arch_round_trips_in_place() {
        for kind in [SlabKind::Base, SlabKind::App] {
            for arch in [SlabArch::X64, SlabArch::Arm64] {
                for page in [4096, 16384] {
                    let bytes = encode(kind, arch, page, |_| ()).unwrap();
                    assert_eq!(bytes, encode(kind, arch, page, |_| ()).unwrap());
                    let s = SlabView::parse(&bytes).unwrap();
                    let segments = [SlabSegment::Code, SlabSegment::Rodata, SlabSegment::IatGot, SlabSegment::RwData, SlabSegment::Metadata]
                        .map(|x| s.segment(x).unwrap());
                    assert_eq!(segments.map(|r| r.off), [1, 2, 3, 4, 5].map(|n| n * u64::from(page)));
                    assert_eq!(s.total_va_span(), Ok(6 * u64::from(page)));
                    assert!(core::ptr::eq(s.code, &bytes[page as usize..page as usize + 128]), "not a copy");
                    assert_eq!(s.init_array().collect::<Vec<_>>(), [64, 16]);
                    assert_eq!(s.iat.iter().filter_map(|i| s.import_name(&i)).collect::<Vec<_>>(), ["malloc", "environ"]);
                    assert!(matches!(s.pc_map, SlabRows::Wire(_)));
                }
            }
        }
        let empty = encode(SlabKind::Base, SlabArch::X64, 4096, |s| *s = SlabView { slab_key: KEY, ..SlabView::new(s.arch, s.kind, 4096) });
        assert_eq!(empty.unwrap().len(), 4096);
    }

    #[test]
    fn a_pc_finds_its_body_and_no_gap() {
        let bytes = encode(SlabKind::App, SlabArch::X64, 4096, |_| ()).unwrap();
        let s = SlabView::parse(&bytes).unwrap();
        for pc in 0..140 {
            let want = PC.iter().find(|e| (e.code_off..e.code_off + e.len).contains(&pc)).copied();
            assert_eq!(s.lookup_pc(pc), want, "{pc}");
        }
        assert_eq!(s.lookup_pc(u32::MAX), None);
    }

    #[test]
    fn a_slab_that_breaks_a_rule_is_neither_written_nor_read() {
        use FixupKind::*;
        let e = |field| WireError::Invalid { field };
        let out = |field| WireError::OutOfBounds { field };
        assert_eq!(refused(|s| s.page_size = 8192), e("slab page size"));
        assert_eq!(refused(|s| s.slab_key = Digest32::ZERO), e("slab key"));
        assert_eq!(refused(|s| s.base_slab_key = Digest32::ZERO), e("base slab key"));
        assert_eq!(refused(|s| s.preferred_va += 2048), WireError::Misaligned { field: "slab address" });
        assert_eq!(refused(|s| s.preferred_va = !4095), WireError::Overflow { field: "slab address" });
        assert_eq!(refused(|s| s.tls.block_off = u32::MAX), out("slab tls block"));
        assert_eq!(refused(|s| s.entry_off = 128), e("slab entry"));
        assert_eq!(refused(|s| s.entry_off = 18), e("slab entry"));
        assert_eq!(refused(|s| s.init_array_len = 12), out("init array"));
        assert_eq!(refused(|s| s.init_array_off = 0), e("init array"));
        assert_eq!(refused(|s| s.unwind = b"MKPUNW02"), e("slab unwind"));
        let [a, b, c] = PC;
        assert_eq!(refused(|s| s.pc_map = SlabRows::Items(&[PC[1], PC[0]])), e("pc map order"));
        for bad in [[a, c, b], [a, PcMapEntry { code_off: 44, ..b }, c], [a, PcMapEntry { len: 0, ..b }, c]] {
            assert_eq!(refused(|s| s.pc_map = SlabRows::Items(std::boxed::Box::leak(std::boxed::Box::new(bad)))), e("pc map order"));
        }
        assert_eq!(refused(|s| s.pc_map = SlabRows::Items(&[PcMapEntry { code_off: 64, len: u32::MAX, slot_id: 0 }])), out("pc map"));
        // A caller's own bytes that end inside a row would shift every table after them.
        assert_eq!(refused(|s| s.pc_map = SlabRows::Wire(&[1; PcMapEntry::LEN + 1])), e("slab table length"));
        const BYTES: &[u8] = &[1; 2 * PcMapEntry::LEN];
        let rows = |n| SlabRows::<PcMapEntry>::Wire(&BYTES[..n]);
        assert_eq!(rows(PcMapEntry::LEN), rows(PcMapEntry::LEN));
        assert_ne!(rows(PcMapEntry::LEN), rows(PcMapEntry::LEN + 1));
        assert_eq!(refused(|s| s.iat = SlabRows::default()), e("iat count"));
        assert_eq!(refused(|s| s.iat_names = b"mallocenvirox"), e("iat name"));
        assert_eq!(refused(|s| s.iat_names = b"malloc"), e("iat name"));
        const fn row(off: u32, kind: FixupKind, target_off: u32) -> SlabFixup { SlabFixup { off, kind, target_off } }
        assert_eq!(refused(|s| s.vtable_fixups = SlabRows::Items(&[const { row(8, SelfAddr, 4096) }, const { row(12, SelfAddr, 4096) }])), e("fixup order"));
        assert_eq!(refused(|s| s.vtable_fixups = SlabRows::Items(&[const { row(33, SelfAddr, 0) }])), out("fixup"));
        assert_eq!(refused(|s| s.vtable_fixups = SlabRows::Items(&[const { row(0, Domain, 0) }])), e("domain fixup"));
        assert_eq!(refused(|s| s.base_relocs = SlabRows::Items(&[const { row(0, Import, 0) }])), e("import fixup"));
        assert_eq!(refused(|s| s.rwdata_fixups = SlabRows::Items(&[const { row(0, Import, 2) }])), e("import fixup"));
        assert_eq!(refused(|s| s.base_relocs = SlabRows::Items(&[const { row(0, SelfAddr, 1 << 20) }])), e("fixup target"));
        // CODE has 128 bytes at 4096, RODATA 40 at 8192 and the IAT 32 at 12288. A target may be right after
        // one, never before CODE or in the padding, where a loader copies nothing.
        static AT: [[SlabFixup; 1]; 13] = {
            const fn at(target_off: u32) -> [SlabFixup; 1] { [SlabFixup { off: 0, kind: SelfAddr, target_off }] }
            [at(4096), at(4224), at(8192), at(8232), at(12288), at(12320), at(0), at(4095), at(4225), at(8191), at(8233), at(12321), at(u32::MAX)]
        };
        for (i, rows) in AT.iter().enumerate() {
            let edit = |s: &mut SlabView<'_>| s.vtable_fixups = SlabRows::Wire(leak(rows));
            if i < 6 { encode(SlabKind::App, SlabArch::Arm64, 4096, edit).unwrap(); } else { assert_eq!(refused(edit), e("fixup target"), "{i}"); }
        }
        const PAD: PatchEntry = PatchEntry { slot_id: 1, pad_off: 40, body_off: 48, thunk_idx: 0 };
        assert_eq!(refused(|s| s.patch_dir = SlabRows::Items(&[PAD, PAD])), e("patch directory order"));
        assert_eq!(refused(|s| s.patch_dir = SlabRows::Items(&[PatchEntry { pad_off: 48, ..PAD }])), e("patch directory"));
        assert_eq!(refused(|s| s.addr_taken = SlabRows::Items(&[AddrTakenEntry { canonical_idx: 0, code_off: 0 }])), e("app slab address table"));
        // What would tie a Base slab to another slab, or let an edit into it.
        for (edit, field) in [((|s| s.base_slab_key = KEY) as fn(&mut SlabView<'_>), "base slab key"),
            (|s| s.patch_dir = SlabRows::Items(&[PAD]), "base slab patch directory"),
            (|s| s.vtable_fixups = SlabRows::Items(&[const { row(0, BaseAddr, 0) }]), "base slab fixup")]
        {
            assert_eq!(encode(SlabKind::Base, SlabArch::X64, 4096, edit).unwrap_err(), e(field));
        }
    }

    #[test]
    fn damaged_files_are_refused() {
        const SEGMENT: usize = 168;
        const TABLE: usize = SEGMENT + SEGMENTS * 32;
        let bytes = encode(SlabKind::App, SlabArch::X64, 4096, |_| ()).unwrap();
        for n in [0, 7, 11, 100, SLAB_HEAD_LEN - 1, SLAB_HEAD_LEN, 4096, bytes.len() - 1] {
            assert!(matches!(SlabView::parse(&bytes[..n]), Err(WireError::Truncated { .. })), "{n}");
        }
        assert_eq!(SlabView::parse(&[&bytes[..], &[0]].concat()), Err(WireError::Trailing { at: bytes.len(), left: 1 }));
        for i in 0..SLAB_HEAD_LEN {
            let mut b = bytes.clone();
            b[i] ^= 0x10;
            let err = SlabView::parse(&b).unwrap_err();
            assert!(matches!((i, err), (0..8, WireError::BadMagic { .. }) | (8..12, WireError::BadVersion { .. }) | (12.., WireError::BadChecksum { .. })), "{i}: {err}");
        }
        let put = |at: usize, v: u64| move |b: &mut [u8]| b[at..at + 8].copy_from_slice(&v.to_le_bytes());
        assert_eq!(resealed(&bytes, |b| b[12] = 9), WireError::UnknownTag { field: "slab arch", tag: 9 });
        assert_eq!(resealed(&bytes, |b| b[20] = 1), WireError::Reserved { field: "slab flags" });
        assert_eq!(resealed(&bytes, put(SEGMENT + 32, 8200)), WireError::Misaligned { field: "slab segment" });
        assert_eq!(resealed(&bytes, put(SEGMENT + 32, 4096)), WireError::Invalid { field: "slab segment address" });
        assert_eq!(resealed(&bytes, |b| { put(SEGMENT + 32, 4096)(b); put(SEGMENT + 48, 4096)(b) }), WireError::Overlap { first: 0, second: 1 });
        assert_eq!(resealed(&bytes, put(SEGMENT + 8, u64::MAX)), WireError::Overflow { field: "slab segment" });
        assert_eq!(resealed(&bytes, put(SEGMENT + 8, 1 << 30)), WireError::OutOfBounds { field: "slab segment" });
        assert_eq!(resealed(&bytes, |b| b[SEGMENT + 28] = 7), WireError::Invalid { field: "slab segment flags" });
        assert_eq!(resealed(&bytes, |b| b[TABLE + 8] += 4), WireError::Misaligned { field: "slab table" });
        assert_eq!(resealed(&bytes, |b| b[TABLE + 8] = 0), WireError::Overlap { first: 0, second: 1 });
        assert_eq!(resealed(&bytes, |b| b[TABLE + 15] = 1), WireError::OutOfBounds { field: "slab table" });
        assert_eq!(resealed(&bytes, |b| b[TABLE + 12] -= 1), WireError::Invalid { field: "slab table length" });
        assert_eq!(resealed(&bytes, |b| b[4095] = 1), WireError::Invalid { field: "slab padding" });
        assert_eq!(resealed(&bytes, put(104, 1 << 20)), WireError::Invalid { field: "slab span" });
        // Rows are read from the file, so a damaged one is caught there too.
        let s = SlabView::parse(&bytes).unwrap();
        let rows = s.segment(SlabSegment::Metadata).unwrap().off as usize + 16;
        assert_eq!(resealed(&bytes, |b| b[rows] = 60), WireError::Invalid { field: "pc map order" });
    }

    #[test]
    fn a_launch_record_is_whole_or_refused() {
        let sha = |b: &[u8]| sha256(b, &NeverCancel).unwrap();
        let head = SlabLaunchHead { seal: KEY, image: Digest32([1; 32]), keys: [Digest32([2; 32]), Digest32([3; 32])],
            files: [Digest32([4; 32]), Digest32([5; 32])], statics_end: 64 };
        let rows: Vec<Vec<u8>> = SlabLaunchHead::ROWS.iter().zip(1..).map(|(n, i)| vec![i; n * usize::from(i)]).collect();
        let sections = core::array::from_fn(|i| &rows[i][..]);
        let bytes = head.encode(sections, &sha).unwrap();
        assert_eq!(SlabLaunchHead::parse(&bytes, &sha), Ok((head, sections)));
        for n in [0, 8, 32, SlabLaunchHead::LEN, bytes.len() - 1] { assert!(SlabLaunchHead::parse(&bytes[..n], &sha).is_err(), "{n}"); }
        for at in 0..bytes.len() {
            let mut bad = bytes.clone();
            bad[at] ^= 1;
            assert!(SlabLaunchHead::parse(&bad, &sha).is_err(), "{at}");
        }
        let whole = |body: &[u8]| [body, &sha(body).0].concat();
        let body = &bytes[..bytes.len() - 32];
        assert_eq!(SlabLaunchHead::parse(&whole(&[body, &[0]].concat()), &sha), Err(invalid("slab launch length")));
        let mut torn = body.to_vec();
        torn[SlabLaunchHead::LEN - 52] = 3;
        assert_eq!(SlabLaunchHead::parse(&whole(&torn), &sha), Err(invalid("slab launch rows")));
        let mut old = body.to_vec();
        old[7] = b'3';
        assert_eq!(SlabLaunchHead::parse(&whole(&old), &sha), Err(WireError::BadMagic { found: *b"MKPSLL03" }));
        // The digest of a file is that of its pieces' digests, whoever computes them.
        let file: Vec<u8> = (0..2 * SLAB_PIECE + 5).map(|i| i as u8).collect();
        let pieces = [&file[..SLAB_PIECE], &file[SLAB_PIECE..2 * SLAB_PIECE], &file[2 * SLAB_PIECE..]].map(|p| sha(p).0).concat();
        assert_eq!(slab_file_digest(&file, &sha), sha(&pieces));
    }

    #[test]
    fn keys_depend_on_every_input_and_on_no_order_but_the_sorted_one() {
        let abi = SlabAbi { arch: SlabArch::Arm64, page_size: 16384, target: Digest32([1; 32]), runtime: Digest32([2; 32]),
            preferred_va: 1 << 32, tls: SlabTls { key: 3, block_off: 40, block_len: 8, fixed_off: 0, fixed_len: 0 } };
        let member = |id: u8, object: u8| SlabMember { id: Digest32([id; 32]), object: Digest32([object; 32]) };
        let members = [member(1, 9), member(2, 8), member(3, 7)];
        let base = compute_base_slab_key(&abi, &members).unwrap();
        // The same set in any order a map yields it, once sorted, is the same key.
        for order in [[2, 0, 1], [1, 2, 0], [2, 1, 0]] {
            let mut m = order.map(|i| members[i]);
            assert_eq!(compute_base_slab_key(&abi, &m), Err(WireError::Invalid { field: "slab member order" }));
            m.sort_unstable();
            assert_eq!(compute_base_slab_key(&abi, &m), Ok(base));
        }
        assert!(compute_base_slab_key(&abi, &[members[0], members[0]]).is_err());
        let seal = Digest32([4; 32]);
        let app = compute_app_slab_key(&abi, &base, &seal, &members).unwrap();
        assert!(compute_app_slab_key(&abi, &Digest32::ZERO, &seal, &members).is_err());
        // A caller's own SHA-256 gives the same keys, and the same refusals.
        let sha = |b: &[u8]| sha256(b, &NeverCancel).unwrap();
        assert_eq!(compute_base_slab_key_with(&abi, &members, &sha), Ok(base));
        assert_eq!(compute_app_slab_key_with(&abi, &base, &seal, &members, &sha), Ok(app));
        assert!(compute_base_slab_key_with(&abi, &[members[0], members[0]], &sha).is_err());
        assert!(compute_app_slab_key_with(&abi, &Digest32::ZERO, &seal, &members, &sha).is_err());
        let tls = |tls| SlabAbi { tls, ..abi };
        let mut keys = vec![base, app,
            compute_app_slab_key(&abi, &app, &seal, &members).unwrap(), compute_app_slab_key(&abi, &base, &base, &members).unwrap(),
            compute_base_slab_key(&abi, &members[..2]).unwrap(), compute_base_slab_key(&abi, &[]).unwrap(),
            compute_base_slab_key(&abi, &[members[0], members[1], member(3, 6)]).unwrap()];
        for abi in [SlabAbi { arch: SlabArch::X64, ..abi }, SlabAbi { page_size: 4096, ..abi }, SlabAbi { target: seal, ..abi },
            SlabAbi { runtime: seal, ..abi }, SlabAbi { preferred_va: 0, ..abi }, tls(SlabTls { key: 4, ..abi.tls }),
            tls(SlabTls { block_off: 48, ..abi.tls }), tls(SlabTls { block_len: 9, ..abi.tls }), tls(SlabTls { fixed_off: -8, ..abi.tls }),
            tls(SlabTls { fixed_len: 1, ..abi.tls })]
        {
            keys.push(compute_base_slab_key(&abi, &members).unwrap());
        }
        let n = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), n);
    }
}
