//! A sealed native startup cache. All offsets are little endian. Only the header and
//! compressed boot section are inspected during load. The last six words of the boot
//! section locate the key offsets, key arena and reload records in the mapped tail.

use super::{image::*, *};
use crate::jit::{self, PcFiles, PcMap, SnapshotBindings};
use relax_base::inflate::crc32;
use std::{io::Write, path::Path, sync::Arc};

const MAGIC: &[u8; 8] = b"MKPCOD01";
const FORMAT_VERSION: u32 = 3;
const HEADER_CRC: usize = 8 + 3 * 4 + 32 + 3 * 8 + 4 + 2 * 8 + 4 + 4 * 4 + 8;
const HEADER: usize = HEADER_CRC + 4;
const _: () = assert!(HEADER == 128);
const PAGE: usize = 4096;

fn arch() -> u32 {
    if cfg!(target_arch = "aarch64") {
        1
    } else if cfg!(target_arch = "x86_64") {
        2
    } else {
        0
    }
}

fn align_up(n: usize, align: usize) -> Option<usize> {
    if !align.is_power_of_two() {
        return None;
    }
    Some(n.checked_add(align - 1)? & !(align - 1))
}

#[derive(Default, Debug, Clone, Copy)]
pub(crate) struct Extent {
    off: u32,
    len: u32,
}

impl Extent {
    fn append(dst: &mut Vec<u8>, src: &[u8]) -> Option<Self> {
        let off = dst.len().try_into().ok()?;
        u32::try_from(dst.len().checked_add(src.len())?).ok()?;
        dst.extend_from_slice(src);
        Some(Self { off, len: src.len().try_into().ok()? })
    }
    fn pair(self) -> (usize, usize) {
        (self.off as usize, self.len as usize)
    }
    pub(crate) fn get<T>(self, data: &[T]) -> Option<&[T]> {
        data.get(self.off as usize..)?.get(..self.len as usize)
    }
}

trait Wire: Sized {
    fn read(d: &mut D) -> Option<Self>;
    fn write(&self, e: &mut E) -> Option<()>;
}

macro_rules! number {
    ($t:ident) => {
        impl Wire for $t {
            fn read(d: &mut D) -> Option<Self> {
                d.$t()
            }
            fn write(&self, e: &mut E) -> Option<()> {
                e.$t(*self);
                Some(())
            }
        }
    };
}
number!(u8);
number!(u32);
number!(u64);
number!(u128);

impl Wire for bool {
    fn read(d: &mut D) -> Option<Self> {
        match d.u8()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
    fn write(&self, e: &mut E) -> Option<()> {
        (*self as u8).write(e)
    }
}
impl Wire for i64 {
    fn read(d: &mut D) -> Option<Self> {
        Some(d.u64()? as i64)
    }
    fn write(&self, e: &mut E) -> Option<()> {
        (*self as u64).write(e)
    }
}
impl Wire for Extent {
    fn read(d: &mut D) -> Option<Self> {
        Some(Self { off: d.u32()?, len: d.u32()? })
    }
    fn write(&self, e: &mut E) -> Option<()> {
        e.u32(self.off);
        e.u32(self.len);
        Some(())
    }
}
impl Wire for String {
    fn read(d: &mut D) -> Option<Self> {
        Some(d.str()?.into())
    }
    fn write(&self, e: &mut E) -> Option<()> {
        u32::try_from(self.len()).ok()?;
        e.str(self);
        Some(())
    }
}
impl<T: Wire> Wire for Vec<T> {
    fn read(d: &mut D) -> Option<Self> {
        let n = d.u32()? as usize;
        if n > d.b.len() - d.p {
            return None;
        }
        // Every element consumes input. Grow only as the records are decoded.
        let mut rows = Vec::new();
        for _ in 0..n {
            rows.push(T::read(d)?);
        }
        Some(rows)
    }
    fn write(&self, e: &mut E) -> Option<()> {
        e.u32(self.len().try_into().ok()?);
        for row in self {
            row.write(e)?;
        }
        Some(())
    }
}
impl Wire for (u32, u32) {
    fn read(d: &mut D) -> Option<Self> {
        Some((d.u32()?, d.u32()?))
    }
    fn write(&self, e: &mut E) -> Option<()> {
        e.u32(self.0);
        e.u32(self.1);
        Some(())
    }
}

macro_rules! record {
    ($name:ident { $($f:ident: $t:ty),+ $(,)? }) => {
        #[derive(Default, Clone)]
        struct $name { $($f: $t),+ }
        impl Wire for $name {
            fn read(d: &mut D) -> Option<Self> { Some(Self { $($f: Wire::read(d)?),+ }) }
            fn write(&self, e: &mut E) -> Option<()> { $(self.$f.write(e)?;)+ Some(()) }
        }
    };
}
#[derive(Clone, Copy)]
pub(crate) struct AliasRecord {
    pub(crate) alias: u32,
    pub(crate) phys: u32,
    pub(crate) crates: Extent,
    pub(crate) deps: Extent,
}

impl Wire for AliasRecord {
    fn read(d: &mut D) -> Option<Self> {
        Some(Self { alias: d.u32()?, phys: d.u32()?, crates: Extent::read(d)?, deps: Extent::read(d)? })
    }
    fn write(&self, e: &mut E) -> Option<()> {
        e.u32(self.alias);
        e.u32(self.phys);
        self.crates.write(e)?;
        self.deps.write(e)
    }
}

record!(Obj { key: u128, off: u32, len: u32, align: u32, vtable: bool, name: u32 });
record!(Pointer { off: u32, kind: u8, target: u32, add: i64 });
record!(Static { def: Extent, size: u32, align: u32, init: Extent, zero: bool, rels: Extent });
record!(Tls { storage: u32, def: Extent, size: u32, align: u32, zero: bool, fixed: bool, shape: u8 });
record!(Rw { size: u64, align: u64 });
record!(Slot {
    id: u32,
    tier: u8,
    entry: u128,
    sum: u64,
    ran: bool,
    code: Extent,
    host: Extent,
    host_crc: u32,
    part_off: u32,
    part: Extent,
    part_crc: u32,
    pc: Extent,
    pc_crc: u32,
    rel: Extent,
    name: u32
});
record!(Reload { id: u32, inlined: Vec<u32>, kept: Vec<u32>, nounwind: Vec<u32>, nocapture: Vec<u32>,
    files: Vec<u64>, makes: Vec<u32>, guards: Vec<(u32,u32)>, slots: Vec<u32>, taken: Vec<u32>, sym_refs: Vec<u32> });

#[derive(Clone, Copy)]
enum Target {
    Rt(u32),
    Data(u32),
    Static(u32),
    Foreign(u32, Extent, bool),
    Site(u32, u32, u32, u32, u32),
    Thunk(u32),
    Rw(u32),
    Provided(u32),
    Copy(u32),
    Tls(u32),
    Tier(u32),
    Note(u32),
    Made(u32),
}

#[derive(Clone, Copy)]
struct Symbol {
    target: Target,
    off: i64,
}

impl Wire for Symbol {
    fn read(d: &mut D) -> Option<Self> {
        use Target::*;
        let tag = d.u8()?;
        let i = d.u32()?;
        let target = match tag {
            1 => Rt(i),
            2 => Data(i),
            3 => Static(i),
            4 => Foreign(i, Extent::read(d)?, bool::read(d)?),
            6 => Site(i, d.u32()?, d.u32()?, d.u32()?, d.u32()?),
            7 => Thunk(i),
            8 => Rw(i),
            9 => Provided(i),
            10 => Copy(i),
            11 => Tls(i),
            12 => Tier(i),
            19 => Note(i),
            28 => Made(i),
            _ => return None,
        };
        Some(Self { target, off: d.u64()? as i64 })
    }
    fn write(&self, e: &mut E) -> Option<()> {
        use Target::*;
        let (tag, id) = match self.target {
            Rt(i) => (1, i),
            Data(i) => (2, i),
            Static(i) => (3, i),
            Foreign(i, ..) => (4, i),
            Site(i, ..) => (6, i),
            Thunk(i) => (7, i),
            Rw(i) => (8, i),
            Provided(i) => (9, i),
            Copy(i) => (10, i),
            Tls(i) => (11, i),
            Tier(i) => (12, i),
            Note(i) => (19, i),
            Made(i) => (28, i),
        };
        e.u8(tag);
        e.u32(id);
        match self.target {
            Foreign(_, def, missing) => {
                def.write(e)?;
                missing.write(e)?;
            }
            Site(_, pos, line, col, msg) => {
                e.u32(pos);
                e.u32(line);
                e.u32(col);
                e.u32(msg);
            }
            _ => {}
        }
        self.off.write(e)
    }
}

#[derive(Default)]
struct Boot {
    strings: Vec<String>,
    provided_crates: Vec<u32>,
    ctors: Vec<u32>,
    ro_align: u64,
    objects: Vec<Obj>,
    ro: Vec<u8>,
    ro_rels: Vec<Pointer>,
    statics: Vec<Static>,
    init: Vec<u8>,
    init_rels: Vec<Pointer>,
    tls: Vec<Tls>,
    rw: Vec<Rw>,
    syms: Vec<Symbol>,
    slots: Vec<Slot>,
    names: Vec<u32>,
    code: Vec<u8>,
    rels: Vec<u8>,
    alias_crates: Vec<u128>,
    aliases: Vec<AliasRecord>,
    pc_files: Vec<u32>,
    keys: Extent,
    arena: Extent,
    reload: Extent,
}

impl Wire for Boot {
    fn write(&self, e: &mut E) -> Option<()> {
        self.strings.write(e)?;
        self.provided_crates.write(e)?;
        self.ctors.write(e)?;
        e.u64(self.ro.len() as u64);
        e.u64(self.ro_align);
        self.objects.write(e)?;
        e.0.extend_from_slice(&self.ro);
        self.ro_rels.write(e)?;
        self.statics.write(e)?;
        for b in [&self.init, &self.code, &self.rels] {
            u32::try_from(b.len()).ok()?;
        }
        e.bytes(&self.init);
        self.init_rels.write(e)?;
        self.tls.write(e)?;
        self.rw.write(e)?;
        self.syms.write(e)?;
        self.slots.write(e)?;
        self.names.write(e)?;
        e.bytes(&self.code);
        e.bytes(&self.rels);
        self.alias_crates.write(e)?;
        self.aliases.write(e)?;
        self.pc_files.write(e)?;
        self.keys.write(e)?;
        self.arena.write(e)?;
        self.reload.write(e)
    }

    fn read(d: &mut D) -> Option<Self> {
        let strings = Vec::read(d)?;
        let provided_crates = Vec::read(d)?;
        let ctors = Vec::read(d)?;
        let ro_size = usize::try_from(d.u64()?).ok()?;
        Some(Self {
            strings,
            provided_crates,
            ctors,
            ro_align: d.u64()?,
            objects: Vec::read(d)?,
            ro: d.take(ro_size)?.to_vec(),
            ro_rels: Vec::read(d)?,
            statics: Vec::read(d)?,
            init: d.bytes()?.to_vec(),
            init_rels: Vec::read(d)?,
            tls: Vec::read(d)?,
            rw: Vec::read(d)?,
            syms: Vec::read(d)?,
            slots: Vec::read(d)?,
            names: Vec::read(d)?,
            code: d.bytes()?.to_vec(),
            rels: d.bytes()?.to_vec(),
            alias_crates: Vec::read(d)?,
            aliases: Vec::read(d)?,
            pc_files: Vec::read(d)?,
            keys: Extent::read(d)?,
            arena: Extent::read(d)?,
            reload: Extent::read(d)?,
        })
    }
}

struct Header {
    flags: u32,
    comp: usize,
    comp_len: usize,
    raw_len: usize,
    boot_crc: u32,
    tail: usize,
    tail_len: usize,
    tail_crc: u32,
    total: u32,
    linked: u32,
    main: u32,
    lang: u32,
}

impl Header {
    fn encode(&self, seal: &[u8; 32]) -> Vec<u8> {
        let mut e = E(MAGIC.to_vec());
        e.u32(FORMAT_VERSION);
        e.u32(self.flags);
        e.u32(arch());
        e.0.extend_from_slice(seal);
        for n in [self.comp, self.comp_len, self.raw_len] {
            e.u64(n as u64);
        }
        e.u32(self.boot_crc);
        e.u64(self.tail as u64);
        e.u64(self.tail_len as u64);
        e.u32(self.tail_crc);
        for n in [self.total, self.linked, self.main, self.lang] {
            e.u32(n);
        }
        e.u64(0);
        e.u32(crc32(&e.0));
        e.0
    }

