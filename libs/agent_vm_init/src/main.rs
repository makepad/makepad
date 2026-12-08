//! `agent-init`: the guest's `/init`.
//!
//! As PID 1 on Linux it does the early boot and serves the host over
//! virtio-vsock until the host goes away, then powers the guest off. Started
//! any other way it serves a supervisor on loopback:
//!
//!   agent-init --vsock                        (Linux: what PID 1 starts)
//!   agent-init --tcp 127.0.0.1:PORT [--proxy-port N] [--cwd DIR]
//!   agent-init --unix /path/to/socket [--proxy-port N] [--cwd DIR]

use makepad_agent_vm_init::{run_guest, GuestConfig, GuestTransport};
use std::process::ExitCode;

fn usage() -> ExitCode {
    eprintln!("usage: agent-init (--tcp <addr:port> | --unix <socket>) [--proxy-port <n>] [--cwd <dir>]");
    #[cfg(unix)]
    eprintln!("       agent-init --mcp-browser");
    ExitCode::from(2)
}

/// Serves a supervisor until the transport closes: the worker PID 1 starts
/// over vsock, or a loopback run on the host.
fn serve(args: Vec<String>) -> ExitCode {
    let mut transport = None;
    let mut config = GuestConfig::local();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        #[cfg(target_os = "linux")]
        if arg == "--vsock" {
            transport = Some(GuestTransport::connect_vsock_host());
            config = GuestConfig::pid1();
            continue;
        }
        let value = args.next();
        match (arg.as_str(), value) {
            ("--tcp", Some(addr)) => match addr.parse() {
                Ok(addr) => transport = Some(GuestTransport::connect_tcp(addr)),
                Err(_) => return usage(),
            },
            #[cfg(unix)]
            ("--unix", Some(path)) => {
                transport = Some(GuestTransport::connect_unix(std::path::Path::new(&path)))
            }
            ("--proxy-port", Some(port)) => match port.parse() {
                Ok(port) => config.proxy_bind.set_port(port),
                Err(_) => return usage(),
            },
            ("--cwd", Some(dir)) => config.default_cwd = dir.into(),
            _ => return usage(),
        }
    }
    let Some(transport) = transport else {
        return usage();
    };
    let transport = match transport {
        Ok(transport) => transport,
        Err(err) => {
            eprintln!("agent-init: cannot reach the supervisor: {err}");
            return ExitCode::FAILURE;
        }
    };
    match run_guest(transport, config) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("agent-init: {err}");
            ExitCode::FAILURE
        }
    }
}

/// PID 1: the early boot, then one worker child that serves the host while
/// this process does nothing but collect every child that ends. The worker
/// waits for its agents itself; PID 1 collects the worker and the orphans the
/// kernel hands it, so neither ever takes a status the other waits for.
#[cfg(target_os = "linux")]
fn serve_as_pid1() -> ExitCode {
    use makepad_agent_vm_init::{boot, sys};
    for step in boot::early_boot() {
        match step.result {
            Ok(()) => eprintln!("agent-init: {}", step.what),
            Err(err) => eprintln!("agent-init: {} FAILED: {err}", step.what),
        }
    }
    match std::process::Command::new("/proc/self/exe").arg("--vsock").spawn() {
        Ok(worker) => {
            let worker_pid = worker.id() as i32;
            loop {
                match sys::wait_any() {
                    Ok((pid, info)) if pid == worker_pid => {
                        eprintln!("agent-init: worker ended with code {}", info.code);
                        break;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        eprintln!("agent-init: wait failed: {err}");
                        break;
                    }
                }
            }
        }
        Err(err) => eprintln!("agent-init: cannot start the worker: {err}"),
    }
    // The host is gone or was never there: nothing may keep running.
    let err = boot::power_off();
    eprintln!("agent-init: power off failed: {err}");
    ExitCode::FAILURE
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(unix)]
    if args.first().is_some_and(|arg| arg == "--mcp-browser") {
        use makepad_agent_vm_init::remote_proxy::{run_mcp_browser, unix_connector, BROWSER_SOCKET};
        use std::io::{stdin, stdout};
        return match run_mcp_browser(&unix_connector(BROWSER_SOCKET.into()), stdin().lock(), stdout().lock()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("agent-init: browser MCP: {err}");
                ExitCode::FAILURE
            }
        };
    }
    #[cfg(target_os = "linux")]
    if std::process::id() == 1 && args.is_empty() {
        return serve_as_pid1();
    }
    serve(args)
}
