//! Stable symbol dictionary and unlinked initial images. The pack carries
//! DataRecord unchanged. Its required DataMeta lives in the binding dictionary,
//! never in the skippable diagnostics. IDs belong to one authenticated namespace.
//! Layout produces an unpublished batch, with no reads of destination storage.
#![forbid(unsafe_code)]

use super::pool_pack::WireSha;
use super::pool_reloc::{self, Local, Receiver};
use crate::jit::Unit;
use crate::program::{DefId, DefKind};
use crate::syms::{self, SymKind, SymShape};
use relax_backend::asm::TargetArch;
use relax_backend::rir::{Sym, SymClass};
use relax_pool_wire::blocks::{VerifiedBlocks, STREAM_BLOCK};
use relax_pool_wire::fast::FastTag;
use relax_pool_wire::image::{DataHead, FastDataImage, FastDataMap, FastDataReloc, LaunchHead};
use relax_pool_wire::record::{DataKind, DataRecord, DiagTail, Table, SELF_SYM};
use relax_pool_wire::{to_usize, Digest32 as Id, RelocField, RelocRole, WireError, WireReader, WireReloc, WireWriter};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::{Arc, OnceLock};

type Result<T> = std::result::Result<T, WireError>;

fn invalid(field: &'static str) -> WireError { WireError::Invalid { field } }

fn require(ok: bool, field: &'static str) -> Result<()> {
    if ok { Ok(()) } else { Err(invalid(field)) }
}

fn put_id(w: &mut impl WireWriter, id: Id) -> Result<()> {
    require(!id.is_zero(), "pool identity")?;
    w.put(&id.0)
}

fn id(r: &mut WireReader<'_>) -> Result<Id> {
    let v = Id(r.array()?);
    require(!v.is_zero(), "pool identity")?;
    Ok(v)
}

fn put_text(w: &mut impl WireWriter, s: &str) -> Result<()> {
    w.put_u64(s.len() as u64)?;
    w.put(s.as_bytes())
}

fn text<'a, T: From<&'a str>>(r: &mut WireReader<'a>) -> Result<T> {
    let n = to_usize(r.u64()?, "string length")?;
    Ok(std::str::from_utf8(r.take(n)?).map_err(|_| invalid("string encoding"))?.into())
}

fn flag(r: &mut WireReader<'_>) -> Result<bool> {
    match r.u8()? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(invalid("presence flag")),
    }
}

macro_rules! tags {
    ($name:ident { $($item:ident = $tag:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(u8)]
        pub enum $name { $($item = $tag),+ }

        impl $name {
            fn read(r: &mut WireReader<'_>) -> Result<Self> {
                match r.u8()? {
                    $($tag => Ok(Self::$item),)+
                    tag => Err(WireError::UnknownTag { field: stringify!($name), tag: tag.into() }),
                }
            }
        }
    }
}

tags!(TierField { Loop = 1 });

tags!(ImportKind { Function = 1, Static = 2 });
tags!(ImportPolicy { Required = 1, Optional = 2 });
tags!(TlsForm { FixedTp = 1, Block = 2 });
tags!(KeyShape { TwoLoad = 1, X64Disp = 2, Arm64Signed = 3, Arm64Scaled = 4 });

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Import<T = String> {
    pub kind: ImportKind,
    pub abi: Id,
    pub def: Id,
    pub name: T,
    pub policy: ImportPolicy,
}

/// Storage order is logical. No TP displacement, process key or helper
/// address survives a restart. The shape specifies indirection and scaling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tls {
    pub def: Id,
    pub order: u64,
    pub initializer: Id,
    pub size: u32,
    pub align: u32,
    pub first_use: Option<u32>,
    pub form: TlsForm,
    pub key: KeyShape,
    pub slow: Id,
}

impl Tls {
    // The lower half is reserved for previously assigned dense ordinals.
    const DEFINITION: u64 = 1 << 63;

    pub(super) fn definition_order(def: Id) -> u64 {
        Self::DEFINITION | u64::from_le_bytes(def.0[..8].try_into().unwrap())
    }