    fn decode(file: &[u8], seal: &[u8; 32]) -> Result<Self, String> {
        let head = file.get(..HEADER).ok_or("truncated code snapshot header")?;
        if crc32(&head[..HEADER_CRC]).to_le_bytes() != head[HEADER_CRC..] {
            return Err("code snapshot header checksum mismatch".into());
        }
        let mut d = D { b: head, p: 0 };
        if d.take(8) != Some(MAGIC) || d.u32() != Some(FORMAT_VERSION) {
            return Err("unknown code snapshot format".into());
        }
        let flags = d.u32().unwrap();
        if flags & !3 != 0 || arch() == 0 || d.u32() != Some(arch()) {
            return Err("incompatible code snapshot target or flags".into());
        }
        if d.take(32) != Some(seal) {
            return Err("code snapshot seal mismatch".into());
        }
        let size = |d: &mut D| usize::try_from(d.u64().unwrap()).map_err(|_| "code snapshot extent overflow");
        let h = Self {
            flags,
            comp: size(&mut d)?,
            comp_len: size(&mut d)?,
            raw_len: size(&mut d)?,
            boot_crc: d.u32().unwrap(),
            tail: size(&mut d)?,
            tail_len: size(&mut d)?,
            tail_crc: d.u32().unwrap(),
            total: d.u32().unwrap(),
            linked: d.u32().unwrap(),
            main: d.u32().unwrap(),
            lang: d.u32().unwrap(),
        };
        if d.u64() != Some(0)
            || h.comp != PAGE
            || h.comp.checked_add(h.comp_len).and_then(|n| align_up(n, PAGE)) != Some(h.tail)
            || h.tail.checked_add(h.tail_len) != Some(file.len())
            || h.linked == 0
            || h.linked > h.total
        {
            return Err("invalid code snapshot extents or slot counts".into());
        }
        Ok(h)
    }
}

pub struct LoadedCodeSnap {
    pub unit: Box<Unit>,
    pub ctor_slots: Vec<u32>,
    pub main_slot: u32,
    pub lang_start_slot: Option<u32>,
}
// The owning boot thread transfers the unit before entering it. Later mutations use the owner.
unsafe impl Send for LoadedCodeSnap {}

fn manifest_section(payload: &[u8]) -> Result<&[u8], String> {
    let mut d = D { b: payload, p: 0 };
    let version = d.u32().ok_or("truncated startup manifest version")?;
    if version != ENTRY_VERSION { return Err(format!("unsupported startup manifest version {version}")); }
    if d.u32() != Some(MANIFEST_SPLIT_MAGIC) { return Err("startup manifest has no split header".into()); }
    let frame = d.u32().ok_or("missing manifest frame size")? as usize;
    d.u32().ok_or("truncated manifest frame header")?;
    d.take(align_up(frame, 8).ok_or("manifest frame size overflow")?).ok_or("truncated manifest frame")?;
    if d.u32() != Some(IMAGE_MAGIC_SPLIT_V3) { return Err("manifest has no split V3 image".into()); }
    Ok(&payload[d.p..])
}

// The caller keeps the unit alive. Every unit/cache borrow ends inside an owner call.
// All cursors, maps and the pinned image belong to the recording thread between slices.
struct CaptureOwner<'a> {
    up: *mut Unit,
    cache: *mut Cache,
    patch_gen: u32,
    collect_epoch: u64,
    stop: &'a dyn Fn() -> bool,
}

impl CaptureOwner<'_> {
    fn rows(&self, mut rows: std::ops::Range<usize>, mut visit: impl FnMut(&mut Unit, &mut Linker, usize) -> Result<(), String>)
        -> Result<(), String>
    {
        while !rows.is_empty() {
            crate::owner::call(crate::owner::Class::Program, || {
                let u = unsafe { &mut *self.up };
                if u.patch_gen != self.patch_gen || u.tcx.collect_epoch.load(Ordering::Relaxed) != self.collect_epoch
                    || u.cache.as_ref().map(|c| c.get()) != Some(self.cache) {
                    return Err("front or cache changed during snapshot capture".to_string());
                }
                let mut linker = unsafe { Linker::new(self.cache) };
                for (n, i) in rows.by_ref().enumerate() {
                    visit(u, &mut linker, i)?;
                    if n % 64 == 63 && (self.stop)() { break; }
                }
                Ok(())
            })?;
            if !rows.is_empty() { std::thread::sleep(std::time::Duration::from_millis(2)); }
        }
        Ok(())
    }
}

struct Recorder<'a> {
    image: &'a Img<'a>,
    boot: Boot,
    trailers: Vec<u8>,
    pc_maps: Vec<u8>,
    definitions: Vec<u8>,
    keys: Vec<Vec<u8>>,
    key_ids: FxHashMap<Vec<u8>, u32>,
    live: Vec<u32>,
    strings: FxHashMap<String, u32>,
    objects: FxHashMap<u128, u32>,
    image_objects: FxHashMap<u128, usize>,
    initial_keys: FxHashMap<DefId, u128>,
    static_ids: FxHashMap<DefId, u32>,
    tls_ids: FxHashMap<DefId, u32>,
    rw_ids: FxHashMap<(bool, u32, u32), u32>,
    sym_ids: FxHashMap<Vec<u8>, u32>,
    stores: Vec<Arc<Store>>,
    stores_open: bool,
    static_initials: Vec<u32>,
}

impl<'a> Recorder<'a> {
    fn new(owner: &CaptureOwner, count: usize, image: &'a Img<'a>, fresh: Arc<Store>) -> Result<Self, String> {
        use crate::gate::Ids;
        if let Some(i) = image.crate_ok.iter().position(|ok| !ok) {
            return Err(format!("startup image crate {i} fingerprint changed"));
        }
        if let Some(i) = image.key_ok.iter().position(|ok| !ok) {
            return Err(format!("startup image key {i} has stale dependencies"));
        }
        let mut r = Self {
            image,
            boot: Boot { ro_align: 1, ..Default::default() },
            trailers: vec![],
            pc_maps: vec![],
            definitions: vec![],
            keys: vec![],
            key_ids: Default::default(),
            live: vec![],
            strings: Default::default(),
            objects: Default::default(),
            image_objects: image.data.iter().enumerate().map(|(i, o)| (o.key, i)).collect(),
            initial_keys: Default::default(),
            static_ids: Default::default(),
            tls_ids: Default::default(),
            rw_ids: Default::default(),
            sym_ids: Default::default(),
            stores: vec![fresh],
            stores_open: false,
            static_initials: vec![],
        };
        let mut live_by_key = FxHashMap::default();
        owner.rows(0..count, |u, linker, i| {
            let id = u32::try_from(i).map_err(|_| "too many live slots")?;
            if !not_in_image(u, id) {
                if let Some(bytes) = linker.cache().slot_bytes_from(u, id).1 {
                    live_by_key.entry(bytes).or_insert(id);
                }
            }
            Ok(())
        })?;
        // A memoized encoding can survive a removed body. Validate the manifest
        // identities against the live front as well as finding their existing slots.
        owner.rows(0..image.keys.len(), |u, linker, i| {
            let bytes = image.keys.key(i).ok_or_else(|| format!("invalid startup image key extent {i}"))?;
            let id = live_by_key.remove(bytes).ok_or_else(|| format!("startup image key {i} has no live slot"))?;
            let kind = bytes.first().and_then(|b| KeyKind::of(*b)).ok_or_else(|| format!("invalid tag for startup key {i}"))?;
            if matches!(kind, KeyKind::Sandbox | KeyKind::Ctfe) { return Err(format!("unsupported startup key {i}")); }
            let mut d = D { b: bytes, p: 0 };
            let saved = linker.cache().closed_body.take();
            let key = linker.dec_fnkey(u, &mut d, 0);
            let closed = std::mem::replace(&mut linker.cache().closed_body, saved);
            let key = u.slot_key_form(key.ok_or_else(|| format!("could not decode startup key {i} for slot {id}"))?);
            if d.p != bytes.len() {
                return Err(format!("startup key {i} decoded {} of {} bytes", d.p, bytes.len()));
            }
            let f = &u.fns[id as usize];
            if !matches!(f.key, FnKey::Glue(jit::GLUE_UNNAMED, _)) && f.key != key {
                return Err(format!("startup key {i} disagrees with live slot {id}"));
            }
            let name = if f.name.is_empty() {
                let name = closed_body_slot_name(u, &key, closed).unwrap_or_else(|| crate::lower::fn_name(u, &key));
                r.slot_name(&name)?
            } else { r.slot_name(&f.name)? };
            r.boot.names.push(name);
            r.key_ids.insert(bytes.into(), i as u32);
            r.keys.push(bytes.into());
            r.live.push(id);
            Ok(())
        })?;
        let mut extra: Vec<_> = live_by_key.into_iter().collect();
        extra.sort_unstable_by_key(|(_, id)| *id);
        let first = r.live.len();
        for (bytes, id) in extra {
            r.key_ids.insert(bytes.clone(), r.keys.len().try_into().map_err(|_| "too many snapshot keys")?);
            r.keys.push(bytes);
            r.live.push(id);
        }
        owner.rows(first..r.live.len(), |u, _, i| {
            let name = r.slot_name(&u.fns[r.live[i] as usize].name)?;
            r.boot.names.push(name);
            Ok(())
        })?;
        owner.rows(0..image.static_obj.len(), |u, linker, i| {
            let (s, o) = image.static_obj[i];
            let b = *image.syms.get(s as usize).ok_or_else(|| format!("invalid static symbol index {s}"))?;
            let pos = match b.first() {
                Some(3) => 1,
                Some(11) => 2,
                tag => return Err(format!("unexpected static symbol {s} tag {tag:?}")),
            };
            let def = linker.cache().dec_def(u, &mut D { b, p: pos }).ok_or_else(|| format!("unresolved static symbol {s}"))?;
            r.initial_keys.insert(def, image.data.get(o as usize).ok_or_else(|| format!("invalid initializer index {o}"))?.key);
            Ok(())
        })?;
        Ok(r)
    }

    fn slot_name(&mut self, name: &str) -> Result<u32, String> {
        if name.is_empty() { Ok(NO_SLOT) } else { self.string(name) }
    }

    fn string(&mut self, s: &str) -> Result<u32, String> {
        if let Some(id) = self.strings.get(s) {
            return Ok(*id);
        }
        let id = self.boot.strings.len().try_into().map_err(|_| "too many snapshot strings")?;
        self.strings.insert(s.into(), id);
        self.boot.strings.push(s.into());
        Ok(id)
    }

    fn obj(&mut self, key: u128) -> Result<u32, String> {
        if let Some(id) = self.objects.get(&key) {
            return Ok(*id);
        }
        let id = self.boot.objects.len().try_into().map_err(|_| "too many snapshot objects")?;
        self.objects.insert(key, id);
        self.boot.objects.push(Obj { key, ..Default::default() });
        Ok(id)
    }

    fn storage(&mut self, u: &Unit, linker: &mut Linker, def: DefId, bytes: &[u8]) -> Result<u32, String> {
        if let Some(&id) = self.static_ids.get(&def) {
            return Ok(id);
        }
        if u.prog.def(def).kind != DefKind::Static || u.is_section_bound(def) {
            return Err(format!("unsupported static storage for {def:?}"));
        }
        let k = match self.initial_keys.get(&def) {
            Some(&k) => k,
            None => {
                let initial = u.snapshot_static_initial(def).ok_or("missing static initializer")?;
                let sym = u.syms.data_at(initial).ok_or("unbound static initializer")?;
                let SymKind::Data(idx) = u.syms.kind(sym.id).ok_or("missing symbol kind")? else { return Err(format!("initializer for {def:?} is not a data object")) };
                linker.cache().data_entry(u, idx).ok_or("missing static data entry")?
            }
        };
        let initial = self.obj(k)?;
        let ty = u.tcx.const_ty(&u.prog, def).ok_or("unknown static type")?;
        let layout = u.layout_of(ty);
        let id = self.boot.statics.len().try_into().map_err(|_| "too many snapshot statics")?;
        self.static_ids.insert(def, id);
        self.static_initials.push(initial);
        // Named static storage is distinct from a tag-10 anonymous domain copy,
        // even when both were initialized from the same immutable object.
        // 'init.off' temporarily names the immutable object until all its relocs are translated.
        self.boot.statics.push(Static {
            def: Extent::append(&mut self.definitions, bytes).ok_or("static definition extent overflow")?,
            size: layout.size.try_into().map_err(|_| "layout.size exceeds snapshot field")?,
            align: layout.align.max(1).try_into().map_err(|_| "layout.align exceeds snapshot field")?,
            init: Extent { off: initial, len: 0 },
            ..Default::default()
        });
        Ok(id)
    }

    fn symbol(&mut self, u: &Unit, linker: &mut Linker, b: &[u8], owner: (bool, u32)) -> Result<u32, String> {
        let local = b.first().ok_or("empty symbol")? == &8;
        if !local {
            if let Some(&id) = self.sym_ids.get(b) {
                return Ok(id);
            }
        }
        let mut d = D { b, p: 0 };
        let tag = d.u8().ok_or("truncated symbol tag or TLS shape")?;
        let target = match tag {
            1 => Target::Rt(self.string(d.str().ok_or("invalid symbol name")?)?),
            2 | 10 => {
                let id = self.obj(d.u128().ok_or("truncated data key")?)?;
                if tag == 2 {
                    Target::Data(id)
                } else {
                    Target::Copy(id)
                }
            }
            3 | 4 | 11 => {
                let shape = if tag == 11 { d.u8().ok_or("truncated symbol tag or TLS shape")? } else { 0 };
                let begin = d.p;
                let def = linker.cache().dec_def(u, &mut d).ok_or("unresolved symbol definition")?;
                let bytes = &b[begin..d.p];
                if tag == 4 {
                    let name = u.link_name(def);
                    let sym = u.foreign_sym(def).ok_or("missing foreign symbol")?;
                    let missing = matches!(u.syms.kind(sym.id).ok_or("missing symbol kind")?, SymKind::Missing(_));
                    // A unit's global_asm (or local native library) can shadow a host symbol.
                    // Only the same binding can be reconstructed by a code-only launch.
                    if !missing && jit::snapshot_foreign_addr(&name) != Some(u.syms.value(sym)) {
                        return Err(format!("foreign binding for {name} differs from host"));
                    }
                    Target::Foreign(self.string(&name)?, Extent::append(&mut self.definitions, bytes).ok_or("static definition extent overflow")?, missing)
                } else {
                    let storage = self.storage(u, linker, def, bytes)?;
                    if tag == 3 {
                        Target::Static(storage)
                    } else {
                        let place = u.tls_places.get(&def).ok_or("unknown TLS place")?;
                        if tls_shape(place) != shape {
                            return Err(format!("TLS shape for {def:?} differs from image"));
                        }
                        let id = *self.tls_ids.entry(def).or_insert_with(|| {
                            let s = &self.boot.statics[storage as usize];
                            let i = self.boot.tls.len() as u32;
                            self.boot.tls.push(Tls {
                                storage,
                                def: s.def,
                                size: s.size.max(1),
                                align: s.align,
                                zero: place.init.is_none(),
                                fixed: place.fixed,
                                shape,
                            });
                            i
                        });
                        Target::Tls(id)
                    }
                }
            }
            6 => {
                let file = linker.cache().dec_file(u, &mut d).ok_or("unknown source file")? as usize;
                let pos = d.u32().ok_or("truncated symbol field")?;
                let msg = d.str().ok_or("invalid symbol name")?;
                let (line, col) = u.prog.files.get(file).ok_or("source file index outside program")?.location(pos);
                Target::Site(
                    self.string(u.prog.file_paths.get(file).ok_or("missing source path")?)?,
                    pos,
                    line.try_into().map_err(|_| "line exceeds snapshot field")?,
                    col.try_into().map_err(|_| "col exceeds snapshot field")?,
                    self.string(msg)?,
                )
            }
            7 | 12 => {
                let start = d.p;
                skip_fnkey(&mut d, 0, &mut no_atoms).ok_or("invalid symbol function key")?;
                let id = *self.key_ids.get(&b[start..d.p]).ok_or("symbol function key has no snapshot slot")?;
                if tag == 7 {
                    Target::Thunk(id)
                } else {
                    Target::Tier(id)
                }
            }
            8 => {
                let size = d.u64().ok_or("truncated writable storage size")?;
                let align = d.u64().ok_or("truncated writable storage alignment")?;
                let ord = d.u32().ok_or("truncated writable storage ordinal")?;
                if !align.is_power_of_two() {
                    return Err(format!("invalid writable storage alignment {align}"));
                }
                let id = *self.rw_ids.entry((owner.0, owner.1, ord)).or_insert_with(|| {
                    let i = self.boot.rw.len() as u32;
                    self.boot.rw.push(Rw { size, align });
                    i
                });
                let rw = &self.boot.rw[id as usize];
                if (rw.size, rw.align) != (size, align) {
                    return Err(format!("conflicting writable storage layout for ordinal {ord}"));
                }
                Target::Rw(id)
            }
            9 => {
                let name = d.str().ok_or("invalid symbol name")?;
                let unit_addr = provided_value(u, name).ok_or_else(|| format!("unresolved unit provided symbol {name}"))?;
                let host_addr = crate::provided::lookup_global_symbol(name)
                    .ok_or_else(|| format!("unresolved host provided symbol {name}"))?;
                if unit_addr != host_addr {
                    return Err(format!("provided symbol {name} differs from host"));
                }
                Target::Provided(self.string(name)?)
            }
            19 => Target::Note(self.string(d.str().ok_or("invalid symbol name")?)?),
            28 => {
                let n = b.len().checked_sub(8).ok_or("missing nested symbol offset")?;
                let nested = self.symbol(u, linker, b.get(d.p..n).ok_or("invalid nested symbol extent")?, owner)?;
                if !matches!(self.boot.syms[nested as usize], Symbol { target: Target::Data(_), off: 0 }) {
                    return Err("made symbol does not refer to an unadjusted data object".into());
                }
                d.p = n;
                Target::Made(nested)
            }
            _ => return Err(format!("unsupported image symbol tag {tag}")),
        };
        let off = d.u64().ok_or("truncated symbol word")? as i64;
        if d.p != b.len() {
            return Err(format!("symbol tag {tag} decoded {} of {} bytes", d.p, b.len()));
        }
        let id = self.boot.syms.len().try_into().map_err(|_| "too many snapshot symbols")?;
        self.boot.syms.push(Symbol { target, off });
        if !local {
            self.sym_ids.insert(b.into(), id);
        }
        Ok(id)
    }

