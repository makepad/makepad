// thread-locals take no pthread key each on Android (libs/thread_local)
#[macro_use(thread_local)]
extern crate makepad_thread_local;

use relax_api::relax_api;
pub use makepad_network_api;
pub use makepad_script;

pub mod data;
pub mod fs;
pub mod net;
pub mod net_types;
pub mod net_values;
pub mod net_adapter;
pub mod run;
pub mod task;
pub mod vm;

pub use data::*;
pub use net::*;
pub use run::*;
pub use task::*;
pub use vm::*;

use makepad_script::*;

#[relax_api(run)]
pub fn script_mod(vm: &mut ScriptVm) {
    crate::fs::script_mod(vm);
    crate::run::script_mod(vm);
    script_mod_isolate(vm);
}

#[relax_api(run)]
pub fn script_mod_isolate(vm: &mut ScriptVm) {
    crate::task::script_mod(vm);
    crate::net::script_mod(vm);
}

#[relax_api(run)]
pub fn pump(host: &mut ScriptHostContext) {
    crate::run::handle_script_child_processes(host);
    crate::net::handle_script_socket_streams(host);
    crate::net::handle_script_http_servers(host);
    crate::task::handle_script_tasks(host);
}

pub fn pump_network_runtime(host: &mut ScriptHostContext) -> Vec<makepad_network_api::NetworkResponse> {
    let responses = crate::net::drain_network_runtime(host.std_mut::<ScriptStd>().unwrap());
    if !responses.is_empty() {
        for response in &responses {
            crate::net_adapter::dispatch_network_response(host, response);
        }
        crate::task::handle_script_tasks(host);
    }
    responses
}

