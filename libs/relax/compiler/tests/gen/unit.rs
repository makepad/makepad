//! A generated crate compiled and run by Relax inside the test process.

use relax_compiler::jit::{self, FnKey};
use relax_compiler::owner::{self, Class};
use relax_compiler::program::DefId;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// The JIT's tier-up state is one per process, and tests run on several threads: one crate at a time.
static ONE: Mutex<()> = Mutex::new(());

pub struct Unit {
    unit: Box<jit::Unit>,
    krate: u32,
    // (dropped after `unit`)
    _one: MutexGuard<'static, ()>,
}

impl Unit {
    /// Loads `src` as a crate with Relax's std. The first calls run baseline code (O0): nothing
    /// tiers up but by `optimise`.
    pub fn load(src: &str, name: &str) -> Result<Unit, String> {
        // (a failed case's panic poisons it; its unit is dropped by then)
        let one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
        jit::CHECK_FIRST.store(false, Ordering::Relaxed);
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        let mut session = relax_compiler::Session::default();
        session.options.t0_baseline = relax_compiler::options::Tier0Baseline::Always;
        session.options.tier1_calls = u64::MAX;
        // O3 builds wait for no borrow check verdict
        session.options.gandalf = false;
        let dir = std::env::temp_dir().join(format!("relax-gen-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join("lib.rs");
        std::fs::write(&path, src).map_err(|e| e.to_string())?;
        let loaded = relax_compiler::load_with_std(&Arc::new(session), &path.to_string_lossy(), name, false);
        let _ = std::fs::remove_dir_all(&dir);
        let (prog, core, krate) = loaded.map_err(|errors| errors.join("\n"))?;
        let mut tcx = relax_compiler::tcx::Tcx::new();
        tcx.collect(&prog);
        Ok(Unit { unit: jit::Unit::new(prog, tcx, core), krate, _one: one })
    }

    /// Calls the crate's `pub fn <name>(&mut T)`.
    pub fn call(&mut self, name: &str, arg: u64) -> Result<(), String> {
        let u = &mut *self.unit;
        let krate = self.krate;
        let def = (0..u.prog.defs.len()).map(|i| DefId(i as u32)).find(|&d| u.prog.def(d).krate == krate && u.prog.name(d) == name).ok_or("no such fn")?;
        let up = u as *mut jit::Unit;
        let entry = owner::call(Class::Program, || {
            let f = u.fn_id(FnKey::Inst(def, vec![]));
            u.entry(f)
        });
        unsafe { jit::call_jit(up, entry, arg) }.map(|_| ()).map_err(|p| p.message)
    }

    /// Builds the crate's own fns that have code at O3 (std's code they inline with them);
    /// returns the names of those refused.
    pub fn optimise(&mut self) -> Vec<String> {
        let up = &mut *self.unit as *mut jit::Unit;
        let u = &*self.unit;
        let own = |id: &u32| {
            let f = &u.fns[*id as usize];
            f.is_compiled() && matches!(f.key(), FnKey::Inst(def, _) if u.prog.def(*def).krate == self.krate)
        };
        let ran: Vec<u32> = (0..u.fns.len() as u32).filter(own).collect();
        // (on the owner: a build off it needs front-end state that a process has once)
        let refused = |id: &u32| !owner::call(Class::Program, || unsafe { jit::compile_tier1(up, *id) });
        let refused: Vec<u32> = ran.into_iter().filter(refused).collect();
        refused.into_iter().map(|id| self.unit.fns[id as usize].name().to_string()).collect()
    }
}
