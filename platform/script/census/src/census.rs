//! Which script modules an app uses, learned by running it (a collect run,
//! a film's analysis). The web optimiser then drops the registration of
//! every module that was registered and not used, and with it the code and
//! the embedded Splash only that registration reached.
//!
//! While recording, each `script_mod` (the function `script_mod!` makes)
//! is bracketed with [`ScriptVm::census_begin`] / [`ScriptVm::census_end`]
//! under its `module_path!()`: the values it sets in the module scope
//! (`mod.widgets.Button = ...`) are its tops, and every object made while
//! it ran is its own. At the end ([`census_used`]) the heap is walked from
//! everything no module made (the app's objects, widget sources, the
//! objects Rust holds): a module's top reached marks the module used, and
//! then all that module made is walked too, until nothing is added. A name
//! merely bound (`use mod.widgets.*`, a prelude's spread) is not a use; the
//! module scopes and the preludes are walls.
use relax_api::relax_api;

use makepad_script::census::{ScriptCensus, CENSUS_OTHER_VM};
use makepad_script::heap::*;
use makepad_script::makepad_live_id::*;
use makepad_script::tokenizer::ScriptToken;
use makepad_script::value::*;
use makepad_script::vm::*;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Some VM records a census: registrations in other VMs are noted.
static RECORDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The modules other VMs registered while one recorded.
static OTHER_VMS: relax_api::sync::Mutex<BTreeSet<&'static str>> = relax_api::sync::Mutex::new(BTreeSet::new());