    /// Independent images may contribute definitions with the same prefix.
    /// Their full paths break ties without depending on discovery order.
    fn order_key(&self) -> (u64, Id) {
        (self.order, if self.order < Self::DEFINITION { Id::ZERO } else { self.def })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sandbox<T = String> {
    SbThunk(Id), SbPlace(Id), SbTls(Id), SbTable, SbHost(T),
}

/// Projection borrows text from the same validated descriptor codec.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PoolSymDesc<T = String> {
    Rt { entry: T, abi: Id },
    Data(Id),
    /// Definition identity names storage. The receiver supplies its domain offset.
    Static(Id),
    StaticAddr(Id),
    /// Allocation site, or the original object for a domain copy of a constant.
    Rw(Id),
    ThreadLocal(Tls),
    Site { file: Id, pos: u32, line: u32, col: u32, msg: T },
    Thunk(Id),
    TierRec { slot: Id, field: TierField },
    Made(Id),
    Note(T),
    Provided { binding: Id, name: T },
    /// Available at capture. Missing records the near stand-in separately.
    Foreign(Import<T>),
    Missing(Import<T>),
    Sandbox { domain: Id, target: Sandbox<T> },
}

/// Keep only the route until every binding has a slot. Consume the
/// definition or site dependency while walking the descriptor table.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum FastRoute { External(FastTag), Thunk(Id), Tier(Id, u16) }

#[derive(Debug, PartialEq, Eq)]
pub(super) enum RouteRef { None, Tls(Tls), Import(Id), Site(Id) }

/// Interface to the producer's stable identity dictionary. Local indices
/// appear only in requests, never in the serialized answer.
pub enum Identity<'a> {
    Abi(&'a str), Object(u32), Definition(DefId), Allocation(u32), Slot(u32),
    File(u32), Provided(&'a str), SandboxDomain, InnerSymbol(u32),
}

pub trait SymbolIds {
    fn stable(&self, key: Identity<'_>) -> Result<Id>;
    fn import(&self, def: DefId) -> Result<(Id, ImportPolicy)>;
    fn tls(&self, def: DefId) -> Result<(u64, Id, KeyShape, Id)>;
}

impl PoolSymDesc {
    /// Returns the residual signed relocation addend. A tier field consumes
    /// its own offset exactly once.
    pub fn capture(u: &Unit, s: Sym, ids: &impl SymbolIds) -> Result<(Self, i64)> {
        use Identity::*;
        let k = u.syms.kind_ref(s.id).ok_or(invalid("unknown symbol"))?;
        let mut addend = s.off;
        let sandbox = |target| Ok::<_, WireError>(Self::Sandbox { domain: ids.stable(SandboxDomain)?, target });
        let desc = match k {
            SymKind::Rt(n) => Self::Rt { entry: n.to_string(), abi: ids.stable(Abi(n))? },
            SymKind::Data(i) => Self::Data(ids.stable(Object(*i))?),
            SymKind::Static(d) => Self::Static(ids.stable(Definition(*d))?),
            SymKind::StaticAddr(d) => Self::StaticAddr(ids.stable(Definition(*d))?),
            SymKind::Rw(i) => {
                let orig = u.syms.const_copies.lock().unwrap_or_else(|e| e.into_inner()).get(&s.id).copied();
                let key = if let Some(start) = orig {
                    let Some(SymKind::Data(j)) = u.syms.data_at(start).and_then(|sym| u.syms.kind(sym.id))
                        else { return Err(invalid("domain copy source")); };
                    let (at, len, align, mutable) = u.syms.obj_info(j).ok_or(invalid("domain copy source"))?;
                    let copy = u.syms.rw_blocks.lock().unwrap_or_else(|e| e.into_inner()).get(*i as usize).copied();
                    require(!mutable && at == start && copy == Some((len.max(1), align.max(1))), "domain copy layout")?;
                    Object(j)
                } else { Allocation(*i) };
                Self::Rw(ids.stable(key)?)
            }
            SymKind::Site(i) => {
                let (f, pos, line, col, msg) = {
                    let sites = u.sites.lock().unwrap_or_else(|e| e.into_inner());
                    let site = sites.get(*i as usize).ok_or(invalid("site"))?;
                    let (_, line, col) = site.location();
                    // An expansion's own offset moves with the bodies before it.
                    // The call it is reported at has the same line and column.
                    let pos = u.prog.files.get(site.file as usize).filter(|f| !f.token_input)
                        .map_or(site.pos, |f| f.diagnostic_pos(site.pos));
                    (site.file, pos, line, col, site.msg.clone())
                };
                Self::Site { file: ids.stable(File(f))?, pos, line, col, msg }
            }
            SymKind::Thunk(i) => Self::Thunk(ids.stable(Slot(*i))?),
            SymKind::TierRec(i) => {
                let field = match s.off {
                    0 => TierField::Loop,
                    _ => return Err(invalid("tier field")),
                };
                addend = 0;
                Self::TierRec { slot: ids.stable(Slot(*i))?, field }
            }
            SymKind::ThreadLocal(d) => {
                let place = u.tls_places.get(d).ok_or(invalid("TLS place"))?;
                let ty = u.tcx.const_ty(&u.prog, *d).ok_or(invalid("TLS type"))?;
                let layout = u.layout_of(ty);
                let (order, initializer, key, slow) = ids.tls(*d)?;
                Self::ThreadLocal(Tls {
                    def: ids.stable(Definition(*d))?, order, initializer, key, slow,
                    size: layout.size.max(1), align: layout.align.max(1),
                    first_use: place.init, form: if place.fixed { TlsForm::FixedTp } else { TlsForm::Block },
                })
            }
            SymKind::Made(inner) => {
                let Some(SymKind::Data(i)) = u.syms.kind_ref(*inner) else { return Err(invalid("made cell")); };
                require(u.syms.is_vtable_obj(*i), "made cell")?;
                Self::Made(ids.stable(Object(*i))?)
            }
            SymKind::Provided(n) => Self::Provided { binding: ids.stable(Provided(n))?, name: n.clone() },
            SymKind::Note(n) => Self::Note(n.clone()),
            SymKind::Foreign(n) | SymKind::Missing(n) => {
                let d = u.syms.foreign_def(s.id).ok_or(invalid("import definition"))?;
                let (kind, addr) = u.pool_import(d, n).ok_or(invalid("import declaration"))?;
                let kind = if kind == DefKind::ForeignFn { ImportKind::Function } else { ImportKind::Static };
                let (abi, policy) = ids.import(d)?;
                let import = Import { kind, abi, policy, name: n.clone(), def: ids.stable(Definition(d))? };
                if matches!(k, SymKind::Missing(_)) {
                    require(addr.is_none(), "shadowed missing import")?;
                    Self::Missing(import)
                } else {
                    require(addr == Some(u.syms.value(Sym::new(s.id))), "shadowed import")?;
                    Self::Foreign(import)
                }
            }
            SymKind::SbThunk(i) => sandbox(Sandbox::SbThunk(ids.stable(Slot(*i))?))?,
            SymKind::SbPlace(i) => sandbox(Sandbox::SbPlace(ids.stable(InnerSymbol(*i))?))?,
            SymKind::SbTls(i) => sandbox(Sandbox::SbTls(ids.stable(InnerSymbol(*i))?))?,
            SymKind::SbTable => sandbox(Sandbox::SbTable)?,
            SymKind::SbHost(n) => sandbox(Sandbox::SbHost(n.clone()))?,
        };
        desc.validate()?;
        Ok((desc, addend))
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> { Self::read(bytes) }

    pub(super) fn is_self_thunk(namespace: Id, bytes: &[u8]) -> Result<bool> {
        Ok(matches!(PoolSymDesc::<&str>::read(bytes)?, PoolSymDesc::Thunk(s) if s == namespace))
    }

    pub(super) fn fast_route(namespace: Id, bytes: &[u8]) -> Result<Option<(FastRoute, RouteRef)>> {
        use PoolSymDesc::*;
        let desc = PoolSymDesc::<&str>::read(bytes)?;
        let tag = match desc {
            Thunk(s) if s == namespace => return Ok(None),
            Thunk(s) => return Ok(Some((FastRoute::Thunk(s), RouteRef::None))),
            TierRec { slot, field } => return Ok(Some((FastRoute::Tier(slot, field as u16), RouteRef::None))),
            ThreadLocal(t) => return Ok(Some((FastRoute::External(FastTag::Tls), RouteRef::Tls(t)))),
            Foreign(i) => return Ok(Some((FastRoute::External(FastTag::Foreign), RouteRef::Import(i.def)))),
            Missing(i) => return Ok(Some((FastRoute::External(FastTag::Missing), RouteRef::Import(i.def)))),
            Site { file, .. } => return Ok(Some((FastRoute::External(FastTag::Site), RouteRef::Site(file)))),
            Data(_) => FastTag::RoData,
            Static(_) | Rw(_) => FastTag::RwData,
            StaticAddr(_) => FastTag::StaticAddr,
            Made(_) => FastTag::Made,
            Rt { .. } => FastTag::Rt,
            Note(_) => FastTag::Note,
            Provided { .. } => FastTag::Provided,
            Sandbox { .. } => return Err(invalid("sandbox desktop binding")),
        };
        Ok(Some((FastRoute::External(tag), RouteRef::None)))
    }
}

impl<T: AsRef<str>> PoolSymDesc<T> {
    pub fn class(&self) -> SymClass {
        match self {
            Self::Rt { entry, .. } => SymShape::Rt(entry.as_ref()),
            Self::Data(_) => SymShape::Data,
            Self::Static(_) => SymShape::Static,
            Self::StaticAddr(_) => SymShape::StaticAddr,
            Self::Rw(_) => SymShape::Rw,
            Self::ThreadLocal(_) => SymShape::ThreadLocal,
            Self::Site { .. } => SymShape::Site,
            Self::Thunk(_) => SymShape::Thunk,
            Self::TierRec { .. } => SymShape::TierRec,
            Self::Made(_) => SymShape::Made,
            Self::Note(_) => SymShape::Note,
            Self::Provided { .. } => SymShape::Provided,
            Self::Foreign(_) => SymShape::Foreign,
            Self::Missing(_) => SymShape::Missing,
            Self::Sandbox { .. } => SymShape::Sandbox,
        }.class()
    }

    fn validate(&self) -> Result<()> {
        let named = |s: &str| !s.is_empty() && !s.contains('\0');
        match self {
            Self::Data(i) | Self::Static(i) | Self::StaticAddr(i) | Self::Rw(i)
            | Self::Thunk(i) | Self::Made(i) | Self::TierRec { slot: i, .. }
            | Self::Site { file: i, .. } => require(!i.is_zero(), "symbol identity"),
            Self::Rt { entry, abi } => require(named(entry.as_ref()) && !abi.is_zero(), "runtime entry"),
            Self::Note(n) => require(named(n.as_ref()), "reach key"),
            Self::ThreadLocal(t) => require(!t.def.is_zero() && !t.initializer.is_zero() && !t.slow.is_zero()
                && (t.order < Tls::DEFINITION || t.order == Tls::definition_order(t.def))
                && t.size != 0 && t.align.is_power_of_two() && t.size % t.align == 0
                && t.first_use.is_none_or(|f| f == t.size && f < u32::MAX), "TLS layout"),
            Self::Provided { name, binding } => require(!binding.is_zero() && named(name.as_ref()) && matches!(name.as_ref().split_once(':'),
                Some(("static" | "shim" | "last_panic" | "drop", key)) if !key.is_empty()), "provided binding"),
            Self::Sandbox { domain, target } => require(!domain.is_zero() && match target {
                Sandbox::SbHost(name) => named(name.as_ref()) && matches!(name.as_ref().split_once(':'), Some(("rt" | "c", key)) if !key.is_empty()),
                Sandbox::SbTable => true,
                Sandbox::SbThunk(i) | Sandbox::SbPlace(i) | Sandbox::SbTls(i) => !i.is_zero(),
            }, "sandbox binding"),
            Self::Foreign(i) | Self::Missing(i) => {
                require(named(i.name.as_ref()) && !i.abi.is_zero() && !i.def.is_zero(), "import identity")?;
                if matches!(self, Self::Missing(_)) || i.policy == ImportPolicy::Optional {
                    require(i.kind == ImportKind::Function && i.policy == ImportPolicy::Optional
                        && !i.name.as_ref().starts_with("__relax_"), "optional foreign function")?;
                }
                Ok(())
            }
        }
    }
}

impl PoolSymDesc {
    pub fn encode(&self, w: &mut impl WireWriter) -> Result<()> {
        self.validate()?;
        w.put_u8(1)?;
        w.put_u8(self.class() as u8)?;
        match self {
            Self::Rt { entry, abi } => { w.put_u8(1)?; put_text(w, entry)?; put_id(w, *abi) }
            Self::Data(v) => { w.put_u8(2)?; put_id(w, *v) }
            Self::Static(v) => { w.put_u8(3)?; put_id(w, *v) }
            Self::StaticAddr(v) => { w.put_u8(4)?; put_id(w, *v) }
            Self::Rw(v) => { w.put_u8(5)?; put_id(w, *v) }
            Self::ThreadLocal(t) => {
                w.put_u8(6)?;
                put_id(w, t.def)?;
                w.put_u64(t.order)?;
                put_id(w, t.initializer)?;
                w.put_u32(t.size)?;
                w.put_u32(t.align)?;
                w.put_u8(t.first_use.is_some() as u8)?;
                if let Some(off) = t.first_use { w.put_u32(off)?; }
                w.put_u8(t.form as u8)?;
                w.put_u8(t.key as u8)?;
                put_id(w, t.slow)
            }
            Self::Site { file, pos, line, col, msg } => {
                w.put_u8(7)?;
                put_id(w, *file)?;
                w.put_u32(*pos)?;
                w.put_u32(*line)?;
                w.put_u32(*col)?;
                put_text(w, msg)
            }
            Self::Thunk(v) => { w.put_u8(8)?; put_id(w, *v) }
            Self::TierRec { slot, field } => { w.put_u8(9)?; put_id(w, *slot)?; w.put_u8(*field as u8) }
            Self::Made(v) => { w.put_u8(10)?; put_id(w, *v) }
            Self::Note(n) => { w.put_u8(11)?; put_text(w, n) }
            Self::Provided { binding, name } => { w.put_u8(12)?; put_id(w, *binding)?; put_text(w, name) }
            Self::Foreign(i) | Self::Missing(i) => {
                w.put_u8(if matches!(self, Self::Missing(_)) { 14 } else { 13 })?;
                w.put_u8(i.kind as u8)?;
                put_id(w, i.abi)?;
                put_id(w, i.def)?;
                put_text(w, &i.name)?;
                w.put_u8(i.policy as u8)
            }
            Self::Sandbox { domain, target } => {
                w.put_u8(15)?;
                put_id(w, *domain)?;
                match target {
                    Sandbox::SbThunk(v) => { w.put_u8(1)?; put_id(w, *v) }
                    Sandbox::SbPlace(v) => { w.put_u8(2)?; put_id(w, *v) }
                    Sandbox::SbTls(v) => { w.put_u8(3)?; put_id(w, *v) }
                    Sandbox::SbTable => w.put_u8(4),
                    Sandbox::SbHost(n) => { w.put_u8(5)?; put_text(w, n) }
                }
            }
        }
    }
}

impl<T: AsRef<str>> PoolSymDesc<T> {
    fn read<'a>(bytes: &'a [u8]) -> Result<Self> where T: From<&'a str> {
        let r = &mut WireReader::new(bytes);
        require(r.u8()? == 1, "symbol version")?;
        let class = r.u8()?;
        let desc = match r.u8()? {
            1 => Self::Rt { entry: text(r)?, abi: id(r)? },
            2 => Self::Data(id(r)?),
            3 => Self::Static(id(r)?),
            4 => Self::StaticAddr(id(r)?),
            5 => Self::Rw(id(r)?),
            6 => Self::ThreadLocal(Tls {
                def: id(r)?, order: r.u64()?, initializer: id(r)?, size: r.u32()?, align: r.u32()?,
                first_use: if flag(r)? { Some(r.u32()?) } else { None },
                form: TlsForm::read(r)?, key: KeyShape::read(r)?, slow: id(r)?,
            }),
            7 => Self::Site { file: id(r)?, pos: r.u32()?, line: r.u32()?, col: r.u32()?, msg: text(r)? },
            8 => Self::Thunk(id(r)?),
            9 => Self::TierRec { slot: id(r)?, field: TierField::read(r)? },
            10 => Self::Made(id(r)?),
            11 => Self::Note(text(r)?),
            12 => Self::Provided { binding: id(r)?, name: text(r)? },
            tag @ (13 | 14) => {
                let i = Import { kind: ImportKind::read(r)?, abi: id(r)?, def: id(r)?, name: text(r)?, policy: ImportPolicy::read(r)? };
                if tag == 13 { Self::Foreign(i) } else { Self::Missing(i) }
            }
            15 => Self::Sandbox { domain: id(r)?, target: match r.u8()? {
                1 => Sandbox::SbThunk(id(r)?),
                2 => Sandbox::SbPlace(id(r)?),
                3 => Sandbox::SbTls(id(r)?),
                4 => Sandbox::SbTable,
                5 => Sandbox::SbHost(text(r)?),
                _ => return Err(invalid("sandbox target")),
            }},
            _ => return Err(invalid("symbol tag")),
        };
        require(r.remaining() == 0 && desc.class() as u8 == class, "symbol class or extent")?;
        desc.validate()?;
        Ok(desc)
    }
}

// DataRecord owns the layout, zero-fill state, ordered pointer targets and
// mutability. For writable objects data_id is the definition or allocation
// site. No byte-based interning takes place here.
tags!(Owner { Content = 1, Named = 2, Static = 3, Allocation = 4, ThreadLocal = 5, MadeVtable = 6 });
tags!(Provenance { Bytes = 1, Typed = 2, Words = 3, Relocs = 4 });

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Vtable {
    pub concrete: Id,
    pub dyn_type: Id,
    pub made: Id,
    pub makers: Vec<Id>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataMeta {
    pub data_id: Id,
    pub owner: Owner,
    pub name: Option<String>,
    pub layout: Id,
    pub provenance: Provenance,
    pub initialized: Vec<Range<u64>>,
    pub vtable: Option<Vtable>,
}

impl DataMeta {
    /// An Rw binding to an immutable initializer denotes a domain copy of that
    /// exact object. A fresh allocation has no constant to restore.
    pub fn const_copy(&self, desc: &PoolSymDesc) -> bool {
        matches!(desc, PoolSymDesc::Rw(id) if *id == self.data_id)
            && matches!(self.owner, Owner::Content | Owner::Named) && self.vtable.is_none()
    }

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<()> {
        w.put_u8(1)?;
        put_id(w, self.data_id)?;
        w.put_u8(self.owner as u8)?;
        w.put_u8(self.name.is_some() as u8)?;
        if let Some(name) = &self.name { put_text(w, name)?; }
        put_id(w, self.layout)?;
        w.put_u8(self.provenance as u8)?;
        w.put_u64(self.initialized.len() as u64)?;
        for range in &self.initialized {
            w.put_u64(range.start)?;
            w.put_u64(range.end)?;
        }
        w.put_u8(self.vtable.is_some() as u8)?;
        if let Some(v) = &self.vtable {
            put_id(w, v.concrete)?;
            put_id(w, v.dyn_type)?;
            put_id(w, v.made)?;
            w.put_u64(v.makers.len() as u64)?;
            for maker in &v.makers { put_id(w, *maker)?; }
        }
        Ok(())
    }

    pub fn decode(bytes: &[u8], record: &DataRecord<'_>) -> Result<Self> {
        record.validate()?;
        Self::decode_for_verified_record(bytes, record)
    }

    fn decode_for_verified_record(bytes: &[u8], record: &DataRecord<'_>) -> Result<Self> {
        let r = &mut WireReader::new(bytes);
        require(r.u8()? == 1, "data metadata version")?;
        let data_id = id(r)?;
        let owner = Owner::read(r)?;
        let name = if flag(r)? { Some(text(r)?) } else { None };
        let layout = id(r)?;
        let provenance = Provenance::read(r)?;
        let n = to_usize(r.u64()?, "initialized ranges")?;
        require(n <= r.remaining() / 16, "initialized ranges")?;
        let mut initialized = Vec::with_capacity(n);
        for _ in 0..n { initialized.push(r.u64()?..r.u64()?); }
        let vtable = if flag(r)? {
            let (concrete, dyn_type, made) = (id(r)?, id(r)?, id(r)?);
            let n = to_usize(r.u64()?, "vtable makers")?;
            require(n <= r.remaining() / Id::LEN, "vtable makers")?;
            let mut makers = Vec::with_capacity(n);
            for _ in 0..n { makers.push(id(r)?); }
            Some(Vtable { concrete, dyn_type, made, makers })
        } else { None };
        require(r.remaining() == 0, "data metadata extent")?;
        let meta = Self { data_id, owner, name, layout, provenance, initialized, vtable };
        meta.check_metadata(record)?;
        Ok(meta)
    }

    fn validate(&self, record: &DataRecord<'_>) -> Result<()> {
        record.validate()?;
        self.check_metadata(record)
    }

    fn check_metadata(&self, record: &DataRecord<'_>) -> Result<()> {
        require(self.data_id == record.data_id && !self.layout.is_zero(), "data identity")?;
        require(matches!((record.kind, self.owner),
            (DataKind::Rodata, Owner::Content | Owner::Named)
            | (DataKind::Vtable, Owner::Named | Owner::MadeVtable)
            | (DataKind::Data | DataKind::Bss, Owner::Static | Owner::Allocation)
            | (DataKind::Tls | DataKind::TlsBss, Owner::ThreadLocal)), "data owner")?;
        require(self.name.as_ref().is_none_or(|s| !s.is_empty())
            && (!matches!(self.owner, Owner::Named | Owner::MadeVtable) || self.name.is_some()), "data name")?;
        require(self.vtable.is_some() == (record.kind == DataKind::Vtable), "vtable metadata")?;
        if let Some(v) = &self.vtable {
            require(!v.concrete.is_zero() && !v.dyn_type.is_zero() && !v.made.is_zero()
                && v.makers.iter().all(|m| !m.is_zero()) && record.align >= 8 && record.size >= 24
                && self.initialized.as_slice() == [0..record.size], "vtable layout")?;
        }
        if self.provenance == Provenance::Bytes { require(record.relocs.is_empty(), "pointer in bytes")?; }
        if self.provenance == Provenance::Words { require(record.size % 8 == 0, "word extent")?; }
        let mut end = 0;
        let mut patches = record.relocs.iter().peekable();
        for range in &self.initialized {
            require(end <= range.start && range.start < range.end && range.end <= record.size, "initialized range")?;
            if !record.kind.zero_filled() {
                require(record.init[end as usize..range.start as usize].iter().all(|b| *b == 0), "uninitialized bytes")?;
            }
            while let Some(p) = patches.next_if(|p| u64::from(p.off) < range.end) {
                let start = u64::from(p.off);
                require(start >= range.start && start + p.field.width() <= range.end, "uninitialized pointer")?;
                require((p.role == RelocRole::Sym || (p.field == RelocField::Pool64 && p.addend == 0))
                    && p.local != WireReloc::NO_LOCAL && matches!(p.role,
                    RelocRole::Sym | RelocRole::Thunk | RelocRole::Slot | RelocRole::Call | RelocRole::Body), "data role")?;
                require(self.provenance != Provenance::Words || (start % 8 == 0 && p.field == RelocField::Pool64), "pointer word")?;
            }
            end = range.end;
        }
        require(patches.next().is_none(), "uninitialized pointer")?;
        if !record.kind.zero_filled() {
            require(record.init[end as usize..].iter().all(|b| *b == 0), "uninitialized bytes")?;
        }
        Ok(())
    }
}

/// A producer supplies explicit provenance, including an empty list for
/// proven plain bytes. None means unknown (e.g. a union) and is never portable.
#[derive(Clone, Copy, Debug)]
pub struct Pointer {
    pub off: u32,
    pub field: RelocField,
    pub role: RelocRole,
    pub symbol: Id,
    pub addend: i64,
}

/// Canonical unlinked record from a declared initializer or a zero fill.
/// The input may contain compiler pointers only at the attributed sites.
pub fn encode_initializer(
    meta: &DataMeta, kind: DataKind, align: u32, size: u64, pristine: &[u8], pointers: Option<&[Pointer]>,
) -> Result<Vec<u8>> {
    let pointers = pointers.ok_or(invalid("unknown pointer provenance"))?;
    require(if kind.zero_filled() { pristine.is_empty() && pointers.is_empty() }
        else { pristine.len() as u64 == size }, "initial image")?;
    let mut image = pristine.to_vec();
    let mut syms: Vec<_> = pointers.iter().map(|p| p.symbol).collect();
    syms.sort_unstable();
    syms.dedup();
    let mut relocs = Vec::with_capacity(pointers.len());
    for p in pointers {
        let local = u32::try_from(syms.binary_search(&p.symbol).map_err(|_| invalid("pointer symbol"))?)
            .map_err(|_| invalid("pointer ordinal"))?;
        let r = WireReloc { off: p.off, field: p.field, role: p.role, local, addend: p.addend };
        r.check(size, syms.len() as u64)?;
        let end = u64::from(r.off) + r.field.width();
        image[r.off as usize..end as usize].fill(0);
        relocs.push(r);
    }
    relocs.sort_unstable_by_key(|r| r.off);
    // A promoted buffer may be over-aligned. Only its storage is rounded
    // up: pointer checks and initialized ranges describe the original bytes.
    require(align.is_power_of_two(), "data align")?;
    let size = size.checked_next_multiple_of(u64::from(align)).ok_or(WireError::Overflow { field: "data size" })?;
    if !kind.zero_filled() { image.resize(to_usize(size, "data size")?, 0); }
    let record = DataRecord { data_id: meta.data_id, kind, align, size, init: &image,
        syms: Table::new(&syms), relocs: Table::new(&relocs), diag: DiagTail::EMPTY };
    meta.validate(&record)?;
    let mut out = Vec::new();
    record.encode(&mut out)?;
    Ok(out)
}

/// Read only images saved before execution. Explicit word/packed tables
/// survive even if their target has the same bits as an integer elsewhere.
pub fn capture_initializer(
    u: &Unit, sym: u32, meta: &DataMeta, kind: DataKind, align: u32,
    mut symbol: impl FnMut(u32) -> Result<Id>,
) -> Result<Vec<u8>> {
    capture_initializer_at(u, sym, meta, kind, align, |_, s| symbol(s))
}

pub(super) fn capture_initializer_at(
    u: &Unit, sym: u32, meta: &DataMeta, kind: DataKind, align: u32,
    mut symbol: impl FnMut(u32, u32) -> Result<Id>,
) -> Result<Vec<u8>> {
    require(u.ptr_bytes() == 8, "pointer width")?;
    let k = u.syms.kind_ref(sym).ok_or(invalid("initializer symbol"))?;
    let start = u.syms.addr(Sym::new(sym));
    match k {
        SymKind::Data(i) => {
            let (_, _, al, mutable) = u.syms.obj_info(*i).ok_or(invalid("data object"))?;
            require(u.syms.data_at(start) == Some(Sym::new(sym)) && al == u64::from(align)
                && mutable == (meta.owner == Owner::Allocation)
                && u.syms.is_vtable_obj(*i) == (kind == DataKind::Vtable), "data registration")?;
        }
        SymKind::Static(_) if matches!(meta.owner, Owner::Static | Owner::ThreadLocal) => {}
        SymKind::Rw(_) if meta.owner == Owner::Allocation => {}
        _ => return Err(invalid("initializer symbol")),
    }
    let mut image = crate::sandbox::initial_bytes(u, sym).map_err(|_| invalid("missing initializer"))?;
    let (len, description) = syms::image_kind(u, start).ok_or(invalid("unknown storage"))?;
    // A ZST static has an addressable byte in the domain but no initializer bytes.
    if len == 0 && image.len() == 1 && matches!(k, SymKind::Static(_)) { image.clear(); }
    require(len == image.len() as u64, "initializer extent")?;
    let mut words = match (description, meta.provenance) {
        (syms::DataKind::Bytes, Provenance::Bytes) => Vec::new(),
        (syms::DataKind::Relocs(p), Provenance::Relocs) => p,
        (syms::DataKind::Words(w), Provenance::Words) => {
            require(w.len().checked_mul(8) == Some(image.len()), "word table")?;
            w.into_iter().enumerate().filter_map(|(i, s)| s.map(|s| (i, s)))
                .map(|(i, s)| Ok((u32::try_from(i * 8).map_err(|_| invalid("word offset"))?, s)))
                .collect::<Result<Vec<_>>>()?
        }
        (syms::DataKind::Typed(t), Provenance::Typed) => {
            let mut words = Vec::new();
            for off in syms::typed_offsets::<true>(u, t, &image).ok_or(invalid("unknown pointer provenance"))? {
                let at = off as usize;
                require(image.len().saturating_sub(at) >= 8, "pointer extent")?;
                let word = syms::word_in(u, &image, at);
                if word < 4096 || word >= u64::MAX - 4095 { continue; }
                // Preserve the actual writable site even where an optimiser
                // reading a Freeze value could promote a read-only copy.
                words.push((off, u.syms.symbol_at(word, u).ok_or(invalid("unattributed pointer"))?));
            }
            words
        }
        _ => return Err(invalid("initializer provenance")),
    };
    // The recorder assigns writable sites as each pointer is resolved.
    words.sort_unstable_by_key(|&(off, _)| off);
    let mut pointers = Vec::with_capacity(words.len());
    for (off, s) in words {
        let target = if s.id == sym { SELF_SYM } else {
            let target = symbol(off, s.id)?;
            require(!target.is_zero(), "pointer identity")?;
            target
        };
        let role = if matches!(u.syms.kind_ref(s.id), Some(SymKind::Thunk(_))) { RelocRole::Thunk } else { RelocRole::Sym };
        pointers.push(Pointer { off, field: RelocField::Pool64, role, symbol: target, addend: s.off });
    }
    let bytes = if kind.zero_filled() {
        require(image.iter().all(|b| *b == 0), "nonzero BSS")?;
        &[][..]
    } else { &image };
    encode_initializer(meta, kind, align, image.len() as u64, bytes, Some(&pointers))
}

/// Lookup follows the receiver's native/shadow rules. Even an absent name
/// needs a matching declaration before an optional stub can be requested.
pub struct ImportLookup {
    pub kind: ImportKind,
    pub abi: Id,
    pub address: Option<u64>,
    pub policy: ImportPolicy,
}

/// A receiver is an unpublished reservation transaction. On failure discard
/// the batch, including TLS reservations, or reuse the same reservations on
/// fallback. reserve() must not write or publish an initializer.
pub trait DataReceiver {
    fn arch(&self) -> TargetArch;
    fn domain_base(&self, domain: u32) -> Result<u64>;
    fn reserve(&mut self, domain: Option<u32>, record: &DataRecord<'_>, meta: &DataMeta) -> Result<u64>;

    fn permits_absolute(&self, _def: Id) -> bool { false }
    fn sandbox_domain(&self) -> Option<Id> { None }
    fn lookup(&self, _import: &Import) -> Result<ImportLookup> { Err(invalid("import")) }
    fn diagnostic_stub(&mut self, _import: &Import) -> Result<u64> { Err(invalid("diagnostic stub")) }

    /// Check target key shape, scaling and slow helper before any reservations.
    fn tls_abi(&self) -> Option<(KeyShape, Id)> { None }
    fn reserve_tls(&mut self, _tls: &Tls) -> Result<(TlsForm, u32)> { Err(invalid("TLS storage")) }

    /// Resolve a checked dictionary reference (including ABI and provider).
    /// Thunk requires the full live function binding, not a raw address.
    fn bind(&mut self, _key: Id, _desc: &PoolSymDesc) -> Result<Local> { Err(invalid("unresolved symbol")) }
}

pub(crate) fn resolve_external(receiver: &mut impl DataReceiver, key: Id, desc: &PoolSymDesc) -> Result<Local> {
    use PoolSymDesc::*;
    match desc {
        Note(_) => Ok(Local::ReachNote),
        Foreign(i) | Missing(i) => {
            let actual = receiver.lookup(i)?;
            require(actual.kind == i.kind && actual.abi == i.abi, "import signature")?;
            let addr = match actual.address {
                // A near stand-in cannot be rebound to an arbitrary far definition.
                Some(a) if matches!(desc, Foreign(_)) => a,
                None if i.kind == ImportKind::Function && i.policy == ImportPolicy::Optional
                    && actual.policy == ImportPolicy::Optional => receiver.diagnostic_stub(i)?,
                _ => return Err(invalid("import availability")),
            };
            require(addr != 0, "null import")?;
            Ok(Local::Symbol(addr))
        }
        Sandbox { domain, .. } if receiver.sandbox_domain() != Some(*domain) => Err(invalid("sandbox domain")),
        _ => match (desc, receiver.bind(key, desc)?) {
            (Thunk(_), f @ Local::Function { callable, .. }) if callable != 0 => Ok(f),
            (Site { .. }, Local::Symbol(n)) if u32::try_from(n).is_ok() => Ok(Local::Symbol(n)),
            (Sandbox { .. }, v @ Local::Symbol(_)) => Ok(v),
            (Rt { entry, .. }, Local::Symbol(offset)) if entry == "tls_base" => {
                require(offset == 0 && receiver.tls_abi().is_some(), "TLS base offset")?;
                Ok(Local::TlsBase)
            }
            (Rt { .. } | Provided { .. } | TierRec { .. } | Made(_), Local::Symbol(a)) if a != 0 => Ok(Local::Symbol(a)),
            _ => Err(invalid("symbol binding")),
        },
    }
}

type Object<'a> = (DataRecord<'a>, DataMeta);

/// Keep the validated record and metadata together from parallel decoding
/// through placement. Graph construction still checks all cross-object edges.
pub(crate) struct CheckedData<'a> {
    record: DataRecord<'a>,
    meta: DataMeta,
}

impl<'a> CheckedData<'a> {
    pub(crate) fn new(record: DataRecord<'a>, meta: DataMeta) -> Result<Self> {
        meta.validate(&record)?;
        Ok(Self { record, meta })
    }

    pub(super) fn for_publication(bytes: &'a [u8], meta: DataMeta) -> Result<(Self, Id)> {
        let (record, digest) = DataRecord::decode_with_digest(bytes, super::pool_cert::sha)?;
        meta.check_metadata(&record)?;
        Ok((Self { record, meta }, digest))
    }

    pub(crate) fn decode(bytes: &'a [u8], digest: Id, metadata: &[u8]) -> Result<Self> {
        let record = DataRecord::decode_verified_parts(bytes, digest, super::pool_cert::sha)?;
        let meta = DataMeta::decode_for_verified_record(metadata, &record)?;
        Ok(Self { record, meta })
    }

    pub(crate) fn parts(&self) -> (&DataRecord<'a>, &DataMeta) { (&self.record, &self.meta) }

    // A mapped launch keeps the checked record until the final copy.
    // Private storage needs its own reset image even without relocations.
    pub(crate) fn direct_init(&self, domain: Option<u32>, mapped: bool) -> Option<&'a [u8]> {
        (mapped && domain.is_none() && self.record.relocs.is_empty()).then_some(self.record.init)
    }
}

/// A closed batch. The reverse graph computes a least fixed point, so a
/// cycle is copied precisely when some path out of it is domain dependent.
pub struct DataGraph<'a> {
    objects: Vec<CheckedData<'a>>,
    symbols: BTreeMap<Id, PoolSymDesc>,
    positions: crate::fxhash::HashMap<Id, usize>,
    private: Vec<bool>,
    tls: BTreeMap<(u64, Id), Id>,
}

/// The launch and every upgrade must describe a single logical order
/// for distinct TLS definitions, each backed by its own template.
#[derive(Default)]
pub(crate) struct TlsBindings {
    order: BTreeMap<(u64, Id), Id>,
    defs: BTreeSet<Id>,
    templates: BTreeSet<Id>,
}

impl TlsBindings {
    pub(crate) fn ordered(&self) -> impl Iterator<Item = Id> + '_ { self.order.values().copied() }

