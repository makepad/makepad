//! makepad inspect's analysis side: the command router (server.rs), the commands that read and
//! measure a running program (`asm`, `prof`, `vsnative`, `eval`, `ab`, `writes`), the reports
//! over what the runtime records (report/: `heap`, `timeline`, `why-tier`, `versions`, recordings
//! and the `prof` stream among them) and the client (`makepad inspect`). The runtime half (the endpoint, events, ledgers and recorders the JIT
//! writes into) is `relax_compiler::inspect`; [`install`] plugs this crate into it. Nothing here
//! is an input of the compiler's code generation.

// thread-locals take no pthread key each on Android (libs/thread_local)
#[allow(unused_imports)]
#[macro_use(thread_local)]
extern crate makepad_thread_local;

#[macro_use]
#[path = "../../print_vfs.rs"]
mod _print;

// the moved modules name the runtime as they did inside it: `crate::jit`, `super::codever`
pub(crate) use relax_compiler::*;
pub(crate) use relax_compiler::inspect::{
    asm_plain, cfi, codever, events, heap, instrument, mem, patches, pstream, remarks, symbols, threads, timeline, vars,
};
pub(crate) use relax_compiler::inspect::{
    capture_all, display_name, frame_json, host_file_query, is_inspect_thread, is_program_frame, is_program_main, is_std_fn, json_str,
    name_handles, now_ms, owner_loading, pick_threads, plain_name, short, staged_path, symbolise_within, tid_label, tid_of, FrontBusy, Out, Req, SERVER_TIDS,
};
pub(crate) use server::schema;
pub(crate) use relax_compiler::inspect::Frame;
pub(crate) use relax_compiler::inspect::{host_query, sample, AGENT, APP};

/// The runtime modules some of whose items reach this crate through `relax_compiler::inspect::host`.
macro_rules! mounted {
    ($($name:ident)*) => { $(
        #[allow(unused_imports)]
        pub(crate) mod $name {
            pub use relax_compiler::$name::*;
            pub use relax_compiler::inspect::host::$name::*;
        }
    )* };
}
mounted!(jit lifeline modules reload restart_parent run syms);
pub(crate) use relax_compiler::inspect::host::harness;

mod answer;
mod asm;
mod calltree;
pub mod client;
mod eval;
mod experiments;
mod gpuprof;
pub mod hotlist;
pub mod natbin;
mod pf;
mod prof;
mod replay;
mod report;
mod server;
mod vsnative;
mod watch;

static SERVER: relax_compiler::inspect::Server = relax_compiler::inspect::Server {
    command: server::dispatch_command,
    collect_samples: prof::collect_ev,
    expand_samples: calltree::expanded_raw,
    watch_waiting: watch::waiting,
    watch_code_installed: watch::code_installed,
    watch_note_sites: watch::note_sites,
    analyse_hitch: report::timeline::analyse,
    services: report::pstream::register,
    record: report::flightrec::save,
    reset_statics,
};

/// Plugs this crate into the runtime. The loader calls it once, before a run can start its
/// endpoint; a later call changes nothing.
pub fn install() {
    relax_compiler::inspect::register_server(&SERVER);
}

/// Only commands with an isolated lease implementation are available on a
/// shared host. In particular, never route to the process-wide app selector.
pub fn lease_command(id: u32, req: &Req, out: &mut Out) -> bool {
    let handler: fn(&Req, &mut Out) = match req.cmd.as_str() {
        "engine-requests" => report::engine_req::cmd_requests,
        "engine-reply" => report::engine_req::cmd_reply,
        "code" => report::codever::cmd_code,
        "probe" => report::probes::cmd,
        "continue" => instrument::cmd,
        "eval" => eval::cmd_eval,
        _ => return false,
    };
    if let Some(schema) = makepad_remote::params::jit(&req.cmd, req.pos.first().map(String::as_str).unwrap_or("")) {
        if let Err(e) = req.validate_params(schema) { out.err(&e); return true; }
    }
    if crate::domain::with_lease(id, || handler(req, out)).is_none() {
        out.err("lease has ended");
    }
    true
}

/// What this crate holds of a run, as a fresh process has it (`run_end`).
unsafe fn reset_statics() {
    report::reset_statics();
    server::reset_statics();
    watch::reset_statics();
}

#[cfg(test)]
mod tests {
    /// The runtime's endpoint answers only what a hang is diagnosed by until [`super::install`]
    /// plugs this crate in; from then on its requests reach the command router.
    #[test]
    fn install_wires_the_command_router_into_the_runtime() {
        let ask = |line: &str| String::from_utf8(makepad_remote::cmd::answer(relax_compiler::inspect::dispatch_command, line)).unwrap();
        let before = ask("help");
        assert!(before.contains("links no relax-inspect"), "no router before install: {before}");
        super::install();
        super::install();
        let help = ask("help");
        for command in ["why-hung", "asm", "prof", "vsnative", "eval", "ab", "writes"] {
            assert!(help.contains(&format!("\"cmd\":\"{command}\"")), "help lists `{command}` through the installed router: {help}");
        }
        let unknown = ask("frobnicate");
        assert!(unknown.contains("unknown command `frobnicate`"), "the router answers unknown commands: {unknown}");
    }
}
