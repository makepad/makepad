//! Every crate the loader provides, as its build links them: what the loader's provided-statics
//! check loads (`makepad check --boundary statics relax-provided-all`, loader_build.sh). The check
//! fails for a provided crate the loader registers that this package does not depend on.

extern crate makepad_cpu_budget as _;
extern crate makepad_hal as _;
extern crate makepad_live_id as _;
extern crate makepad_script as _;
extern crate makepad_script_audio_aot as _;
extern crate makepad_script_census as _;
extern crate makepad_script_compute as _;
extern crate makepad_script_std as _;
extern crate makepad_shader as _;
extern crate makepad_tween_script as _;
extern crate relax_provided_fixture as _;
