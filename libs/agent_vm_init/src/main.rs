//! `agent-init`: the guest's `/init`.
//!
//! As PID 1 on Linux it does the early boot and serves the host until the
//! host goes away, then powers the guest off: over the arm64 soft VM's
//! virtio-console port (`/dev/vport0p1`, waited for; the workspace then
//! waits for the host's `MountWorkspace`) when the boot devices say soft VM
//! (`boot_probe::host_link`), else over virtio-vsock. Started any
//! other way it serves a supervisor on loopback:
//!
//!   agent-init --vsock                        (Linux: what PID 1 starts)
//!   agent-init --devhub-vsock                 (Linux: seeded build guest)
//!   agent-init --vport [PATH]                 (the soft VM: /dev/vport0p1)
//!   agent-init --tcp 127.0.0.1:PORT [--proxy-port N] [--cwd DIR]
//!   agent-init --unix /path/to/socket [--proxy-port N] [--cwd DIR]

use makepad_agent_vm_init::transport::VIRTIO_PORT_PATH;
use makepad_agent_vm_init::{run_guest, GuestConfig, GuestTransport};
use std::path::Path;
use std::process::ExitCode;

fn usage() -> ExitCode {
    eprintln!("usage: agent-init (--tcp <addr:port> | --unix <socket>) [--proxy-port <n>] [--cwd <dir>]");
    eprintln!("       agent-init --vport [<port device>]");
    #[cfg(unix)]
    eprintln!("       agent-init --mcp-browser");
    ExitCode::from(2)
}

/// Serves a supervisor until the transport closes: the worker PID 1 starts
/// over vsock, or a loopback run on the host.
fn serve(args: Vec<String>) -> ExitCode {
    let mut transport = None;
    let mut config = GuestConfig::local();
    #[cfg(target_os = "linux")]
    let mut over_vsock = false;
    let mut args = args.into_iter().peekable();
    while let Some(arg) = args.next() {
        if arg == "--vport" {
            let path = args.next_if(|next| !next.starts_with("--")).unwrap_or_else(|| VIRTIO_PORT_PATH.to_string());
            transport = Some(GuestTransport::open_virtio_port(Path::new(&path)));
            config = GuestConfig::soft_vm();
            continue;
        }
        #[cfg(target_os = "linux")]
        if arg == "--vsock" || arg == "--devhub-vsock" {
            // PID 1 is at the other end of a build guest's standard input.
            #[cfg(target_os = "linux")]
            if arg == "--devhub-vsock" {
                use makepad_agent_vm_init::{release, sys};
                if let Err(err) = sys::take_stdin().and_then(|init| release::connect(init.into())) {
                    eprintln!("agent-init: the target disk cannot be given back: {err}");
                }
            }
            transport = Some(GuestTransport::connect_vsock_host());
            over_vsock = arg == "--vsock";
            config = if over_vsock { GuestConfig::pid1() } else { GuestConfig::devhub() };
            makepad_agent_vm_init::boot::default_openssl_conf(Path::new("/"), &mut config.base_env);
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
    // Stopped when dropped, after the supervisor is served. Its host streams
    // open per client, so a host without port 5004 costs nothing here.
    #[cfg(target_os = "linux")]
    let _aios_relay = over_vsock.then(start_aios_relay).flatten();
    match run_guest(transport, config) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("agent-init: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Guest AI programs' socket to the host's AI services; agents still run
/// without it.
#[cfg(target_os = "linux")]
fn start_aios_relay() -> Option<makepad_agent_vm_init::aios_relay::AiosRelay> {
    use makepad_agent_vm_init::aios_relay::{AiosRelay, VsockUpstream, AIOS_SOCKET};
    match AiosRelay::start(Path::new(AIOS_SOCKET), std::sync::Arc::new(VsockUpstream)) {
        Ok(relay) => {
            eprintln!("agent-init: AI relay on {AIOS_SOCKET}");
            Some(relay)
        }
        Err(err) => {
            eprintln!("agent-init: AI relay on {AIOS_SOCKET} failed: {err}");
            None
        }
    }
}

/// PID 1: the early boot, then one worker child that serves the host while
/// this process does nothing but collect every child that ends. The worker
/// waits for its agents itself; PID 1 collects the worker and the orphans the
/// kernel hands it, so neither ever takes a status the other waits for. A build
/// guest's worker also has PID 1 give the target disk back.
#[cfg(target_os = "linux")]
fn serve_as_pid1() -> ExitCode {
    use makepad_agent_vm_init::{boot, boot_probe, release, sys};
    let report = |steps: Vec<boot::BootStep>| {
        for step in steps {
            match step.result {
                Ok(()) => eprintln!("agent-init: {}", step.what),
                Err(err) => eprintln!("agent-init: {} FAILED: {err}", step.what),
            }
        }
    };
    report(boot::early_boot_pre_mount());
    // Never guess a legacy writable workspace when the boot policy is unreadable.
    let policy = std::fs::read_to_string("/proc/cmdline").and_then(|cmdline| {
        if boot_probe::devhub_guest(&cmdline) && !boot_probe::devtmpfs_mounted(&std::fs::read_to_string("/proc/mounts")?) {
            return Err(std::io::Error::other("missing devtmpfs on /dev"));
        }
        Ok(())
    });
    if let Err(err) = policy {
        eprintln!("agent-init: cannot establish guest boot policy: {err}");
        eprintln!("agent-init: power off failed: {}", boot::power_off());
        return ExitCode::FAILURE;
    }
    let link = boot_probe::await_host_link(Path::new("/"), sys::vsock_available, boot_probe::LINK_PATIENCE);
    let worker_args: &[&str] = match link {
        boot_probe::HostLink::DevHub => &["--devhub-vsock"],
        boot_probe::HostLink::SoftVm => {
            boot_probe::wait_for_device(Path::new(VIRTIO_PORT_PATH));
            &["--vport", VIRTIO_PORT_PATH]
        }
        boot_probe::HostLink::Vsock => {
            let result = boot::mount_workspace(boot::WORKSPACE_TAG, boot::WORKSPACE_DIR, false);
            report(vec![boot::BootStep { what: format!("mount virtiofs on {}", boot::WORKSPACE_DIR), result }]);
            &["--vsock"]
        }
    };
    let mut command = std::process::Command::new("/proc/self/exe");
    command.args(worker_args);
    let mut channel = None;
    if link == boot_probe::HostLink::DevHub {
        match std::os::unix::net::UnixStream::pair() {
            Ok((ours, theirs)) => {
                command.stdin(std::os::fd::OwnedFd::from(theirs));
                channel = Some(ours);
            }
            Err(err) => eprintln!("agent-init: no channel to the worker: {err}"),
        }
    }
    let worker = command.spawn();
    // With it goes this process's copy of the worker's end.
    drop(command);
    match worker {
        Ok(worker) => {
            let worker_pid = worker.id() as i32;
            if let Some(channel) = channel {
                // Beside the loop below, which collects what the release ends.
                let release = move || release::serve(channel, || boot::release_target(worker_pid));
                if let Err(err) = std::thread::Builder::new().name("release".into()).spawn(release) {
                    eprintln!("agent-init: no release thread: {err}");
                }
            }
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
    #[cfg(target_os = "linux")]
    if let [mode, bin, rest @ ..] = args.as_slice() {
        if mode == makepad_agent_vm_init::inputs::EXEC {
            let error = makepad_agent_vm_init::inputs::exec(bin, rest);
            eprintln!("agent-init: start {bin} with DevHub inputs: {error}");
            return ExitCode::from(126);
        }
    }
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