    pub(crate) fn insert(&mut self, key: Id, t: &Tls) -> Result<()> {
        require(self.order.insert(t.order_key(), key).is_none() && self.defs.insert(t.def)
            && self.templates.insert(t.initializer), "duplicate TLS storage")
    }
}

/// Only immutable layout information crosses a producer turn. The next
/// election must prove the same initializer before assigning new offsets.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct BakedRef {
    pub row: FastDataMap,
    pub vtable: bool,
}

pub(super) type BakedRefs = crate::fxhash::HashMap<Id, BakedRef>;

impl PoolSymDesc {
    pub(super) fn storage(&self) -> Option<Id> {
        match self {
            Self::Made(id) => Some(*id),
            Self::ThreadLocal(t) => Some(t.initializer),
            _ => self.object(),
        }
    }

    fn object(&self) -> Option<Id> {
        match *self {
            Self::Static(i) | Self::StaticAddr(i) | Self::Rw(i) | Self::Data(i) => Some(i),
            _ => None,
        }
    }

    fn check_role(&self, role: RelocRole) -> Result<()> {
        require(!matches!(self, Self::Note(_)) && matches!(self, Self::Thunk(_)) == (role != RelocRole::Sym),
            "initializer target role")
    }
}

impl<'a> DataGraph<'a> {
    pub fn new(
        objects: impl IntoIterator<Item = Object<'a>>,
        symbols: impl IntoIterator<Item = (Id, PoolSymDesc)>,
    ) -> Result<Self> {
        let checked = objects.into_iter().map(|(r, m)| CheckedData::new(r, m)).collect::<Result<_>>()?;
        Self::from_tables(checked, Self::symbol_table(symbols)?, |_| false)
    }

    fn symbol_table(symbols: impl IntoIterator<Item = (Id, PoolSymDesc)>) -> Result<BTreeMap<Id, PoolSymDesc>> {
        let mut count = 0;
        let table: BTreeMap<_, _> = symbols.into_iter().inspect(|_| count += 1).collect();
        require(table.len() == count, "duplicate symbol")?;
        Ok(table)
    }

    fn prepare<'s>(objects: &[CheckedData<'a>], symbols: impl Iterator<Item = (Id, &'s PoolSymDesc)>, prior: &BakedRefs)
        -> Result<(crate::fxhash::HashMap<Id, usize>, Vec<bool>, TlsBindings)> {
        let (positions, mut private) = Self::positions(objects)?;
        let mut tls = TlsBindings::default();
        Self::check_symbols(objects, &positions, symbols, prior, |i| private[i] = true, |key, t| tls.insert(key, t))?;
        Ok((positions, private, tls))
    }

    /// Where each object is, and whether its own kind makes it private.
    fn positions(objects: &[CheckedData<'a>]) -> Result<(crate::fxhash::HashMap<Id, usize>, Vec<bool>)> {
        let count = objects.len();
        let mut positions = crate::fxhash::HashMap::with_capacity_and_hasher(count, Default::default());
        let mut private = Vec::with_capacity(count);
        for (i, (rec, _)) in objects.iter().map(CheckedData::parts).enumerate() {
            private.push(!matches!(rec.kind, DataKind::Rodata | DataKind::Vtable));
            require(positions.insert(rec.data_id, i).is_none(), "duplicate object")?;
        }
        Ok((positions, private))
    }

    /// Checks each descriptor against the storage it names. Gives `copied` the objects a domain
    /// copies and `tls` the thread-locals, whose order only all the symbols together decide.
    fn check_symbols<'s>(objects: &[CheckedData<'a>], positions: &crate::fxhash::HashMap<Id, usize>,
        symbols: impl Iterator<Item = (Id, &'s PoolSymDesc)>, prior: &BakedRefs, mut copied: impl FnMut(usize),
        mut tls: impl FnMut(Id, &'s Tls) -> Result<()>) -> Result<()> {
        use PoolSymDesc::*;
        let object = |id: &Id| positions.get(id).map(|&i| objects[i].parts());
        for (key, desc) in symbols {
            require(!key.is_zero(), "reserved symbol")?;
            if let Some(old) = desc.storage().and_then(|id| prior.get(&id)) {
                let row = old.row;
                require(!positions.contains_key(&row.data_id), "resubmitted baked data")?;
                let rw = row.slab == FastDataReloc::RW;
                match desc {
                    ThreadLocal(t) => {
                        require(rw && row.size == u64::from(t.size) && row.align == t.align, "baked TLS initializer")?;
                        tls(key, t)?;
                    }
                    Made(_) => require(old.vtable, "baked vtable")?,
                    Rw(_) | Static(_) | StaticAddr(_) => require(rw, "baked domain storage")?,
                    Data(_) => {}
                    _ => return Err(invalid("baked descriptor")),
                }
                continue;
            }
            if let Some(target) = desc.object() {
                let (_, meta) = object(&target).ok_or(invalid("missing initializer"))?;
                require(matches!((desc, meta.owner),
                    (Data(_), Owner::Content | Owner::Named | Owner::MadeVtable | Owner::Allocation)
                    | (Static(_) | StaticAddr(_), Owner::Static)
                    | (Rw(_), Owner::Allocation)) || meta.const_copy(desc), "storage identity")?;
                if matches!(desc, Rw(_)) { copied(positions[&target]); }
            }
            match desc {
                ThreadLocal(t) => {
                    let (rec, _) = object(&t.initializer).ok_or(invalid("missing TLS initializer"))?;
                    require(matches!(rec.kind, DataKind::Tls | DataKind::TlsBss)
                        && rec.size == u64::from(t.size) && rec.align == t.align
                        && rec.kind.zero_filled() == t.first_use.is_none(), "TLS initializer")?;
                    tls(key, t)?;
                }
                Made(v) => require(object(v).and_then(|(_, m)| m.vtable.as_ref())
                    .is_some_and(|vt| vt.made == key), "made cell association")?,
                _ => {}
            }
        }
        Ok(())
    }

    fn check_edges(rec: &DataRecord<'_>, meta: &DataMeta, templates: &BTreeSet<Id>, used: &mut Vec<bool>,
        mut visit: impl FnMut(Id, RelocRole, bool) -> Result<()>) -> Result<()> {
        if meta.owner == Owner::ThreadLocal { require(templates.contains(&rec.data_id), "unbound TLS")?; }
        used.clear();
        used.resize(rec.syms.len(), false);
        for patch in rec.relocs.iter() {
            let local = patch.local as usize;
            let key = rec.syms.get(local).ok_or(invalid("missing local"))?;
            let first = !std::mem::replace(&mut used[local], true);
            if key == SELF_SYM {
                require(patch.role == RelocRole::Sym, "self pointer")?;
            } else {
                visit(key, patch.role, first)?;
            }
        }
        require(used.iter().all(|v| *v), "unused initializer symbol")
    }

    /// Publication has just validated each descriptor in PoolSymDesc::encode.
    /// Use that same sorted slice for edge checks without building a receiver table.
    pub(super) fn check_publication(objects: &[CheckedData<'a>], symbols: &[(Id, PoolSymDesc)], prior: &BakedRefs) -> Result<()> {
        require(symbols.windows(2).all(|p| p[0].0 < p[1].0), "duplicate symbol")?;
        let (positions, _) = Self::positions(objects)?;
        let found = super::pool_pack::map_chunks(symbols, |part| {
            let mut found = Vec::new();
            Self::check_symbols(objects, &positions, part.iter().map(|(key, desc)| (*key, desc)), prior, |_| {},
                |key, t| { found.push((key, t)); Ok(()) })?;
            Ok::<_, WireError>(found)
        })?;
        let mut tls = TlsBindings::default();
        for (key, t) in found.into_iter().flatten() { tls.insert(key, t)?; }
        let symbol = |key: &Id| symbols.binary_search_by(|s| s.0.cmp(key)).ok().map(|i| &symbols[i].1);
        let check = |part: &[CheckedData<'_>]| {
            let mut used = Vec::new();
            for (rec, meta) in part.iter().map(CheckedData::parts) {
                Self::check_edges(rec, meta, &tls.templates, &mut used, |key, role, _| {
                    symbol(&key).ok_or(invalid("missing data symbol"))?.check_role(role)
                })?;
                Self::check_vtable(rec, meta, prior, symbol, |id| objects[positions[id]].record.kind)?;
            }
            Ok::<_, WireError>(())
        };
        if std::mem::size_of_val(objects) <= relax_pool_wire::fast::BLOCK_SIZE {
            return check(objects);
        }
        let per = objects.len().div_ceil(super::pool_pack::pack_workers());
        crate::pool::scope(|scope| {
            let mut parts = objects.chunks(per);
            let first = parts.next().unwrap_or_default();
            let jobs: Vec<_> = parts.map(|part| scope.spawn(move || check(part))).collect();
            check(first)?;
            for job in jobs { job.join().map_err(|_| invalid("initializer edge worker"))??; }
            Ok(())
        })
    }

    /// Keep a single ordered copy of the validated launch records and
    /// descriptors, including their names and relocation tables.
    pub(crate) fn from_tables(objects: Vec<CheckedData<'a>>, symbols: BTreeMap<Id, PoolSymDesc>,
        direct_slot: impl Fn(&Id) -> bool) -> Result<Self> {
        Self::with_prior(objects, symbols, direct_slot, &BakedRefs::default())
    }

    fn with_prior(mut objects: Vec<CheckedData<'a>>, symbols: BTreeMap<Id, PoolSymDesc>,
        direct_slot: impl Fn(&Id) -> bool, prior: &BakedRefs) -> Result<Self> {
        use std::collections::btree_map::Entry;
        use PoolSymDesc::*;
        if !objects.is_sorted_by_key(|o| o.record.data_id) { objects.sort_unstable_by_key(|o| o.record.data_id); }
        for desc in symbols.values() { desc.validate()?; }
        let (positions, private, tls) = Self::prepare(&objects, symbols.iter().map(|(&key, desc)| (key, desc)), prior)?;
        let mut graph = Self { objects, symbols, positions, private, tls: tls.order };
        let count = graph.objects.len();
        let mut parents = vec![Vec::new(); count];
        let mut used = Vec::new();
        for (i, (rec, meta)) in graph.objects.iter().map(CheckedData::parts).enumerate() {
            Self::check_edges(rec, meta, &tls.templates, &mut used, |key, role, first| {
                // Fast images omit a self thunk's descriptor. Resolve it
                // only at a callable patch with a checked direct binding.
                let desc = match graph.symbols.entry(key) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) if role != RelocRole::Sym && !key.is_zero() && direct_slot(&key) =>
                        entry.insert(Thunk(key)),
                    Entry::Vacant(_) => return Err(invalid("missing data symbol")),
                };
                desc.check_role(role)?;
                if first && !graph.private[i] {
                    if let Some(target) = desc.object() {
                        if let Some(old) = prior.get(&target) {
                            graph.private[i] = old.row.slab == FastDataReloc::RW;
                        } else { parents[graph.positions[&target]].push(i); }
                    }
                }
                Ok(())
            })?;
            Self::check_vtable(rec, meta, prior, |key| graph.symbols.get(key), |id| graph.objects[graph.positions[id]].record.kind)?;
        }
        let mut work: Vec<_> = (0..count).filter(|&i| graph.private[i]).collect();
        while let Some(target) = work.pop() {
            for &user in &parents[target] {
                if !std::mem::replace(&mut graph.private[user], true) { work.push(user); }
            }
        }
        Ok(graph)
    }

    pub(crate) fn records(&self) -> &[CheckedData<'a>] { &self.objects }
    pub(crate) fn object_index(&self, id: &Id) -> Result<usize> {
        self.positions.get(id).copied().ok_or(invalid("missing initializer"))
    }
    pub(crate) fn symbols(&self) -> &BTreeMap<Id, PoolSymDesc> { &self.symbols }
    pub(crate) fn into_tables(self) -> (Vec<CheckedData<'a>>, BTreeMap<Id, PoolSymDesc>) { (self.objects, self.symbols) }

    /// The word index is the slot ordinal. The same patches that produce
    /// the pointers identify drop, methods and supertables, including holes.
    fn check_vtable<'s>(rec: &DataRecord<'_>, meta: &DataMeta, prior: &BakedRefs, symbol: impl Fn(&Id) -> Option<&'s PoolSymDesc>,
        kind: impl Fn(&Id) -> DataKind) -> Result<()> {
        let Some(v) = &meta.vtable else { return Ok(()) };
        require(symbol(&v.made) == Some(&PoolSymDesc::Made(rec.data_id)), "vtable made cell")?;
        let word = |at| u64::from_le_bytes(rec.init[at..at + 8].try_into().unwrap());
        let align = word(16);
        require(align.is_power_of_two() && word(8) % align == 0, "concrete layout")?;
        let mut patches = rec.relocs.iter().peekable();
        for at in (0..rec.init.len()).step_by(8) {
            if matches!(at, 8 | 16) { continue; }
            let Some(p) = patches.next_if(|p| p.off as usize == at) else {
                require(word(at) == 0, "unattributed vtable slot")?;
                continue;
            };
            require(p.field == RelocField::Pool64 && p.addend == 0, "vtable pointer")?;
            let key = rec.syms.get(p.local as usize).ok_or(invalid("vtable symbol"))?;
            match symbol(&key) {
                Some(PoolSymDesc::Thunk(_)) if p.role == RelocRole::Thunk => {}
                Some(PoolSymDesc::Data(target)) if at > 16 && p.role == RelocRole::Sym
                    && prior.get(target).map_or_else(|| kind(target) == DataKind::Vtable, |r| r.vtable) => {}
                _ => return Err(invalid("vtable target")),
            }
        }
        require(patches.next().is_none(), "vtable slot order")
    }
}

#[derive(Debug)]
pub struct Image {
    pub address: u64,
    pub size: u64,
    pub align: u32,
    /// The live pointer map can be explicit even for a typed initializer.
    pub(crate) provenance: Provenance,
    /// Empty for BSS. Mapped launches also omit unstaged immutable bytes.
    pub bytes: Vec<u8>,
}

type ImageRow = (Option<u32>, Id, Image);

fn image_index(images: &[ImageRow], domain: u32, object: Id) -> Option<usize> {
    let i = images.partition_point(|(d, id, _)| *id < object || *id == object && d.is_some_and(|n| n < domain));
    let (d, id, _) = images.get(i)?;
    (*id == object && d.is_none_or(|n| n == domain)).then_some(i)
}

/// Demand reads one identity at a time. Binary search only authenticates
/// the probed blocks. Only successful lookups retain an address and extent.
enum ImageTable {
    Owned(Vec<ImageRow>),
    Mapped {
        head: DataHead,
        bases: [u64; 2],
        dom0: u64,
        read: Box<dyn Fn(usize) -> Result<FastDataMap> + Send + Sync>,
        groups: Box<[OnceLock<Box<[OnceLock<ImageRow>]>>]>,
        /// By row, the addresses of a launch from slabs, whose objects are not in the image's order.
        at: Box<[u64]>,
    },
}

impl ImageTable {
    const GROUP: usize = STREAM_BLOCK as usize / FastDataMap::LEN;

    fn len(&self) -> usize {
        match self {
            Self::Owned(rows) => rows.len(),
            Self::Mapped { head, .. } => head.data_map_count as usize,
        }
    }

    fn row(&self, idx: usize) -> Result<&ImageRow> {
        if let Some(row) = self.cached(idx) { return Ok(row); }
        let Self::Mapped { head, bases, groups, read, at, .. } = self else {
            return Err(invalid("image index"));
        };
        require(idx < self.len(), "image index")?;
        let group = &groups[idx / Self::GROUP];
        let _kept = crate::zone_alloc::kept();
        let entries = group.get_or_init(|| {
            let n = Self::GROUP.min(self.len() - idx / Self::GROUP * Self::GROUP);
            (0..n).map(|_| OnceLock::new()).collect()
        });
        let cell = &entries[idx % Self::GROUP];
        if let Some(row) = cell.get() { return Ok(row); }
        let row = read(idx)?;
        row.validate(head)?;
        let address = match at.get(idx) {
            Some(&at) => at,
            None => bases[row.slab as usize].checked_add(row.offset.into()).ok_or(invalid("image address"))?,
        };
        let domain = (row.slab == FastDataReloc::RW).then_some(0);
        let provenance = Provenance::read(&mut WireReader::new(&[row.provenance as u8]))?;
        let image = Image { address, size: row.size, align: row.align, provenance, bytes: Vec::new() };
        Ok(cell.get_or_init(|| (domain, row.data_id, image)))
    }

    fn cached(&self, idx: usize) -> Option<&ImageRow> {
        match self {
            Self::Owned(rows) => rows.get(idx),
            Self::Mapped { groups, .. } => groups.get(idx / Self::GROUP)?.get()?.get(idx % Self::GROUP)?.get(),
        }
    }

    fn index(&self, domain: u32, object: Id) -> Result<usize> {
        self.find(domain, object)?.ok_or(invalid("missing data image"))
    }

    fn find(&self, domain: u32, object: Id) -> Result<Option<usize>> {
        let read = match self {
            Self::Owned(rows) => return Ok(image_index(rows, domain, object)),
            Self::Mapped { read, .. } => read,
        };
        let (mut lo, mut hi) = (0, self.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let key = if let Some(row) = self.cached(mid) { row.1 } else { read(mid)?.data_id };
            match key.cmp(&object) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => {
                    let (d, key, _) = self.row(mid)?;
                    require(*key == object && d.is_none_or(|n| n == domain), "data image domain")?;
                    return Ok(Some(mid));
                }
            }
        }
        Ok(None)
    }
}

