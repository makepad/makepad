// ported from N:rustc_const_eval/src/interpret/{intern.rs,validity.rs} @8d1a764
//! The final value: interning (no dangling or partial pointer may remain) and validity.
use super::*;

/// Where in the validated value a part is, written out only for an error.
#[derive(Clone, Copy)]
enum Path<'a> {
    Root,
    Deref(&'a Path<'a>),
    Tuple(&'a Path<'a>, usize),
    Index(&'a Path<'a>, u64),
    EnumTag(&'a Path<'a>),
    Field(&'a Path<'a>, &'a str),
    VariantField(&'a Path<'a>, &'a str, &'a str),
}

impl std::fmt::Display for Path<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Path::Root => Ok(()),
            Path::Deref(up) => write!(f, "{up}.<deref>"),
            Path::Tuple(up, i) => write!(f, "{up}.{i}"),
            Path::Index(up, i) => write!(f, "{up}[{i}]"),
            Path::EnumTag(up) => write!(f, "{up}.<enum-tag>"),
            Path::Field(up, name) => write!(f, "{up}.{name}"),
            Path::VariantField(up, variant, name) => write!(f, "{up}.<enum-variant({variant})>.{name}"),
        }
    }
}

impl Interp<'_> {
    pub(super) fn intern_and_validate(&mut self, root: u32, is_static: bool) -> R<()> {
        let what = if is_static { "static" } else { "constant" };
        // intern.rs intern_const_alloc_recursive: every allocation the value reaches
        let mut todo = vec![root];
        let mut seen = std::collections::HashSet::new();
        while let Some(a) = todo.pop() {
            if !seen.insert(a) { continue; }
            let al = &self.allocs[a as usize];
            // (memory already in tcx -- another constant's or a static's -- is interned already)
            if al.global { continue; }
            if !al.frags.is_empty() { return Err(Stop::Item(format!("encountered partial pointer in final value of {what}"))); }
            for &(_, p) in &al.ptrs {
                let t = &self.allocs[p.alloc as usize];
                if !t.live { return Err(Stop::Item(format!("encountered dangling pointer in final value of {what}"))); }
                todo.push(p.alloc);
            }
        }
        let ty = self.frames_root_ty.unwrap_or_else(|| self.tcx.tys.unit);
        let place = MPlace { ptr: Ptr { prov: Some(Prov { alloc: root, shared: false }), off: 0 }, meta: None, ty, variant: None, packed: None };
        let mut visited = std::collections::HashSet::new();
        self.validating = true;
        let r = self.validate(place, Path::Root, 0, &mut visited);
        self.validating = false;
        match r {
            Err(Stop::Item(m)) => Err(Stop::Item(format!("E0080: constructing invalid value of type {}: {m}", self.ty_str(ty)))),
            Err(Stop::Ub(_)) => unsupported("validity read"),
            r => r,
        }
    }

    /// The interned value at `root` and the memory it reaches. `static_mut`: of a `static mut`,
    /// whose memory stays writable; elsewhere it is read-only (intern.rs, inner_mutability).
    pub(super) fn export(&self, root: u32, static_mut: bool) -> R<Vec<ExportedAlloc>> {
        let mut ids = vec![root];
        let mut index = HashMap::from([(root, 0)]);
        let mut out = Vec::new();
        while let Some(&a) = ids.get(out.len()) {
            let al = &self.allocs[a as usize];
            if !al.frags.is_empty() { return unsupported("part of a pointer in the final value"); }
            let mut bytes: Vec<u8> = al.bytes.iter().zip(&al.init).map(|(&b, &init)| if init { b } else { 0 }).collect();
            let mut relocs = Vec::with_capacity(al.ptrs.len());
            for &(offset, p) in &al.ptrs {
                let t = &self.allocs[p.alloc as usize];
                let target = match t.kind {
                    Kind::Function(f) => ExportTarget::Function(f),
                    Kind::Static(d) => ExportTarget::Static(d),
                    Kind::Stack | Kind::Global => {
                        if !t.live { return Err(Stop::Item("encountered dangling pointer in final value".into())); }
                        // the memory of a `static mut` read here is that static's: a copy of it would not be shared
                        if t.global && t.mutable && t.size() > 0 { return unsupported("a pointer to another static's mutable memory"); }
                        // intern.rs: only a `static mut` may keep a mutable pointer to memory of its own
                        if !static_mut && !p.shared && t.mutable && t.size() > 0 { return Err(Stop::Item("encountered mutable pointer in final value".into())); }
                        ExportTarget::Alloc(*index.entry(p.alloc).or_insert_with(|| { ids.push(p.alloc); ids.len() as u32 - 1 }))
                    }
                };
                relocs.push(ExportedReloc { offset, addend: al.ptr_bits(offset, self.ps), target });
                bytes[offset as usize..(offset + self.ps) as usize].fill(0);
            }
            relocs.sort_unstable_by_key(|r| r.offset);
            out.push(ExportedAlloc { bytes, align: al.align, mutable: al.mutable && static_mut, relocs });
        }
        Ok(out)
    }

    /// step.rs: validate_operand of an assigned place of an uninhabited layout.
    pub(super) fn validate_assigned(&mut self, place: MPlace) -> R<()> {
        // (an uninhabited type whose check is missing must not pass, exporting or not)
        let saved = (self.validating, self.exporting);
        (self.validating, self.exporting) = (true, false);
        let r = self.validate(place, Path::Root, 0, &mut std::collections::HashSet::new());
        (self.validating, self.exporting) = saved;
        match r {
            Err(Stop::Item(m)) => Err(Stop::Item(format!("E0080: constructing invalid value of type {}: {m}", self.ty_str(place.ty)))),
            Err(Stop::Ub(_)) => unsupported("validity read"),
            r => r,
        }
    }

    fn ty_str(&self, t: TyId) -> String { crate::typeck::ty_to_string(false, self.prog, self.tcx, t) }

    fn invalid<T>(&self, path: &Path<'_>, what: String) -> R<T> {
        Err(Stop::Item(if matches!(path, Path::Root) { format!("encountered {what}") } else { format!("at {path}, encountered {what}") }))
    }

    /// validate_value, where an export goes on past a value whose check the interpreter does not
    /// have: the values beside it are still checked.
    fn validate(&mut self, p: MPlace, path: Path<'_>, depth: u32, visited: &mut std::collections::HashSet<(u32, u64, TyId)>) -> R<()> {
        match self.validate_value(p, path, depth, visited) {
            Err(Stop::Unsupported(_)) if self.exporting => Ok(()),
            r => r,
        }
    }

    /// validity.rs ValidityVisitor (const mode: references are followed).
    fn validate_value(&mut self, p: MPlace, path: Path<'_>, depth: u32, visited: &mut std::collections::HashSet<(u32, u64, TyId)>) -> R<()> {
        if depth > 32 { return unsupported("deep validation"); }
        let p = MPlace { ty: self.normal(p.ty)?, ..p };
        let tys = &self.tcx.tys;
        let kind = tys.kind(p.ty).clone();
        let expected = |k: &str| k.to_string();
        match kind {
            TyKind::Bool | TyKind::Int(_) | TyKind::Float(_) | TyKind::Char => {
                let v = self.read_place(p)?;
                let k = match kind { TyKind::Bool => "a boolean", TyKind::Char => "a unicode scalar value", TyKind::Float(_) => "a floating point number", _ => "an integer" };
                if v.init.iter().any(|b| !b) { return self.invalid(&path, format!("uninitialized memory, but expected {k}")); }
                if !v.ptrs.is_empty() || !v.frags.is_empty() { return self.invalid(&path, format!("a pointer, but expected {k}")); }
                let x = self.int_of(&v)?;
                match kind {
                    TyKind::Bool if x > 1 => return self.invalid(&path, format!("{x:#04x}, but expected a boolean")),
                    TyKind::Char if char::from_u32(x as u32).is_none() => return self.invalid(&path, format!("{x:#010x}, but expected a valid unicode scalar value (in `0..=0x10FFFF` but not in `0xD800..=0xDFFF`)")),
                    _ => {}
                }
                Ok(())
            }
            TyKind::FnDef(..) => Ok(()),
            TyKind::Never => self.invalid(&path, "a value of the never type `!`".into()),
            TyKind::Ptr(..) => {
                let v = self.read_place(p)?;
                if v.init.iter().any(|b| !b) { return self.invalid(&path, expected("uninitialized memory, but expected a raw pointer")); }
                Ok(())
            }
            TyKind::FnPtr(..) => {
                let v = self.read_place(p)?;
                if v.init.iter().any(|b| !b) { return self.invalid(&path, expected("uninitialized memory, but expected a function pointer")); }
                let q = match self.ptr_of(&v, 0) { Ok(q) => q, Err(_) => return self.invalid(&path, "a partial pointer, but expected a function pointer".into()) };
                match q.prov { Some(pr) if matches!(self.allocs[pr.alloc as usize].kind, Kind::Function(_)) && q.off == 0 => Ok(()), _ => self.invalid(&path, format!("{}, but expected a function pointer", self.ptr_str(q))) }
            }
            TyKind::Ref(_, pointee, _) => {
                let v = self.read_place(p)?;
                if v.init.iter().any(|b| !b) { return self.invalid(&path, expected("uninitialized memory, but expected a reference")); }
                let q = match self.ptr_of(&v, 0) { Ok(q) => q, Err(_) => return self.invalid(&path, "a partial pointer, but expected a reference".into()) };
                let fat = self.is_fat(pointee)?;
                let meta = if fat { Some(self.int_of(&v.slice(self.ps, self.ps, self.ps))? as u64) } else { None };
                let size = match (self.tcx.tys.kind(pointee), meta) {
                    (TyKind::Slice(e), Some(n)) => {
                        let (s, _) = self.size_align(*e)?;
                        let Some(size) = s.checked_mul(n) else { return self.invalid(&path, "a dangling reference (going beyond the bounds of its allocation)".into()) };
                        size
                    }
                    (TyKind::Str, Some(n)) => n,
                    (_, Some(_)) => return unsupported("unsized struct reference"),
                    _ => self.size_align(pointee)?.0,
                };
                let align = match self.tcx.tys.kind(pointee) { TyKind::Slice(e) => self.size_align(*e)?.1, TyKind::Str => 1, _ => self.size_align(pointee)?.1 };
                match q.prov {
                    None if q.off == 0 => return self.invalid(&path, "a null reference".into()),
                    None if size > 0 => return self.invalid(&path, format!("a dangling reference ({:#x}[noalloc] has no provenance)", q.off)),
                    None => { if q.off % align != 0 { return self.invalid(&path, format!("an unaligned reference (required {align} byte alignment but found {})", 1u64 << q.off.trailing_zeros().min(63))); } return Ok(()); }
                    Some(pr) => {
                        let a = &self.allocs[pr.alloc as usize];
                        if !a.live { return self.invalid(&path, "a dangling reference (use-after-free)".into()); }
                        if q.off.checked_add(size).is_none_or(|end| end > a.size()) { return self.invalid(&path, "a dangling reference (going beyond the bounds of its allocation)".into()); }
                        if align > 1 && (a.align < align || q.off % align != 0) { return self.invalid(&path, format!("an unaligned reference (required {align} byte alignment but found {})", a.align.min(1u64 << q.off.trailing_zeros().min(63)))); }
                        if matches!(a.kind, Kind::Function(_)) { return self.invalid(&path, "a reference pointing to a function".into()); }
                        // validity.rs check_safe_pointer: a static is checked on its own (static mode);
                        // a constant does not look into mutable memory of one
                        if let Kind::Static(_) = a.kind { if self.static_root.is_some() || a.mutable { return Ok(()); } }
                    }
                }
                if !visited.insert((q.prov.unwrap().alloc, q.off, pointee)) { return Ok(()); }
                let inner = MPlace { ptr: q, meta, ty: pointee, variant: None, packed: None };
                self.validate_pointee(inner, Path::Deref(&path), depth + 1, visited)
            }
            TyKind::Tuple(l) => {
                let l2: Vec<TyId> = tys.list(l).to_vec();
                let lay = self.layout(p.ty)?;
                for (i, t) in l2.iter().enumerate() {
                    let f = MPlace { ptr: Ptr { off: p.ptr.off + lay.fields[i] as u64, ..p.ptr }, meta: None, ty: *t, variant: None, packed: p.packed };
                    self.validate(f, Path::Tuple(&path, i), depth, visited)?;
                }
                Ok(())
            }
            TyKind::Array(e, n) => {
                let Some(n) = n.try_to_target_usize(tys) else { return unsupported("array length") };
                let (size, _) = self.size_align(e)?;
                // (the elements of a zero-sized array are one value)
                let n = if size == 0 { n.min(1) } else { n };
                // validity.rs: an array of integers or floats is one read (its elements only name a bad one)
                if matches!(tys.kind(e), TyKind::Int(_) | TyKind::Float(_)) {
                    let v = self.read_place(p)?;
                    if v.ptrs.is_empty() && v.frags.is_empty() && v.init.iter().all(|&b| b) { return Ok(()); }
                }
                for i in 0..n {
                    let f = MPlace { ptr: Ptr { off: p.ptr.off + i * size, ..p.ptr }, meta: None, ty: e, variant: None, packed: p.packed };
                    self.validate(f, Path::Index(&path, i), depth, visited)?;
                }
                Ok(())
            }
            TyKind::Adt(d, args, _) => {
                let Some(adt) = self.tcx.adts.get(&d) else { return unsupported("adt") };
                if adt.is_union { return Ok(()); }
                if adt.is_box() { return unsupported("box validity"); }
                let lay = self.layout(p.ty)?;
                // validity.rs visit_value: the layout's uninhabited check comes after the walk of the fields, so
                // a struct wrapping an uninhabited field reports the field (a variant-less enum has none)
                if lay.uninhabited && adt.variants.is_empty() { return self.invalid(&path, format!("a value of uninhabited type `{}`", self.ty_str(p.ty))); }
                let args: Vec<TyId> = tys.list(args).to_vec();
                let (vi, offs) = if adt.is_enum {
                    let vi = match self.read_variant(p) {
                        Ok(v) => v,
                        Err(Stop::Ub(_)) => return self.invalid(&Path::EnumTag(&path), "an invalid enum tag".into()),
                        Err(e) => return Err(e),
                    };
                    (vi as usize, lay.variant_fields.get(vi as usize).cloned().unwrap_or_default())
                } else { (0, lay.fields.clone()) };
                let variant = &adt.variants[vi];
                for (i, f) in variant.fields.iter().enumerate() {
                    let o = match offs.get(i) {
                        Some(&o) if o != u32::MAX => o,
                        _ if self.exporting => continue,
                        Some(_) => return unsupported("extension field"),
                        None => return unsupported("field offset"),
                    };
                    let t = tys.subst_erasing_regions(f.ty, &args);
                    let name = self.prog.syms.str(f.name);
                    let seg = if adt.is_enum { Path::VariantField(&path, self.prog.syms.str(variant.name), name) } else { Path::Field(&path, name) };
                    let packed = if adt.repr_packed > 0 { Some(p.packed.map_or(adt.repr_packed as u64, |q| q.min(adt.repr_packed as u64))) } else { p.packed };
                    self.validate(MPlace { ptr: Ptr { off: p.ptr.off + o as u64, ..p.ptr }, meta: None, ty: t, variant: None, packed }, seg, depth, visited)?;
                }
                if lay.uninhabited { return self.invalid(&path, format!("a value of uninhabited type `{}`", self.ty_str(p.ty))); }
                if adt.valid_start().is_some() || adt.valid_end().is_some() {
                    let Some(range) = lay.niche else { return unsupported("scalar valid range") };
                    return self.validate_range(p, range, &path);
                }
                Ok(())
            }
            _ => unsupported("validity of this type"),
        }
    }

    /// validity.rs visit_scalar: the scalar of a `rustc_layout_scalar_valid_range_*` struct.
    fn validate_range(&mut self, p: MPlace, range: crate::layout::Niche, path: &Path<'_>) -> R<()> {
        let v = self.read(Ptr { off: p.ptr.off + range.off as u64, ..p.ptr }, range.bytes as u64, 1)?;
        if v.init.iter().any(|b| !b) { return self.invalid(path, "uninitialized memory, but expected initialized scalar value".into()); }
        let (start, end) = (range.start, range.end);
        let max = u128::MAX >> (128 - range.bytes * 8);
        let expected = if start > end { format!("less or equal to {end}, or greater or equal to {start}") }
            else if start == end { format!("equal to {start}") }
            else if start == 0 { format!("less or equal to {end}") }
            else if end == max { format!("greater or equal to {start}") }
            else { format!("in the range {start}..={end}") };
        if !v.ptrs.is_empty() {
            // an address is not known, only that memory is not at null
            let q = self.ptr_of(&v, 0)?;
            if (start, end) != (1, max) { return self.invalid(path, format!("a pointer, but expected something that cannot possibly fail to be {expected}")); }
            if q.prov.is_some_and(|pr| q.off <= self.allocs[pr.alloc as usize].size()) { return Ok(()); }
            return self.invalid(path, format!("a maybe-null pointer, but expected something that cannot possibly fail to be {expected}"));
        }
        let x = self.int_of(&v)?;
        let valid = if start <= end { (start..=end).contains(&x) } else { x >= start || x <= end };
        if valid { Ok(()) } else { self.invalid(path, format!("{x}, but expected something {expected}")) }
    }

    fn validate_pointee(&mut self, p: MPlace, path: Path<'_>, depth: u32, visited: &mut std::collections::HashSet<(u32, u64, TyId)>) -> R<()> {
        match (self.tcx.tys.kind(p.ty).clone(), p.meta) {
            (TyKind::Str, _) => Ok(()),
            (TyKind::Slice(e), Some(n)) => {
                let (size, align) = self.size_align(e)?;
                // validity.rs: a slice of integers or floats is one read as well
                if n > 0 && matches!(self.tcx.tys.kind(e), TyKind::Int(_) | TyKind::Float(_)) {
                    let whole = size.checked_mul(n).map(|len| self.read(p.ptr, len, align));
                    if let Some(Ok(v)) = whole { if v.ptrs.is_empty() && v.frags.is_empty() && v.init.iter().all(|&b| b) { return Ok(()); } }
                }
                for i in 0..n { self.validate(MPlace { ptr: Ptr { off: p.ptr.off + i * size, ..p.ptr }, meta: None, ty: e, variant: None, packed: None }, Path::Index(&path, i), depth, visited)?; }
                Ok(())
            }
            _ => self.validate(p, path, depth, visited),
        }
    }
}