    fn data_payload(&mut self, linker: &mut Linker, key: u128) -> Option<Vec<u8>> {
        if let Some((_, entry)) =
            linker.cache().pending.iter().rev().find(|(_, e)| e.key == key && e.kind == KIND_DATA)
        {
            return Some(entry.payload.clone());
        }
        self.stores.iter().find_map(|s| {
            let (kind, p) = s.get_payload_checked(key)?;
            (kind == KIND_DATA).then(|| p.into_owned())
        })
    }

    fn record_object(&mut self, u: &Unit, linker: &mut Linker, id: u32) -> Result<(), String> {
        let key = self.boot.objects[id as usize].key;
        let payload;
        let (align, name, bytes, mut words) =
            if let Some(o) = self.image_objects.get(&key).map(|&i| &self.image.data[i]).filter(|o| o.ok) {
                let mut words = Vec::new();
                for ri in (o.rel.0..o.rel.1).step_by(DREL_SIZE) {
                    let (off, kind, target, add) = self.image.drel_at(ri);
                    let idx = match kind {
                        DATA_OBJ => self.obj(self.image.data.get(target as usize).ok_or("unknown data relocation object")?.key)?,
                        DATA_SYM => self.symbol(u, linker, self.image.syms.get(target as usize).ok_or("unknown data relocation symbol")?, (true, id))?,
                        _ => return Err(format!("unknown data relocation kind {kind}")),
                    };
                    words.push(Pointer { off, kind, target: idx, add: add as i64 });
                }
                (o.align, o.name.map(std::str::from_utf8).transpose().map_err(|_| "invalid UTF-8 data object name")?, o.bytes, words)
            } else {
                // Tag 10 and the vtable nested in tag 28 need not have a top-level image data row.
                payload = self.data_payload(linker, key).ok_or_else(|| format!("no checked data payload for {key:032x}"))?;
                let mut d = D { b: &payload, p: 0 };
                if d.u32().ok_or("truncated data record field")? != ENTRY_VERSION {
                    return Err("unsupported data entry version".into());
                }
                let align = d.u64().ok_or("truncated data alignment")?;
                let name = if bool::read(&mut d).ok_or("invalid data name marker")? { Some(d.str().ok_or("invalid data name")?) } else { None };
                let bytes = d.bytes().ok_or("truncated data contents")?;
                let mut words = Vec::new();
                for _ in 0..d.u32().ok_or("truncated data record field")? {
                    let off = d.u32().ok_or("truncated data record field")?;
                    let start = d.p;
                    super::image::skip_sym(&mut d, false).ok_or("malformed data relocation symbol")?;
                    let idx = self.symbol(u, linker, &payload[start..d.p], (true, id))?;
                    words.push(Pointer { off, kind: DATA_SYM, target: idx, add: 0 });
                }
                if d.p != payload.len() {
                    return Err(format!("data entry decoded {} of {} bytes", d.p, payload.len()));
                }
                (align, name, bytes, words)
            };
        let off = align_up(self.boot.ro.len(), align.try_into().map_err(|_| "data alignment overflow")?).ok_or("invalid or overflowing data alignment")?;
        off.checked_add(bytes.len()).and_then(|n| n.checked_add(1)).and_then(|n| u32::try_from(n).ok())
            .ok_or("snapshot read-only data exceeds wire format")?;
        self.boot.ro.resize(off, 0);
        self.boot.ro.extend_from_slice(bytes);
        self.boot.ro.push(0);
        self.boot.ro_align = self.boot.ro_align.max(align);
        let name_idx = match name {
            Some(s) => self.string(s)?,
            None => NO_SLOT,
        };
        self.boot.objects[id as usize] = Obj {
            key,
            off: off as u32,
            len: bytes.len() as u32,
            align: align.try_into().map_err(|_| "data alignment overflow")?,
            vtable: name.is_some_and(|s| s.starts_with(crate::syms::VTABLE_NAME)),
            name: name_idx,
        };
        words.sort_unstable_by_key(|w| w.off);
        for w in &mut words {
            if u64::from(w.off) + 8 > bytes.len() as u64 {
                return Err(format!("pointer at {} outside object of {} bytes", w.off, bytes.len()));
            }
            w.off += off as u32;
        }
        self.boot.ro_rels.extend(words);
        Ok(())
    }

    fn data(&mut self, owner: &CaptureOwner, paths: &[PathBuf]) -> Result<(), String> {
        // Recording pointers can discover additional objects. Finish each batch
        // before taking the next range so every object is visited exactly once.
        let mut start = 0;
        while start < self.boot.objects.len() {
            let end = self.boot.objects.len();
            if !self.stores_open && self.boot.objects[start..end].iter().any(|o|
                self.image_objects.get(&o.key).is_none_or(|&i| !self.image.data[i].ok)) {
                for path in paths {
                    if self.stores.iter().all(|s| &s.path != path) {
                        if let Some(store) = Store::open(path) { self.stores.push(Arc::new(store)); }
                    }
                }
                self.stores_open = true;
            }
            owner.rows(start..end, |u, linker, i| {
                self.record_object(u, linker, i as u32).map_err(|e| format!("data object {i}: {e}"))
            })?;
            start = end;
        }
        for s in &mut self.boot.statics {
            let o = &self.boot.objects[s.init.off as usize];
            if o.len < s.size {
                return Err(format!("static needs {} bytes, initializer holds {}", s.size, o.len));
            }
            let bytes = self.boot.ro.get(o.off as usize..).ok_or("invalid initializer offset")?.get(..s.size as usize).ok_or("truncated static initializer")?;
            let lo = self.boot.ro_rels.partition_point(|w| w.off < o.off);
            let hi = self.boot.ro_rels.partition_point(|w| w.off < o.off + s.size);
            let words = &self.boot.ro_rels[lo..hi];
            s.zero = words.is_empty() && bytes.iter().all(|&b| b == 0);
            s.init = if s.zero { Extent::default() } else { Extent::append(&mut self.boot.init, bytes).ok_or("static initializer extent overflow")? };
            s.rels = Extent {
                off: self.boot.init_rels.len().try_into().map_err(|_| "static relocation offset overflow")?,
                len: words.len().try_into().map_err(|_| "static relocation count overflow")?,
            };
            self.boot.init_rels.extend(words.iter().map(|w| Pointer { off: w.off - o.off, ..w.clone() }));
        }
        Ok(())
    }

    fn slots(&mut self, owner: &CaptureOwner) -> Result<Vec<Reload>, String> {
        let mut reload = Vec::new();
        let im = self.image;
        for hot in [true, false] {
            owner.rows(0..im.slots.len(), |u, linker, i| {
                let s = &im.slots[i];
                if hot == (s.tier & !TIER_PROVISIONAL == TIER_O3) {
                    let row = self.record_slot(u, linker, s, hot).map_err(|e| format!("image slot {}: {e}", s.key))?;
                    reload.push(row);
                }
                Ok(())
            })?;
        }
        Ok(reload)
    }

    fn record_slot(&mut self, u: &Unit, linker: &mut Linker, s: &ImgSlot, hot: bool) -> Result<Reload, String> {
        let im = self.image;
        let id = s.key;
        // A carried body can be in the store even if this boot never entered its live slot.
        let live = &u.fns[*self.live.get(id as usize).ok_or("missing slot identity")? as usize];
        let text = im.blob.get(s.code.0..).ok_or("invalid code offset")?.get(..s.code.1).ok_or("invalid code size")?;
        let trailer = im.mapped_tail.get(s.trailer.0..s.trailer.1).ok_or("invalid unwind extent")?;
        let (host, part) = if trailer.is_empty() && !hot {
            (&[][..], None)
        } else {
            relax_backend::rir::split_unwind_region(trailer, s.code.1.try_into().map_err(|_| "code size exceeds wire format")?).ok_or("invalid unwind trailer")?
        };
        let (part_off, part) = part.unwrap_or((NO_SLOT, &[]));
        let pc = im.mapped_tail.get(s.pc.0..s.pc.1).ok_or("invalid PC map extent")?;
        let code_off = align_up(self.boot.code.len(), if hot { jit::hot_align() as usize } else { 16 }).ok_or("invalid code alignment")?;
        self.boot.code.resize(code_off, 0);
        let code = Extent::append(&mut self.boot.code, text).ok_or("code extent exceeds wire format")?;
        let mut deps = Reload {
            id,
            inlined: im.flat[s.inl.0..s.inl.1].to_vec(),
            kept: im.flat[s.kept.0..s.kept.1].to_vec(),
            files: im.summary_files[s.summary_files.0..s.summary_files.1].to_vec(),
            ..Default::default()
        };
        for p in im.flat[s.direct.0..s.direct.1].chunks_exact(2) {
            if p[1] & u32::from(CERT_NOUNWIND) != 0 {
                deps.nounwind.push(p[0]);
            }
            if p[1] & u32::from(CERT_NOCAPTURE) != 0 {
                deps.nocapture.push(p[0]);
            }
        }
        let rel_start = self.boot.rels.len();
        for ri in (s.rel.0..s.rel.1).step_by(REL_SIZE) {
            let (_, _, kind, mut ix) = im.rel_at(ri).ok_or("invalid code relocation")?;
            match kind {
                IMG_SLOT | IMG_THUNK | IMG_CALL | IMG_BODY => {
                    self.live.get(ix as usize).ok_or("relocation slot outside identity table")?;
                    deps.slots.push(ix);
                    if kind == IMG_THUNK {
                        deps.taken.push(ix);
                    }
                }
                IMG_SYM => {
                    ix = self.symbol(u, linker, im.syms.get(ix as usize).ok_or("invalid relocation symbol index")?, (false, id))?;
                    let sym = self.boot.syms[ix as usize];
                    deps.sym_refs.push(ix);
                    if sym.off == jit::PATCH_FLAG_OFF || sym.off == jit::COPY_VER_OFF {
                        deps.guards.push((ix, sym.off as u32));
                    }
                    if let Target::Data(obj) = sym.target {
                        if sym.off == 0 {
                            deps.makes.push(obj);
                        }
                    }
                }
                IMG_TLS_KEY | IMG_TLS_SLOW | IMG_RESUME => {}
                _ => return Err(format!("unsupported relocation kind {kind}")),
            }
            self.boot.rels.extend_from_slice(&im.bytes[ri..ri + 6]);
            self.boot.rels.extend_from_slice(&ix.to_le_bytes());
        }
        if deps
            .inlined
            .iter()
            .chain(&deps.kept)
            .chain(&deps.nounwind)
            .chain(&deps.nocapture)
            .any(|&i| i as usize >= self.live.len())
        {
            return Err("reload dependency outside slot table".into());
        }
        self.boot.slots.push(Slot {
            id,
            tier: s.tier,
            entry: s.entry,
            sum: s.sum,
            ran: live.ran_before.load(Ordering::Relaxed),
            code,
            host: Extent::append(&mut self.trailers, host).ok_or("unwind extent overflow")?,
            host_crc: crc32(host),
            part_off,
            part: if part_off == NO_SLOT {
                Extent::default()
            } else {
                Extent::append(&mut self.trailers, part).ok_or("unwind partition extent overflow")?
            },
            part_crc: crc32(part),
            pc: Extent::append(&mut self.pc_maps, pc).ok_or("PC map extent overflow")?,
            pc_crc: crc32(pc),
            rel: Extent {
                off: rel_start.try_into().map_err(|_| "slot relocation offset overflow")?,
                len: (self.boot.rels.len() - rel_start).try_into().map_err(|_| "slot relocation count overflow")?,
            },
            name: self.boot.names[id as usize],
        });
        Ok(deps)
    }
}

