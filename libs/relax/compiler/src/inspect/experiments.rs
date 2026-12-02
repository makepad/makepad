//! The option tokens an `ab` experiment (relax-inspect) gives one slot's inspect O3 build.

use std::collections::HashMap;

static OPTS: relax_session::sync::Mutex<Option<HashMap<u32, Vec<String>>>> = relax_session::sync::Mutex::new(None);

/// The experiment's extra option tokens for slot `id`'s inspect O3 build.
pub fn opts_for(id: u32) -> Option<Vec<String>> {
    OPTS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&id).cloned())
}

pub fn set_opts(id: u32, v: Option<Vec<String>>) {
    let _k = crate::zone_alloc::kept();
    let mut g = OPTS.lock().unwrap_or_else(|e| e.into_inner());
    let m = g.get_or_insert_with(HashMap::new);
    match v {
        Some(v) => {
            m.insert(id, v);
        }
        None => {
            m.remove(&id);
        }
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&OPTS, relax_session::sync::Mutex::new(None));
}