/// A body's data edges in the exact layout used for relocation. The table
/// owns the checked identities and becomes immutable on the first binding.
#[derive(Default)]
pub struct ImageRefs {
    table: Option<Arc<ImageTable>>,
    indices: Vec<usize>,
}

impl ImageRefs {
    pub(crate) fn bind(&mut self, layout: Option<&DomainRehomer>, domain: u32, id: Id) -> Result<u64> {
        let layout = layout.ok_or(invalid("missing image layout"))?;
        let index = layout.images.index(domain, id)?;
        self.bind_at(Some(layout), domain, index, id)
    }

    /// A sealed relocation carries the data-map ordinal. Authenticate the
    /// selected row against this layout before retaining the edge.
    pub(crate) fn bind_at(&mut self, layout: Option<&DomainRehomer>, domain: u32, index: usize, id: Id) -> Result<u64> {
        let layout = layout.ok_or(invalid("missing image layout"))?;
        let (owner, key, image) = layout.images.row(index)?;
        require(*key == id && owner.is_none_or(|n| n == domain), "data image identity")?;
        let table = self.table.get_or_insert_with(|| layout.images.clone());
        require(Arc::ptr_eq(table, &layout.images), "mixed image layouts")?;
        self.indices.push(index);
        Ok(image.address)
    }

    pub(crate) fn valid(&self, layout: Option<&DomainRehomer>, domain: u32) -> bool {
        let Some(table) = &self.table else { return self.indices.is_empty() };
        layout.is_some_and(|g| Arc::ptr_eq(table, &g.images))
            && self.indices.iter().all(|&i| table.cached(i).is_some_and(|(d, _, _)| d.is_none_or(|n| n == domain)))
    }

    pub(crate) fn ids(&self) -> impl Iterator<Item = Id> + '_ {
        self.table.iter().flat_map(move |table| self.indices.iter().map(move |&i| table.cached(i).expect("bound image").1))
    }
}

/// An initializer takes an object's absolute address in its own domain.
/// The same symbol in shared code can instead be an offset or have no
/// near address. Resolve the checked object ordinal once for both uses.
#[derive(Clone, Copy)]
enum Binding {
    External(Local),
    Object { index: usize, code: Option<Local> },
}

/// A placed Rw symbol alone cannot distinguish a writable allocation from
/// a domain copy of a constant. Keep the checked shape and symbolic edges,
/// leaving the original initialized bytes in Syms.
pub(crate) struct PrivateInitializer {
    pub sym: u32,
    pub meta: DataMeta,
    pub kind: DataKind,
    pub align: u32,
    pub pointers: Range<usize>,
}

#[derive(Default)]
pub(crate) struct PrivateInitializers {
    pub objects: Vec<PrivateInitializer>,
    pub pointers: Vec<(u32, Pointer)>,
    /// Static and TLS pointer sites whose target was placed as Rw.
    pub targets: Vec<((Id, u32), Id)>,
}

/// The publisher computes the domain closure and flattens symbolic edges once.
/// Only initialized bytes travel in the image. Offsets in the map include BSS.
pub(crate) struct BakedData {
    ro: Vec<u8>,
    rw: Vec<u8>,
    rw_total_len: u64,
    align: u32,
    relocs: Vec<FastDataReloc>,
    map: Vec<FastDataMap>,
}

impl BakedData {
    fn place(&mut self, slab: u32, align: u32, size: u64, init: Option<&[u8]>) -> Result<u32> {
        let private = slab == FastDataReloc::RW;
        let cursor = if private { self.rw_total_len } else { self.ro.len() as u64 };
        let start = cursor.checked_next_multiple_of(u64::from(align)).ok_or(invalid("image alignment"))?;
        // Distinct addresses for ZSTs and space for a one-past pointer or TLS first-use flag.
        let end = start.checked_add(size).and_then(|n| n.checked_add(1)).ok_or(invalid("image extent"))?;
        let offset = u32::try_from(start).map_err(|_| invalid("image offset"))?;
        if let Some(init) = init {
            let out = if private { &mut self.rw } else { &mut self.ro };
            let n = to_usize(end, "image extent")?;
            out.try_reserve(n - out.len()).map_err(|_| WireError::NoRoom { at: out.len(), need: n - out.len() })?;
            out.resize(offset as usize, 0);
            out.extend_from_slice(init);
            out.push(0);
        }
        if private { self.rw_total_len = end; }
        self.align = self.align.max(align);
        Ok(offset)
    }

    pub(super) fn from_records<'r, 'm>(records: impl IntoIterator<Item = (DataRecord<'r>, &'m [u8])>,
        symbols: BTreeMap<Id, PoolSymDesc>, slot: impl Fn(&Id) -> Option<u32>, import: impl Fn(&Id) -> Option<u32>,
        prior: Option<(&super::pool_index::MappedImage, &BakedRefs)>) -> Result<Self> {
        let mut objects = Vec::new();
        let mut digests = crate::fxhash::HashMap::default();
        for (record, payload) in records {
            let (digest, metadata) = payload.split_at_checked(Id::LEN).ok_or(invalid("data proof"))?;
            let digest = Id(digest.try_into().unwrap());
            require(record.digest(&WireSha)? == digest, "initializer digest")?;
            let meta = DataMeta::decode_for_verified_record(metadata, &record)?;
            require(digests.insert(record.data_id, digest).is_none(), "duplicate initializer")?;
            objects.push(CheckedData { record, meta });
        }
        let empty = BakedRefs::default();
        let base = prior.map_or(&empty, |(_, refs)| refs);
        let graph = DataGraph::with_prior(objects, symbols, |key| slot(key).is_some(), base)?;
        let mut edges = Vec::new();
        let mut result = Self { ro: Vec::new(), rw: Vec::new(), rw_total_len: 0, align: 1, relocs: Vec::new(),
            map: vec![FastDataMap::default(); graph.objects.len()] };
        for bss in [false, true] {
            for (i, (rec, meta)) in graph.objects.iter().map(CheckedData::parts).enumerate() {
                if rec.kind.zero_filled() != bss { continue; }
                let private = graph.private[i];
                require(!private || meta.vtable.is_none(), "domain-dependent vtable")?;
                let slab = u32::from(private);
                let offset = result.place(slab, rec.align, rec.size, (!bss).then_some(rec.init))?;
                result.map[i] = FastDataMap { data_id: rec.data_id, init_digest: digests[&rec.data_id], slab,
                    offset, size: rec.size, align: rec.align, provenance: meta.provenance as u32 };
            }
        }
        for (i, checked) in graph.objects.iter().enumerate() {
            let rec = &checked.record;
            let dst = result.map[i];
            for p in rec.relocs.iter() {
                require(p.field == RelocField::Pool64, "image pointer width")?;
                let key = rec.syms.get(p.local as usize).ok_or(invalid("image local"))?;
                let this = PoolSymDesc::Data(rec.data_id);
                let desc = if key == SELF_SYM { &this }
                    else { graph.symbols.get(&key).ok_or(invalid("image descriptor"))? };
                let (target_kind, target_idx) = if let Some(target) = desc.object() {
                    let within = u64::try_from(p.addend).map_err(|_| invalid("image pointer before object"))?;
                    if let Some(old) = base.get(&target) {
                        require(within <= old.row.size && (dst.slab != 0 || old.row.slab == 0), "baked pointer target")?;
                        edges.push((rec.data_id, p.off, target, within));
                        continue;
                    }
                    let loc = result.map[graph.object_index(&target)?];
                    require(within <= loc.size && (dst.slab != 0 || loc.slab == 0), "image pointer target")?;
                    let at = u64::from(loc.offset).checked_add(within).and_then(|n| u32::try_from(n).ok())
                        .ok_or(invalid("image pointer offset"))?;
                    (loc.slab, at)
                } else {
                    require(p.addend == 0, "external image addend")?;
                    match desc {
                        PoolSymDesc::Thunk(sym) if p.role == RelocRole::Thunk =>
                            (FastDataReloc::SLOT, slot(sym).ok_or(invalid("image thunk"))?),
                        PoolSymDesc::Foreign(_) | PoolSymDesc::Missing(_) =>
                            (FastDataReloc::IMPORT, import(&key).ok_or(invalid("image import"))?),
                        _ => return Err(invalid("image relocation target")),
                    }
                };
                let dst_off = dst.offset.checked_add(p.off).ok_or(invalid("image patch offset"))?;
                result.relocs.push(FastDataReloc { dst_slab: dst.slab, dst_off, target_kind, target_idx });
            }
        }
        if let Some((image, _)) = prior { result.inherit(image, slot, import)?; }
        // The resolver has fixed both sets of offsets. Link new objects
        // referring to existing storage without ever reading the live values.
        if !edges.is_empty() {
            let at = |id, add: u64| {
                let i = result.map.binary_search_by_key(&id, |m| m.data_id).map_err(|_| invalid("baked pointer"))?;
                let row = result.map[i];
                let off = u64::from(row.offset).checked_add(add).and_then(|n| u32::try_from(n).ok()).ok_or(invalid("baked offset"))?;
                Ok::<_, WireError>((row.slab, off))
            };
            for (id, off, target, within) in edges {
                let (dst_slab, dst_off) = at(id, off.into())?;
                let (target_kind, target_idx) = at(target, within)?;
                result.relocs.push(FastDataReloc { dst_slab, dst_off, target_kind, target_idx });
            }
        }
        result.relocs.sort_unstable_by_key(|r| (r.dst_slab, r.dst_off));
        Ok(result)
    }

    /// Merge two closed initializer graphs. Only the prior graph still uses
    /// the incumbent's code and import ordinals. Both use local slab offsets.
    fn inherit(&mut self, prior: &super::pool_index::MappedImage,
        slot: impl Fn(&Id) -> Option<u32>, import: impl Fn(&Id) -> Option<u32>) -> Result<()> {
        use relax_pool_wire::fast::FastRows;
        let map_len = prior.columns()?.data_map.stored_len();
        let head = DataSlabs::open(&prior.columns()?.data, &prior.launch()?.head, map_len)?.head;
        let bytes = prior.columns()?.data.read(0, prior.columns()?.data.table(&WireSha)?.head.raw_len, &WireSha)?;
        let mut r = WireReader::new(&bytes);
        r.take(DataHead::LEN)?;
        let ro = r.take(to_usize(head.ro_len, "image ro")?)?;
        let rw = r.take(to_usize(head.rw_init_len, "image rw")?)?;
        let padding = to_usize(head.relocs_off()?, "image relocation offset")? - r.position();
        require(r.take(padding)?.iter().all(|&b| b == 0), "image padding")?;
        let patches = FastRows::<FastDataReloc>::decode(r.take(r.remaining())?)?;
        let rows = FastRows::<FastDataMap>::decode(prior.columns()?.data_map.range(0..map_len, &WireSha)?)?;

        // Join in identity order. Keep the inverse address indexes separate:
        // the same address can refer to unrelated objects in the two inputs.
        let mut old = rows.iter();
        let mut incoming = self.map.iter().copied();
        let mut next = [old.next().transpose()?, incoming.next()];
        let slabs = [[ro, rw], [&self.ro[..], &self.rw[..]]];
        let mut spans = [Vec::with_capacity(rows.len()), Vec::with_capacity(self.map.len())];
        let mut result = Self { ro: Vec::new(), rw: Vec::new(), rw_total_len: 0, align: 1, relocs: Vec::new(), map: Vec::new() };
        let mut initializers = Vec::new();
        let mut last = Id::ZERO;
        while let Some(id) = next.iter().flatten().map(|m| m.data_id).min() {
            require(last < id, "image data order")?;
            last = id;
            let mut selected = None;
            let mut duplicate = false;
            for i in 0..2 {
                let Some(mut m) = next[i].filter(|m| m.data_id == id) else { continue };
                if i == 0 {
                    m.validate(&head)?;
                    next[i] = old.next().transpose()?;
                } else {
                    next[i] = incoming.next();
                }
                let data = slabs[i][m.slab as usize];
                let end = u64::from(m.offset).checked_add(m.size).ok_or(invalid("image data extent"))?;
                let init = if m.slab == FastDataReloc::RW && m.offset as usize >= data.len() { None } else {
                    Some(data.get(m.offset as usize..to_usize(end, "image data extent")?).ok_or(invalid("image data extent"))?)
                };
                spans[i].push((m.slab, m.offset, end, result.map.len()));
                m.offset = 0;
                if let Some(other) = selected {
                    require(other == (m, init), "conflicting image initializer")?;
                    duplicate = true;
                }
                selected = Some((m, init));
            }
            let (m, init) = selected.ok_or(invalid("image initializer"))?;
            result.map.push(m);
            initializers.push((init, duplicate));
        }
        for index in &mut spans {
            index.sort_unstable();
            for pair in index.windows(2) {
                let (a, b) = (pair[0], pair[1]);
                require(a.0 != b.0 || a.1 < b.1 && a.2 <= u64::from(b.1), "image data overlap")?;
            }
        }
        for bss in [false, true] {
            for (i, &(init, _)) in initializers.iter().enumerate() {
                if init.is_none() != bss { continue; }
                let m = result.map[i];
                result.map[i].offset = result.place(m.slab, m.align, m.size, init)?;
            }
        }

        // A target may be interior or exactly one past its object. A patch
        // destination must instead fit the full pointer in initialized data.
        let mut shared = [Vec::new(), Vec::new()];
        let mut last_patch = None;
        let imports = u32::try_from(prior.boot.imports.len()).map_err(|_| invalid("image imports"))?;
        let inputs = patches.iter().map(|r| (0usize, r)).chain(self.relocs.iter().map(|&r| (1, Ok(r))));
        for (i, patch) in inputs {
            let mut p = patch?;
            if i == 0 {
                p.validate(&head, prior.total_syms(), imports)?;
                require(last_patch.is_none_or(|end| end <= (p.dst_slab, u64::from(p.dst_off))), "image patch order")?;
                last_patch = Some((p.dst_slab, u64::from(p.dst_off) + 8));
            }
            let rebase = |slab: u32, off: u32, width: u64| {
                let n = spans[i].partition_point(|s| (s.0, s.1) <= (slab, off));
                let &(kind, start, end, row) = spans[i][..n].last().ok_or(invalid("image pointer object"))?;
                require(kind == slab && u64::from(off) + width <= end, "image pointer extent")?;
                let at = result.map[row].offset.checked_add(off - start).ok_or(invalid("image pointer offset"))?;
                Ok::<_, WireError>((row, at))
            };
            let (row, dst) = rebase(p.dst_slab, p.dst_off, 8)?;
            p.dst_off = dst;
            let data = if p.dst_slab == FastDataReloc::RO { &result.ro } else { &result.rw };
            require(data.get(dst as usize..).is_some_and(|s| s.starts_with(&[0; 8])), "image pointer placeholder")?;
            p.target_idx = match p.target_kind {
                FastDataReloc::RO | FastDataReloc::RW => rebase(p.target_kind, p.target_idx, 0)?.1,
                _ if i != 0 => p.target_idx,
                FastDataReloc::SLOT => slot(&prior.digest(p.target_idx)?.sym).ok_or(invalid("image thunk"))?,
                FastDataReloc::IMPORT => import(&prior.boot.imports[p.target_idx as usize].0).ok_or(invalid("image import"))?,
                _ => return Err(invalid("image relocation target")),
            };
            if initializers[row].1 { shared[i].push(p); } else { result.relocs.push(p); }
        }
        let order = |p: &FastDataReloc| (p.dst_slab, p.dst_off);
        for patches in &mut shared { patches.sort_unstable_by_key(order); }
        require(shared[0] == shared[1], "conflicting image relocations")?;
        result.relocs.append(&mut shared[0]);
        result.relocs.sort_unstable_by_key(order);
        *self = result;
        Ok(())
    }

    pub(crate) fn image(&self) -> FastDataImage<'_> {
        FastDataImage { ro: &self.ro, rw_init: &self.rw, rw_total_len: self.rw_total_len, align: self.align,
            relocs: &self.relocs, map: &self.map }
    }
}

/// An image's data as separate objects, for a writer that places them again.
pub(super) struct ImageObjects {
    /// By identity.
    pub rows: Vec<FastDataMap>,
    slabs: [Vec<u8>; 2],
    /// Ascending by destination.
    patches: Vec<FastDataReloc>,
    /// Slab and offset of each row, ascending, with its index.
    starts: Vec<(u32, u32, u32)>,
}