fn build(
    owner: &CaptureOwner, inputs: &CaptureInputs, im: &Img, fresh: Arc<Store>,
) -> Result<PreparedCodeSnapshot, String> {
    let mut r = Recorder::new(owner, inputs.live_count, im, fresh)?;
    for pc in &inputs.provided {
        let name = r.string(pc)?;
        r.boot.provided_crates.push(name);
    }
    let mut reload = r.slots(owner)?;
    r.data(owner, &inputs.store_paths)?;
    for row in &mut reload {
        row.makes.retain(|&id| r.boot.objects[id as usize].vtable);
    }
    let mut tail = std::mem::take(&mut r.trailers);
    let pc_base = Extent::append(&mut tail, &r.pc_maps).ok_or("PC tail overflow")?.off;
    let def_base = Extent::append(&mut tail, &r.definitions).ok_or("definitions tail overflow")?.off;
    for slot in &mut r.boot.slots {
        slot.pc.off = slot.pc.off.checked_add(pc_base).ok_or("PC extent overflow")?;
    }
    for s in &mut r.boot.statics {
        s.def.off = s.def.off.checked_add(def_base).ok_or("static definition extent overflow")?;
    }
    for t in &mut r.boot.tls {
        t.def.off = t.def.off.checked_add(def_base).ok_or("TLS definition extent overflow")?;
    }
    for sym in &mut r.boot.syms {
        if let Target::Foreign(_, ref mut def, _) = sym.target {
            def.off = def.off.checked_add(def_base).ok_or("foreign definition extent overflow")?;
        }
    }
    let mut e = E::default();
    let mut keys = Vec::new();
    for b in &r.keys {
        e.u32(keys.len().try_into().map_err(|_| "key arena exceeds wire format")?);
        keys.extend_from_slice(b);
    }
    e.u32(keys.len().try_into().map_err(|_| "key arena exceeds wire format")?);
    r.boot.keys = Extent::append(&mut tail, &e.0).ok_or("tail extent overflow")?;
    r.boot.arena = Extent::append(&mut tail, &keys).ok_or("key arena extent overflow")?;
    let mut e = E::default();
    reload.write(&mut e).ok_or("reload metadata overflow")?;
    r.static_initials.write(&mut e).ok_or("initializer table overflow")?;
    r.boot.reload = Extent::append(&mut tail, &e.0).ok_or("tail extent overflow")?;
    owner.rows(0..im.files.len(), |u, linker, i| {
        let path_str = match linker.cache().dec_file(u, &mut D { b: im.files[i], p: 0 }) {
            Some(f) => u.prog.file_paths.get(f as usize).map(String::as_str)
                .ok_or_else(|| format!("invalid PC file path index {f}"))?,
            None => "",
        };
        let path = r.string(path_str)?;
        r.boot.pc_files.push(path);
        Ok(())
    })?;
    for a in &im.aliases {
        let mut idents = |(lo, hi)| -> Result<Extent, String> {
            let ids = im.alias_crates.get(lo..hi).ok_or("invalid image alias crate range")?;
            let off = r.boot.alias_crates.len().try_into().map_err(|_| "alias crate offset overflow")?;
            let len = ids.len().try_into().map_err(|_| "alias crate count overflow")?;
            for &ci in ids {
                let ident = im.crate_ident.get(ci as usize).ok_or_else(|| format!("alias {} has unknown image crate {ci}", a.key))?;
                r.boot.alias_crates.push(*ident);
            }
            Ok(Extent { off, len })
        };
        r.boot.aliases.push(AliasRecord {
            alias: a.key, phys: a.phys, crates: idents(a.crates)?, deps: idents(a.deps)?,
        });
    }
    let linked: FxHashMap<_, _> = r.boot.slots.iter().map(|s| (r.live[s.id as usize], s.id)).collect();
    let entry = |id, role| linked.get(&id).copied().ok_or_else(|| format!(
        "{role} slot {id} is not linked (start_order={}, image slots={}, live identities={}, linked={})",
        inputs.start_count, im.slots.len(), r.live.len(), linked.len()));
    let main = entry(inputs.main, "main")?;
    let lang = inputs.lang.map(|id| entry(id, "lang start")).transpose()?.unwrap_or(NO_SLOT);
    r.boot.ctors = inputs.ctors.iter().map(|&id| entry(id, "constructor")).collect::<Result<_, _>>()?;
    let boot = r.boot;
    let flags = inputs.routes_allocator as u32 | ((boot.tls.iter().any(|t| t.fixed) as u32) << 1);
    let total = boot.names.len().try_into().map_err(|_| "too many snapshot slots")?;
    let linked = boot.slots.len().try_into().map_err(|_| "too many linked snapshot slots")?;
    let h = Header { flags, comp: PAGE, comp_len: 0, raw_len: 0, boot_crc: 0, tail: PAGE,
        tail_len: tail.len(), tail_crc: 0, total, linked, main, lang };
    boot.valid(&h)?;
    boot.object_order()?;
    Ok(PreparedCodeSnapshot { flags, boot, tail, total, linked, main, lang })
}

pub(crate) struct PreparedCodeSnapshot {
    flags: u32,
    boot: Boot,
    tail: Vec<u8>,
    total: u32,
    linked: u32,
    main: u32,
    lang: u32,
}

impl PreparedCodeSnapshot {
    pub(crate) fn write_sealed(self, seal: &[u8; 32], path: &Path) -> Result<(), String> {
        let mut raw = E::default();
        self.boot.write(&mut raw).ok_or("snapshot boot payload exceeds wire format")?;
        drop(self.boot);
        let raw_len = raw.0.len();
        let comp = crate::lz4::compress_framed(&raw.0);
        drop(raw);
        let h = Header {
            flags: self.flags,
            comp: PAGE,
            comp_len: comp.len(),
            raw_len,
            boot_crc: crc32(&comp),
            tail: align_up(PAGE + comp.len(), PAGE).ok_or("snapshot too large")?,
            tail_len: self.tail.len(),
            tail_crc: crc32(&self.tail),
            total: self.total,
            linked: self.linked,
            main: self.main,
            lang: self.lang,
        };
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let name = path.file_name().and_then(|n| n.to_str()).ok_or("invalid snapshot file name")?;
        pack::write_atomic_with(dir, name, |f| {
            let pad = [0; PAGE];
            f.write_all(&h.encode(seal))?;
            f.write_all(&pad[..PAGE - HEADER])?;
            f.write_all(&comp)?;
            f.write_all(&pad[..h.tail - PAGE - comp.len()])?;
            f.write_all(&self.tail)?;
            f.sync_all()
        })
        .map_err(|e| e.to_string())?;
        Ok(())
    }
}

pub(crate) enum SnapPrepareOutcome {
    Prepared(PreparedCodeSnapshot),
    Skipped(String),
}

struct CaptureInputs {
    main: u32,
    lang: Option<u32>,
    ctors: Vec<u32>,
    live_count: usize,
    start_count: usize,
    provided: Vec<String>,
    routes_allocator: bool,
    store_paths: Vec<PathBuf>,
    key: u128,
    fingerprints: FxHashMap<u128, u128>,
}

/// Called off the owner with a live unit. Only the rows that consult the unit or
/// its cache run on the owner. The recording thread owns and pins both image sections.
pub(crate) unsafe fn prepare_code_snapshot(up: *mut Unit, root: u32, stop: &dyn Fn() -> bool)
    -> Result<SnapPrepareOutcome, String>
{
    use SnapPrepareOutcome::{Prepared, Skipped};
    let setup = crate::owner::call(crate::owner::Class::Program, || -> Result<_, String> {
        let u = &mut *up;
        if arch() == 0 || u.prog.ptr_bytes != 8 { return Err("unsupported snapshot target".into()); }
        if root as usize >= u.prog.crates.len() { return Err(format!("invalid root crate {root}")); }
        let def = crate::run::find_main(&u.prog, root).ok_or("root has no main function")?;
        let main = u.fn_id(FnKey::Inst(def, vec![]));
        let lang = crate::run::lang_start_slot(u, def).map_err(|e| format!("unresolved lang start: {e}"))?;
        let tables = crate::sections::constructors(u, root).map_err(|e| format!("unresolved constructors: {e}"))?;
        let ctors = tables.iter().map(|&(def, a)| u.thunk_slot(a).ok_or_else(|| format!("constructor {def:?} is not a slot")))
            .collect::<Result<_, _>>()?;
        let c = u.cache.as_ref().ok_or("no disk cache attached")?;
        let owner = CaptureOwner { up, cache: c.get(), patch_gen: u.patch_gen, collect_epoch: u.tcx.collect_epoch.load(Ordering::Relaxed), stop };
        let inputs = CaptureInputs {
            main, lang, ctors, live_count: u.fns.len(), start_count: u.start_order.len(),
            provided: u.provided.iter().map(|(_, p)| p.name.to_string()).collect(),
            routes_allocator: u.routes_allocator,
            store_paths: c.code_path.clone(),
            key: c.manifest_key(root).ok_or("no manifest key")?,
            fingerprints: c.crate_by_ident.iter().filter_map(|(&id, &ci)| Some((id, c.fp_now(ci as usize)?))).collect(),
        };
        Ok((owner, inputs))
    });
    let (owner, inputs) = match setup {
        Ok(setup) => setup,
        Err(why) => return Ok(Skipped(why)),
    };
    let path = inputs.store_paths.get(root as usize).ok_or("no code store path")?;
    let store = Arc::new(Store::open(path).ok_or("could not reopen code store")?);
    let Some((KIND_MANIFEST, payload)) = store.get_mapped_checked(inputs.key) else {
        return Ok(Skipped("missing or corrupt flushed manifest".into()));
    };
    let section = match manifest_section(payload) {
        Ok(section) => section,
        Err(why) => return Ok(Skipped(why)),
    };
    let pinned = ManifestImage { _store: store.clone(), at: section.as_ptr() as usize, len: section.len() };
    let bytes = pinned.bytes();
    let Some(raw) = image_boot(bytes) else { return Ok(Skipped("invalid startup image boot payload".into())); };
    let mut why = None;
    let valid_crate = |id, fp| inputs.fingerprints.get(&id) == Some(&fp);
    let Some(image) = parse_image_with_reason(bytes, &raw, store.clone(), valid_crate, &mut why) else {
        return Ok(Skipped(why.unwrap_or_else(|| "invalid startup image tables".into())));
    };
    Ok(match build(&owner, &inputs, &image, store) {
        Ok(prepared) => Prepared(prepared),
        Err(why) => Skipped(why),
    })
}

