//! Scalar replacement within a single, replayable SSA region. At the last
//! use no temporary identity remains live. Earlier exits resume before any
//! allocation, so the VM constructs the original objects before reentry.
use super::*;
use spec::Init;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Step {
    Begin { last: usize, constructor: Option<Init>, entries: u64, depth: u64 },
    Construct(Init),
    Omit,
    Read { distance: usize, reg: usize },
}

impl Step {
    pub fn constructor(self) -> Option<Init> {
        match self {
            Self::Begin { constructor, .. } => constructor,
            Self::Construct(init) => Some(init),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Pending {
    pub last: usize,
    pub retry: u32,
    pub poll: u32,
    pub fuel: Option<(VReg, u64)>,
}

/// A fresh receiver followed by field reads or read-only methods.
/// No identity can reach a snapshot, an outgoing edge or the return value.
#[derive(Clone, Copy)]
pub(super) struct Region {
    pub last: usize,
    pub entries: u64,
    pub depth: u64,
}

fn local_constant(i: Insn) -> bool {
    i.op == Opcode::LoadSpecial && matches!(i.b as u8,
        special::UNDEFINED | special::NULL | special::TRUE | special::FALSE | special::HOLE)
}

/// Arithmetic exits precede any coercion. No script runs until the VM retries.
fn pure_value(op: Opcode) -> bool {
    use Opcode::*;
    matches!(op, LoadConst | LoadI16 | Add | AddI8 | AddK | Sub | Mul | Div | Rem | Neg
        | BitAnd | BitOr | BitXor | BitImm | BitAndK | Shl | Shr | UShr)
}

impl Tier2Ir {
    /// All initialized fields are overwritten before anyone observes
    /// the object. Only a pure calculation may separate these writes.
    pub fn initial_writes(&self, spec: &Spec, n: &Node, rest: &[Node], init: Init)
        -> Option<(usize, [Id; INLINE_SLOTS])>
    {
        use Opcode::*;
        let count = n.site.insn.c as usize;
        let base = n.site.insn.b as usize + 2;
        if count == 0 || count > INLINE_SLOTS || init.zero_default
            && n.inputs[base..base + count].iter().any(|&id| self.types[id] != Ty::Int) { return None; }
        let shape = spec.shape_label(init.slot + Init::HEADER);
        let mut fields = [0; INLINE_SLOTS];
        let mut left = count;
        for (i, next) in rest.iter().enumerate() {
            let insn = next.site.insn;
            match next.op {
                Op::Property(Property::Own { shape: key, slot, write: true }) => {
                    let slot = usize::from(slot);
                    if insn.op != SetPropIC || next.receiver() != n.result || spec.shape_label(key) != shape
                        || slot >= count || fields[slot] != 0 { return None; }
                    let src = next.inputs[insn.b as usize];
                    if src == n.result || src == 0 { return None; }
                    fields[slot] = src;
                    left -= 1;
                    if left == 0 { return Some((i + 1, fields)); }
                    continue;
                }
                Op::Bytecode if insn.op == Mov => continue,
                Op::Bytecode if pure_value(insn.op) => {}
                Op::Property(Property::Own { write: false, .. }) if next.second == 0 => {}
                _ => return None,
            }
            let (reads, _) = verify::effects(&insn)?;
            if next.effects != 0 || regs(reads).any(|r| next.inputs[r] == n.result) { return None; }
        }
        None
    }

    pub fn scalar_methods(&mut self, spec: &Spec, flow: &Flow) {
        for block in &self.blocks {
            let mut next = 0;
            for (i, n) in block.nodes.iter().enumerate() {
                if n.site.pc < next { continue; }
                if let Some(region) = self.observers(spec, flow, block, i) {
                    next = region.last + 1;
                    self.regions.insert(n.site.pc, region);
                }
            }
        }
    }

    fn observers(&self, spec: &Spec, flow: &Flow, block: &BasicBlock, start: usize) -> Option<Region> {
        use Opcode::*;
        let first = &block.nodes[start];
        let (ctor, owner, wrapper) = match first.op {
            Op::Allocate { .. } => (first, spec, 0),
            Op::Inline(index) => {
                let call = &spec.calls[index];
                let [arm] = &*call.arms else { return None };
                if call.fallback() || call.factory.is_some() { return None; }
                (self.bodies[index][0].returned_allocation(&arm.spec)?, &arm.spec, 1)
            }
            _ => return None,
        };
        let Op::Allocate { init, field: None } = ctor.op else { return None };
        let shape = owner.shape_label(init.slot + Init::HEADER);
        let mut depth = wrapper + init.entries();
        let mut entries = depth;
        let mut methods = Vec::new();
        let mut roots = vec![first.result];
        for (i, n) in block.nodes.iter().enumerate().skip(start + 1) {
            let alias = |methods: &[(Id, Id)], id| roots.contains(&id) || methods.iter().any(|&(_, r)| id == r);
            if n.effects != 0 && !matches!(n.op, Op::Inline(_)) { return None; }
            match n.op {
                // Register copies preserve the SSA name of the receiver.
                Op::Bytecode if matches!(n.site.insn.op, Mov | GetGlobalIC | GetUpval | GetUpvalRaw) => continue,
                Op::Bytecode if local_constant(n.site.insn) => continue,
                Op::Bytecode if pure_value(n.site.insn.op) => {
                    let (reads, _) = verify::effects(&n.site.insn)?;
                    if regs(reads).any(|r| alias(&methods, n.inputs[r])) { return None; }
                    continue;
                }
                Op::Property(Property::Own { shape: key, slot, write: false }) => {
                    if !alias(&methods, n.receiver()) { continue; }
                    // The initializer supplied every slot. No lookup may
                    // read the placeholder carrying the virtual receiver.
                    if n.site.insn.op != GetPropIC || !roots.contains(&n.receiver()) || n.second != 0
                        || spec.shape_label(key) != shape || u32::from(slot) >= ctor.site.insn.c { return None; }
                }
                Op::Property(Property::Inherited { array: false, .. })
                    if n.site.insn.op == GetMethodIC && roots.contains(&n.receiver()) => {
                        methods.push((n.result, n.second));
                        continue;
                    }
                Op::Inline(index) => {
                    let call = &spec.calls[index];
                    let [target] = &*call.arms else { return None };
                    let base = call.base;
                    if call.fallback() || call.factory.is_some() { return None; }
                    let (callee, this) = (n.inputs[base - 2], n.inputs[base - 1]);
                    let method = methods.contains(&(callee, this));
                    let args = &n.inputs[base..base + n.site.insn.c as usize];
                    if !method && (alias(&methods, this) || alias(&methods, callee)) { return None; }
                    if args.iter().any(|&id| !roots.contains(&id) && alias(&methods, id)) { return None; }
                    let child = &self.bodies[index][0];
                    let observes = method || args.iter().any(|id| roots.contains(id));
                    entries += 1;
                    if n.effects != 0 {
                        let made = child.returned_allocation(&target.spec)?;
                        let Op::Allocate { init, field } = made.op else { return None };
                        entries += init.entries();
                        depth = depth.max(1 + init.entries());
                        if !observes {
                            // Independent producers can share one unpaid
                            // region. Each retains its own header and values.
                            if field.is_some() || made.site.insn.c != ctor.site.insn.c
                                || target.spec.shape_label(init.slot + Init::HEADER) != shape { return None; }
                            roots.push(n.result);
                            continue;
                        }
                    }
                    if !observes || !child.ir.reads_fields(&target.spec, args, &roots, method, shape, ctor.site.insn.c) {
                        return None;
                    }
                }
                _ => return None,
            }
            let state = block.nodes.get(i + 1).map_or(&block.out, |next| &next.inputs);
            if !regs(flow.live(n.site.next)?).any(|r| alias(&methods, state[r])) {
                return Some(Region { last: n.site.pc, entries, depth });
            }
            // Construction from virtual fields commits the entire
            // prefix. This can only be the final observer.
            if n.effects != 0 { return None; }
        }
        None
    }

    /// The implicit receiver and any explicit alias may be used only as
    /// bases of ordinary data reads supplied by the constructor arguments.
    fn reads_fields(&self, spec: &Spec, args: &[Id], roots: &[Id], receiver: bool, shape: usize, fields: u32) -> bool {
        use Opcode::*;
        let [block] = &*self.blocks else { return false };
        let alias = |id| block.phis.iter().any(|p| p.id == id && args.get(p.reg).is_some_and(|id| roots.contains(id)));
        for n in &block.nodes {
            let insn = n.site.insn;
            if n.effects != 0 && !matches!(n.op, Op::Allocate { .. } | Op::Property(Property::Own { write: true, .. })) {
                return false;
            }
            match n.op {
                Op::Bytecode if insn.op == Mov || local_constant(insn) => continue,
                Op::Bytecode if pure_value(insn.op) || matches!(insn.op,
                    GetGlobalIC | GetUpval | GetUpvalRaw | Ret | RetUndef) => {}
                Op::Allocate { .. } | Op::Property(Property::Own { .. }) => {}
                _ => return false,
            }
            let Some((reads, _)) = verify::effects(&insn) else { return false };
            if receiver && matches!(insn.op, GetThisPropIC | GetThisMethodIC) || regs(reads).any(|r| alias(n.inputs[r])) {
                let Op::Property(Property::Own { shape: key, slot, write: false }) = n.op else { return false };
                if n.second != 0 || spec.shape_label(key) != shape || u32::from(slot) >= fields { return false; }
            }
        }
        true
    }
}

#[derive(Clone, Copy)]
enum Source {
    Value { definition: usize, reg: usize },
    Object(usize),
}

struct Field {
    key: Atom,
    source: Source,
}

struct Analysis<'a> {
    vm: &'a makepad_js::vm::Vm,
    code: &'a FunctionBytecode,
    flow: &'a Flow,
    hints: &'a [spec::Hint],
    entries: BTreeSet<usize>,
    constructors: &'a [(usize, ObjId, Option<Init>)],
    words: &'a mut Vec<u64>,
    objects: &'a mut Vec<ObjId>,
}

pub(super) fn analyze(vm: &makepad_js::vm::Vm, code: &FunctionBytecode, flow: &Flow, hints: &[spec::Hint],
    constructors: &[(usize, ObjId, Option<Init>)], words: &mut Vec<u64>, objects: &mut Vec<ObjId>) -> Box<[(usize, Step)]>
{
    if flow.captured != 0 || constructors.is_empty() && !flow.sites.iter().any(|s| s.insn.op == Opcode::NewObject) {
        return Box::default();
    }
    let entries = flow.sites.iter().filter_map(Site::target).collect();
    let mut analysis = Analysis { vm, code, flow, hints, entries, constructors, words, objects };
    let mut steps = Vec::new();
    let mut next = 0;
    for (index, site) in flow.sites.iter().enumerate() {
        if index < next || !matches!(site.insn.op, Opcode::NewObject | Opcode::Construct) { continue; }
        let checkpoint = (steps.len(), analysis.words.len(), analysis.objects.len());
        if let Some(end) = analysis.region(index, &mut steps) {
            next = end + 1;
        } else {
            steps.truncate(checkpoint.0);
            analysis.words.truncate(checkpoint.1);
            analysis.objects.truncate(checkpoint.2);
        }
    }
    steps.into()
}

impl Analysis<'_> {
    fn fields(&mut self, site: Site) -> Option<(Init, Vec<(Atom, u8)>)> {
        let pos = self.constructors.binary_search_by_key(&site.pc, |&(pc, ..)| pc).ok()?;
        let (_, ctor, init) = self.constructors[pos];
        if let Some(init) = init {
            let shape = Init::shape(self.words[init.slot + Init::HEADER]);
            let fields = self.vm.heap.shapes.get(shape).props.iter()
                .map(|p| Some((p.atom, u8::try_from(p.slot).ok()?))).collect::<Option<_>>()?;
            return Some((init, fields));
        }
        // A direct constructor can reorder arguments even when no
        // contiguous allocation plan exists for this call.
        let (proto, fields) = self.vm.jit_init_fields(ctor)?;
        let init = Init { slot: self.words.len(), forward: false, zero_default: false };
        self.words.extend([ctor, proto].map(|id| JsValue::from_obj(id).bits()));
        self.objects.extend([ctor, proto]);
        Some((init, fields))
    }

    fn region(&mut self, first: usize, steps: &mut Vec<(usize, Step)>) -> Option<usize> {
        use Opcode::*;
        let start = steps.len();
        let mut fields = Vec::<Vec<Field>>::new();
        let mut object = [0usize; MAX_TRACKED_REGS];
        let mut aliases = 0u64;
        let mut forwarded = false;
        let (mut entries, mut depth) = (0, 0);
        for (index, &site) in self.flow.sites.iter().enumerate().skip(first) {
            if index != first && self.entries.contains(&site.pc) { return None; }
            let Insn { op, a, b, c } = site.insn;
            let (reads, writes) = verify::effects(&site.insn)?;
            let uses = reads & aliases;
            let mut receiver = None;
            let source = |reg| if aliases & (1u64 << reg) != 0 { Source::Object(object[reg]) }
                else { Source::Value { definition: index, reg } };
            let step = match op {
                NewObject => {
                    receiver = Some(fields.len());
                    fields.push(Vec::new());
                    Step::Omit
                }
                Construct if uses & !verify::span(b + 2, c) == 0 => {
                    let (init, sources) = self.fields(site)?;
                    if uses != 0 && init.zero_default { return None; }
                    let mut props = Vec::with_capacity(sources.len());
                    for (key, arg) in sources {
                        if u32::from(arg) >= c { return None; }
                        props.push(Field { key, source: source((b + 2 + u32::from(arg)) as usize) });
                    }
                    receiver = Some(fields.len());
                    fields.push(props);
                    entries += init.entries();
                    depth = depth.max(init.entries());
                    Step::Construct(init)
                }
                Mov if uses != 0 => {
                    receiver = Some(object[b as usize]);
                    Step::Omit
                }
                CheckTdz if uses != 0 => Step::Omit,
                GetPropIC if uses != 0 => {
                    let key = self.code.ic_atoms[c as usize];
                    let field = fields[object[b as usize]].iter().find(|f| f.key == key)?;
                    match field.source {
                        Source::Object(id) => {
                            receiver = Some(id);
                            Step::Omit
                        }
                        Source::Value { definition, reg } => {
                            forwarded = true;
                            Step::Read { distance: index - definition, reg }
                        }
                    }
                }
                DefinePropIC | SetPropIC if uses & (1 << a) != 0 => {
                    let key = self.code.ic_atoms[c as usize];
                    let props = &mut fields[object[a as usize]];
                    let value = Field { key, source: source(b as usize) };
                    if let Some(old) = props.iter_mut().find(|f| f.key == key) {
                        *old = value;
                    } else {
                        // Only literal definitions bypass inherited setters.
                        if op != DefinePropIC || key == Atom::PROTO || self.vm.atoms.array_index(key).is_some()
                            || self.vm.atoms.is_private(key) { return None; }
                        props.push(value);
                    }
                    Step::Omit
                }
                _ if uses == 0 && self.pure(site.insn) => {
                    aliases &= !writes;
                    continue;
                }
                _ => return None,
            };
            steps.push((site.pc, step));
            aliases &= !writes;
            if let Some(id) = receiver {
                object[a as usize] = id;
                aliases |= writes;
            }
            if aliases & self.flow.live(site.next)? == 0 {
                // A proven ordinary constructor can also have no observer
                // at all. Still guard the target and charge every entry.
                if !forwarded && !(index == first && op == Construct) { return None; }
                let constructor = steps[start].1.constructor();
                steps[start].1 = Step::Begin { last: site.pc, constructor, entries, depth };
                return Some(index);
            }
        }
        None
    }

    fn pure(&self, insn: Insn) -> bool {
        use Opcode::*;
        match insn.op {
            Mov | LoadSpecial | CheckTdz | GetGlobalIC | GetUpval | GetUpvalRaw => true,
            op if pure_value(op) => true,
            GetPropIC | GetThisPropIC => prop_ic_site(&insn).is_some_and(|(ic, _)|
                matches!(self.hints[ic as usize].prop, Some(Property::Own { write: false, .. } | Property::Inherited { .. }))),
            _ => false,
        }
    }
}