impl ImageObjects {
    pub(super) fn read(image: &super::pool_index::MappedImage) -> Result<Self> {
        use relax_pool_wire::fast::FastRows;
        let map_len = image.columns()?.data_map.stored_len();
        let head = DataSlabs::open(&image.columns()?.data, &image.launch()?.head, map_len)?.head;
        let bytes = image.columns()?.data.read(0, image.columns()?.data.table(&WireSha)?.head.raw_len, &WireSha)?;
        let mut r = WireReader::new(&bytes);
        r.take(DataHead::LEN)?;
        let ro = r.take(to_usize(head.ro_len, "image ro")?)?.to_vec();
        let rw = r.take(to_usize(head.rw_init_len, "image rw")?)?.to_vec();
        r.take(to_usize(head.relocs_off()?, "image relocation offset")?.checked_sub(r.position()).ok_or(invalid("image relocation offset"))?)?;
        let patches = FastRows::<FastDataReloc>::decode(r.take(r.remaining())?)?.iter().collect::<Result<Vec<_>>>()?;
        require(patches.is_sorted_by_key(|p| (p.dst_slab, p.dst_off)), "image patch order")?;
        let rows = FastRows::<FastDataMap>::decode(image.columns()?.data_map.range(0..map_len, &WireSha)?)?.iter().collect::<Result<Vec<_>>>()?;
        for row in &rows { row.validate(&head)?; }
        let mut starts: Vec<_> = rows.iter().enumerate().map(|(i, r)| (r.slab, r.offset, i as u32)).collect();
        starts.sort_unstable();
        Ok(Self { rows, slabs: [ro, rw], patches, starts })
    }

    /// The object's initial bytes, None for one that starts as zeros.
    pub(super) fn init(&self, row: &FastDataMap) -> Result<Option<&[u8]>> {
        let slab = &self.slabs[row.slab as usize];
        if row.slab == FastDataReloc::RW && row.offset as usize >= slab.len() { return Ok(None); }
        let end = to_usize(u64::from(row.offset) + row.size, "image data extent")?;
        slab.get(row.offset as usize..end).map(Some).ok_or(invalid("image data extent"))
    }

    /// The object a pointer into a slab belongs to. Its end counts as inside.
    pub(super) fn at(&self, slab: u32, off: u32) -> Result<&FastDataMap> {
        let n = self.starts.partition_point(|s| (s.0, s.1) <= (slab, off));
        let row = n.checked_sub(1).map(|n| &self.rows[self.starts[n].2 as usize]).filter(|r| r.slab == slab && u64::from(off - r.offset) <= r.size);
        row.ok_or(invalid("image pointer object"))
    }

    /// The pointers in an object.
    pub(super) fn patches(&self, row: &FastDataMap) -> &[FastDataReloc] {
        let from = |off: u64| self.patches.partition_point(|p| (p.dst_slab, u64::from(p.dst_off)) < (row.slab, off));
        &self.patches[from(row.offset.into())..from(u64::from(row.offset) + row.size)]
    }
}

pub(crate) fn data_map_row(map: &VerifiedBlocks<'_>, index: usize) -> Result<FastDataMap> {
    let at = index.checked_mul(FastDataMap::LEN).ok_or(invalid("data map index"))?;
    let end = at.checked_add(FastDataMap::LEN).ok_or(invalid("data map row"))?;
    FastDataMap::decode(map.range(at..end, &WireSha)?)
}

/// Authenticated layout before allocation, then the bases of the private
/// receiver slabs. No publication is possible until all workers succeed.
pub(crate) struct DataSlabs {
    pub head: DataHead,
    bases: Option<[u64; 2]>,
}

impl DataSlabs {
    /// The slabs of a page or of an app of a release archive.
    pub(crate) fn of(image: &super::pool_index::MappedImage) -> Result<Self> {
        if let Some(app) = image.archive() { return Ok(Self { head: app.data_head(), bases: None }); }
        let c = image.columns()?;
        Self::open(&c.data, &image.launch()?.head, c.data_map.stored_len())
    }

    /// Writes both slabs, with every pointer in them final.
    pub(crate) fn fill(&mut self, image: &super::pool_index::MappedImage, ro: &mut [u8], rw: &mut [u8],
        callable: impl Fn(u32) -> u64 + Sync, imports: &[u64], workers: usize) -> Result<()> {
        let Some(app) = image.archive() else {
            return self.materialize(&image.columns()?.data, ro, rw, image.total_syms(), callable, imports, workers);
        };
        self.bases = None;
        let bases = [ro.as_ptr() as u64, rw.as_ptr() as u64];
        for (addr, len) in bases.into_iter().zip([ro.len(), rw.len()]) {
            require(len == 0 || addr % u64::from(self.head.align) == 0, "data image address")?;
        }
        app.fill(ro, rw, bases, callable, imports, workers)?;
        self.bases = Some(bases);
        Ok(())
    }

    pub(crate) fn open(image: &VerifiedBlocks<'_>, launch: &LaunchHead, map_len: usize) -> Result<Self> {
        let table = image.table(&WireSha)?;
        require(table.head.block_raw == STREAM_BLOCK, "data image block size")?;
        let head = DataHead::decode(&image.read(0, DataHead::LEN as u64, &WireSha)?)?;
        head.validate(launch.ro_len, launch.rw_len, table.head.raw_len, map_len as u64)?;
        Ok(Self { head, bases: None })
    }

    pub(crate) fn materialize(&mut self, image: &VerifiedBlocks<'_>, ro: &mut [u8], rw: &mut [u8], slots: u32,
        callable: impl Fn(u32) -> u64 + Sync, imports: &[u64], workers: usize) -> Result<()> {
        self.bases = None;
        let bases = [ro.as_ptr() as u64, rw.as_ptr() as u64];
        let head = self.head;
        let table = image.table(&WireSha)?;
        require(table.head.block_raw == STREAM_BLOCK, "data image block size")?;
        head.validate(ro.len() as u64, rw.len() as u64, table.head.raw_len, u64::from(head.data_map_count) * FastDataMap::LEN as u64)?;
        for (addr, len) in bases.into_iter().zip([ro.len(), rw.len()]) {
            require(len == 0 || addr % u64::from(head.align) == 0, "data image address")?;
        }
        let rw_init = head.rw_init_len as usize;
        let raw_len = to_usize(table.head.raw_len, "image length")?;
        let reloc_start = to_usize(head.relocs_off()?, "image relocation offset")?;
        let mut patches = Vec::new();
        let bytes = raw_len - reloc_start;
        patches.try_reserve_exact(bytes).map_err(|_| WireError::NoRoom { at: 0, need: bytes })?;
        patches.resize(bytes, 0);
        rw[rw_init..].fill(0);

        // Split each output once. Only blocks crossing one of the boundaries
        // need a scratch copy. All other blocks decode into their final slab.
        let mut header = [0; DataHead::LEN];
        let mut padding = [0; FastDataReloc::LEN];
        let pad_len = reloc_start - DataHead::LEN - ro.len() - rw_init;
        let mut regions = [&mut header[..], &mut *ro, &mut rw[..rw_init], &mut padding[..pad_len], &mut patches[..]];
        let mut blocks = Vec::with_capacity(table.head.block_count as usize);
        for i in 0..table.head.block_count {
            let mut left = table.head.raw_of(i)? as usize;
            let slices = regions.each_mut().map(|region| {
                let n = region.len().min(left);
                left -= n;
                let (out, rest) = std::mem::take(region).split_at_mut(n);
                *region = rest;
                out
            });
            require(left == 0, "data image block extent")?;
            blocks.push(slices);
        }
        let workers = workers.max(1);
        let per = blocks.len().div_ceil(workers);
        let decode = |first: usize, blocks: &mut [[&mut [u8]; 5]]| -> Result<()> {
            let mut scratch = Vec::new();
            for (i, slices) in blocks.iter_mut().enumerate() {
                let idx = first + i;
                let n = table.head.raw_of(idx as u32)? as usize;
                if let Some(out) = slices.iter_mut().find(|out| out.len() == n) {
                    image.decode(idx, out, &WireSha)?;
                } else {
                    scratch.resize(n, 0);
                    image.decode(idx, &mut scratch, &WireSha)?;
                    let mut at = 0;
                    for out in slices {
                        out.copy_from_slice(&scratch[at..at + out.len()]);
                        at += out.len();
                    }
                }
            }
            Ok(())
        };
        crate::pool::scope(|scope| {
            let (first, rest) = blocks.split_at_mut(per);
            let jobs: Vec<_> = rest.chunks_mut(per).enumerate().map(|(i, part)| {
                scope.spawn(move || decode((i + 1) * per, part))
            }).collect();
            decode(0, first)?;
            for job in jobs { job.join().map_err(|_| invalid("data block worker"))??; }
            Ok::<_, WireError>(())
        })?;
        require(DataHead::decode(&header)? == head && padding.iter().all(|&b| b == 0), "data image framing")?;

        let n_imports = u32::try_from(imports.len()).map_err(|_| invalid("image imports"))?;
        let patch = |rows: &[u8], mut offsets: [usize; 2], mut out: [&mut [u8]; 2]| -> Result<()> {
            for row in rows.chunks_exact(FastDataReloc::LEN) {
                let p = FastDataReloc::decode(row)?;
                p.validate(&head, slots, n_imports)?;
                let addr = match p.target_kind {
                    FastDataReloc::SLOT => callable(p.target_idx),
                    FastDataReloc::IMPORT => imports[p.target_idx as usize],
                    slab => bases[slab as usize].checked_add(p.target_idx.into()).ok_or(invalid("image address"))?,
                };
                let slab = p.dst_slab as usize;
                let at = (p.dst_off as usize).checked_sub(offsets[slab]).ok_or(invalid("image relocation order"))?;
                let (_, tail) = std::mem::take(&mut out[slab]).split_at_mut_checked(at).ok_or(invalid("image patch range"))?;
                let (word, rest) = tail.split_at_mut_checked(8).ok_or(invalid("image patch width"))?;
                require(addr != 0 && word.iter().all(|&b| b == 0), "image pointer placeholder")?;
                word.copy_from_slice(&addr.to_le_bytes());
                out[slab] = rest;
                offsets[slab] = p.dst_off as usize + 8;
                if slab == 1 { out[0] = &mut []; }
            }
            Ok(())
        };
        // Split at the first destination of each successive group. A row
        // out of order or overlapping another group cannot fit its slice.
        let per = (head.reloc_count as usize).div_ceil(workers).max(1) * FastDataReloc::LEN;
        crate::pool::scope(|scope| {
            let mut jobs = Vec::new();
            let mut rest = [&mut *ro, &mut rw[..rw_init]];
            let mut offsets = [0; 2];
            let mut groups = patches.chunks(per).peekable();
            while let Some(rows) = groups.next() {
                let Some(next) = groups.peek() else {
                    patch(rows, offsets, rest)?;
                    break;
                };
                let p = FastDataReloc::decode(&next[..FastDataReloc::LEN])?;
                p.validate(&head, slots, n_imports)?;
                let end = if p.dst_slab == 0 { [p.dst_off as usize, 0] } else { [head.ro_len as usize, p.dst_off as usize] };
                let mut part: [&mut [u8]; 2] = [&mut [], &mut []];
                for i in 0..2 {
                    let n = end[i].checked_sub(offsets[i]).ok_or(invalid("image relocation order"))?;
                    (part[i], rest[i]) = std::mem::take(&mut rest[i]).split_at_mut_checked(n).ok_or(invalid("image patch group"))?;
                }
                let patch = &patch;
                jobs.push(scope.spawn(move || patch(rows, offsets, part)));
                offsets = end;
            }
            for job in jobs { job.join().map_err(|_| invalid("image relocation worker"))??; }
            Ok::<_, WireError>(())
        })?;
        self.bases = Some(bases);
        Ok(())
    }

    pub(crate) fn into_layout(self, row: impl Fn(usize) -> Result<FastDataMap> + Send + Sync + 'static,
        dom0: u64) -> Result<DomainRehomer> {
        let bases = self.bases.ok_or(invalid("unplaced slabs"))?;
        if self.head.rw_total_len != 0 {
            let off = bases[1].checked_sub(dom0).ok_or(invalid("image domain"))?;
            require(off != 0 && off.checked_add(self.head.rw_total_len).is_some_and(|n| n <= 1 << 32), "image domain extent")?;
        }
        Ok(self.layout(bases, Box::default(), row, dom0))
    }

    /// As [`DataSlabs::into_layout`], of objects that are at the addresses `at`, by row.
    pub(crate) fn into_layout_at(self, at: Box<[u64]>, row: impl Fn(usize) -> Result<FastDataMap> + Send + Sync + 'static, dom0: u64) -> Result<DomainRehomer> {
        require(at.len() == self.head.data_map_count as usize && !at.contains(&0), "image places")?;
        Ok(self.layout([0; 2], at, row, dom0))
    }

    fn layout(self, bases: [u64; 2], at: Box<[u64]>, row: impl Fn(usize) -> Result<FastDataMap> + Send + Sync + 'static, dom0: u64) -> DomainRehomer {
        let count = (self.head.data_map_count as usize).div_ceil(ImageTable::GROUP);
        let groups = (0..count).map(|_| OnceLock::new()).collect();
        let map = ImageTable::Mapped { head: self.head, bases, dom0, read: Box::new(row), groups, at };
        DomainRehomer { images: Arc::new(map), bindings: Default::default(), private: Default::default() }
    }
}

/// Shared images have no domain. Private images have one address per domain
/// but one offset for code shared between domains.
pub struct DomainRehomer {
    // Ordered by object then domain. A single-domain launch has exactly
    // one row per data record and can place them in a single traversal.
    images: Arc<ImageTable>,
    bindings: crate::fxhash::HashMap<Id, Binding>,
    pub(crate) private: PrivateInitializers,
}

impl DomainRehomer {
    pub(super) fn baked(&self, object: Id) -> Result<Option<FastDataMap>> {
        let ImageTable::Mapped { read, head, .. } = self.images.as_ref() else { return Ok(None) };
        let Some(idx) = self.images.find(0, object)? else { return Ok(None) };
        let mut row = read(idx)?;
        row.validate(head)?;
        row.offset = 0;
        Ok(Some(row))
    }

    pub fn image(&self, domain: u32, object: Id) -> Option<&Image> {
        let idx = self.images.index(domain, object).ok()?;
        Some(&self.images.cached(idx)?.2)
    }

    /// The image of an object, and whether it is in the writable slab, each domain's own. Its row says
    /// so: where it is tells nothing, as a Base that units share may be on either side of this unit.
    pub(crate) fn placed(&self, domain: u32, object: Id) -> Option<(bool, &Image)> {
        let idx = self.images.index(domain, object).ok()?;
        let (private, _, image) = self.images.cached(idx)?;
        Some((private.is_some(), image))
    }

    pub fn images(&self) -> impl Iterator<Item = (Option<u32>, Id, &Image)> {
        (0..self.images.len()).map_while(|i| self.images.row(i).ok()).map(|(domain, id, image)| (*domain, *id, image))
    }

    pub(crate) fn images_mut(&mut self) -> Result<impl ExactSizeIterator<Item = (Option<u32>, Id, &mut Image)>> {
        let Some(ImageTable::Owned(images)) = Arc::get_mut(&mut self.images) else { return Err(invalid("published image layout")); };
        Ok(images.iter_mut().map(|(domain, id, image)| (*domain, *id, image)))
    }

    pub(crate) fn external(&mut self, key: Id, local: Local) -> Result<()> {
        require(self.bindings.insert(key, Binding::External(local)).is_none(), "duplicate external")
    }

    pub(crate) fn bind_image(&mut self, key: Id, desc: &PoolSymDesc, allowed: bool) -> Result<()> {
        let ImageTable::Mapped { dom0, .. } = self.images.as_ref() else { return Err(invalid("missing image map")); };
        let index = self.images.index(0, desc.object().ok_or(invalid("data descriptor"))?)?;
        let (domain, _, image) = self.images.row(index)?;
        let code = match desc {
            PoolSymDesc::Static(_) | PoolSymDesc::Rw(_) if domain.is_some() => {
                let off = image.address.checked_sub(*dom0).and_then(|n| u32::try_from(n).ok()).ok_or(invalid("domain offset"))?;
                Some(Local::Domain(off))
            }
            PoolSymDesc::StaticAddr(_) if allowed && domain.is_some() => Some(Local::Symbol(image.address)),
            PoolSymDesc::Data(_) => domain.is_none().then_some(Local::Symbol(image.address)),
            _ => return Err(invalid("image binding")),
        };
        require(self.bindings.insert(key, Binding::Object { index, code }).is_none(), "duplicate image binding")
    }

    /// Absolute pointer words in initializers and offsets in shared code are
    /// distinct projections. A near load cannot be changed to a domain load.
    pub fn code_local(&self, key: Id) -> Result<Local> {
        self.bindings.get(&key).and_then(|binding| match *binding {
            Binding::External(local) => Some(local),
            Binding::Object { code, .. } => code,
        }).ok_or(invalid("unbound or domain-dependent near symbol"))
    }

    /// The mapped dictionary also contains initializer-only edges. A
    /// constant containing a domain pointer has a private copy, so these
    /// edges have an image but no near address usable by a code relocation.
    pub(crate) fn demand_local(&self, key: Id, desc: &PoolSymDesc) -> Result<Option<Local>> {
        if let (PoolSymDesc::Data(id), Some(Binding::Object { index, code: None })) = (desc, self.bindings.get(&key)) {
            // The owned graph indexes objects before replicating their domain rows.
            let i = match self.images.as_ref() {
                ImageTable::Owned(_) => self.images.index(0, *id)?,
                ImageTable::Mapped { .. } => *index,
            };
            let (domain, target, _) = self.images.row(i)?;
            require(domain == &Some(0) && target == id, "private image")?;
            return Ok(None);
        }
        self.code_local(key).map(Some)
    }

    /// Once the mapped loader has transferred every placed local to
    /// demand, only addresses and extents are needed for callbacks.
    pub(crate) fn release_bindings(&mut self) { self.bindings = crate::fxhash::HashMap::default(); }

    pub fn layout(graph: &DataGraph<'_>, domains: &[u32], receiver: &mut impl DataReceiver) -> Result<Self> {
        Self::layout_with_workers(graph, domains, receiver, 1, false)
    }