impl Boot {
    fn valid(&self, h: &Header) -> Result<(), String> {
        let name = |i: u32| (i as usize) < self.strings.len();
        let obj = |i: u32| (i as usize) < self.objects.len();
        let tail = |r: Extent| (r.off as usize).checked_add(r.len as usize).is_some_and(|e| e <= h.tail_len);
        let align = |a: u64| a.is_power_of_two() && a <= self.ro_align;
        if self.names.len() != h.total as usize
            || self.slots.len() != h.linked as usize
            || self.names.iter().any(|&i| i != NO_SLOT && !name(i))
            || self.pc_files.iter().any(|&i| !name(i))
            || self.provided_crates.iter().any(|&i| !name(i))
            || !self.ro_align.is_power_of_two()
            || self.ro_align > u32::MAX as u64
            || self.keys.len as u64 != (u64::from(h.total) + 1) * 4
            || ![self.keys, self.arena, self.reload].into_iter().all(tail)
        {
            return Err("invalid snapshot table sizes, names or tail extents".into());
        }
        let mut end = 0;
        for o in &self.objects {
            if !align(o.align as u64)
                || o.off % o.align != 0
                || o.off < end
                || (Extent { off: o.off, len: o.len }).get(&self.ro).is_none()
                || o.name != NO_SLOT && !name(o.name)
                || o.vtable
                    != self.strings.get(o.name as usize).is_some_and(|s| s.starts_with(crate::syms::VTABLE_NAME))
            {
                return Err(format!("invalid read-only object {:032x} layout or name", o.key));
            }
            let Some(next) = o.off.checked_add(o.len).and_then(|n| n.checked_add(1)) else { return Err("read-only object extent overflow".into()) };
            end = next;
        }
        let valid_ptr = |p: &Pointer| match p.kind {
            DATA_OBJ => obj(p.target),
            DATA_SYM => (p.target as usize) < self.syms.len(),
            _ => false,
        };
        if !self.ro_rels.windows(2).all(|p| p[0].off.checked_add(8).is_some_and(|e| e <= p[1].off)) {
            return Err("overlapping read-only relocations".into());
        }
        for p in &self.ro_rels {
            let at = self.objects.partition_point(|o| o.off <= p.off);
            if at == 0 {
                return Err(format!("relocation at {} has no containing object", p.off));
            }
            let o = &self.objects[at - 1];
            if !valid_ptr(p) || u64::from(p.off) + 8 > u64::from(o.off) + u64::from(o.len) {
                return Err(format!("invalid read-only relocation at offset {}", p.off));
            }
        }
        for s in &self.statics {
            if !s.align.is_power_of_two()
                || !tail(s.def)
                || s.def.len == 0
                || s.init.get(&self.init).is_none()
                || s.init.len != if s.zero { 0 } else { s.size }
            {
                return Err("invalid snapshot static layout or initializer extent".into());
            }
            if !s
                .rels
                .get(&self.init_rels)
                .is_some_and(|r| r.iter().all(|p| valid_ptr(p) && u64::from(p.off) + 8 <= u64::from(s.size)))
            {
                return Err("invalid static initializer relocations".into());
            }
        }
        if self.tls.iter().any(|t| {
            self.statics.get(t.storage as usize).is_none_or(|s| {
                t.def.pair() != s.def.pair()
                    || t.size != s.size.max(1)
                    || t.align != s.align
                    || t.zero != s.zero
                    || t.shape != t.fixed as u8 | ((!t.zero as u8) << 1)
            })
        }) || self.tls.iter().any(|t| t.size.checked_add(u32::from(!t.zero)).is_none())
            || (h.flags & 2 != 0) != self.tls.iter().any(|t| t.fixed)
            || self
                .rw
                .iter()
                .any(|r| !r.align.is_power_of_two() || r.size.max(1) > jit::UNIT_RW_SIZE || r.align > jit::UNIT_RW_SIZE)
        {
            return Err("invalid snapshot TLS or writable storage layout".into());
        }
        for (i, s) in self.syms.iter().enumerate() {
            if !match s.target {
                Target::Rt(n) | Target::Provided(n) | Target::Note(n) => name(n),
                Target::Site(f, _, _, _, m) => name(f) && name(m),
                Target::Foreign(n, def, _) => name(n) && tail(def) && def.len != 0,
                Target::Data(n) | Target::Copy(n) => obj(n),
                Target::Static(n) => (n as usize) < self.statics.len(),
                Target::Tls(n) => (n as usize) < self.tls.len(),
                Target::Rw(n) => (n as usize) < self.rw.len(),
                Target::Thunk(n) | Target::Tier(n) => n < h.total,
                Target::Made(n) => {
                    (n as usize) < i
                        && matches!(self.syms[n as usize],Symbol {target:Target::Data(o),off:0} if self.objects[o as usize].vtable)
                }
            } {
                return Err(format!("invalid target for snapshot symbol {i}"));
            }
        }
        let mut linked = FxHashSet::default();
        let mut code_end = 0usize;
        let mut reloc_end = 0usize;
        for s in &self.slots {
            if s.id >= h.total
                || !linked.insert(s.id)
                || s.name != self.names[s.id as usize]
                || s.code.len == 0
                || s.code.get(&self.code).is_none()
                || (s.code.off as usize) < code_end
                || s.code.off % 16 != 0
                || !matches!(s.tier & !TIER_PROVISIONAL, TIER_O1 | TIER_BASE | TIER_O2 | TIER_O3)
                || ![s.host, s.part, s.pc].into_iter().all(tail)
                || (s.part_off == NO_SLOT) != (s.part.len == 0)
                || s.part_off != NO_SLOT && (s.part_off == 0 || s.part_off >= s.code.len)
            {
                return Err(format!("invalid or repeated snapshot code slot {} (tier {}, code {}+{})", s.id, s.tier, s.code.off, s.code.len));
            }
            code_end = s.code.off as usize + s.code.len as usize;
            let Some(rels) = s.rel.get(&self.rels) else { return Err(format!("invalid relocation extent for slot {}", s.id)) };
            if s.rel.off as usize != reloc_end || rels.len() % REL_SIZE != 0 {
                return Err(format!("misaligned or noncontiguous relocation table for slot {}", s.id));
            }
            reloc_end += rels.len();
            for rel in rels.chunks_exact(REL_SIZE) {
                let (off, k, t, ix) = reloc(rel);
                let Some(kind) = kind_of(k) else { return Err(format!("unknown relocation kind {k} for slot {}", s.id)) };
                if off >= s.code.len || off.checked_add(reloc_width(kind)).is_none_or(|end| end > s.code.len)
                    || !match t {
                        IMG_SYM => (ix as usize) < self.syms.len(),
                        IMG_SLOT | IMG_THUNK | IMG_CALL | IMG_BODY => ix < h.total,
                        IMG_TLS_KEY | IMG_TLS_SLOW | IMG_RESUME => ix == 0,
                        _ => false,
                    }
                {
                    return Err(format!("invalid slot {} relocation at {off} (target {t}, index {ix})", s.id));
                }
            }
        }
        if reloc_end != self.rels.len()
            || !linked.contains(&h.main)
            || h.lang != NO_SLOT && !linked.contains(&h.lang)
            || self.ctors.iter().any(|id| !linked.contains(id))
        {
            return Err("unclaimed relocations or unlinked entry point".into());
        }
        let mut aliases = FxHashSet::default();
        for a in &self.aliases {
            if a.alias >= h.total || a.phys >= h.total || a.alias == a.phys || linked.contains(&a.alias)
                || !linked.contains(&a.phys) || !aliases.insert(a.alias) {
                return Err(format!("invalid snapshot alias {} -> {}", a.alias, a.phys));
            }
            if a.crates.get(&self.alias_crates).is_none() || a.deps.get(&self.alias_crates).is_none() {
                return Err(format!("invalid snapshot alias crate range for slot {}", a.alias));
            }
        }
        Ok(())
    }
}

fn reloc(b: &[u8]) -> (u32, u8, u8, u32) {
    (u32::from_le_bytes(b[..4].try_into().unwrap()), b[4], b[5], u32::from_le_bytes(b[6..10].try_into().unwrap()))
}

fn reloc_width(kind: RelocKind) -> u32 {
    match kind {
        RelocKind::Note => 0,
        RelocKind::Pool64 | RelocKind::A64MovzMovk => 8,
        RelocKind::X64Rel32 | RelocKind::X64Branch32 | RelocKind::Imm32 | RelocKind::A64Adrp
        | RelocKind::A64AddLo12 | RelocKind::A64LdrLo12X | RelocKind::A64LdrUImm12X
        | RelocKind::A64Branch26 | RelocKind::A64CoverageBit { .. } => 4,
    }
}

pub(crate) fn tier_flags(tier: u8) -> (bool, bool, Option<u8>) {
    let level = tier & !super::TIER_PROVISIONAL;
    let o3 = tier == super::TIER_O3;
    // Provisional O3 stands in for O2 and never enters the provisional rebuild queue.
    let provisional = (level != super::TIER_O3 && tier & super::TIER_PROVISIONAL != 0)
        .then(|| super::tier_level(tier));
    (level == super::TIER_BASE, o3, provisional)
}

/// Restores the initial tier verdict for a hydrated snapshot slot, matching `slot_books` in
/// `cache/image.rs` so queued slots and provisional O3 stand-ins keep counting toward O3.
pub(crate) fn slot_verdict(cache: &Cache, slot_id: u32, entry: u128, tier: u8) -> super::TierVerdict {
    let sum_ok = cache.linked_key.get(&slot_id).copied() == Some(entry);
    if tier == super::TIER_O3 {
        super::TierVerdict::None
    } else if tier == (super::TIER_O3 | super::TIER_PROVISIONAL) {
        if sum_ok {
            match cache.tier_verdict_key(entry) {
                super::TierVerdict::None => super::TierVerdict::Queued(0),
                v => v,
            }
        } else {
            super::TierVerdict::Queued(0)
        }
    } else if sum_ok {
        cache.tier_verdict_key(entry)
    } else {
        super::TierVerdict::None
    }
}

/// Only the boot owner enters the returned unit. The input is a native-code cache and
/// must have the same trusted origin as the program being launched.
///
/// # Safety
/// The caller controls the snapshot file and its writer. CRCs detect damage, and do
/// not authenticate native instructions. The mapped inode must stay immutable.
pub unsafe fn load_code_snapshot(
    session: &Arc<crate::Session>,
    seal_hash: &[u8; 32],
    path: &Path,
) -> Result<LoadedCodeSnap, String> {
    let bytes =
        crate::zone_alloc::kept_with(|| pack::Bytes::map(path).map(Arc::new)).ok_or("could not map code snapshot")?;
    let h = Header::decode(&bytes, seal_hash)?;
    if session.options.no_codegen || crate::web32::on() {
        return Err("snapshot incompatible with this session".into());
    }
    let comp = &bytes[h.comp..h.comp + h.comp_len];
    if crc32(comp) != h.boot_crc {
        return Err("code snapshot boot checksum mismatch".into());
    }
    if crate::lz4::framed_len(comp, h.raw_len) != Some(h.raw_len) {
        return Err("invalid snapshot frame length".into());
    }
    let raw = crate::lz4::decompress_framed(comp, h.raw_len).ok_or("invalid snapshot LZ4 payload")?;
    let mut d = D { b: &raw, p: 0 };
    let boot = Boot::read(&mut d).ok_or("invalid code snapshot boot payload")?;
    if d.p != raw.len() { return Err("trailing bytes in code snapshot boot payload".into()); }
    boot.valid(&h)?;
    drop(raw);
    let bound_names: Vec<_> = boot.provided_crates.iter().map(|&i| boot.strings[i as usize].as_str()).collect();
    if crate::provided::crates_run_in_program(&bound_names)? != (h.flags & 1 != 0) {
        return Err("snapshot incompatible with this session's allocator routing".into());
    }
    let externs: Vec<_> = boot
        .syms
        .iter()
        .map(|s| match s.target {
            Target::Foreign(i, _, false) => jit::snapshot_foreign_addr(&boot.strings[i as usize])
                .ok_or_else(|| format!("unresolved snapshot foreign symbol {}", boot.strings[i as usize])),
            Target::Provided(i) => crate::provided::lookup_global_symbol(&boot.strings[i as usize])
                .ok_or_else(|| format!("unresolved provided symbol {}", boot.strings[i as usize])),
            _ => Ok(0),
        })
        .collect::<Result<_, _>>()?;
    let object_order = boot.object_order()?;
    let fixed = fixed_tls(&boot, session)?;
    crate::owner::call(crate::owner::Class::Program, || {
        let _keep = crate::zone_alloc::kept();
        let mut u = Unit::new_code_only(session, h.flags & 1 != 0);
        // A failed placement owns an unpublished unit. Retired Unit::drop releases its
        // native arenas and slot segments. The OS key belongs to every unit in the process.
        u.retired = true;
        if u.new_slots_timed(boot.names.len()).0 != 0 {
            return Err("snapshot unit already has slots".into());
        }
        for (i, &n) in boot.names.iter().enumerate() {
            if n != NO_SLOT {
                u.fns[i].name = crate::zone_alloc::slots_with(|| boot.strings[n as usize].as_str().into());
            }
        }
        let mut bindings = SnapshotBindings {
            tail_bytes: Some(bytes.clone()),
            tail_off: h.tail,
            tail_crc32: h.tail_crc,
            key_offs_range: boot.keys.pair(),
            key_arena_range: boot.arena.pair(),
            reload_tail_range: boot.reload.pair(),
            total_slots: h.total,
            ..Default::default()
        };
        let mut dynamic_tls = jit::UnpublishedSnapshotTls::default();
        let syms = boot.place_data(&mut u, &externs, &fixed, object_order, &mut dynamic_tls, &mut bindings)?;
        boot.place_code(&mut u, &syms, &mut bindings, bytes)?;
        bindings.aliases = boot.aliases;
        bindings.alias_crates = boot.alias_crates;
        u.hydrate.set_bindings(crate::zone_alloc::kept_with(|| Box::new(bindings)));
        dynamic_tls.publish();
        u.retired = false;
        Ok(LoadedCodeSnap {
            unit: u,
            ctor_slots: boot.ctors,
            main_slot: h.main,
            lang_start_slot: (h.lang != NO_SLOT).then_some(h.lang),
        })
    })
}

fn fixed_tls(b: &Boot, session: &crate::Session) -> Result<Vec<u64>, String> {
    let mut offsets = vec![0; b.tls.len()];
    let (mut size, mut align) = (0usize, 1u32);
    for (i, t) in b.tls.iter().enumerate().filter(|(_, t)| t.fixed) {
        size = align_up(size, t.align as usize).ok_or("static TLS overflow")?;
        offsets[i] = size as u64;
        size = size.checked_add(t.size as usize + usize::from(!t.zero)).ok_or("static TLS overflow")?;
        align = align.max(t.align);
    }
    if size != 0 {
        if relax_backend::stats::opt_off(&session.options, "-statictls") {
            return Err("static TLS disabled".into());
        }
        // init_tls normally emits this short probe in the unit. Compatibility must be
        // known before creating one. The OS caches the offset, never the probe address.
        let page = crate::os::mem::page_size() as usize;
        let probe = std::cell::Cell::new(0);
        crate::os::tls::static_tls_init(&|code| {
            let a = crate::os::mem::reserve(page, 0);
            probe.set(a);
            unsafe { crate::os::mem::write_code(a, code) };
            a
        });
        if probe.get() != 0 {
            crate::os::mem::release(probe.get(), page, 0);
        }
        // Fixed TLS is a process-wide bump arena with no release operation. Its
        // offsets stay reserved until run_end, including after a later placement failure.
        let base = crate::os::tls::static_tls_alloc(size.try_into().map_err(|_| "static TLS too large")?, align)
            .ok_or("snapshot static TLS unavailable")? as u32;
        for (i, _) in b.tls.iter().enumerate().filter(|(_, t)| t.fixed) {
            offsets[i] = u64::from(base.wrapping_add(offsets[i] as u32));
        }
    }
    Ok(offsets)
}

impl Boot {
    // A data entry can reference another object or its domain copy. Ordinary RO
    // pointers only need the addresses. When a copy is needed in data, finish its
    // reachable objects first because rehoming reads both the words and their types.
    fn object_order(&self) -> Result<Vec<usize>, String> {
        let n = self.objects.len();
        if !self
            .ro_rels
            .iter()
            .any(|w| w.kind == DATA_SYM && matches!(self.syms[w.target as usize].target, Target::Copy(_)))
        {
            return Ok((0..n).collect());
        }
        let mut users = vec![Vec::new(); n];
        let mut needs = vec![0; n];
        for w in &self.ro_rels {
            let owner = self.objects.partition_point(|o| o.off <= w.off) - 1;
            let dependency = if w.kind == DATA_OBJ {
                w.target
            } else {
                match self.syms[w.target as usize].target {
                    Target::Data(i) | Target::Copy(i) => i,
                    _ => continue,
                }
            };
            users[dependency as usize].push(owner);
            needs[owner] += 1;
        }
        let mut order: Vec<_> = (0..n).filter(|&i| needs[i] == 0).collect();
        let mut i = 0;
        while i < order.len() {
            for &user in &users[order[i]] {
                needs[user] -= 1;
                if needs[user] == 0 {
                    order.push(user);
                }
            }
            i += 1;
        }
        if order.len() != n {
            return Err("cyclic snapshot constant-copy dependencies".into());
        }
        Ok(order)
    }

