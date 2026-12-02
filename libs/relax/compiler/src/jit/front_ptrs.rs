use super::{FrontRead, Program, Tcx};
use std::sync::atomic::{AtomicPtr, Ordering};
/// A front state's pointers to its unit's program and type context. The fields are private:
/// the only way to the program off the owner is `get` with a front read, whose lifetime the
/// references take, so none outlives the read the settle rebuild's front write waits for.
#[derive(Default)]
pub(crate) struct FrontPtrs {
    prog: AtomicPtr<Program>,
    tcx: AtomicPtr<Tcx>,
}
impl FrontPtrs {
    pub(crate) fn set(&self, prog: &Program, tcx: &Tcx) {
        self.prog.store(prog as *const Program as *mut Program, Ordering::SeqCst);
        self.tcx.store(tcx as *const Tcx as *mut Tcx, Ordering::SeqCst);
    }
    pub(crate) fn get<'g>(&self, _read: &'g FrontRead) -> (&'g Program, &'g Tcx) {
        unsafe { (&*self.prog.load(Ordering::Acquire), &*self.tcx.load(Ordering::Acquire)) }
    }
}