    pub(crate) fn layout_with_workers(graph: &DataGraph<'_>, domains: &[u32], receiver: &mut impl DataReceiver,
        workers: usize, mapped: bool) -> Result<Self> {
        let mut images = Vec::with_capacity(graph.objects.len());
        let mut bindings = crate::fxhash::HashMap::with_capacity_and_hasher(graph.symbols.len(), Default::default());
        let mut offsets = vec![0u32; graph.objects.len()];
        let unique: BTreeSet<_> = domains.iter().copied().collect();
        require(!unique.is_empty() && unique.len() == domains.len(), "domain set")?;
        let arch = receiver.arch();
        for (&key, desc) in &graph.symbols {
            match desc {
                PoolSymDesc::StaticAddr(i) => require(domains == [0] && receiver.permits_absolute(*i), "absolute static")?,
                PoolSymDesc::ThreadLocal(t) => {
                    require(receiver.tls_abi() == Some((t.key, t.slow)) && matches!((arch, t.key),
                        (_, KeyShape::TwoLoad) | (TargetArch::X64, KeyShape::X64Disp)
                        | (TargetArch::Arm64, KeyShape::Arm64Scaled | KeyShape::Arm64Signed)), "TLS ABI")?;
                }
                _ if desc.object().is_none() => { bindings.insert(key, Binding::External(resolve_external(receiver, key, desc)?)); }
                _ => {}
            }
        }

        // Pass 1. Reserve templates as well as storage. A TLS offset is
        // assigned once per Unit, not once for every domain's initial image.
        let mut spans = Vec::with_capacity(graph.objects.len());
        for (i, (rec, meta)) in graph.objects.iter().map(CheckedData::parts).enumerate() {
            let id = rec.data_id;
            let private = graph.private[i];
            for &d in if private { domains } else { &domains[..1] } {
                let domain = private.then_some(d);
                let address = receiver.reserve(domain, rec, meta)?;
                require(address != 0 && address % u64::from(rec.align) == 0, "data address")?;
                let end = address.checked_add(rec.size.max(1)).ok_or(invalid("data extent"))?;
                spans.push((address, end));
                if private && meta.owner != Owner::ThreadLocal {
                    let base = receiver.domain_base(d)?;
                    let offset = address.checked_sub(base).and_then(|off| u32::try_from(off).ok()).ok_or(invalid("domain offset"))?;
                    require(offset != 0 && end - base <= 1 << 32
                        && (offsets[i] == 0 || offsets[i] == offset), "domain layout")?;
                    offsets[i] = offset;
                }
                images.push((domain, id, Image { address, size: rec.size, align: rec.align, provenance: meta.provenance, bytes: Vec::new() }));
            }
        }
        if !domains.is_sorted() { images.sort_unstable_by_key(|(d, id, _)| (*id, *d)); }
        spans.sort_unstable();
        require(spans.windows(2).all(|p| p[0].1 <= p[1].0), "overlapping images")?;
        drop(spans);
        let mut tls_spans = Vec::new();
        for &key in graph.tls.values() {
            let PoolSymDesc::ThreadLocal(t) = &graph.symbols[&key] else { return Err(invalid("TLS order")); };
            let (form, off) = receiver.reserve_tls(t)?;
            require(form == t.form && off % t.align == 0, "TLS placement")?;
            let start = if form == TlsForm::FixedTp { i64::from(off as i32) } else { i64::from(off) };
            let end = start + i64::from(t.size) + i64::from(t.first_use.is_some());
            require(end <= if form == TlsForm::FixedTp { 1 << 31 } else { 1 << 32 }, "TLS extent")?;
            tls_spans.push((form as u8, start, end));
            bindings.insert(key, Binding::External(Local::Symbol(u64::from(off))));
        }
        tls_spans.sort_unstable();
        require(tls_spans.windows(2).all(|p| p[0].0 != p[1].0 || p[0].2 <= p[1].1), "overlapping TLS")?;

        // With one domain the graph and reservation vectors have identical
        // ordinals. Multi-domain images can have varying numbers of copies.
        let address = |images: &[ImageRow], i: usize, domain: u32| -> Result<u64> {
            let id = graph.objects[i].record.data_id;
            if domains.len() == 1 {
                let (d, key, image) = &images[i];
                require(*key == id && d.is_none_or(|n| n == domain), "data edge")?;
                Ok(image.address)
            } else {
                Ok(images[image_index(images, domain, id).ok_or(invalid("data edge"))?].2.address)
            }
        };
        for (&key, desc) in &graph.symbols {
            let Some(id) = desc.object() else { continue };
            let i = graph.positions[&id];
            let code = match desc {
                PoolSymDesc::Static(_) | PoolSymDesc::Rw(_) => {
                    require(offsets[i] != 0, "unplaced domain offset")?;
                    Some(Local::Domain(offsets[i]))
                }
                PoolSymDesc::StaticAddr(_) => Some(Local::Symbol(address(&images, i, 0)?)),
                PoolSymDesc::Data(_) if !graph.private[i] => Some(Local::Symbol(address(&images, i, 0)?)),
                _ => None,
            };
            bindings.insert(key, Binding::Object { index: i, code });
        }

        // Pass 2. Every address is final. Workers read the same reservations
        // and patch disjoint unpublished buffers, including cyclic pointers.
        let patch = |first: usize, records: &[CheckedData<'_>], out: &mut [Vec<u8>]| -> Result<()> {
            let mut row = 0;
            let mut locals = Vec::new();
            let mut relocs = Vec::new();
            let mut patches = Vec::new();
            for (i, checked) in records.iter().enumerate() {
                let rec = &checked.record;
                relocs.clear();
                relocs.extend(rec.relocs.iter());
                let copies = if graph.private[first + i] { domains.len() } else { 1 };
                for _ in 0..copies {
                    let (domain, id, image) = &images[first + row];
                    require(*id == rec.data_id, "data reservation order")?;
                    if checked.direct_init(*domain, mapped).is_some() {
                        row += 1;
                        continue;
                    }
                    let d = domain.unwrap_or(domains[0]);
                    let base = image.address;
                    locals.clear();
                    for sym in rec.syms.iter() {
                        let local = if sym == SELF_SYM { Local::Symbol(base) } else {
                            match bindings[&sym] {
                                Binding::External(local) => local,
                                Binding::Object { index, .. } => Local::Symbol(address(&images, index, d)?),
                            }
                        };
                        locals.push(local);
                    }
                    let mut bytes = rec.init.to_vec();
                    let receiver = Receiver { locals: &locals, ..Receiver::default() };
                    pool_reloc::patch_reloc_with_scratch(arch, &mut bytes, base, &relocs, &receiver, &mut patches)
                        .map_err(|_| invalid("initializer relocation"))?;
                    out[row] = bytes;
                    row += 1;
                }
            }
            require(row == out.len(), "data reservation count")
        };
        let mut staged = vec![Vec::new(); images.len()];
        let per = graph.objects.len().div_ceil(workers.max(1)).max(1);
        // Only single-domain layouts have identical object and image ranges.
        if domains.len() == 1 && graph.objects.len() > per {
            crate::pool::scope(|scope| {
                let patch = &patch;
                let (first, rest) = staged.split_at_mut(per);
                let jobs: Vec<_> = rest.chunks_mut(per).enumerate().map(|(i, out)| {
                    let start = (i + 1) * per;
                    let records = &graph.objects[start..start + out.len()];
                    scope.spawn(move || {
                        let _kept = crate::zone_alloc::kept();
                        patch(start, records, out)
                    })
                }).collect();
                patch(0, &graph.objects[..per], first)?;
                for job in jobs { job.join().map_err(|_| invalid("initializer worker"))??; }
                Ok::<_, WireError>(())
            })?;
        } else {
            patch(0, &graph.objects, &mut staged)?;
        }
        for ((_, _, image), bytes) in images.iter_mut().zip(staged) { image.bytes = bytes; }
        Ok(Self { images: Arc::new(ImageTable::Owned(images)), bindings, private: PrivateInitializers::default() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PoolSymDesc as D;

    fn key(n: u8) -> Id { Id([n; 32]) }

    struct Ids;

    impl SymbolIds for Ids {
        fn stable(&self, input: Identity<'_>) -> Result<Id> {
            Ok(match input {
                Identity::Abi(_) => key(1),
                Identity::Object(_) => key(2),
                Identity::Definition(_) => key(3),
                Identity::Allocation(_) => key(4),
                Identity::Slot(_) => key(5),
                Identity::File(_) => key(6),
                Identity::Provided(_) => key(7),
                Identity::SandboxDomain => key(8),
                Identity::InnerSymbol(_) => key(9),
            })
        }
        fn import(&self, _: DefId) -> Result<(Id, ImportPolicy)> { Ok((key(10), ImportPolicy::Optional)) }
        fn tls(&self, _: DefId) -> Result<(u64, Id, KeyShape, Id)> { Ok((2, key(11), KeyShape::TwoLoad, key(12))) }
    }

    fn round_trip(desc: &D) {
        let mut bytes = Vec::new();
        desc.encode(&mut bytes).unwrap();
        let decoded = D::decode(&bytes).unwrap();
        assert_eq!(&decoded, desc);
        for namespace in [key(5), key(63)] {
            let own = matches!(&decoded, D::Thunk(slot) if *slot == namespace);
            assert_eq!(D::is_self_thunk(namespace, &bytes), Ok(own));
            let route = D::fast_route(namespace, &bytes);
            let external = |tag| Some((FastRoute::External(tag), RouteRef::None));
            let expected = match &decoded {
                D::Rt { .. } => external(FastTag::Rt),
                D::Data(_) => external(FastTag::RoData),
                D::Static(_) | D::Rw(_) => external(FastTag::RwData),
                D::StaticAddr(_) => external(FastTag::StaticAddr),
                D::ThreadLocal(t) => Some((FastRoute::External(FastTag::Tls), RouteRef::Tls(t.clone()))),
                D::Site { file, .. } => Some((FastRoute::External(FastTag::Site), RouteRef::Site(*file))),
                D::Thunk(slot) => (!own).then_some((FastRoute::Thunk(*slot), RouteRef::None)),
                D::TierRec { slot, field } => Some((FastRoute::Tier(*slot, *field as u16), RouteRef::None)),
                D::Made(_) => external(FastTag::Made),
                D::Note(_) => external(FastTag::Note),
                D::Provided { .. } => external(FastTag::Provided),
                D::Foreign(i) => Some((FastRoute::External(FastTag::Foreign), RouteRef::Import(i.def))),
                D::Missing(i) => Some((FastRoute::External(FastTag::Missing), RouteRef::Import(i.def))),
                D::Sandbox { .. } => {
                    assert_eq!(route, Err(invalid("sandbox desktop binding")));
                    continue;
                }
            };
            assert_eq!(route, Ok(expected));
        }
        assert!(D::decode(&bytes[..bytes.len() - 1]).is_err());
        assert!(D::fast_route(key(5), &bytes[..bytes.len() - 1]).is_err());
        bytes[1] ^= 1;
        assert!(D::decode(&bytes).is_err());
        assert!(D::is_self_thunk(key(5), &bytes).is_err());
        assert!(D::fast_route(key(5), &bytes).is_err());
        bytes[1] ^= 1;
        bytes.push(0);
        assert!(D::decode(&bytes).is_err());
        assert!(D::is_self_thunk(key(5), &bytes).is_err());
    }

    #[test]
    fn pool_data_all_live_symbol_kinds_and_initial_images() {
        isolated_test!(pool_data_all_live_symbol_kinds_and_initial_images);
        use crate::cache::tests::snapshot_def;
        use SymKind::*;
        let (mut u, slots) = crate::jit::tests::unit_of("pool_symbols", r#"#![no_std]
            pub static VALUE: u64 = 7;
            pub static EMPTY: [u32; 0] = [];
            pub union Mixed { p: *const u8, n: u64 }
            pub type MixedArray = [Mixed; 2];
            pub fn f() {}
            extern "C" { pub fn pool_present(); pub fn pool_absent(); }
        "#, &["f"], false);
        let empty = snapshot_def(&u, 0, "EMPTY");
        let at = u.static_addr(empty);
        let zst = u.static_sym_at(at).unwrap();
        crate::sandbox::capture_initial_data(&u, zst);
        let m = DataMeta { initialized: vec![], provenance: Provenance::Typed, ..meta(1, Owner::Static, 0) };
        let bytes = capture_initializer(&u, zst.id, &m, DataKind::Data, 4, |_| unreachable!()).unwrap();
        assert_eq!(DataRecord::decode(&bytes).unwrap().size, 0);
        let def = snapshot_def(&u, 0, "VALUE");
        let mixed = u.tcx.type_of(&u.prog, snapshot_def(&u, 0, "MixedArray")).unwrap();
        assert_eq!(syms::typed_offsets::<true>(&u, mixed, &[0; 16]), None);
        let slot = slots[0];
        let site = u.site(0, 3, "panic Δ") as u32;
        let mut original = [9u64, 13];
        let start = original.as_ptr() as u64;
        let data = u.syms.add_data(start, 16, 8, syms::DataKind::Words(vec![None, None]), false);
        u.syms.set_data_name(start, "vtable:T#00000001:D#00000002".into());
        let tls = u.syms.intern(ThreadLocal(def), 0);
        u.tls_places.insert(def, crate::jit::TlsPlace { sym: tls, fixed: true, init: Some(8) });
        let mut symbols = vec![data, tls, u.rw_sym(8, 8, None)];
        for kind in [
            Rt("panic_site"), Rt("memcpy"), Static(def), StaticAddr(def), Site(site), Thunk(slot), TierRec(slot),
            Made(data.id), Note("reach".into()), Provided("shim:op".into()), Provided("static:item".into()),
            Provided("drop:T".into()), Provided("last_panic:crate".into()), SbThunk(slot), SbPlace(data.id),
            SbTls(tls.id), SbTable, SbHost("c:external".into()), SbHost("rt:helper".into()),
        ] {
            symbols.push(u.syms.intern(kind, 0));
        }
        for kind in [Foreign("pool_present".into()), Missing("pool_absent".into())] {
            let name = match &kind { Foreign(n) | Missing(n) => n, _ => unreachable!() };
            let d = snapshot_def(&u, 0, name);
            let sym = u.syms.intern(kind, 1234);
            u.syms.foreign_defs.lock().unwrap().by_symbol.insert(sym.id, d);
            symbols.push(sym);
        }
        for sym in symbols {
            let (desc, off) = D::capture(&u, sym, &Ids).unwrap();
            assert_eq!(desc.class(), syms::class_of(u.syms.kind_ref(sym.id).unwrap()));
            assert_eq!(off, 0);
            round_trip(&desc);
        }
        assert!(D::capture(&u, u.syms.intern(TierRec(slot), 0).plus(8), &Ids).is_err(), "only the loop counter is named");
        u.syms.set_data_name(start, "constant".into());
        let copied = crate::domain::const_copy(&u, start);
        let copy = u.syms.rw_sym_at(copied).unwrap();
        let (desc, off) = D::capture(&u, copy.plus(8), &Ids).unwrap();
        assert_eq!((&desc, off), (&D::Rw(key(2)), 8));
        round_trip(&desc);
        assert!(meta(2, Owner::Named, 16).const_copy(&desc));
        assert!(!meta(2, Owner::Allocation, 16).const_copy(&desc));
        u.syms.const_copies.lock().unwrap().insert(copy.id, start + 1);
        assert!(D::capture(&u, copy, &Ids).is_err());
        let m = DataMeta { name: Some("constant".into()), ..meta(1, Owner::Named, 16) };
        assert!(capture_initializer(&u, data.id, &m, DataKind::Rodata, 8, |_| unreachable!()).is_err());
        let pristine = words(&original);
        u.syms.initial_data.lock().unwrap().insert(data.id, pristine.clone());
        original[0] = 77;
        let bytes = capture_initializer(&u, data.id, &m, DataKind::Rodata, 8, |_| unreachable!()).unwrap();
        assert_eq!(DataRecord::decode(&bytes).unwrap().init, pristine);
        assert_ne!(words(&original), pristine);
        u.syms.set_data_kind(start, syms::DataKind::Words(vec![None]));
        assert!(capture_initializer(&u, data.id, &m, DataKind::Rodata, 8, |_| unreachable!()).is_err());
    }

    fn meta(n: u8, owner: Owner, size: u64) -> DataMeta {
        DataMeta { data_id: key(n), owner, name: (owner == Owner::Named).then(|| format!("object-{n}")),
            layout: key(99), provenance: Provenance::Words, initialized: vec![0..size], vtable: None }
    }

    #[test]
    fn pool_data_overaligned_storage_preserves_logical_extent() {
        let mut m = meta(1, Owner::Content, 3);
        m.provenance = Provenance::Bytes;
        let bytes = encode_initializer(&m, DataKind::Rodata, 8, 3, b"abc", Some(&[])).unwrap();
        let r = DataRecord::decode(&bytes).unwrap();
        assert_eq!((r.align, r.size), (8, 8));
        assert_eq!(r.init, b"abc\0\0\0\0\0");
        assert_eq!(m.initialized, [0..3]);
        m.provenance = Provenance::Typed;
        assert!(encode_initializer(&m, DataKind::Rodata, 8, 3, b"abc", Some(&[pointer(0, 2)])).is_err());
        m.owner = Owner::Allocation;
        let bytes = encode_initializer(&m, DataKind::Bss, 8, 3, &[], Some(&[])).unwrap();
        let r = DataRecord::decode(&bytes).unwrap();
        assert!(r.init.is_empty() && r.size == 8);
    }

    fn words(v: &[u64]) -> Vec<u8> { v.iter().flat_map(|x| x.to_le_bytes()).collect() }

    fn pointer(off: u32, n: u8) -> Pointer {
        Pointer { off, field: RelocField::Pool64, role: RelocRole::Sym, symbol: key(n), addend: 0 }
    }

    struct Packed {
        bytes: Vec<u8>,
        metadata: Vec<u8>,
    }

    impl Packed {
        fn new(meta: DataMeta, kind: DataKind, init: &[u64], pointers: &[Pointer]) -> Self {
            let size = if kind.zero_filled() { 8 } else { init.len() as u64 * 8 };
            Self::with_layout(meta, kind, 8, size, init, pointers)
        }

        fn with_layout(meta: DataMeta, kind: DataKind, align: u32, size: u64, init: &[u64], pointers: &[Pointer]) -> Self {
            let bytes = encode_initializer(&meta, kind, align, size, &words(init), Some(pointers)).unwrap();
            let mut metadata = Vec::new();
            meta.encode(&mut metadata).unwrap();
            Self { bytes, metadata }
        }

        fn ro(n: u8, init: &[u64], pointers: &[Pointer]) -> Self {
            Self::new(meta(n, Owner::Content, init.len() as u64 * 8), DataKind::Rodata, init, pointers)
        }

        fn read(&self) -> Object<'_> {
            let record = DataRecord::decode(&self.bytes).unwrap();
            (record, DataMeta::decode(&self.metadata, &record).unwrap())
        }
    }

    #[derive(Default)]
    struct Fake {
        absolute: bool,
        optional: bool,
        wrong_abi: bool,
        present: bool,
        stubs: Vec<String>,
        tls: Vec<u64>,
        block_only: bool,
        sandbox: Option<Id>,
    }

    impl DataReceiver for Fake {
        fn arch(&self) -> TargetArch { TargetArch::X64 }
        fn domain_base(&self, d: u32) -> Result<u64> { Ok(0x100000 * (u64::from(d) + 1)) }
        fn reserve(&mut self, d: Option<u32>, rec: &DataRecord<'_>, _: &DataMeta) -> Result<u64> {
            let base = match d { Some(d) => self.domain_base(d)?, None => 0x10000000 };
            Ok(base + 0x100 * u64::from(rec.data_id.0[0]))
        }
        fn permits_absolute(&self, _: Id) -> bool { self.absolute }
        fn sandbox_domain(&self) -> Option<Id> { self.sandbox }
        fn lookup(&self, i: &Import) -> Result<ImportLookup> {
            Ok(ImportLookup { kind: i.kind, abi: if self.wrong_abi { key(90) } else { i.abi },
                address: self.present.then_some(0x1234), policy: if self.optional { ImportPolicy::Optional } else { ImportPolicy::Required } })
        }
        fn diagnostic_stub(&mut self, i: &Import) -> Result<u64> {
            self.stubs.push(i.name.clone());
            Ok(0x4321)
        }
        fn tls_abi(&self) -> Option<(KeyShape, Id)> { Some((KeyShape::X64Disp, key(40))) }
        fn reserve_tls(&mut self, t: &Tls) -> Result<(TlsForm, u32)> {
            self.tls.push(t.order);
            Ok((if self.block_only { TlsForm::Block } else { t.form }, 0x100 * self.tls.len() as u32))
        }
        fn bind(&mut self, _: Id, desc: &D) -> Result<Local> {
            match desc {
                D::Thunk(slot) => Ok(Local::Function { table: 1, body: 2, callable: 0x5000 + u64::from(slot.0[0]), thunk: 3 }),
                D::Made(_) => Ok(Local::Symbol(0x6600)),
                D::Sandbox { .. } => Ok(Local::Symbol(0x7700)),
                D::Rt { .. } => Ok(Local::Symbol(0)),
                _ => Err(invalid("required binding")),
            }
        }
    }

    fn word(image: &Image, at: usize) -> u64 { u64::from_le_bytes(image.bytes[at..at + 8].try_into().unwrap()) }

    fn callback() -> D {
        D::Foreign(Import { kind: ImportKind::Function, abi: key(42), def: key(43),
            name: "callback".into(), policy: ImportPolicy::Required })
    }

    fn bake(packed: &[&Packed], symbols: BTreeMap<Id, D>, slot: u32, import: u32) -> BakedData {
        bake_with_prior(packed, symbols, slot, import, None).unwrap()
    }

    fn bake_with_prior(packed: &[&Packed], symbols: BTreeMap<Id, D>, slot: u32, import: u32,
        prior: Option<(&super::super::pool_index::MappedImage, &BakedRefs)>) -> Result<BakedData> {
        let proofs: Vec<_> = packed.iter().map(|p| {
            let mut proof = p.read().0.digest(&WireSha).unwrap().0.to_vec();
            proof.extend_from_slice(&p.metadata);
            proof
        }).collect();
        BakedData::from_records(packed.iter().zip(&proofs).map(|(p, proof)| (p.read().0, &proof[..])),
            symbols, |id| (*id == key(40)).then_some(slot), |id| (*id == key(41)).then_some(import), prior)
    }

    fn data_page(data: FastDataImage<'_>) -> (LaunchHead, Vec<u8>) {
        use relax_pool_wire::image::{encode_image, ColdMeta, ImageInput, Slot};
        let launch = LaunchHead { seal: super::super::pool_pack::tests::seal(1), sealed_inputs: key(60), root_crate: key(61),
            ro_len: data.ro.len() as u64, rw_len: data.rw_total_len, exec_len: 0,
            mapped_o1: 0, mapped_o3_baseline: 0, mapped_o3_pgo: 0, startup_slot_count: 0 };
        let mut slot = Slot::default();
        slot.digest.sym = key(40);
        slot.digest.family = key(44);
        slot.meta.alias_target = ColdMeta::NO_ALIAS;
        let mut descriptor = Vec::new();
        callback().encode(&mut descriptor).unwrap();
        let mut plan = key(41).0.to_vec();
        plan.put_u32(descriptor.len() as u32).unwrap();
        plan.extend(descriptor);
        plan.put_zeros(1 + 5 * 4).unwrap(); // slot traits and five empty lists
        let bytes = encode_image(&ImageInput { generation: 1, launch, roots: &[0, 0], ctors: &[], callbacks: &[],
            feature_stamps: &[], packs: &[], pack_heads: &[], profile_gens: &[], cert_scopes: &[], startup: &[], slots: &[slot], descriptors: &[],
            desc_pool: &[], data, import_count: 1, plan: &plan, dict: &[], proofs: &[], names: &[] }, &WireSha).unwrap();
        (launch, bytes)
    }

    fn mapped_data(data: &BakedData) -> super::super::pool_index::MappedImage {
        use super::super::{pool_index, pool_pack};
        use relax_pool_wire::{image, page::{PageEntry, PageKind}, FileId16, MappedBytes};
        struct Page(Vec<u8>);
        impl AsRef<[u8]> for Page { fn as_ref(&self) -> &[u8] { &self.0 } }
        impl MappedBytes for Page {}
        let (launch, bytes) = data_page(data.image());
        let entry = PageEntry { key: launch.seal.key, kind: PageKind::Image, seal: pool_index::seal_id(&launch.seal).unwrap(),
            written: 1, file: FileId16([1; 16]), file_len: bytes.len() as u64, head_sha256: pool_pack::digest(&bytes[..image::HEAD_LEN]),
            first_ref: 0, ref_count: 0 };
        let page: Arc<dyn MappedBytes> = Arc::new(Page(bytes));
        pool_index::MappedImage::open(&page, &entry).unwrap()
    }

    #[test]
    fn pool_data_inherits_baked_graphs_like_a_single_capture() {
        let literal = Packed::ro(1, &[55], &[]);
        let new = Packed::new(meta(2, Owner::Static, 16), DataKind::Data, &[0; 2], &[
            Pointer { addend: 4, ..pointer(0, 14) }, pointer(8, 16),
        ]);
        let mut empty = meta(3, Owner::Content, 0);
        empty.initialized.clear();
        let zst = Packed::new(empty, DataKind::Rodata, &[], &[]);
        let shared = Packed::ro(4, &[0, 0, 27], &[Pointer { role: RelocRole::Thunk, ..pointer(0, 40) }, pointer(8, 41)]);
        let bss = Packed::with_layout(meta(6, Owner::Static, 1 << 26), DataKind::Bss, 64, 1 << 26, &[], &[]);
        let old = Packed::new(meta(7, Owner::Static, 32), DataKind::Data, &[0; 4], &[
            Pointer { addend: 16, ..pointer(0, 14) }, Pointer { addend: 24, ..pointer(8, 14) },
            pointer(16, 13), Pointer { addend: 17, ..pointer(24, 16) },
        ]);
        let tls = Packed::new(meta(8, Owner::ThreadLocal, 8), DataKind::Tls, &[91], &[]);
        let common: BTreeMap<_, _> = [(key(14), D::Data(key(4))), (key(16), D::Static(key(6))), (key(41), callback())].into();
        let mut symbols = common.clone();
        symbols.insert(key(13), D::Data(key(3)));
        symbols.insert(key(18), D::ThreadLocal(Tls { def: key(19), order: 0, initializer: key(8), size: 8, align: 8,
            first_use: Some(8), form: TlsForm::Block, key: KeyShape::X64Disp, slow: key(20) }));
        let prior = mapped_data(&bake(&[&zst, &shared, &bss, &old, &tls], symbols.clone(), 0, 0));
        let mut delta = bake(&[&literal, &new, &shared, &bss], common, 5, 7);
        let expected = bake(&[&literal, &new, &zst, &shared, &bss, &old, &tls], symbols, 5, 7);
        let slot = |id: &Id| (*id == key(40)).then_some(5);
        let import = |id: &Id| (*id == key(41)).then_some(7);
        assert!(delta.inherit(&prior, |_| None, import).is_err());
        assert!(delta.inherit(&prior, slot, |_| None).is_err());
        assert!(delta.inherit(&prior, slot, |_| Some(8)).is_err());
        delta.inherit(&prior, slot, import).unwrap();
        assert_eq!(delta.map, expected.map);
        assert_eq!(delta.relocs, expected.relocs);
        assert_eq!(delta.ro, expected.ro);
        assert_eq!(delta.rw, expected.rw);
        assert_eq!((delta.rw_total_len, delta.align), (expected.rw_total_len, 64));
        assert!(delta.rw_total_len > 1 << 26 && delta.rw.len() < 128);
        assert_eq!(&delta.rw[delta.map.last().unwrap().offset as usize..], &[91, 0, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn pool_data_inherits_writable_closure_through_a_new_graph() {
        let literal = Packed::ro(1, &[61], &[]);
        let leaf = Packed::new(meta(4, Owner::Static, 16), DataKind::Data, &[22, 23], &[]);
        let link = Packed::ro(3, &[0, 0], &[pointer(0, 11), Pointer { addend: 8, ..pointer(8, 14) }]);
        let root = Packed::ro(2, &[0], &[pointer(0, 13)]);
        let old = bake(&[&leaf, &literal], BTreeMap::new(), 0, 0);
        let image = mapped_data(&old);
        let refs = old.map.iter().map(|&row| (row.data_id, BakedRef { row, vtable: false })).collect();
        let symbols: BTreeMap<_, _> = [(key(11), D::Data(key(1))), (key(13), D::Data(key(3))), (key(14), D::Static(key(4)))].into();
        let expected = bake(&[&literal, &root, &link, &leaf], symbols.clone(), 0, 0);
        let prepare = |link: &Packed| bake_with_prior(&[&root, link], symbols.clone(), 0, 0, Some((&image, &refs)));
        let delta = prepare(&link).unwrap();
        assert_eq!(delta.map, expected.map);
        assert!(delta.map[1..].iter().all(|row| row.slab == FastDataReloc::RW));
        assert_eq!(delta.relocs, expected.relocs);
        assert_eq!(delta.ro, expected.ro);
        assert_eq!(delta.rw, expected.rw);
        let bad = Packed::ro(3, &[0], &[Pointer { addend: 17, ..pointer(0, 14) }]);
        assert!(matches!(prepare(&bad), Err(WireError::Invalid { field: "baked pointer target" })));
    }

    #[test]
    fn pool_data_inherit_rejects_conflicts_and_out_of_object_patches() {
        let target = Packed::ro(1, &[48], &[]);
        let holder = Packed::ro(2, &[0], &[pointer(0, 11)]);
        let source = || bake(&[&target, &holder], [(key(11), D::Data(key(1)))].into(), 0, 0);
        let mut delta = source();
        let mut conflict = |old: &BakedData| {
            assert_eq!(delta.inherit(&mapped_data(old), |_| None, |_| None), Err(invalid("conflicting image initializer")));
        };
        let mut old = source();
        old.map[0].init_digest = key(99);
        conflict(&old);
        old = source();
        old.map[0].provenance = Provenance::Bytes as u32;
        conflict(&old);
        old = source();
        old.map[0].align = 4;
        conflict(&old);
        old = source();
        old.map[0].size = 0;
        conflict(&old);
        old = source();
        old.ro[0] ^= 1;
        conflict(&old);
        let private = bake(&[&target, &holder], [(key(11), D::Data(key(1))), (key(12), D::Rw(key(1)))].into(), 0, 0);
        conflict(&private);
        let expected = source();
        assert_eq!(delta.map, expected.map);
        assert_eq!(delta.ro, expected.ro);
        assert_eq!(delta.relocs, expected.relocs);

        let mut empty = bake(&[], BTreeMap::new(), 0, 0);
        let mut check = |old: &BakedData| empty.inherit(&mapped_data(old), |_| None, |_| None);
        old = source();
        old.relocs[0].target_idx = 9; // Alignment gap after the one-past byte.
        assert_eq!(check(&old), Err(invalid("image pointer extent")));
        old = source();
        old.relocs[0].dst_off = 1; // Crosses the end of the first object.
        assert_eq!(check(&old), Err(invalid("image pointer extent")));
        old = source();
        old.map[1].offset = old.map[0].offset;
        assert_eq!(check(&old), Err(invalid("image data overlap")));
        check(&expected).unwrap();
        assert_eq!(empty.map, expected.map);
        assert_eq!(empty.relocs, expected.relocs);
    }

    #[test]
    fn pool_data_bakes_cross_block_pointers_and_authenticates_the_map_lazily() {
        use relax_pool_wire::image::{ImageHead, ImageLaunch, ImageSection as Section};

        let packed = [
            Packed::new(meta(3, Owner::Static, 8), DataKind::Bss, &[], &[]),
            Packed::ro(1, &vec![7; STREAM_BLOCK as usize / 4], &[
                Pointer { role: RelocRole::Thunk, ..pointer(0, 40) }, pointer(8, 41),
            ]),
            Packed::new(meta(2, Owner::Static, 16), DataKind::Data, &[0; 2], &[
                Pointer { addend: 16, ..pointer(0, 11) }, pointer(8, 13),
            ]),
        ];
        let symbols = [(key(11), D::Data(key(1))), (key(13), D::Static(key(3))), (key(41), callback())].into();
        let baked = bake(&packed.each_ref(), symbols, 0, 0);
        let data = baked.image();
        assert!(data.rw_total_len > data.rw_init.len() as u64);
        assert!(data.map.iter().map(|r| r.data_id).eq([key(1), key(2), key(3)]));
        let (launch, bytes) = data_page(data);
        let head = ImageHead::parse(&bytes, bytes.len() as u64).unwrap();
        let section = |s| {
            let range = head.range(s);
            &bytes[range.start as usize..range.end as usize]
        };
        let tables = ImageLaunch::decode(section(Section::FastLaunch)).unwrap();
        let raw = section(Section::FastDataImage);
        let image = VerifiedBlocks::new(raw, tables.data_image_hashes, Some(STREAM_BLOCK)).unwrap();
        let map = VerifiedBlocks::new(section(Section::FastDataMap), tables.data_map_hashes, None).unwrap();
        let mut slabs = DataSlabs::open(&image, &launch, map.stored_len()).unwrap();
        let mut ro = vec![0; data.ro.len()];
        let mut rw = vec![255; data.rw_total_len as usize];
        slabs.materialize(&image, &mut ro, &mut rw, 1, |_| 0x1234, &[0x5678], 4).unwrap();
        assert_eq!(&ro[..16], words(&[0x1234, 0x5678]));
        assert_eq!(&ro[16..], &data.ro[16..]);
        let bss = rw.as_ptr() as u64 + u64::from(data.map[2].offset);
        assert_eq!(&rw[..16], words(&[ro.as_ptr() as u64 + 16, bss]));
        assert!(rw[16..].iter().all(|&b| b == 0));
        assert_eq!(map.verified_count(), 0);
        assert_eq!(data_map_row(&map, 2).unwrap(), data.map[2]);
        let rows = data.map.to_vec();
        let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reads = probes.clone();
        let mut layout = slabs.into_layout(move |i| {
            reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(rows[i])
        }, rw.as_ptr() as u64 - 64).unwrap();
        let mut refs = ImageRefs::default();
        assert!(refs.bind_at(None, 0, 2, key(3)).is_err());
        assert!(refs.bind_at(Some(&layout), 0, usize::MAX, key(3)).is_err());
        assert!(refs.bind_at(Some(&layout), 1, 2, key(3)).is_err());
        assert!(refs.bind_at(Some(&layout), 0, 2, key(1)).is_err());
        assert!(refs.valid(None, 0));
        assert_eq!(refs.bind_at(Some(&layout), 0, 2, key(3)).unwrap(), bss);
        assert_eq!(probes.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(refs.ids().eq([key(3)]));
        assert_eq!(refs.bind_at(Some(&layout), 1, 0, key(1)).unwrap(), ro.as_ptr() as u64);
        assert_eq!(refs.bind(Some(&layout), 0, key(3)).unwrap(), bss);
        assert!(refs.valid(Some(&layout), 0) && !refs.valid(Some(&layout), 1));
        assert!(layout.bind_image(key(12), &D::StaticAddr(key(3)), false).is_err());
        layout.bind_image(key(13), &D::Static(key(3)), false).unwrap();
        assert!(matches!(layout.code_local(key(13)), Ok(Local::Domain(n)) if n == 64 + data.map[2].offset));

        let mut flipped = raw.to_vec();
        *flipped.last_mut().unwrap() ^= 1;
        let bad = VerifiedBlocks::new(&flipped, tables.data_image_hashes, Some(STREAM_BLOCK)).unwrap();
        let mut slabs = DataSlabs::open(&bad, &launch, map.stored_len()).unwrap();
        assert_eq!(slabs.materialize(&bad, &mut ro, &mut rw, 1, |_| 1, &[2], 4), Err(WireError::CorruptBlock));
        assert!(slabs.into_layout(|_| unreachable!(), 0).is_err());
    }

    #[test]
    fn nested_ro_and_cycles_rehome_only_the_domain_closure() {
        let packed = [
            Packed::ro(1, &[55, 55], &[pointer(0, 12)]),
            Packed::ro(2, &[55, 55], &[pointer(8, 11), pointer(0, 13)]),
            Packed::new(meta(3, Owner::Static, 8), DataKind::Data, &[7], &[]),
            Packed::ro(4, &[55, 55], &[pointer(0, 0)]),
            Packed::ro(5, &[55], &[pointer(0, 14)]),
        ];
        let graph = DataGraph::new(packed.iter().map(Packed::read), [
            (key(11), D::Data(key(1))), (key(12), D::Data(key(2))),
            (key(13), D::Static(key(3))), (key(14), D::Data(key(4))),
        ]).unwrap();
        let mut result = DomainRehomer::layout(&graph, &[0, 1], &mut Fake::default()).unwrap();
        assert_eq!(result.images().count(), 8);
        for d in [0, 1] {
            let single = DomainRehomer::layout(&graph, &[d], &mut Fake::default()).unwrap();
            for (_, id, image) in single.images() {
                let expected = result.image(d, id).unwrap();
                assert_eq!((image.address, image.size, &image.bytes), (expected.address, expected.size, &expected.bytes));
            }
            // Split the cycle across workers and exercise an uneven final chunk.
            for workers in [3, 5] {
                let parallel = DomainRehomer::layout_with_workers(&graph, &[d], &mut Fake::default(), workers, false).unwrap();
                assert_eq!(parallel.images().count(), single.images().count());
                for (domain, id, image) in parallel.images() {
                    let expected = single.image(d, id).unwrap();
                    assert_eq!(domain, (id.0[0] <= 3).then_some(d));
                    assert_eq!((image.address, image.size, &image.bytes), (expected.address, expected.size, &expected.bytes));
                }
            }
            let [c, b, s, p, q] = [1, 2, 3, 4, 5].map(|n| result.image(d, key(n)).unwrap());
            assert_eq!((word(c, 0), word(c, 8)), (b.address, 55));
            assert_eq!((word(b, 0), word(b, 8)), (s.address, c.address));
            assert_eq!((word(p, 0), word(q, 0)), (p.address, p.address));
            assert_eq!(word(s, 0), 7);
        }
        for n in 1..=5 {
            assert_eq!(result.image(0, key(n)).unwrap().address == result.image(1, key(n)).unwrap().address, n >= 4);
        }
        result.images_mut().unwrap().find(|(d, id, _)| *d == Some(0) && *id == key(3)).unwrap().2.bytes[0] = 42;
        assert_eq!(word(result.image(1, key(3)).unwrap(), 0), 7);
        assert!(matches!(result.code_local(key(13)), Ok(Local::Domain(0x300))));
        assert!(result.code_local(key(12)).is_err());
        assert!(result.demand_local(key(12), &D::Data(key(2))).unwrap().is_none());
        assert!(result.demand_local(key(12), &D::Rw(key(2))).is_err());
        assert!(result.demand_local(key(12), &D::Data(key(6))).is_err());
        assert!(matches!(result.demand_local(key(14), &D::Data(key(4))), Ok(Some(Local::Symbol(_)))));

        let replica = DomainRehomer::layout(&graph, &[0, 1], &mut Fake::default()).unwrap();
        let mut edges = ImageRefs::default();
        assert!(edges.valid(None, 0));
        assert!(edges.bind(None, 0, key(4)).is_err());
        assert!(edges.bind(Some(&result), 0, key(6)).is_err());
        assert!(edges.bind(Some(&result), 2, key(3)).is_err());
        assert_eq!(edges.bind(Some(&result), 0, key(4)).unwrap(), result.image(1, key(4)).unwrap().address);
        assert!(edges.valid(Some(&result), 1));
        assert!(result.images_mut().is_err());
        assert!(!edges.valid(Some(&replica), 0));
        assert!(edges.bind(Some(&replica), 0, key(3)).is_err());
        assert_eq!(edges.bind(Some(&result), 0, key(3)).unwrap(), result.image(0, key(3)).unwrap().address);
        assert!(edges.valid(Some(&result), 0));
        assert!(!edges.valid(Some(&result), 1));
        assert!(!edges.valid(None, 0));
        assert_eq!(edges.ids().collect::<Vec<_>>(), [key(4), key(3)]);
        edges.indices.push(usize::MAX);
        assert!(!edges.valid(Some(&result), 0));
    }

    #[test]
    fn mapped_layout_borrows_only_shared_literals() {
        let packed = [
            Packed::ro(1, &[55], &[]),
            Packed::ro(2, &[0], &[pointer(0, 11)]),
            Packed::ro(3, &[77], &[]),
            Packed::new(meta(4, Owner::Static, 8), DataKind::Bss, &[], &[]),
        ];
        let graph = DataGraph::new(packed.iter().map(Packed::read), [
            (key(11), D::Data(key(1))), (key(12), D::Rw(key(3))),
        ]).unwrap();
        let owned = DomainRehomer::layout(&graph, &[0], &mut Fake::default()).unwrap();
        assert_eq!(word(owned.image(0, key(1)).unwrap(), 0), 55);
        for workers in [1, 3] {
            let mapped = DomainRehomer::layout_with_workers(&graph, &[0], &mut Fake::default(), workers, true).unwrap();
            assert_eq!(mapped.images().count(), packed.len());
            for ((domain, id, image), checked) in mapped.images().zip(graph.records()) {
                let expected = owned.image(0, id).unwrap();
                let direct = checked.direct_init(domain, true);
                assert_eq!(direct.is_some(), id == key(1));
                assert_eq!(direct.unwrap_or(&image.bytes), expected.bytes.as_slice());
                assert_eq!(image.bytes.is_empty(), id == key(1) || id == key(4));
            }
            assert_eq!(word(mapped.image(0, key(2)).unwrap(), 0), mapped.image(0, key(1)).unwrap().address);
            assert_eq!(word(mapped.image(0, key(3)).unwrap(), 0), 77);
        }
    }

    #[test]
    fn canonical_sites_and_rejected_batches() {
        let edges = [pointer(0, 12), pointer(8, 11)];
        let a = Packed::ro(1, &[55, 66], &edges);
        let b = Packed::ro(1, &[77, 88], &[edges[1], edges[0]]);
        assert_eq!(a.bytes, b.bytes);
        let ro = Packed::ro(2, &[33], &[]);
        let symbols = [(key(11), D::Data(key(2))), (key(12), D::Rw(key(2)))];
        assert!(DataGraph::new([a.read(), b.read(), ro.read()], symbols.clone()).is_err());
        let graph = DataGraph::new([ro.read(), a.read()], symbols).unwrap();
        let mut result = DomainRehomer::layout(&graph, &[1, 0], &mut Fake::default()).unwrap();
        assert!(matches!(result.code_local(key(12)), Ok(Local::Domain(0x200))));
        result.release_bindings();
        assert!(result.code_local(key(12)).is_err());
        assert!(result.image(2, key(1)).is_none());
        assert!(result.image(0, key(0)).is_none());
        assert!(result.image(0, key(3)).is_none());
        for d in [0, 1] {
            let pair = result.image(d, key(1)).unwrap();
            assert_eq!(word(pair, 0), result.image(d, key(2)).unwrap().address);
            assert_eq!(word(pair, 8), word(pair, 0));
        }
        let bad = Packed::ro(3, &[0], &[Pointer { addend: i64::MIN, ..pointer(0, 0) }]);
        let graph = DataGraph::new([ro.read(), bad.read()], []).unwrap();
        for (workers, mapped) in [(1, false), (2, false), (1, true), (2, true)] {
            let result = DomainRehomer::layout_with_workers(&graph, &[0], &mut Fake::default(), workers, mapped);
            assert!(matches!(result, Err(WireError::Invalid { field: "initializer relocation" })));
        }
    }

    #[test]
    fn only_a_checked_callable_patch_can_supply_an_implicit_thunk() {
        let callable = Packed::ro(1, &[0], &[Pointer { role: RelocRole::Thunk, ..pointer(0, 11) }]);
        let address = Packed::ro(1, &[0], &[pointer(0, 11)]);
        let graph = |packed: &Packed, symbols, direct| {
            let (r, meta) = packed.read();
            DataGraph::from_tables(vec![CheckedData::new(r, meta)?], symbols,
                |k| direct && k == &key(11)).map(|graph| graph.into_tables().1)
        };
        let publish = |packed: &Packed, symbols: &[(Id, D)]| {
            let (r, meta) = packed.read();
            DataGraph::check_publication(&[CheckedData::new(r, meta)?], symbols, &BakedRefs::default())
        };
        assert_eq!(graph(&callable, BTreeMap::new(), true).unwrap()[&key(11)], D::Thunk(key(11)));
        let named = BTreeMap::from([(key(11), D::Thunk(key(7)))]);
        for body in [&address, &callable] {
            for table in [named.clone(), BTreeMap::new()] {
                let sorted: Vec<_> = table.clone().into_iter().collect();
                assert_eq!(publish(body, &sorted), graph(body, table, false).map(drop));
            }
        }
        let thunk = (key(11), D::Thunk(key(7)));
        assert!(publish(&callable, &[thunk.clone(), thunk.clone()]).is_err());
        assert!(publish(&callable, &[(key(12), D::Thunk(key(7))), thunk]).is_err());
        assert_eq!(graph(&callable, named.clone(), true).unwrap(), named);
        assert!(graph(&callable, BTreeMap::new(), false).is_err());
        assert!(graph(&address, BTreeMap::new(), true).is_err());
        assert!(graph(&address, named, true).is_err());
    }

    #[test]
    fn allocation_sites_and_absolute_statics() {
        let packed = [
            Packed::new(meta(1, Owner::Allocation, 8), DataKind::Bss, &[], &[]),
            Packed::new(meta(2, Owner::Allocation, 8), DataKind::Bss, &[], &[]),
            Packed::ro(3, &[0; 3], &[pointer(0, 11), pointer(8, 12), pointer(16, 11)]),
        ];
        let graph = DataGraph::new(packed.iter().map(Packed::read),
            [(key(11), D::Rw(key(1))), (key(12), D::Rw(key(2)))]).unwrap();
        let mut rx = Fake::default();
        let result = DomainRehomer::layout(&graph, &[0, 1], &mut rx).unwrap();
        for domain in [0, 1] {
            let table = result.image(domain, key(3)).unwrap();
            assert_eq!(word(table, 0), word(table, 16));
            assert_ne!(word(table, 0), word(table, 8));
            assert_eq!(word(table, 8), result.image(domain, key(2)).unwrap().address);
        }
        let s = Packed::new(meta(4, Owner::Static, 8), DataKind::Bss, &[], &[]);
        let graph = DataGraph::new([s.read()], [(key(1), D::StaticAddr(key(4)))]).unwrap();
        assert!(DomainRehomer::layout(&graph, &[0], &mut rx).is_err());
        rx.absolute = true;
        assert!(DomainRehomer::layout(&graph, &[0, 1], &mut rx).is_err());
        assert!(DomainRehomer::layout(&graph, &[1], &mut rx).is_err());
        let result = DomainRehomer::layout(&graph, &[0], &mut rx).unwrap();
        assert!(matches!(result.code_local(key(1)), Ok(Local::Symbol(0x100400))));
    }

    #[test]
    fn imports_require_both_permissions_and_the_declared_signature() {
        let optional = Import { kind: ImportKind::Function, abi: key(2), def: key(3),
            name: "optional_audio".into(), policy: ImportPolicy::Optional };
        let mut rx = Fake::default();
        let link = |desc: D, rx: &mut Fake| {
            let graph = DataGraph::new([], [(key(1), desc)])?;
            DomainRehomer::layout(&graph, &[0], rx)?.code_local(key(1))
        };
        let missing = D::Missing(optional.clone());
        assert!(link(missing.clone(), &mut rx).is_err());
        rx.optional = true;
        rx.wrong_abi = true;
        assert!(link(missing.clone(), &mut rx).is_err());
        rx.wrong_abi = false;
        for desc in [
            D::Foreign(Import { policy: ImportPolicy::Required, ..optional.clone() }),
            D::Foreign(Import { kind: ImportKind::Static, policy: ImportPolicy::Required, ..optional.clone() }),
            D::Missing(Import { kind: ImportKind::Static, ..optional.clone() }),
            D::Missing(Import { name: "__relax_required".into(), ..optional.clone() }),
            D::Rt { entry: "panic_site".into(), abi: key(2) },
            D::Provided { binding: key(2), name: "shim:required".into() },
            D::Static(key(5)), D::Data(key(6)),
        ] {
            assert!(link(desc, &mut rx).is_err());
        }
        assert!(rx.stubs.is_empty());
        assert!(matches!(link(missing.clone(), &mut rx), Ok(Local::Symbol(0x4321))));
        assert_eq!(rx.stubs, ["optional_audio"]);
        rx.present = true;
        assert!(link(missing, &mut rx).is_err());
        assert!(matches!(link(D::Foreign(optional), &mut rx), Ok(Local::Symbol(0x1234))));
        let sandbox = D::Sandbox { domain: key(3), target: Sandbox::SbTable };
        assert!(link(sandbox.clone(), &mut rx).is_err());
        rx.sandbox = Some(key(3));
        assert!(matches!(link(sandbox, &mut rx), Ok(Local::Symbol(0x7700))));
        assert!(matches!(link(D::Rt { entry: "tls_base".into(), abi: key(2) }, &mut rx), Ok(Local::TlsBase)));
    }

    #[test]
    fn ordered_tls_preserves_access_and_first_use() {
        let t = Tls { def: key(20), order: 2, initializer: key(1), size: 8, align: 8, first_use: Some(8),
            form: TlsForm::FixedTp, key: KeyShape::X64Disp, slow: key(40) };
        let zero = Tls { def: key(21), order: 1, initializer: key(2), first_use: None, form: TlsForm::Block, ..t.clone() };
        for shape in [KeyShape::TwoLoad, KeyShape::X64Disp, KeyShape::Arm64Scaled, KeyShape::Arm64Signed] {
            round_trip(&D::ThreadLocal(Tls { key: shape, ..t.clone() }));
        }
        round_trip(&D::ThreadLocal(zero.clone()));
        let packed = [
            Packed::new(meta(1, Owner::ThreadLocal, 8), DataKind::Tls, &[7], &[]),
            Packed::new(meta(2, Owner::ThreadLocal, 8), DataKind::TlsBss, &[], &[]),
        ];
        let graph = DataGraph::new(packed.iter().map(Packed::read),
            [(key(11), D::ThreadLocal(t)), (key(12), D::ThreadLocal(zero))]).unwrap();
        let mut rx = Fake::default();
        let result = DomainRehomer::layout(&graph, &[0, 1], &mut rx).unwrap();
        assert_eq!(rx.tls, [1, 2]);
        assert!(matches!(result.code_local(key(11)), Ok(Local::Symbol(512))));
        assert_eq!(word(result.image(1, key(1)).unwrap(), 0), 7);
        rx.block_only = true;
        assert!(DomainRehomer::layout(&graph, &[0], &mut rx).is_err());
    }

    #[test]
    fn tls_definition_prefix_ties_use_the_full_path() {
        let first = key(20);
        let mut last = first;
        last.0[31] += 1;
        let order = Tls::definition_order(first);
        assert_eq!(order, Tls::definition_order(last));
        let packed = [
            Packed::new(meta(1, Owner::ThreadLocal, 8), DataKind::TlsBss, &[], &[]),
            Packed::new(meta(2, Owner::ThreadLocal, 8), DataKind::TlsBss, &[], &[]),
        ];
        let tls = |def, initializer, order| D::ThreadLocal(Tls { def, order, initializer, size: 8, align: 8, first_use: None,
            form: TlsForm::Block, key: KeyShape::X64Disp, slow: key(40) });
        let graph = |a, b| DataGraph::new(packed.iter().map(Packed::read), [(key(11), a), (key(12), b)]);
        for (a, b, earlier) in [(first, last, key(11)), (last, first, key(12))] {
            let g = graph(tls(a, key(1), order), tls(b, key(2), order)).unwrap();
            let result = DomainRehomer::layout(&g, &[0], &mut Fake::default()).unwrap();
            assert!(matches!(result.code_local(earlier), Ok(Local::Symbol(256))));
        }
        assert!(graph(tls(first, key(1), 0), tls(last, key(2), 0)).is_err());
        assert!(graph(tls(first, key(1), order), tls(first, key(2), order)).is_err());
        assert!(graph(tls(first, key(1), order), tls(last, key(1), order)).is_err());
        assert!(graph(tls(first, key(1), order), tls(last, key(2), order ^ 1)).is_err());
    }

    #[test]
    fn vtable_drop_method_hole_and_supertable() {
        let vtable = |n, init: &[u64], pointers: &[Pointer]| {
            let mut m = meta(n, Owner::Named, init.len() as u64 * 8);
            if n == 1 { m.owner = Owner::MadeVtable; }
            m.vtable = Some(Vtable { concrete: key(21), dyn_type: key(30 + n), made: key(40 + n), makers: vec![key(81), key(82)] });
            let packed = Packed::new(m.clone(), DataKind::Vtable, init, pointers);
            assert_eq!(packed.read().1, m);
            // The same initializer can be shared by two app images whose
            // sets of functions constructing the vtable are disjoint.
            m.vtable.as_mut().unwrap().makers = vec![key(83)];
            let other = Packed::new(m.clone(), DataKind::Vtable, init, pointers);
            assert_eq!(packed.bytes, other.bytes);
            assert_ne!(packed.metadata, other.metadata);
            assert_eq!(other.read().1, m);
            assert_eq!(packed.read().1.vtable.unwrap().makers, [key(81), key(82)]);
            packed
        };
        let a = vtable(1, &[55, 16, 8, 55, 0, 55], &[
            Pointer { role: RelocRole::Thunk, ..pointer(0, 11) },
            Pointer { role: RelocRole::Thunk, ..pointer(24, 12) }, pointer(40, 13),
        ]);
        let b = vtable(2, &[0, 16, 8], &[]);
        let graph = DataGraph::new([a.read(), b.read()], [
            (key(11), D::Thunk(key(1))), (key(12), D::Thunk(key(2))), (key(13), D::Data(key(2))),
            (key(41), D::Made(key(1))), (key(42), D::Made(key(2))),
        ]).unwrap();
        let result = DomainRehomer::layout(&graph, &[0, 1], &mut Fake::default()).unwrap();
        let vt = result.image(0, key(1)).unwrap();
        assert_eq!(vt.bytes, words(&[0x5001, 16, 8, 0x5002, 0, result.image(1, key(2)).unwrap().address]));
    }

    #[test]
    fn packed_words_ranges_and_unknown_provenance() {
        let mut m = meta(1, Owner::Content, 24);
        m.provenance = Provenance::Relocs;
        m.initialized = vec![1..9, 16..24];
        let mut bytes = vec![0; 24];
        bytes[1..9].fill(0xff);
        bytes[16..].fill(0xff);
        let encode = |ptrs: Option<&[Pointer]>| encode_initializer(&m, DataKind::Rodata, 8, 24, &bytes, ptrs);
        assert!(encode(None).is_err());
        assert!(encode(Some(&[pointer(0, 0)])).is_err());
        assert!(encode(Some(&[pointer(1, 0), pointer(1, 0)])).is_err());
        let image = encode(Some(&[Pointer { addend: -1, ..pointer(1, 0) }])).unwrap();
        let rec = DataRecord::decode(&image).unwrap();
        assert_eq!(&rec.init[..16], &[0; 16]);
        assert_eq!(&rec.init[16..], &[0xff; 8]);
        let mut metadata = Vec::new();
        m.encode(&mut metadata).unwrap();
        for n in 0..metadata.len() { assert!(DataMeta::decode(&metadata[..n], &rec).is_err()); }
        let digest = rec.digest(&crate::cache::pool_pack::WireSha).unwrap();
        let checked = CheckedData::decode(&image, digest, &metadata).unwrap();
        assert_eq!(checked.parts(), (&rec, &m));
        assert!(CheckedData::decode(&image, Id::ZERO, &metadata).is_err());
        let mut malformed = metadata.clone();
        malformed[1..1 + Id::LEN].copy_from_slice(&key(2).0);
        assert!(CheckedData::decode(&image, digest, &malformed).is_err());
        let invalid = DataRecord { align: 0, ..rec };
        assert!(DataGraph::new([(invalid, m.clone())], []).is_err());
        let graph = DataGraph::new([(rec, m)], []).unwrap();
        let result = DomainRehomer::layout(&graph, &[0], &mut Fake::default()).unwrap();
        let image = result.image(0, key(1)).unwrap();
        assert_eq!(word(image, 1), image.address - 1);
    }
}
