//! Only structural choices are hashed. Equal slots express an equality
//! constraint on the new installation, never an identity from the old one.
use super::*;
use makepad_js::value::ShapeId;
use std::hash::{DefaultHasher, Hash, Hasher};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Property {
    Own { shape: usize, slot: u16, write: bool },
    Live(u16),
    LiveStore(u16),
    Poly { index: usize, write: bool },
    Transition { key: usize, offset: usize },
    Prototypes(usize),
    Inherited { header: usize, operand: usize, array: bool, shape: usize },
    Length,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Intrinsic {
    Unary(FUn), Fround, Min, Max, Imul, Clz, Push, Pop, Sin, Cos, StringMethod,
    AddMasked { shape: usize, field: u16, mask: i32 },
}

impl Intrinsic {
    pub fn argc(self) -> u32 {
        match self {
            Self::Min | Self::Max | Self::Imul => 2,
            Self::Pop => 0,
            _ => 1,
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "abs" => Self::Unary(FUn::Abs),
            "sqrt" => Self::Unary(FUn::Sqrt),
            "sin" => Self::Sin,
            "cos" => Self::Cos,
            "floor" => Self::Unary(FUn::Floor),
            "ceil" => Self::Unary(FUn::Ceil),
            "trunc" => Self::Unary(FUn::Trunc),
            "fround" => Self::Fround,
            "min" => Self::Min,
            "max" => Self::Max,
            "imul" => Self::Imul,
            "clz32" => Self::Clz,
            "push" => Self::Push,
            "pop" => Self::Pop,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub(super) struct Hint {
    pub prop: Option<Property>,
    pub intrinsic: Option<(Intrinsic, usize)>,
    pub global: Ty,
    pub binding: Option<(usize, u16)>,
    pub live_name: Option<u32>,
    pub live_own: bool,
}

/// A checked construction has one argument for each initialized inline
/// slot. Only the kind and table offset survive in a shared code image.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Init {
    pub slot: usize,
    pub forward: bool,
    pub zero_default: bool,
}

impl Init {
    pub const HEADER: usize = 2;
    pub const METHOD_SLOT: usize = 3;
    pub const METHOD: usize = 4;
    pub const METHOD_HEADER: usize = 5;
    pub const APPLY_SLOT: usize = 6;
    pub const APPLY: usize = 7;

    pub fn shape(header: u64) -> ShapeId { ShapeId((header >> 32) as u32 & SHAPE_ID_MASK) }

    fn sample(profile: Tier2Profile<'_>, ctor: ObjId, argc: usize, words: &mut Vec<u64>,
        shapes: &mut Vec<ShapeId>, objects: &mut Vec<ObjId>) -> Option<Self>
    {
        let vm = profile.vm;
        if profile.widened || !vm.heap.is_live_obj(ctor) || vm.fn_realm_of(ctor) != vm.current_realm() {
            return None;
        }
        let plan = vm.jit_init_plan(ctor, argc)?;
        let proto = JsValue::from_jit_bits(plan.proto).as_obj()?;
        if !vm.heap.obj(proto).is_proto() { return None; }
        let init = Self { slot: words.len(), forward: plan.method != 0, zero_default: plan.zero_default };
        objects.extend([ctor, proto]);
        words.extend([JsValue::from_obj(ctor).bits(), plan.proto, plan.header]);
        if init.forward {
            // Both the inherited method and Function.prototype.apply can
            // be replaced with a data overwrite, even with no epoch change.
            let holder = |operand: u64| ObjId((operand >> 32) as u32);
            objects.extend([holder(plan.method_slot), holder(plan.apply_slot),
                JsValue::from_jit_bits(plan.method).as_obj().unwrap(), JsValue::from_jit_bits(plan.apply).as_obj().unwrap()]);
            shapes.push(Self::shape(plan.method_header));
            words.extend([plan.method_slot, plan.method, plan.method_header, plan.apply_slot, plan.apply]);
        }
        Some(init)
    }

    pub fn entries(self) -> u64 { if self.forward { 2 } else { 1 } }
}

#[derive(PartialEq, Eq, Hash)]
pub(crate) struct Spec {
    /// Local operand slot to a structural identity shared by every
    /// inlined frame. Only equalities, never heap shape IDs, are cached.
    labels: Box<[(usize, usize)]>,
    poly_labels: Box<[usize]>,
    pub(super) poly: Vec<Box<[(usize, u16)]>>,
    pub(super) protos: Vec<Box<[(usize, usize)]>>,
    pub(super) calls: Vec<inline::Call>,
    pub(super) scalars: Box<[(usize, escape::Step)]>,
    pub(super) direct_init: Box<[(usize, Option<Init>)]>,
    pub(super) registers: Box<[Ty]>,
    pub(super) upvalues: Box<[Ty]>,
    pub(super) hints: Box<[Hint]>,
    pub(super) pc: usize,
    pub(super) widened: bool,
}

impl Spec {
    pub(crate) fn sample(code: &FunctionBytecode, profile: Tier2Profile<'_>, flow: &Flow) -> Option<(Self, Tier2Data, inline::Bodies)> {
        // A virtual frame adds a cold continuation to each child guard.
        // Keep the expansion small even for short roots with many callees.
        if flow.captured != 0 { return None; }
        let loops = flow.loops();
        let building = flow.sites.iter().any(|s| s.insn.op == Opcode::Construct);
        let expansion = if loops && !profile.retrying { 32 } else if loops || building { 48 } else { 40 };
        let mut budget = 384usize.checked_sub(flow.sites.len())?.min(expansion);
        let (mut spec, mut data, targets) = Self::local(code, profile, flow, &[])?;
        if profile.widened || flow.sites.len() > 60 && (loops || !building) { budget = 0; }
        let bodies = spec.expand(profile, flow, &mut data, &targets, &mut vec![profile.func()], &mut budget);
        if !spec.calls.is_empty() || !spec.direct_init.is_empty() {
            spec.label_shapes(&data.words, &mut BTreeMap::new(), &mut BTreeMap::new());
        }
        if profile.retrying { spec.label_names(&mut BTreeMap::new()); }
        Some((spec, data, bodies))
    }

    /// The image depends only on equality between live named reads.
    /// No atom ID is retained across installations or heaps.
    fn label_names(&mut self, names: &mut BTreeMap<u32, u32>) {
        for hint in &mut self.hints {
            if let Some(key) = &mut hint.live_name {
                let next = names.len() as u32;
                *key = *names.entry(*key).or_insert(next);
            }
        }
        for arm in self.calls.iter_mut().flat_map(|call| &mut call.arms) {
            arm.spec.label_names(names);
        }
    }

    fn label_shapes(&mut self, words: &[u64], shapes: &mut BTreeMap<u32, usize>,
        groups: &mut BTreeMap<Vec<(u32, u16)>, usize>)
    {
        let mut labels = BTreeMap::new();
        let mut bind = |slot, shape| {
            let next = shapes.len();
            labels.insert(slot, *shapes.entry(shape).or_insert(next));
        };
        for hint in &self.hints {
            if let Some(Property::Own { shape, .. } | Property::Inherited { shape, .. }) = hint.prop {
                bind(shape, words[shape] as u32);
            }
            if let Some((Intrinsic::AddMasked { shape, .. }, _)) = hint.intrinsic {
                bind(shape, words[shape] as u32);
            }
        }
        for init in self.direct_init.iter().filter_map(|&(_, init)| init) {
            let slot = init.slot + Init::HEADER;
            bind(slot, Init::shape(words[slot]).0);
        }
        self.labels = labels.into_iter().collect();
        // Equivalent shape-to-slot maps may arrive in different IC order.
        self.poly_labels = self.poly.iter().map(|ways| {
            let mut fields: Vec<_> = ways.iter().map(|&(i, slot)| (words[i] as u32, slot)).collect();
            fields.sort_unstable();
            let next = groups.len();
            *groups.entry(fields).or_insert(next)
        }).collect();
        for arm in self.calls.iter_mut().flat_map(|call| &mut call.arms) {
            arm.spec.label_shapes(&words[arm.offset + inline::Arm::DATA..], shapes, groups);
        }
    }

    pub fn poly_label(&self, index: usize) -> usize {
        self.poly_labels.get(index).copied().unwrap_or(index)
    }

    pub fn shape_label(&self, slot: usize) -> usize {
        if self.labels.is_empty() { return slot; }
        let i = self.labels.binary_search_by_key(&slot, |&(slot, _)| slot).expect("bound shape");
        self.labels[i].1
    }

    pub(super) fn local(code: &FunctionBytecode, profile: Tier2Profile<'_>, flow: &Flow,
        enclosing: &[ShapeId])
        -> Option<(Self, Tier2Data, Vec<(usize, ObjId)>)>
    {
        if usize::from(code.frame_size) > MAX_TRACKED_REGS { return None; }
        let loops = flow.loops();
        // Keep simple argument readers on their direct baseline path.
        // A loop may resume with the marker, so require the interpreter's
        // exact mask and independently validate every alias and use.
        if code.uses_arguments() && (!loops || flow.arguments == 0 || flow.arguments != code.deferred_arguments()) {
            return None;
        }
        let vm = profile.vm;
        let mut words = vec![vm.jit_proto_epoch(), vm.jit_realm_key()];
        let mut fields = Vec::new();
        let mut objects = Vec::new();
        let mut hints = vec![Hint::default(); code.ic_atoms.len()];
        let mut poly = Vec::new();
        let mut protos = Vec::new();
        let mut slots = BTreeMap::new();
        let mut bind = |word| *slots.entry(word).or_insert_with(|| {
            words.push(word);
            words.len() - 1
        });
        let sample = |v: JsValue| {
            if v.is_int() && !profile.widened { return Ty::Int; }
            if v.is_number() { return Ty::Double; }
            if v.is_bool() { return Ty::Bool; }
            let Some(o) = v.as_obj().filter(|o| vm.heap.is_live_obj(*o)) else { return Ty::Any };
            if let Some(kind) = vm.typed_array_info(o).and_then(|i| DenseView::kind(i.kind)) {
                Ty::Array(kind, false)
            } else if vm.is_array(v) {
                Ty::Array(DenseView::ORDINARY, !profile.widened && vm.jit_packed(o))
            } else { Ty::Any }
        };
        // A forwarding wrapper uses its receiver once, then works on
        // the delegated object. Keeping the receiver lookup in the live
        // IC lets the method inline outlive short-lived wrapper shapes.
        let delegate = match &flow.sites[..] {
            [first, second, ..] if !profile.registers.is_empty()
                && first.insn.op == Opcode::GetThisPropIC && second.insn.op == Opcode::GetMethodIC
                && second.insn.b == first.insn.a && !flow.sites[1..].iter().any(|s| {
                    matches!(s.insn.op, Opcode::GetThisPropIC | Opcode::GetThisMethodIC | Opcode::SetThisPropIC)
                        || prop_ic_site(&s.insn).is_some_and(|(ic, _)| u32::from(ic) == first.insn.b)
                }) => Some(first.insn.b as u16),
            _ => None,
        };
        // A field feeding a loop-invariant array view need not freeze
        // the wrapper layout either. The element view guards the actual
        // backing object and every subsequent access checks its index.
        let mut live = BTreeSet::from_iter(delegate);
        if !profile.registers.is_empty() && loops {
            let mut arrays = 0u64;
            for site in flow.sites.iter().rev() {
                let i = site.insn;
                if matches!(i.op, Opcode::GetThisPropIC | Opcode::GetPropIC) && arrays & (1 << i.a) != 0 {
                    live.insert(prop_ic_site(&i)?.0);
                }
                arrays &= !verify::writes(&i);
                if i.op == Opcode::GetElem { arrays |= 1 << i.b; }
            }
        }
        let id = profile.func();
        let rows = vm.jit_mono_ics(id);
        // A fresh object built across several assignments can have a
        // different weak shape at every step. Once additions start, use
        // the live ICs for that receiver instead of retaining the chain.
        if !profile.registers.is_empty() && !loops {
            let (mut fresh, mut changing) = (0u64, 0u64);
            for site in &flow.sites {
                let i = site.insn;
                let copies = |set: u64| i.op == Opcode::Mov && set & (1 << i.b) != 0;
                let created = i.op == Opcode::Construct || copies(fresh);
                let changed = copies(changing);
                match i.op {
                    Opcode::GetPropIC | Opcode::GetMethodIC if changing & (1 << i.b) != 0 => {
                        live.insert(i.c as u16);
                    }
                    Opcode::SetPropIC if fresh & (1 << i.a) != 0 => {
                        if rows.get(i.c as usize * JIT_IC_WAYS).is_some_and(|r| r.access == JitAccess::Add) {
                            changing |= 1 << i.a;
                        }
                        if changing & (1 << i.a) != 0 {
                            hints[i.c as usize].prop = Some(Property::LiveStore(i.c as u16));
                        }
                    }
                    _ => {}
                }
                let writes = verify::writes(&i);
                fresh &= !writes;
                changing &= !writes;
                if created { fresh |= 1 << i.a; }
                if changed { changing |= 1 << i.a; }
            }
        }
        // A retired root can be holding the same short-lived receiver
        // shape across its method lookups and all the inlined getters.
        // On retry borrow the live rows of these reads independently.
        let mut receivers = BTreeSet::new();
        if profile.retrying && !flow.sites.iter().any(|s| s.insn.op == Opcode::SetThisPropIC) {
            for s in &flow.sites {
                if matches!(s.insn.op, Opcode::GetThisPropIC | Opcode::GetThisMethodIC) {
                    receivers.insert(s.insn.b as u16);
                }
            }
        }
        // An early loop backedge can trigger compilation before later
        // method sites have run. Only predict for empty method lookups.
        let mut methods = BTreeSet::new();
        if loops && !profile.registers.is_empty() && !profile.widened {
            for s in &flow.sites {
                if s.insn.op == Opcode::GetMethodIC && code.ic_atoms[s.insn.c as usize].as_index().is_none() {
                    methods.insert(s.insn.c as u16);
                }
            }
        }
        let globals = vm.jit_global_slots();
        for (index, hint) in hints.iter_mut().enumerate() {
            if hint.prop.is_some() { continue; }
            let ic = u16::try_from(index).ok()?;
            if let Some(row) = rows.get(index * JIT_IC_WAYS) {
                let slot = row.slot.wrapping_sub(globals.first);
                if row.access == JitAccess::Global && row.epoch == vm.jit_global_epoch() && slot < globals.len.into() {
                    hint.binding = Some((bind(row.epoch), slot as u16));
                }
            }
            let property = profile.property(ic);
            if property.is_none() && code.ic_atoms[index].as_index().is_none() {
                if let Some(method) = profile.string_method(ic) {
                    objects.push(method);
                    hint.intrinsic = Some((Intrinsic::StringMethod, bind(JsValue::from_obj(method).bits())));
                    hint.prop = Some(Property::Live(ic));
                    continue;
                }
            }
            // The caller already depends on some shapes. Their guards
            // can still share field copies without adding a weak dependency.
            let shared = matches!(property, Some(Tier2Property::Own { shape, .. }) if enclosing.contains(&shape));
            if receivers.contains(&ic) && !shared && code.ic_atoms[index].as_index().is_none()
                && matches!(property, Some(Tier2Property::Own { write: false, .. }
                    | Tier2Property::Poly(_) | Tier2Property::Prototypes(_) | Tier2Property::Inherited { array: false, .. }))
            {
                hint.live_own = matches!(property, Some(Tier2Property::Own { .. } | Tier2Property::Poly(_)));
                hint.prop = Some(Property::Live(ic));
                hint.live_name = Some(code.ic_atoms[index].0);
                continue;
            }
            if property.is_some() || methods.contains(&ic) {
                if let Some((name, id)) = profile.intrinsic_hint(ic, property.as_ref()) {
                    if let Some(intrinsic) = Intrinsic::from_name(name) {
                        objects.push(id);
                        hint.intrinsic = Some((intrinsic, bind(JsValue::from_obj(id).bits())));
                        if property.is_none() {
                            hint.prop = Some(Property::Live(ic));
                            continue;
                        }
                    }
                }
            }
            let stores = if property.is_none() { profile.poly_write(ic) } else { None };
            let write = stores.is_some();
            let property = property.or_else(|| stores.map(Tier2Property::Poly));
            hint.prop = match property {
                Some(Tier2Property::Prototypes(_)) if !profile.registers.is_empty()
                    && code.ic_atoms[index].as_index().is_none() => Some(Property::Live(ic)),
                Some(Tier2Property::Own { write: false, .. } | Tier2Property::Poly(_)) if !write && (live.contains(&ic)
                    || (!loops || profile.retrying) && matches!(property, Some(Tier2Property::Poly(_)))
                        && !profile.registers.is_empty()
                        && code.ic_atoms[index].as_index().is_none()) =>
                {
                    hint.live_own = true;
                    Some(Property::Live(ic))
                }
                Some(Tier2Property::Own { shape, slot, write }) => {
                    fields.push((ic, shape));
                    Some(Property::Own { shape: bind(u64::from(shape.0)), slot, write })
                }
                Some(Tier2Property::Poly(ways)) if !ways.is_empty() => {
                    let mut cases: Vec<_> = ways.into_iter().map(|(shape, slot)| {
                        fields.push((ic, shape));
                        (bind(u64::from(shape.0)), slot)
                    }).collect();
                    cases.sort_unstable();
                    poly.push(cases.into_boxed_slice());
                    Some(Property::Poly { index: poly.len() - 1, write })
                }
                Some(Tier2Property::Prototypes(ways)) if !ways.is_empty() => {
                    let cases = ways.into_iter().map(|(shape, proto, holder, slot)| {
                        fields.push((ic, shape));
                        objects.extend([holder, proto]);
                        let header = bind((u64::from(shape.0) << 32) | u64::from(proto.0));
                        (header, bind(held_slot(holder, slot.into())))
                    }).collect();
                    protos.push(cases);
                    Some(Property::Prototypes(protos.len() - 1))
                }
                Some(Tier2Property::Inherited { shape, proto, holder, slot, array }) => {
                    fields.push((ic, shape));
                    objects.extend([holder, proto]);
                    let header = bind((u64::from(shape.0) << 32) | u64::from(proto.0));
                    if let Some((id, shape, field, mask)) = profile.masked_field(holder, slot) {
                        objects.push(id);
                        fields.push((ic, shape));
                        let shape = bind(u64::from(shape.0));
                        hint.intrinsic = Some((Intrinsic::AddMasked { shape, field, mask }, bind(JsValue::from_obj(id).bits())));
                    }
                    let operand = bind(held_slot(holder, slot.into()));
                    // A header with a root shape and an unrelated shape
                    // ID can have identical bits. Label the shape alone.
                    Some(Property::Inherited { header, operand, array, shape: bind(u64::from(shape.0)) })
                }
                Some(Tier2Property::Length) => Some(Property::Length),
                _ => None,
            };
        }
        for site in &flow.sites {
            let Some((ic, access)) = prop_ic_site(&site.insn) else { continue };
            if access == PropAccess::Get || hints[ic as usize].prop.is_some() { continue; }
            let Some(ways) = rows.as_chunks::<JIT_IC_WAYS>().0.get(ic as usize) else { continue };
            let row = &ways[0];
            if row.access != JitAccess::Add || row.epoch == 0 || row.epoch != vm.jit_proto_epoch() { continue; }
            // A literal definition bypasses inherited setters. Never
            // use that proof for an assignment sharing the IC index,
            // even in a handler reachable only by the interpreter.
            if ways[1..].iter().any(|r| r.access != JitAccess::Empty)
                || makepad_js::reg_bytecode::insns(&code.ops).filter_map(|(_, i)| prop_ic_site(&i))
                    .any(|(i, other)| i == ic && other != access)
            { continue; }
            let offset = row.slot as usize;
            if !(INLINE_SLOTS_OFFSET..INLINE_SLOTS_OFFSET + INLINE_SLOTS * 8).contains(&offset)
                || offset % 8 != 0 { continue; }
            let proto = ObjId(row.key as u32);
            if proto != ObjId::NONE { objects.push(proto); }
            fields.extend([(ic, Init::shape(row.key)), (ic, ShapeId(row.next))]);
            hints[ic as usize].prop = Some(Property::Transition { key: words.len(), offset });
            words.extend([row.key, u64::from(row.next)]);
        }
        // Follow data properties of globals and captures through namespace
        // objects. Predictions only choose candidates. Lowering still checks
        // each live target, including after branches and reassignments.
        let mut values = [None; MAX_TRACKED_REGS];
        let mut targets = Vec::new();
        let mut direct_init = Vec::new();
        let mut plans = BTreeMap::new();
        let mut shapes = Vec::new();
        let mut written = 0;
        for site in &flow.sites {
            let i = site.insn;
            if !profile.registers.is_empty() && site.pc == profile.pc as usize {
                for r in regs(flow.live(site.pc)?) {
                    values[r] = profile.registers[r].as_obj();
                }
            }
            if i.op == Opcode::Construct {
                let predicted = values[i.b as usize].into_iter()
                    .chain(profile.call_targets(site.pc).map(|p| p.0))
                    .find(|&id| profile.has_direct_init(JsValue::from_obj(id)) || i.c == 0 && vm.has_nested_init(id));
                if let Some(ctor) = predicted {
                    let init = *plans.entry((ctor.0, i.c)).or_insert_with(||
                        Init::sample(profile, ctor, i.c as usize, &mut words, &mut shapes, &mut objects));
                    direct_init.push((site.pc, ctor, init));
                }
            } else if i.op == Opcode::Call {
                if let Some(obj) = values[i.b as usize] { targets.push((site.pc, obj)); }
            }
            let value = match i.op {
                Opcode::GetGlobalIC => vm.jit_fast_get_global(id, i.b as u16).and_then(|v| {
                    if let ty @ (Ty::Array(..) | Ty::Int) = sample(v) { hints[i.b as usize].global = ty; }
                    v.as_obj()
                }),
                Opcode::GetUpval | Opcode::GetUpvalRaw => profile.upvalue(i.b as usize).and_then(JsValue::as_obj),
                Opcode::GetPropIC | Opcode::GetMethodIC => values[i.b as usize]
                    .and_then(|obj| vm.jit_fast_get_prop(id, i.c as u16, JsValue::from_obj(obj)))
                    .and_then(JsValue::as_obj),
                Opcode::Mov => values[i.b as usize],
                _ => None,
            };
            let writes = verify::writes(&i);
            written |= writes;
            for r in regs(writes) { values[r] = None; }
            if value.is_some() { values[i.a as usize] = value; }
        }
        let scalars = escape::analyze(vm, code, flow, &hints, &direct_init, &mut words, &mut objects);
        // The scalar path reads forwarded values and never installs a
        // result header. Only guards still emitted need weak shapes.
        let scalar = |pc| scalars.binary_search_by_key(&pc, |&(pc, _)| pc).is_ok();
        if !scalars.is_empty() && !fields.is_empty() {
            // Different instructions can name the same cache entry.
            let mut used = vec![false; hints.len()];
            for site in &flow.sites {
                if let Some((ic, _)) = prop_ic_site(&site.insn) {
                    if !scalar(site.pc) { used[ic as usize] = true; }
                }
            }
            fields.retain(|&(ic, _)| used[ic as usize]);
            for (hint, used) in hints.iter_mut().zip(used) {
                if !used {
                    hint.prop = None;
                    hint.intrinsic = None;
                }
            }
        }
        shapes.extend(fields.into_iter().map(|(_, shape)| shape));
        let direct_init = direct_init.into_iter().map(|(pc, _, plan)| {
            if let Some(init) = plan.filter(|_| !scalar(pc)) {
                shapes.push(Init::shape(words[init.slot + Init::HEADER]));
            }
            (pc, plan)
        }).collect();
        let mut registers = vec![Ty::Any; usize::from(code.frame_size)];
        // A poll can sample any helper PC, including calls later inlined
        // into a straight-line block. Specialize at stable entry points
        // and keep invariant array hints independent of the sampling PC.
        let mut pc = profile.pc as usize;
        let entry = pc == 0 || flow.sites.iter().any(|s| s.target() == Some(pc));
        for r in regs(flow.live(pc)?) {
            let Some(&v) = profile.registers.get(r) else { continue };
            let ty = sample(v);
            if entry || matches!(ty, Ty::Array(..)) && written & (1 << r) == 0 {
                registers[r] = ty;
            }
        }
        if !entry || registers.iter().all(|&ty| ty == Ty::Any) { pc = 0; }
        let registers = registers.into_boxed_slice();
        let upvalues = (0..code.upvalue_descs.len()).map(|i| {
            if loops && !profile.widened && profile.upvalue(i).is_some_and(|v| v.is_int()) { Ty::Int }
            else { Ty::Any }
        }).collect();
        let spec = Self { poly, protos, upvalues, labels: Box::default(), poly_labels: Box::default(),
            calls: Vec::new(), scalars, direct_init, registers, hints: hints.into(), pc, widened: profile.widened };
        let deps = Tier2WeakDeps { objects: objects.into(), shapes: shapes.into(), funcs: Box::default() };
        Some((spec, Tier2Data { words: words.into(), deps }, targets))
    }

    pub(crate) fn digest(&self, root: u64) -> u64 {
        let mut hash = DefaultHasher::new();
        root.hash(&mut hash);
        self.hash(&mut hash);
        hash.finish()
    }

    pub(crate) fn bytes(&self) -> usize {
        std::mem::size_of_val(&*self.direct_init) + std::mem::size_of_val(&*self.registers) + std::mem::size_of_val(&*self.hints)
            + std::mem::size_of_val(&*self.upvalues)
            + std::mem::size_of_val(&*self.labels) + std::mem::size_of_val(&*self.poly_labels)
            + std::mem::size_of_val(&*self.scalars)
            + std::mem::size_of_val(&*self.protos) + self.protos.iter().map(|p| std::mem::size_of_val(&**p)).sum::<usize>()
            + std::mem::size_of_val(&*self.calls) + self.calls.iter().map(inline::Call::bytes).sum::<usize>()
            + std::mem::size_of_val(&*self.poly) + self.poly.iter().map(|p| std::mem::size_of_val(&**p)).sum::<usize>()
    }
}
