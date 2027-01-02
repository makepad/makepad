use super::*;
use relax_session::sync::{Mutex, MutexGuard};
use std::sync::{Arc, RwLock, RwLockWriteGuard};

// Include suspended callers and auxiliary units too. A unit may retire while the
// fork is being prepared. Keeping its tables alive does not keep its JIT world alive.
type Tables = (Arc<Mutex<Vec<Site>>>, Arc<RwLock<CodeTables>>);
static TABLES: Mutex<Vec<Tables>> = Mutex::new(Vec::new());

pub(super) fn register(u: &Unit) {
    TABLES.lock().unwrap_or_else(|e| e.into_inner()).push((u.sites.clone(), u.code.clone()));
}
pub(super) fn unregister(u: &Unit) {
    TABLES.lock().unwrap_or_else(|e| e.into_inner()).retain(|t| !Arc::ptr_eq(&t.0, &u.sites));
}
pub(super) unsafe fn reset_statics() { relax_session::reset_static(&TABLES, Mutex::new(Vec::new())); }

type UnitGuards = (RwLockWriteGuard<'static, CodeTables>, MutexGuard<'static, Vec<Site>>);
struct Guards {
    // Fields drop in this order. Unit guards drop in reverse registration order.
    globals: (relax_types::tcx::ForkGuard, MutexGuard<'static, Vec<u32>>, MutexGuard<'static, queue::Queue>),
    units: Vec<UnitGuards>,
    registry: MutexGuard<'static, Vec<Tables>>,
}
thread_local! { static HELD: std::cell::Cell<Option<Guards>> = const { std::cell::Cell::new(None) }; }

pub(super) fn prepare() {
    let registry = TABLES.lock().unwrap_or_else(|e| e.into_inner());
    let mut units = Vec::with_capacity(registry.len());
    for (sites, code) in registry.iter() {
        // SAFETY: registry owns both allocations and stays locked until after every
        // guard in units is dropped. Moving Guards moves neither allocation.
        let sites = unsafe { &*Arc::as_ptr(sites) }.lock().unwrap_or_else(|e| e.into_inner());
        let code = unsafe { &*Arc::as_ptr(code) }.write().unwrap_or_else(|e| e.into_inner());
        units.push((code, sites));
    }
    let q = queue::queue().lock().unwrap_or_else(|e| e.into_inner());
    let active = TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    let bound_vars = relax_types::tcx::lock_for_fork();
    HELD.with(|h| h.set(Some(Guards { globals: (bound_vars, active, q), units, registry })));
    crate::vfs::fork_prepare();
}

pub(super) fn release() {
    if let Some(Guards { globals, mut units, registry }) = HELD.with(std::cell::Cell::take) {
        drop(globals);
        while let Some(pair) = units.pop() { drop(pair); }
        drop(registry);
    }
}