/// (`crate::end_run`)
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn end_run() {
    RECORDING.store(false, std::sync::atomic::Ordering::Relaxed);
    OTHER_VMS.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// What the module registrations made, while recording.
#[derive(Default)]
pub struct Census {
    modules: Vec<&'static str>,
    tops: HashMap<ScriptObject, (usize, LiveId)>,
    made: HashMap<ScriptObject, usize>,
    /// What Rust held when a registration ended (a type's proto, a
    /// registry's template): holding it then is not a use.
    held_at_registration: HashSet<ScriptObject>,
    /// Modules that made a module scope of their own (`mod.sdf`): named as
    /// a whole (`..mod.sdf`, `mod.ime.X`), so always used.
    defines: HashMap<usize, LiveId>,
    /// The script bodies each registration evaluated (by body index).
    bodies: HashMap<usize, usize>,
    /// The type defaults each registration set (`set_type_default() do
    /// #(DrawX::script_shader(vm)){..}`): a Rust type's registration,
    /// often with nothing set in a module scope.
    defaults: HashMap<ScriptObject, usize>,
    /// The type defaults Rust made an instance from while recording
    /// (`script_new_with_default`, a typed field filled from its type's
    /// default): uses no heap walk at the end can see, since the instance
    /// may be gone by then.
    defaults_used: std::cell::RefCell<HashSet<ScriptObject>>,
    stack: Vec<Bracket>,
}

struct Bracket {
    module: usize,
    defaults: HashSet<ScriptObject>,
    scopes: HashSet<LiveId>,
    bodies: usize,
    values: HashMap<(ScriptObject, LiveId), ScriptValue>,
    objects: HashSet<ScriptObject>,
}

/// The modules an app registered, and those it used with what used each
/// first (`the app's script`, or the using module's path).
/// The caller's own value: filled through [`ModuleUseOut`], never made by
/// this crate (its methods are compiled where they are used).
#[derive(Debug)]
pub struct ModuleUse {
    pub registered: BTreeSet<String>,
    pub used: BTreeMap<String, String>,
}

// These collections belong to the caller; trait helpers must not turn them
// into opaque values owned by the provided census crate.
impl Clone for ModuleUse {
    #[inline(always)]
    fn clone(&self) -> Self {
        Self { registered: self.registered.clone(), used: self.used.clone() }
    }
}

impl PartialEq for ModuleUse {
    #[inline(always)]
    fn eq(&self, other: &Self) -> bool {
        self.registered == other.registered && self.used == other.used
    }
}

impl Default for ModuleUse {
    #[inline(always)]
    fn default() -> Self {
        Self { registered: BTreeSet::new(), used: BTreeMap::new() }
    }
}

fn module_values(heap: &ScriptHeap) -> HashMap<(ScriptObject, LiveId), ScriptValue> {
    let mut out = HashMap::new();
    for (_, m) in heap.object_slots()[heap.modules].map.iter() {
        let Some(module) = m.value.as_object() else { continue };
        for (key, entry) in heap.object_slots()[module].map.iter() {
            if let Some(key) = key.as_id() {
                out.insert((module, key), entry.value);
            }
        }
    }
    out
}

fn module_scopes(heap: &ScriptHeap) -> HashSet<LiveId> {
    heap.object_slots()[heap.modules].map.iter().filter_map(|(k, _)| k.as_id()).collect()
}

fn alloced(heap: &ScriptHeap) -> Vec<ScriptObject> {
    (1..heap.object_slots().len())
        .filter(|&i| heap.object_slots().get_at(i).tag.is_alloced())
        .map(|i| ScriptObject::new(i as u32, heap.object_slots().generation(i)))
        .collect()
}

fn valid(heap: &ScriptHeap, obj: ScriptObject) -> bool {
    heap.object_slots().is_valid(obj) && heap.object_slots()[obj].tag.is_alloced()
}

/// The walk: from `seeds`, through protos, map and vec entries and arrays,
/// asking `follow(from, key, to)` before each object.
fn reach(
    heap: &ScriptHeap,
    seeds: &[ScriptObject],
    visited: &mut HashSet<ScriptObject>,
    follow: &mut dyn FnMut(ScriptObject, ScriptValue, ScriptObject) -> bool,
) {
    let mut stack: Vec<ScriptObject> = seeds.iter().copied().filter(|s| valid(heap, *s) && visited.insert(*s)).collect();
    let mut arrays: HashSet<ScriptArray> = HashSet::new();
    let mut edges: Vec<(ScriptValue, ScriptValue)> = Vec::new();
    while let Some(from) = stack.pop() {
        let object = &heap.object_slots()[from];
        edges.clear();
        edges.push((NIL, object.proto));
        edges.extend(object.map.iter().map(|(k, e)| (*k, e.value)));
        edges.extend(object.vec.iter().map(|kv| (kv.key, kv.value)));
        let mut i = 0;
        while i < edges.len() {
            let (key, value) = edges[i];
            i += 1;
            if let Some(to) = value.as_object() {
                if valid(heap, to) && !visited.contains(&to) && follow(from, key, to) {
                    visited.insert(to);
                    stack.push(to);
                }
            } else if let Some(arr) = value.as_array() {
                if heap.array_slots().is_valid(arr) && arrays.insert(arr) {
                    for j in 0..heap.array_len(arr) {
                        edges.push((NIL, heap.array_index_unchecked(arr, j)));
                    }
                }
            }
        }
    }
}

/// Records the module registrations in `vm` from now on: before the first
/// script module.
#[relax_api]
pub fn census_record(vm: &mut ScriptVm) {
    RECORDING.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = CENSUS_OTHER_VM.set(note_other_vm);
    if vm.bx.heap.census.is_none() {
        vm.bx.heap.census = Some(Box::<Census>::default());
    }
}

/// Another VM (a document's own) registering while one records: the module
/// is used there, whatever the recording VM does.
fn note_other_vm(module_path: &'static str) {
    if RECORDING.load(std::sync::atomic::Ordering::Relaxed) {
        if let Ok(mut other) = OTHER_VMS.lock() {
            relax_api::process_heap(|| other.insert(module_path));
        }
    }
}

impl ScriptCensus for Census {
    fn begin(&mut self, heap: &ScriptHeap, code: &ScriptCode, module_path: &'static str) {
        let values = module_values(heap);
        let scopes = module_scopes(heap);
        let bodies = code.bodies.borrow().len();
        let objects = alloced(heap).into_iter().collect();
        let defaults = heap.type_default_objects().into_iter().collect();
        let module = match self.modules.iter().position(|m| *m == module_path) {
            Some(i) => i,
            None => {
                self.modules.push(module_path);
                self.modules.len() - 1
            }
        };
        self.stack.push(Bracket { module, defaults, scopes, bodies, values, objects });
    }

    /// What a registration set and made is its own (an inner module's keeps
    /// what it claimed first).
    fn end(&mut self, heap: &ScriptHeap, code: &ScriptCode) {
        let Some(bracket) = self.stack.pop() else { return };
        let after = module_values(heap);
        let made: Vec<ScriptObject> = alloced(heap).into_iter().filter(|o| !bracket.objects.contains(o)).collect();
        let held = heap.rooted_objects();
        let scopes = module_scopes(heap);
        let bodies = code.bodies.borrow().len();
        let defaults: Vec<ScriptObject> = heap.type_default_objects().into_iter().filter(|d| !bracket.defaults.contains(d)).collect();
        for default in defaults {
            self.defaults.entry(default).or_insert(bracket.module);
        }
        for body in bracket.bodies..bodies {
            self.bodies.entry(body).or_insert(bracket.module);
        }
        if let Some(scope) = scopes.difference(&bracket.scopes).next() {
            self.defines.entry(bracket.module).or_insert(*scope);
        }
        self.held_at_registration.extend(held);
        for ((module, key), value) in after {
            let Some(obj) = value.as_object() else { continue };
            if bracket.values.get(&(module, key)) == Some(&value) || self.tops.contains_key(&obj) {
                continue;
            }
            self.tops.insert(obj, (bracket.module, key));
        }
        for obj in made {
            self.made.entry(obj).or_insert(bracket.module);
        }
    }

    fn default_used(&self, obj: ScriptObject) {
        if let Ok(mut used) = self.defaults_used.try_borrow_mut() {
            used.insert(obj);
        }
    }

    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

/// The modules registered and used (see the module docs); `None` when the
/// census was not recording. Runs a garbage collection first.
#[inline(always)]
pub fn census_used(vm: &mut ScriptVm) -> Option<ModuleUse> {
    census_used_from(vm, &[])
}

/// One row of [`census_used_into`]'s answer: a module registered (`used`
/// false), or used, with what used it first (`by`), into a caller-owned
/// [`ModuleUse`].
#[relax_api(plain)]
#[repr(C)]
pub struct ModuleUseOut<'a> {
    ctx: *mut u8,
    row: unsafe extern "C-unwind" fn(*mut u8, *const u8, usize, *const u8, usize, bool),
    _out: std::marker::PhantomData<&'a mut u8>,
}

impl<'a> ModuleUseOut<'a> {
    #[inline(always)]
    pub fn new(out: &'a mut ModuleUse) -> Self {
        unsafe extern "C-unwind" fn row(ctx: *mut u8, path: *const u8, path_len: usize, by: *const u8, by_len: usize, used: bool) {
            let out = &mut *(ctx as *mut ModuleUse);
            let path = std::str::from_utf8_unchecked(std::slice::from_raw_parts(path, path_len)).to_string();
            if used {
                let by = std::str::from_utf8_unchecked(std::slice::from_raw_parts(by, by_len)).to_string();
                out.used.insert(path, by);
            } else {
                out.registered.insert(path);
            }
        }
        Self { ctx: out as *mut ModuleUse as *mut u8, row, _out: std::marker::PhantomData }
    }

    fn row(&mut self, path: &str, by: &str, used: bool) {
        unsafe { (self.row)(self.ctx, path.as_ptr(), path.len(), by.as_ptr(), by.len(), used) }
    }
}

/// [`census_used`] with the app's own crates as roots: every module of
/// those crates is used (the app's script registers its UI inside its own
/// `script_mod`, which Rust holds from that registration on, so no walk
/// from the app's objects would start there), and so is everything their
/// scripts name.
#[inline(always)]
pub fn census_used_from(vm: &mut ScriptVm, app_crates: &[&str]) -> Option<ModuleUse> {
    let mut out = ModuleUse::default();
    census_used_into(vm, app_crates, &mut ModuleUseOut::new(&mut out)).then_some(out)
}

/// [`census_used_from`] into `out`; false when the census was not recording.
#[relax_api]
pub fn census_used_into(vm: &mut ScriptVm, app_crates: &[&str], out: &mut ModuleUseOut) -> bool {
    if vm.bx.heap.census.is_none() {
        return false;
    }
    vm.gc();
    let Some(census) = vm.bx.heap.census.take().and_then(|c| c.into_any().downcast::<Census>().ok()) else { return false };
    let heap = &vm.bx.heap;
    let name = |m: usize| census.modules[m].to_string();
    for m in &census.modules {
        out.row(m, "", false);
    }
    let tops: HashMap<ScriptObject, (usize, LiveId)> = census.tops.iter().filter(|(o, _)| valid(heap, **o)).map(|(o, v)| (*o, *v)).collect();
    // The module scopes and the preludes hold every name: walls.
    let mut walls: HashSet<ScriptObject> = HashSet::new();
    walls.insert(heap.modules);
    for (key, m) in heap.object_slots()[heap.modules].map.iter() {
        let Some(module) = m.value.as_object() else { continue };
        // A module scope is made with its name as its proto; anything else
        // set at the top (`mod.theme = mod.themes.dark`) is an ordinary
        // value, walked from the start.
        if heap.object_slots()[module].proto != *key {
            continue;
        }
        walls.insert(module);
        if key.as_id() == Some(id!(prelude)) {
            walls.extend(heap.object_slots()[module].map.iter().filter_map(|(_, v)| v.value.as_object()));
        }
    }
    // What the modules made, and all their values reach.
    let mut owned: HashMap<usize, Vec<ScriptObject>> = HashMap::new();
    for (obj, (m, _)) in &tops {
        owned.entry(*m).or_default().push(*obj);
    }
    for (obj, m) in &census.made {
        if valid(heap, *obj) {
            owned.entry(*m).or_default().push(*obj);
        }
    }
    let seeds: Vec<ScriptObject> = owned.values().flatten().copied().collect();
    let mut module_made: HashSet<ScriptObject> = HashSet::new();
    reach(heap, &seeds, &mut module_made, &mut |_, _, to| !walls.contains(&to));
    // The walk starts at everything else, and at the tops Rust holds.
    let mut seeds: Vec<ScriptObject> = alloced(heap).into_iter().filter(|o| !module_made.contains(o) && !walls.contains(o)).collect();
    let mut label: HashMap<ScriptObject, usize> = HashMap::new();
    let mut used: HashMap<usize, String> = HashMap::new();
    // Rust holding a module's object (the app's root widget's source, a
    // template looked up by name) uses the module.
    for obj in heap.rooted_objects().iter() {
        if census.held_at_registration.contains(obj) {
            continue;
        }
        let Some(m) = tops.get(obj).map(|(m, _)| *m).or_else(|| census.made.get(obj).copied()) else { continue };
        if valid(heap, *obj) && !used.contains_key(&m) {
            used.insert(m, "held by Rust".into());
            for o in owned.get(&m).into_iter().flatten() {
                label.insert(*o, m);
                seeds.push(*o);
            }
        }
    }
    // A Rust type made from a default a module registered uses the module.
    for obj in census.defaults_used.borrow().iter() {
        let Some(&m) = census.defaults.get(obj) else { continue };
        if !used.contains_key(&m) {
            used.insert(m, "a Rust type made from its default".into());
            for o in owned.get(&m).into_iter().flatten() {
                label.insert(*o, m);
                seeds.push(*o);
            }
        }
    }
    let other_vms: BTreeSet<&'static str> = OTHER_VMS.lock().map(|o| o.clone()).unwrap_or_default();
    for (m, path) in census.modules.iter().enumerate() {
        let krate = path.split("::").next().unwrap_or("");
        let why = if app_crates.contains(&krate) {
            "the app"
        } else if other_vms.contains(path) {
            "registered by another VM"
        } else {
            continue;
        };
        if !used.contains_key(&m) {
            used.insert(m, why.to_string());
            for o in owned.get(&m).into_iter().flatten() {
                label.insert(*o, m);
                seeds.push(*o);
            }
        }
    }
    for (m, scope) in &census.defines {
        if !used.contains_key(m) {
            used.insert(*m, format!("defines mod.{scope}"));
            for o in owned.get(m).into_iter().flatten() {
                label.insert(*o, *m);
                seeds.push(*o);
            }
        }
    }
    // Names: a script body naming another module's top uses it, whether
    // or not the line ran yet (a shader resolves its helpers by name when
    // it compiles, a function when it is called).
    let mut top_names: HashMap<LiveId, Vec<usize>> = HashMap::new();
    for (m, top) in tops.values() {
        top_names.entry(*top).or_default().push(*m);
    }
    let bodies = vm.bx.code.bodies.borrow();
    let named_by = |body: usize, out: &mut Vec<(usize, LiveId)>| {
        let (dot, spread) = (LiveId::from_str("."), LiveId::from_str(".."));
        if let Some(b) = bodies.get(body) {
            let tokens = &b.tokenizer.tokens;
            for (i, t) in tokens.iter().enumerate() {
                let ScriptToken::Identifier(id) = t.token else { continue };
                let Some(modules) = top_names.get(&id) else { continue };
                // Made (`X{`), called (`X(`), reached into (`X.f`) or
                // spread (`..X`); a bare name is a value (`place: Right`),
                // too often another module's word for something else.
                let next = tokens.get(i + 1).map(|t| &t.token);
                // The start of the dotted path this name ends (`mod.draw.X`).
                let mut start = i;
                while start >= 2
                    && matches!(&tokens[start - 1].token, ScriptToken::Operator(op) if *op == dot)
                    && matches!(&tokens[start - 2].token, ScriptToken::Identifier(_))
                {
                    start -= 2;
                }
                let before = start.checked_sub(1).map(|p| &tokens[p].token);
                let is_use = matches!(before, Some(ScriptToken::Identifier(u)) if *u == id!(use));
                // A qualified name (`mod.draw.DrawVector`) outside a `use`
                // names exactly that definition: a use, whatever it is used
                // for (a spread `..mod.draw.DrawVector` copies its fields at
                // registration, so no heap edge ever leads to it).
                let qualified = start < i && !is_use;
                let named = qualified
                    || matches!(next, Some(ScriptToken::OpenCurly | ScriptToken::OpenRound))
                    || matches!(next, Some(ScriptToken::Operator(op)) if *op == dot)
                    || matches!(before, Some(ScriptToken::Operator(op)) if *op == spread);
                if named {
                    out.extend(modules.iter().map(|m| (*m, id)));
                }
            }
        }
    };
    let mut names: Vec<(usize, LiveId)> = Vec::new();
    for body in 0..bodies.len() {
        if !census.bodies.contains_key(&body) {
            named_by(body, &mut names);
        }
    }
    let by_name = |names: &mut Vec<(usize, LiveId)>, from: Option<usize>, used: &mut HashMap<usize, String>, fresh: &mut Vec<usize>| {
        for (m, id) in names.drain(..) {
            if !used.contains_key(&m) {
                used.insert(m, format!("{} names {id}", from.map_or_else(|| "the app's script".to_string(), name)));
                fresh.push(m);
            }
        }
    };
    let mut visited: HashSet<ScriptObject> = HashSet::new();
    let mut fresh: Vec<usize> = Vec::new();
    by_name(&mut names, None, &mut used, &mut fresh);
    for m in fresh.drain(..) {
        for o in owned.get(&m).into_iter().flatten() {
            label.insert(*o, m);
            seeds.push(*o);
        }
    }
    let mut module_bodies: HashMap<usize, Vec<usize>> = HashMap::new();
    for (body, m) in &census.bodies {
        module_bodies.entry(*m).or_default().push(*body);
    }
    let mut named_done: HashSet<usize> = HashSet::new();
    loop {
        let mut fresh: Vec<usize> = Vec::new();
        reach(heap, &seeds, &mut visited, &mut |from, key, to| {
            if walls.contains(&to) {
                return false;
            }
            let from_label = label.get(&from).copied();
            if let Some((m, top_name)) = tops.get(&to) {
                // A name bound is not a use.
                if key.as_id() == Some(*top_name) {
                    return false;
                }
                if !used.contains_key(m) {
                    used.insert(*m, from_label.map_or_else(|| "the app's script".to_string(), name));
                    fresh.push(*m);
                }
                label.insert(to, *m);
            } else if let Some(m) = census.made.get(&to).copied().filter(|m| !used.contains_key(m)) {
                // An object a registration made, reached from something in
                // use, uses that registration even without a top of its own:
                // one that patches another module's definition
                // (`mod.draw.LocalShadowSampling.local_shadow_map = …`, render's
                // hardware shadow sampling) made what the patched definition
                // now holds, and the build without it makes other shaders.
                used.insert(m, from_label.map_or_else(|| "the app's script".to_string(), name));
                fresh.push(m);
                label.insert(to, m);
            } else if let Some(l) = from_label {
                label.insert(to, l);
            }
            true
        });
        // The names in every used module's own script.
        let in_use: Vec<usize> = used.keys().copied().filter(|m| !named_done.contains(m)).collect();
        for m in in_use {
            named_done.insert(m);
            for body in module_bodies.get(&m).into_iter().flatten() {
                named_by(*body, &mut names);
            }
            by_name(&mut names, Some(m), &mut used, &mut fresh);
        }
        if fresh.is_empty() {
            break;
        }
        seeds = Vec::new();
        for m in fresh {
            for o in owned.get(&m).into_iter().flatten() {
                label.insert(*o, m);
                seeds.push(*o);
            }
        }
    }
    for (m, by) in used {
        out.row(census.modules[m], &by, true);
    }
    true
}