    fn place_data(
        &self,
        u: &mut Unit,
        externs: &[u64],
        fixed: &[u64],
        object_order: Vec<usize>,
        dynamic_tls: &mut jit::UnpublishedSnapshotTls,
        b: &mut SnapshotBindings,
    ) -> Result<Vec<Sym>, String> {
        let base = u.data_block(self.ro.len() as u64, self.ro_align);
        unsafe {
            std::ptr::copy_nonoverlapping(self.ro.as_ptr(), base as *mut u8, self.ro.len());
        }
        let ro: Vec<_> = self
            .objects
            .iter()
            .map(|o| {
                let addr = base + u64::from(o.off);
                b.ro_addrs.push(addr);
                b.data_addrs.push((o.key, addr));
                let s = u.syms.add_data(addr, o.len.into(), o.align.into(), DataKind::Bytes, false);
                if o.name != NO_SLOT {
                    u.syms.set_data_name(addr, self.strings[o.name as usize].clone());
                }
                s
            })
            .collect();
        let statics: Vec<_> = self
            .statics
            .iter()
            .map(|s| {
                let addr = u.rw_data(s.size.max(1).into(), s.align.into());
                let sym = u.syms.snapshot_static(addr, s.size.into(), s.align.into());
                if !s.zero {
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            s.init.get(&self.init).unwrap().as_ptr(),
                            addr as *mut u8,
                            s.size as usize,
                        );
                    }
                }
                b.statics.push(jit::SnapStaticBind {
                    def_enc_tail: s.def.pair(),
                    live_buf: addr,
                    size: s.size.into(),
                    unbound_sym: Some(sym.id),
                    ..Default::default()
                });
                sym
            })
            .collect();
        // A single reservation can fail cleanly if other units have used the shared TLS
        // block. Keep alignment and the lazy-initialization flag byte of every place.
        let mut offsets = vec![0; self.tls.len()];
        let (mut size, mut alignment) = (0usize, 1u32);
        for (i, t) in self.tls.iter().enumerate().filter(|(_, t)| !t.fixed) {
            let at = align_up(size, t.align as usize).ok_or("snapshot TLS layout overflow")?;
            offsets[i] = u32::try_from(at).map_err(|_| "snapshot TLS block too large")?;
            size = at.checked_add(t.size as usize + usize::from(!t.zero)).ok_or("snapshot TLS layout overflow")?;
            alignment = alignment.max(t.align);
        }
        let block = if size == 0 {
            0
        } else {
            dynamic_tls.reserve(u, size.try_into().map_err(|_| "snapshot TLS block too large")?, alignment)
                .ok_or("snapshot TLS block unavailable")?
        };
        for (i, t) in self.tls.iter().enumerate() {
            if !t.fixed {
                offsets[i] += block;
            }
        }
        let tls: Vec<_> = self
            .tls
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let value = if t.fixed { fixed[i] } else { u64::from(offsets[i]) };
                let sym = u.syms.snapshot_tls(value);
                b.tls_places.push(jit::SnapTlsBind {
                    def_enc_tail: t.def.pair(),
                    value,
                    fixed: t.fixed,
                    init: (!t.zero).then_some(t.size),
                    unbound_sym: Some(sym.id),
                    ..Default::default()
                });
                sym
            })
            .collect();
        let rw: Vec<_> = self.rw.iter().map(|r| u.rw_sym(r.size.max(1), r.align, None)).collect();
        let mut syms: Vec<Sym> = Vec::with_capacity(self.syms.len());
        for (i, s) in self.syms.iter().enumerate() {
            let mut sym = match s.target {
                Target::Rt(n) => {
                    let name = &self.strings[n as usize];
                    u.syms
                        .find_rt(name)
                        .or_else(|| crate::lower::intern_lazy_rt(u, name))
                        .ok_or_else(|| format!("unresolved snapshot runtime symbol {name}"))?
                }
                Target::Data(n) => ro[n as usize],
                Target::Static(n) => statics[n as usize],
                Target::Tls(n) => tls[n as usize],
                Target::Foreign(n, def, missing) => {
                    let name = &self.strings[n as usize];
                    let sym = if missing {
                        u.snapshot_missing_foreign(name)
                    } else {
                        u.syms.intern(SymKind::Foreign(name.clone()), externs[i])
                    };
                    b.foreign_syms.push(jit::SnapForeignBind {
                        sym_id: sym.id,
                        def_enc_tail: def.pair(),
                        ..Default::default()
                    });
                    sym
                }
                Target::Site(f, pos, l, c, m) => {
                    let file = &self.strings[f as usize];
                    let file_id = NO_SLOT - f - 1;
                    b.site_paths.entry(file_id).or_insert_with(|| file.clone());
                    u.site_syms_raw(file_id, file, pos, l, c, &self.strings[m as usize])
                }
                Target::Thunk(n) => u.syms.intern(SymKind::Thunk(n), u.entry(n)),
                Target::Tier(n) => jit::loop_counter_sym(u, n),
                Target::Provided(n) => u.syms.intern(SymKind::Provided(self.strings[n as usize].clone()), externs[i]),
                Target::Rw(n) => rw[n as usize],
                Target::Note(n) => u.syms.note_str(&self.strings[n as usize]),
                Target::Made(n) => {
                    let vt = syms[n as usize];
                    if !u.syms.is_vtable_sym(vt) {
                        return Err("invalid made-cell vtable".into());
                    }
                    u.syms.made_sym(vt)
                }
                Target::Copy(_) => Sym::new(NO_SLOT), // resolved after the object's pointer words
            };
            sym.off = s.off;
            syms.push(sym);
        }
        let mut pending = Vec::new();
        // Install writable initializers before const_copy follows any reference into
        // domain memory. A word pointing at a copy is finished when that copy exists.
        for (i, s) in self.statics.iter().enumerate() {
            for w in s.rels.get(&self.init_rels).unwrap() {
                let mut target = if w.kind == DATA_OBJ { ro[w.target as usize] } else { syms[w.target as usize] };
                let at = b.statics[i].live_buf + u64::from(w.off);
                if target.id == NO_SLOT {
                    pending.push((at, w));
                    continue;
                }
                target.off = target.off.wrapping_add(w.add);
                unsafe {
                    (at as *mut u64).write_unaligned(u.syms.addr(target));
                }
            }
        }
        let mut copies = FxHashMap::default();
        let mut copy = |n: u32| -> Result<Sym, String> {
            if let Some(&s) = copies.get(&n) {
                return Ok(s);
            }
            let orig = b.ro_addrs[n as usize];
            let addr = crate::domain::const_copy(u, orig);
            let s = u.syms.rw_sym_at(addr).filter(|_| addr != orig).ok_or("snapshot constant copy was not rehomed")?;
            copies.insert(n, s);
            b.const_copies.push((self.objects[n as usize].key, addr));
            Ok(s)
        };
        // Most data has no references to anonymous per-domain copies. Install its typed
        // pointer map before rehoming any object (const_copy walks those maps transitively).
        for oi in object_order {
            let o = &self.objects[oi];
            let words = &self.ro_rels[self.ro_rels.partition_point(|r| r.off < o.off)
                ..self.ro_rels.partition_point(|r| r.off < o.off + o.len)];
            let mut rels = Vec::with_capacity(words.len());
            for w in words {
                let mut s = if w.kind == DATA_OBJ { ro[w.target as usize] } else { syms[w.target as usize] };
                if s.id == NO_SLOT {
                    let sym = self.syms[w.target as usize];
                    let Target::Copy(n) = sym.target else {
                        return Err("unresolved data dependency".into());
                    };
                    s = Sym { off: sym.off, ..copy(n)? };
                    syms[w.target as usize] = s;
                }
                s.off = s.off.wrapping_add(w.add);
                unsafe {
                    ((base + u64::from(w.off)) as *mut u64).write_unaligned(u.syms.addr(s));
                }
                if !o.vtable && u.syms.is_vtable_sym(s) {
                    u.syms.set_made(s);
                }
                rels.push((w.off - o.off, s));
            }
            u.syms.set_data_kind(b.ro_addrs[oi], DataKind::Relocs(rels));
        }
        for (i, s) in self.syms.iter().enumerate() {
            if let Target::Copy(n) = s.target {
                syms[i] = Sym { off: s.off, ..copy(n)? };
            }
        }
        for (at, w) in pending {
            let mut s = syms[w.target as usize];
            s.off = s.off.wrapping_add(w.add);
            unsafe {
                (at as *mut u64).write_unaligned(u.syms.addr(s));
            }
        }
        for (i, s) in self.statics.iter().enumerate() {
            crate::domain::capture_static_sized(u, statics[i], s.size as usize);
        }
        b.resolved_snap_syms = syms.iter().map(|s| s.id).collect();
        Ok(syms)
    }

    fn place_code(
        &self,
        u: &mut Unit,
        syms: &[Sym],
        b: &mut SnapshotBindings,
        bytes: Arc<pack::Bytes>,
    ) -> Result<(), String> {
        let keep = crate::zone_alloc::slots_with(|| {
            Arc::new(PcFiles {
                files: (0..self.pc_files.len() as u32).collect(),
                keep: Box::new(SnapshotFiles { _mapping: bytes.clone(), translated: Default::default() }),
            })
        });
        b.pc_files = Some((keep.clone(), self.pc_files.iter().map(|&i| self.strings[i as usize].clone()).collect()));
        // Taking a subslice constructs a pointer and a length. The only consumers
        // dereferencing these ranges are the checked pc-map and unwind readers.
        let mapped = |r: Extent| -> &'static [u8] {
            unsafe { std::slice::from_raw_parts(bytes.as_ptr().add(b.tail_off + r.off as usize), r.len as usize) }
        };
        let at = u.code_block(self.code.len() as u64);
        let mut batch = PrelinkBatch { sandbox_free: true, pre_split_trailers: true, ..Default::default() };
        let mut patches = Vec::with_capacity(self.slots.len());
        let env = &u.env;
        let resolve = |dst: &mut [(u32, RelocKind, u64)], encoded: &[u8]| {
            for (record, r) in dst.iter_mut().zip(encoded.chunks_exact(REL_SIZE)) {
                let (off, k, target, ix) = reloc(r);
                let kind = kind_of(k).unwrap();
                let t = match target {
                    IMG_SLOT => Reloc::Slot(ix),
                    IMG_CALL => Reloc::Call(ix),
                    IMG_THUNK => Reloc::Thunk(ix),
                    IMG_BODY => Reloc::Body(ix),
                    IMG_SYM => Reloc::Sym(syms[ix as usize]),
                    IMG_TLS_KEY => Reloc::TlsKey,
                    IMG_TLS_SLOW => Reloc::TlsSlow,
                    _ => Reloc::Resume,
                };
                *record = (off, kind, if kind == RelocKind::Note { 0 } else { env.reloc_value(t) });
            }
        };
        let mut resolved = vec![(0, RelocKind::Note, 0); self.rels.len() / REL_SIZE];
        let workers = if self.rels.len() >= 256 * 1024 { image_workers().min(resolved.len()) } else { 1 };
        if workers > 1 {
            let width = resolved.len().div_ceil(workers);
            std::thread::scope(|scope| {
                for (dst, src) in resolved.chunks_mut(width).zip(self.rels.chunks(width * REL_SIZE)) {
                    scope.spawn(|| resolve(dst, src));
                }
            });
        } else {
            resolve(&mut resolved, &self.rels);
        }

        // Veneers allocate executable memory on the owner, in the same order as the image linker.
        for s in &self.slots {
            let start = at + u64::from(s.code.off);
            let lo = s.rel.off as usize / REL_SIZE;
            let range = lo..lo + s.rel.len as usize / REL_SIZE;
            for (off, kind, value) in &mut resolved[range.clone()] {
                if matches!(kind, RelocKind::A64Branch26 | RelocKind::X64Branch32) {
                    let pc = start + u64::from(*off) + if *kind == RelocKind::X64Branch32 { 4 } else { 0 };
                    if !relax_backend::rir::branch_reaches(*kind, pc, *value) {
                        *value = u.veneer(*kind, *value, pc).ok_or("snapshot branch out of range")?;
                    }
                }
            }
            patches.push(ImagePatch {
                off: s.code.off as usize,
                text: s.code.get(&self.code).unwrap(),
                relocs: range,
                ok: true,
                refs_meta: jit::RefsMeta::EMPTY,
                bypassed: 0..0,
            });
            let (base, o3, provisional) = tier_flags(s.tier);
            batch.slots.push(PrelinkedSlot {
                id: s.id,
                at: start,
                len: s.code.len,
                trailer: mapped(s.host),
                trailer_crc32: Some(s.host_crc),
                part_trailer: (s.part_off != NO_SLOT).then(|| (s.part_off, mapped(s.part))),
                part_trailer_crc32: Some(s.part_crc),
                pc: PcMap::mapped_checked(mapped(s.pc), keep.clone(), s.pc_crc),
                inlined: (0, 0),
                kept: (0, 0),
                o3,
                guards: Vec::new(),
                refs_meta: jit::RefsMeta::EMPTY,
                o2: s.tier & !TIER_PROVISIONAL == TIER_O2 || s.tier == (TIER_O3 | TIER_PROVISIONAL),
                base,
                provisional,
                kind: None,
                verdict: TierVerdict::None,
                digest: None,
            });
            b.slot_tiers.push(jit::SnapSlotTier {
                slot_id: s.id,
                entry_key: s.entry,
                entry_sum: s.sum,
                tier: s.tier,
                ran_before: s.ran,
            });
        }
        unsafe {
            fill_image_code_at(at, self.code.len(), &mut patches, &resolved, 0);
        }
        if patches.iter().any(|p| !p.ok) {
            return Err("could not patch native snapshot code".into());
        }
        u.code.write().unwrap_or_else(|e| e.into_inner()).install_prelinked_batch(&batch, true, &u.fns);
        let now = Unit::first_code_timestamp();
        for (s, meta) in batch.slots.into_iter().zip(&self.slots) {
            u.stats.code_bytes += u64::from(s.len);
            let f = &mut u.fns[s.id as usize];
            f.code = s.at;
            f.code_len = s.len;
            f.compiled = true;
            f.version += 1;
            f.pc_map = s.pc;
            f.first_code_ns.store(now, Ordering::Relaxed);
            f.ran_before.store(meta.ran, Ordering::Relaxed);
            f.o3.store(s.o3, Ordering::Relaxed);
            f.base_code.store(s.base, Ordering::Relaxed);
            jit::SlotWord::of(&u.slots, s.id).store(s.at, Ordering::Release);
        }
        for &AliasRecord { alias, phys, .. } in &self.aliases {
            let target = jit::SlotWord::of(&u.slots, phys).load(Ordering::Acquire);
            jit::SlotWord::of(&u.slots, alias).store(target, Ordering::Release);
        }
        Ok(())
    }
}

pub(crate) struct SnapshotFiles {
    _mapping: Arc<pack::Bytes>,
    pub(crate) translated: std::sync::OnceLock<Vec<u32>>,
}

pub(crate) struct ReloadMetadata(Vec<Reload>);

/// Called only after verify_tail. Validate every table before changing the front.
pub(crate) fn reload_metadata(b: &mut SnapshotBindings) -> Result<ReloadMetadata, String> {
    if b.reload_tail_range.1 == 0 {
        return Ok(ReloadMetadata(vec![]));
    }
    let bytes =
        b.tail_bytes.as_ref().and_then(|p| p.get(b.tail_range(b.reload_tail_range)?)).ok_or("invalid reload extent")?;
    let mut d = D { b: bytes, p: 0 };
    let rows = Vec::<Reload>::read(&mut d).ok_or("invalid snapshot reload records")?;
    let initials = Vec::<u32>::read(&mut d).ok_or("invalid static initial addresses")?;
    if d.p != bytes.len() || rows.len() != b.slot_tiers.len() || initials.len() != b.statics.len() {
        return Err("snapshot reload count mismatch".into());
    }
    for (s, id) in b.statics.iter_mut().zip(initials) {
        s.initial_addr = Some(*b.ro_addrs.get(id as usize).ok_or("invalid snapshot initial object")?);
    }
    for (r, t) in rows.iter().zip(&b.slot_tiers) {
        if r.id != t.slot_id
            || r.inlined
                .iter()
                .chain(&r.kept)
                .chain(&r.nounwind)
                .chain(&r.nocapture)
                .chain(&r.slots)
                .chain(&r.taken)
                .any(|&i| i >= b.total_slots)
            || r.sym_refs.iter().any(|&i| i as usize >= b.resolved_snap_syms.len())
            || r.guards.iter().any(|&(i, off)| {
                i as usize >= b.resolved_snap_syms.len()
                    || !matches!(i64::from(off as i32), jit::PATCH_FLAG_OFF | jit::COPY_VER_OFF)
            })
            || r.makes.iter().any(|&i| i as usize >= b.ro_addrs.len())
        {
            return Err("invalid snapshot reload dependency".into());
        }
    }
    Ok(ReloadMetadata(rows))
}

pub(crate) fn attach_reload(u: &mut Unit, b: &SnapshotBindings, rows: ReloadMetadata) {
    for row in rows.0 {
        let mut refs = jit::RefList { slots: row.slots, taken: row.taken, ..Default::default() };
        for s in row.sym_refs {
            let id = b.resolved_snap_syms[s as usize];
            refs.sym_ref(id, u.syms.kind_ref(id));
        }
        let f = &u.fns[row.id as usize];
        u.code.write().unwrap_or_else(|e| e.into_inner()).attach_snapshot_deps(
            f.code,
            refs,
            f.o3.load(Ordering::Relaxed).then_some(&row.inlined),
        );
        u.attach_snapshot_inlines(row.id, &row.inlined, &row.kept);
        jit::note_guard_reads(
            u,
            row.guards
                .into_iter()
                .map(|(i, off)| Sym { id: b.resolved_snap_syms[i as usize], off: i64::from(off as i32) }),
        );
        u.restore_linked_summary_deps(row.id, &row.nounwind, &row.nocapture, &row.files);
        for i in row.makes {
            u.note_vtable_maker(b.ro_addrs[i as usize], row.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{open_test_cache, slot, snapshot_dir, std_snapshot_unit};
    use super::*;
    use crate::jit::HydrateState;
    use std::sync::atomic::{AtomicBool, AtomicU64};

    const SEAL: [u8; 32] = [0x53; 32];
    const PROGRAM: &str = r#"
static mut COUNT: u64 = 7;
static mut OBSERVED: u64 = 0;
#[thread_local] static mut LOCAL: u64 = 3;
use support::{read, Item};
pub fn ctor_count(out:&mut u64) { unsafe { *out=support::STARTED; } }
#[inline(never)] fn apply(f: impl Fn(u64) -> u64, x:u64) -> u64 { f(x) }
pub extern "C" fn main() -> u64 {
    unsafe {
        LOCAL += read(&Item(2));
        COUNT = apply(|x| x + LOCAL, COUNT);
        OBSERVED = LOCAL;
        COUNT
    }
}
pub fn call_main(out:&mut u64) { *out=main(); }
pub fn inspect(out: &mut [u64;5]) {
    unsafe {
        out[0] = (&raw mut COUNT) as u64;
        out[1] = (&raw mut LOCAL) as u64;
        out[2] = COUNT; out[3] = LOCAL;
        out[4] = OBSERVED;
    }
}
pub fn inspect_alias(out: &mut [u64;5]) { inspect(out); }
pub fn identity<T>(x: T) -> T { x }
pub fn cold(out: &mut [u64;5]) {
    unsafe {
        out[0] = (&raw mut COUNT) as u64;
        out[1] = (&raw mut LOCAL) as u64;
        out[2] = COUNT; out[3] = LOCAL;
        out[4] = OBSERVED;
    }
}
"#;

    // A linked application's dependency supplies both the constructor and the vtable.
    const SUPPORT: &str = r#"
pub trait Value { fn value(&self) -> u64; }
pub struct Item(pub u64);
impl Value for Item { fn value(&self) -> u64 { self.0 } }
#[inline(never)] pub fn read(v: &dyn Value) -> u64 { v.value() }
pub static mut STARTED: u64 = 0;
extern "C" fn init() { unsafe { STARTED += 1; } }
#[link_section = "CTOR_SECTION"] static INIT: extern "C" fn() = init;
"#;

    fn state_program(dir: &Path, session: Arc<crate::Session>) -> (crate::program::Program, crate::tcx::Tcx, u32, u32) {
        let section = if cfg!(target_vendor = "apple") {
            "__DATA,__mod_init_func"
        } else if cfg!(windows) {
            ".CRT$XCU"
        } else {
            ".init_array"
        };
        std::fs::write(dir.join("support.rs"), SUPPORT.replace("CTOR_SECTION", section)).unwrap();
        let mut prog = crate::program::Program::new(&session);
        let (core, mut deps) = crate::load_std_crates(&session, &mut prog).unwrap();
        let cfg = crate::program_cfg(&session, &[]);
        let dep = prog
            .load_crate_deferred("support", dir.join("support.rs").to_str().unwrap(), 2021, cfg.clone(), deps.clone())
            .unwrap();
        deps.push((prog.syms.intern("support"), dep));
        let root = prog.load_crate_deferred("app", dir.join("app.rs").to_str().unwrap(), 2021, cfg, deps).unwrap();
        prog.prelude_crate = Some(core);
        prog.resolve_imports();
        assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        (prog, tcx, core, root)
    }

    fn state_unit(dir: &Path, tier1: bool) -> (Box<Unit>, u32) {
        let mut session = crate::Session::default();
        session.options.ctfe = crate::options::Ctfe::Off;
        session.options.tyck_ahead = false;
        session.options.tier1 = tier1;
        let (prog, tcx, core, root) = state_program(dir, Arc::new(session));
        (Unit::new(prog, tcx, core), root)
    }

    struct Fixture {
        front: Box<Unit>,
        root: u32,
        dir: PathBuf,
    }

    impl Fixture {
        fn path(&self) -> PathBuf {
            self.dir.join("jit_code_snap.bin")
        }
        fn load(&self) -> LoadedCodeSnap {
            unsafe { load_code_snapshot(&self.front.session, &SEAL, &self.path()).unwrap() }
        }
        fn new(tag: &str, source: &str, prepare: impl FnOnce(&mut Unit, u32)) -> Self {
            Self::new_with(tag, source, false, prepare)
        }
        fn new_with(tag: &str, source: &str, tier1: bool, prepare: impl FnOnce(&mut Unit, u32)) -> Self {
            let dir = snapshot_dir(tag, source);
            let (mut front, root) = if source == PROGRAM { state_unit(&dir, tier1) } else { std_snapshot_unit(&dir) };
            let cache = open_test_cache(&front, &dir.join("db"));
            front.set_cache(cache);
            unsafe {
                jit::set_runtime_unit(&mut *front);
            }
            if tier1 { jit::begin_startup_phase(); }
            prepare(&mut front, root);
            let f = Self { front, root, dir };
            f.record()
        }
        fn record(mut self) -> Self {
            let path = self.path();
            unsafe {
                jit::record_startup_and_flush_forced(&mut *self.front, self.root, true).unwrap();
                assert_eq!(
                    jit::record_code_snapshot(&mut *self.front, self.root, &SEAL, &path).unwrap(), jit::CodeSnapWriteOutcome::Recorded,
                    "flushed startup image must be recordable"
                );
            }
            self
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn call(u: &mut Unit, id: u32, arg: u64) -> u64 {
        let entry = u.entry(id);
        unsafe { jit::call_jit(u, entry, arg).unwrap_or_else(|p| panic!("{}: {}", p.kind, p.message)) }
    }

    fn slot_named(u: &Unit, name: &str) -> u32 {
        u.fns
            .iter()
            .position(|f| f.name.rsplit("::").next() == Some(name))
            .unwrap_or_else(|| panic!("missing published name {name}")) as u32
    }

    fn record_state(tag: &str) -> Fixture {
        record_state_with(tag, false)
    }

    fn record_state_with(tag: &str, tier1: bool) -> Fixture {
        Fixture::new_with(tag, PROGRAM, tier1, |u, root| {
            unsafe {
                crate::sections::run_constructors(u, root, None).unwrap();
            }
            let (main, inspect, cold) = (slot(u, root, "main"), slot(u, root, "inspect"), slot(u, root, "cold"));
            let mut returned = 0u64;
            let wrapper = slot(u, root, "call_main");
            call(u, wrapper, &mut returned as *mut u64 as u64);
            assert_eq!(returned, 12);
            let ctor_count = slot(u, root, "ctor_count");
            call(u, ctor_count, &mut returned as *mut u64 as u64);
            assert_eq!(returned, 1);
            assert!(u.fns[main as usize].compiled);
            let mut out = [0u64; 5];
            call(u, inspect, out.as_mut_ptr() as u64);
            if tier1 {
                let alias = slot(u, root, "inspect_alias");
                u.attach_alias(alias, inspect);
                // The image writer includes shape dependencies in the validation set.
                u.shape_pool.alias_deps.insert(alias, vec![root, u.core_crate, root].into_boxed_slice());
            }
            assert!(!u.fns[cold as usize].compiled);
        })
    }

    #[test]
    fn code_snap_roundtrip_runs_main_statics_tls_vtables_and_closures_before_hydration() {
        isolated_test!(code_snap_roundtrip_runs_main_statics_tls_vtables_and_closures_before_hydration);
        let mut f = record_state("code-snap-state");
        // The freshly flushed image owns this body, even if its live slot was never called.
        let carried = slot(&f.front, f.root, "inspect") as usize;
        f.front.fns[carried].compiled = false;
        f.front.fns[carried].ran_before.store(false, Ordering::Relaxed);
        // A waiter at each checkpoint forces capture to hand the owner back
        // while walking these unused but encodable identities.
        let identity = super::super::tests::snapshot_def(&f.front, f.root, "identity");
        for n in 1..=65 {
            let tys = &f.front.tcx.tys;
            let array = tys.mk_array(tys.prim(crate::program::Prim::U8), tys.const_usize(n));
            f.front.fn_id(FnKey::Inst(identity, vec![array]));
        }
        let checkpoints = std::sync::atomic::AtomicUsize::new(0);
        let prepared = unsafe { prepare_code_snapshot(&mut *f.front, f.root, &|| {
            checkpoints.fetch_add(1, Ordering::Relaxed);
            true
        }) }.unwrap();
        match prepared {
            SnapPrepareOutcome::Prepared(p) => p.write_sealed(&SEAL, &f.path()).unwrap(),
            SnapPrepareOutcome::Skipped(why) => panic!("could not capture carried body: {why}"),
        }
        assert!(checkpoints.load(Ordering::Relaxed) > 0, "capture reached a yield checkpoint");
        let path = f.path();
        assert_eq!(unsafe { jit::record_code_snapshot(&mut *f.front, u32::MAX, &SEAL, &path) }.unwrap(),
            jit::CodeSnapWriteOutcome::Skipped(format!("invalid root crate {}", u32::MAX)));

        let mut loaded = f.load();
        let u = &mut *loaded.unit;
        assert_eq!(u.hydrate.state(), HydrateState::Deferred);
        assert!(u.prog.crates.is_empty());
        let cold = slot_named(u, "cold");
        assert!(!u.fns[cold as usize].compiled);
        assert!(u.syms.vtable_count() > 0);
        let inspect = slot_named(u, "inspect");
        assert!(!u.fns[inspect as usize].ran_before.load(Ordering::Relaxed), "carried body retains its run flag");
        unsafe {
            jit::set_runtime_unit(u);
            crate::domain::run_boot_entry_slots(
                u,
                "snapshot",
                f.root,
                &loaded.ctor_slots,
                loaded.main_slot,
                loaded.lang_start_slot,
            )
            .unwrap();
        }
        assert_eq!(loaded.ctor_slots.len(), 1);
        let ctor_count = slot_named(u, "ctor_count");
        let mut ran = 0u64;
        call(u, ctor_count, &mut ran as *mut u64 as u64);
        assert_eq!(ran, 1);
        let mut out = [0u64; 5];
        call(u, inspect, out.as_mut_ptr() as u64);
        assert_eq!(out[2], 12, "main used the immutable initializer and relocated vtable");
        assert_eq!(out[4], 5, "main observed the initialized, mutated TLS");
        let wrapper = slot_named(u, "call_main");
        let mut returned = 0u64;
        call(u, wrapper, &mut returned as *mut u64 as u64);
        assert_eq!(returned, 12 + out[3] + 2, "exact native main return value");
        assert_eq!(u.hydrate.state(), HydrateState::Deferred);
    }

    #[test]
    fn code_snap_rejects_bad_seal_bad_crc_and_truncated_bytes() {
        isolated_test!(code_snap_rejects_bad_seal_bad_crc_and_truncated_bytes);
        let mut f = record_state("code-snap-crc");
        let path = f.path();
        let original = std::fs::read(&path).unwrap();
        let previous_unit = jit::current_unit();
        let reject = |seal: &[u8; 32], message: &str| {
            let error =
                unsafe { load_code_snapshot(&f.front.session, seal, &path) }.err().expect("corrupt snapshot accepted");
            assert!(error.contains(message), "{error}");
            assert_eq!(jit::current_unit(), previous_unit);
        };
        reject(&[0; 32], "seal");
        for (off, reason) in [(HEADER_CRC, "header checksum"), (PAGE, "boot checksum")] {
            let mut data = original.clone();
            data[off] ^= 1;
            std::fs::write(&path, data).unwrap();
            reject(&SEAL, reason);
        }
        for n in [0, HEADER - 1, PAGE, original.len() - 1] {
            std::fs::write(&path, &original[..n]).unwrap();
            assert!(unsafe { load_code_snapshot(&f.front.session, &SEAL, &path) }.is_err());
        }
        assert_eq!(jit::current_unit(), previous_unit);
        assert!(crate::postframe::hydrate_status().is_none());
        let header = Header::decode(&original, &SEAL).unwrap();
        let raw = crate::lz4::decompress_framed(&original[header.comp..header.comp + header.comp_len], header.raw_len)
            .unwrap();
        let mut boot = Boot::read(&mut D { b: &raw, p: 0 }).unwrap();
        let unused = (0..header.total).find(|&id| boot.slots.iter().all(|s| s.id != id)).unwrap();
        boot.aliases.push(AliasRecord {
            alias: unused, phys: header.main,
            crates: Extent { off: 0, len: 1 }, deps: Extent::default(),
        });
        assert!(boot.valid(&header).unwrap_err().contains("alias crate range"));
        boot.aliases.pop();
        let field = boot.slots.iter().find(|s| s.rel.len != 0 && s.code.len >= 8).unwrap();
        let (at, len) = (field.rel.off as usize, field.code.len);
        for (kind, width) in [(RelocKind::Pool64, 8), (RelocKind::A64MovzMovk, 8), (RelocKind::Imm32, 4)] {
            boot.rels[at + 4] = kind_code(kind);
            boot.rels[at..at + 4].copy_from_slice(&(len - width).to_le_bytes());
            assert!(boot.valid(&header).is_ok(), "{kind:?} field ending at the slot boundary");
            boot.rels[at..at + 4].copy_from_slice(&(len - width + 1).to_le_bytes());
            assert!(boot.valid(&header).is_err(), "{kind:?} field crossing the slot boundary");
        }
        let slot = boot
            .slots
            .iter()
            .find(|s| s.pc.len != 0 && s.host.len != 0)
            .expect("fixture needs a pc map and an unwind trailer");
        std::fs::write(&path, &original).unwrap();
        {
            let good = f.load();
            let func = &good.unit.fns[slot.id as usize];
            assert!(!func.pc_map.entries().is_empty());
            assert!(good.unit.code.read().unwrap().frame_pointer_at(func.code + 1, 0x1000).is_ok());
        }
        let mut damaged = original;
        damaged[header.tail + slot.host.off as usize] ^= 1;
        damaged[header.tail + slot.pc.off as usize] ^= 1;
        // A previous mapping may still be pinned, so replace the inode atomically.
        pack::write_atomic_with(&f.dir, "jit_code_snap.bin", |file| file.write_all(&damaged)).unwrap();
        let mut loaded = f.load();
        assert_eq!(loaded.unit.hydrate.state(), HydrateState::Deferred);
        let func = &loaded.unit.fns[slot.id as usize];
        assert!(func.pc_map.entries().is_empty() && func.pc_map.lookup(0).is_none());
        assert!(loaded.unit.code.read().unwrap().frame_pointer_at(func.code + 1, 0x1000).is_err());
        let cache = open_test_cache(&f.front, &f.dir.join("db"));
        let session = f.front.session.clone();
        let prog = std::mem::replace(&mut f.front.prog, crate::program::Program::new(&session));
        let tcx = std::mem::replace(&mut f.front.tcx, crate::tcx::Tcx::new());
        let err =
            unsafe { Unit::attach_hydrated_front(&mut *loaded.unit, prog, tcx, f.front.core_crate, vec![], cache) }
                .unwrap_err();
        assert!(err.contains("tail checksum"), "{err}");
        assert_eq!(loaded.unit.hydrate.state(), HydrateState::Failed);
    }

    #[test]
    fn code_snap_trampoline_miss_blocks_with_ui_wait_and_completes_after_hydration() {
        isolated_test!(code_snap_trampoline_miss_blocks_with_ui_wait_and_completes_after_hydration);
        let mut f = record_state_with("code-snap-miss", true);
        // Only one tiering unit may exist in the process at once. Retire the recording unit's
        // cache handle and clear TIER_UNIT without running Unit::drop (which latches process-wide
        // preempt::stop_all / TIER_STOP for process teardown).
        let dummy = Unit::new_code_only(&f.front.session.clone(), false);
        let mut prev = std::mem::replace(&mut f.front, dummy);
        drop(prev.cache.take());
        unsafe { jit::clear_runtime_unit_for_test(&mut *prev); }
        std::mem::forget(prev);
        let (mut prog, tcx, core, hyd_root) = state_program(&f.dir, f.front.session.clone());
        assert_eq!(hyd_root, f.root);
        // A loader may register additional crates that this snapshot never bound.
        static RUN: relax_api::Entry = relax_api::Entry {
            kind: relax_api::OP, run: true, module: "unrelated", key: || "unrelated::op", sig: || "",
            shim: None, slots: &[], size: 0, align: 0, offsets: &[], enum_layout: &[], drop: None, addr: None,
        };
        unsafe extern "C" fn last_panic(_: *mut *const u8, _: *mut usize) {}
        crate::provided::register("unrelated", Default::default(), Default::default(), Default::default(),
            Default::default(), Default::default(), last_panic, 0, &[], vec![&RUN]);
        assert_eq!(crate::provided::crates_run_in_program(&["unrelated"]), Ok(true));
        assert_eq!(crate::provided::crates_run_in_program(&["unrelated", "missing"]), Err("missing provided crate missing".into()));
        let mut loaded = f.load();
        // Only one unit in the process may tier. Enable counters on the restored unit.
        let options = crate::options::Options { tier1: true, ..loaded.unit.session.options.clone() };
        loaded.unit.tier1 = jit::Tier1Cfg::from_options(&options);
        let up = &mut *loaded.unit as *mut Unit;
        let main = loaded.main_slot;
        let cold = slot_named(&loaded.unit, "cold");
        let inspect = slot_named(&loaded.unit, "inspect");
        let cold_name = loaded.unit.fns[cold as usize].name.as_ptr();
        unsafe {
            jit::set_runtime_unit(up);
        }
        crate::domain::enter(loaded.unit.syms.dom0());
        call(&mut loaded.unit, main, 0);
        let mut before = [0u64; 5];
        call(&mut loaded.unit, inspect, before.as_mut_ptr() as u64);
        assert_eq!(&before[2..], &[12, 5, 5]);
        let (provided, cache) = Cache::prepare_hydration_cache(
            &mut prog,
            &tcx,
            core,
            f.dir.join("db"),
            None,
            f.root,
        )
        .unwrap();
        static HOOK: AtomicBool = AtomicBool::new(false);
        crate::postframe::on_ui_wait(|| HOOK.store(true, Ordering::Release));
        let (tx, rx) = std::sync::mpsc::channel();
        loaded.unit.hydrate.set_on_urgent(Box::new(move || tx.send(()).unwrap()));
        jit::MAIN_TID.store(jit::current_thread_id(), Ordering::Release);
        let address = up as usize;
        // Transfer the uniquely owned front as a single unit (Program carries front-only pointers).
        impl Front {
            fn attach(self, address: usize, core: u32) -> Result<(), String> {
                unsafe { Unit::attach_hydrated_front(address as *mut Unit, self.0, self.1, core, self.2, self.3) }
            }
        }
        struct Front(
            crate::program::Program,
            crate::tcx::Tcx,
            Vec<(u32, crate::provided::ProvidedCrate)>,
            Cache,
        );
        unsafe impl Send for Front {}
        let front = Front(prog, tcx, provided, cache);
        let bg = std::thread::spawn(move || {
            rx.recv_timeout(std::time::Duration::from_secs(5)).expect("urgent miss did not wake hydrator");
            let waiting = crate::postframe::live_snapshot().ui_waiting && HOOK.load(Ordering::Acquire);
            front.attach(address, core).unwrap();
            waiting
        });
        let mut after = [0u64; 5];
        let entry = loaded.unit.entry(cold);
        unsafe { jit::call_jit(up, entry, after.as_mut_ptr() as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
        assert!(bg.join().unwrap(), "UI wait visible before attach");
        assert!(!crate::postframe::live_snapshot().ui_waiting);
        assert_eq!(loaded.unit.hydrate.state(), HydrateState::Ready);
        assert!(loaded.unit.cache.is_some() && loaded.unit.fns[cold as usize].compiled);
        assert_eq!(cold_name, loaded.unit.fns[cold as usize].name.as_ptr());
        assert!(loaded.unit.hydrate.take_bindings().is_none());
        let published = &loaded.unit.fns[inspect as usize];
        let tables = loaded.unit.code.read().unwrap();
        assert!(
            !tables.refs_at(published.code).unwrap().statics().is_empty(),
            "restored reverse dependencies on statics"
        );
        assert!(!published.pc_map.entries().is_empty(), "PC bytes stay mapped after attachment");
        drop(tables);
        assert_eq!(before, after, "cold code uses both original addresses and their mutated values");
        let budget = unsafe { &*(loaded.unit.slots.tier(inspect) as *const AtomicU64) };
        let armed = budget.load(Ordering::Acquire);
        assert_ne!(armed, 0, "hydration arms the prelinked slot's tier counter");
        call(&mut loaded.unit, inspect, after.as_mut_ptr() as u64);
        assert!(budget.load(Ordering::Acquire) < armed, "the published count stub charges a call");
        let alias = slot_named(&loaded.unit, "inspect_alias");
        assert_eq!(loaded.unit.fns[alias as usize].alias_of, Some(inspect));
        let cache = loaded.unit.cache.as_ref().unwrap();
        let validation = &cache.alias_crates[&alias];
        assert!(validation.contains(&core) && validation.contains(&f.root), "alias lost its validation crates");
        assert_eq!(&*loaded.unit.shape_pool.alias_deps[&alias], &[f.root], "distinct non-core shape dependencies");
        assert!(cache.image_slots > 0);
        assert!(jit::prelinked_not_called(&loaded.unit).is_empty());
        unsafe {
            // Re-seal with force_image=false, matching warm self-heal after demand misses.
            jit::record_startup_and_flush_forced(up, f.root, false).unwrap();
            assert_eq!(jit::record_code_snapshot(up, f.root, &SEAL, &f.path()).unwrap(), jit::CodeSnapWriteOutcome::Recorded, "hydrated snapshot can be re-sealed");
        }
        let dummy2 = Unit::new_code_only(&loaded.unit.session.clone(), false);
        let mut prev2 = std::mem::replace(&mut loaded.unit, dummy2);
        drop(prev2.cache.take());
        unsafe { jit::clear_runtime_unit_for_test(&mut *prev2); }
        std::mem::forget(prev2);
        let mut reloaded = f.load();
        let reloaded_main = reloaded.main_slot;
        let reloaded_cold = slot_named(&reloaded.unit, "cold");
        assert!(reloaded.unit.fns[reloaded_cold as usize].compiled, "re-sealed snapshot must prelink healed cold slot");
        unsafe { jit::set_runtime_unit(&mut *reloaded.unit); }
        call(&mut reloaded.unit, reloaded_main, 0);
        let mut healed_out = [0u64; 5];
        call(&mut reloaded.unit, reloaded_cold, healed_out.as_mut_ptr() as u64);
        assert_eq!(&healed_out[2..], &[12, 5, 5]);
        assert_eq!(reloaded.unit.hydrate.state(), HydrateState::Deferred);
    }

    #[test]
    fn code_snap_panic_and_catch_unwind_work_before_hydration() {
        isolated_test!(code_snap_panic_and_catch_unwind_work_before_hydration);
        let source = r#"pub extern "C" fn main() -> u64 { 7 }
pub fn caught(out:&mut u64) {
    *out = if std::panic::catch_unwind(|| boom(*out as usize)).is_err() { 23 } else { 0 };
}
#[inline(never)] pub fn boom(x:usize) -> u64 {
    [4u64,5][x]
}
"#;
        let f = Fixture::new("code-snap-panic", source, |u, r| {
            let main = slot(u, r, "main");
            let catch = slot(u, r, "caught");
            call(u, main, 0);
            let mut result = 3u64;
            call(u, catch, &mut result as *mut u64 as u64);
            assert_eq!(result, 23);
        });
        let mut loaded = f.load();
        let u = &mut *loaded.unit;
        let catch = slot_named(u, "caught");
        let boom = slot_named(u, "boom");
        unsafe {
            jit::set_runtime_unit(u);
        }
        let mut result = 3u64;
        call(u, catch, &mut result as *mut u64 as u64);
        assert_eq!(result, 23);
        let entry = u.entry(boom);
        let panic = unsafe { jit::call_jit(u, entry, 3) }.unwrap_err();
        assert_eq!(panic.message, "index out of bounds: the len is 2 but the index is 3");
        let sites = u.sites.lock().unwrap();
        let (path, line, col) = sites[panic.site as usize].location();
        assert!(std::str::from_utf8(path).unwrap().ends_with("app.rs\0"));
        assert_eq!((line, col), (6, 5));
        assert_eq!(u.hydrate.state(), HydrateState::Deferred);
    }
}
