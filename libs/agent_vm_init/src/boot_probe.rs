//! What PID 1 reads to decide how it boots: which link to the host it has,
//! and whether the workspace is mounted the way the host asked. Plain file
//! reads under a root directory (`/` in the guest), so the decisions are
//! tested on any host.
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

/// How PID 1 reaches its host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostLink {
    /// The arm64 soft VM's virtio-console agent port. The workspace waits
    /// for the host's `MountWorkspace`, after the resume handshake.
    SoftVm,
    /// virtio-vsock (a hypervisor backend); the workspace is mounted at boot.
    Vsock,
}

/// A kernel command line word that names the arm64 soft VM outright.
pub const SOFT_VM_CMDLINE: &str = "makepad.softvm=1";
/// The agent port device, as devtmpfs names it once the host opened it.
pub const PORT_DEVICE: &str = "dev/vport0p1";
/// The same port in sysfs; its `name` file holds the port's name.
pub const PORT_SYSFS: &str = "sys/class/virtio-ports/vport0p1";
/// The name the soft VM gives its agent port (`arm64_softvm`'s
/// `dev::virtio_console::AGENT_PORT_NAME`).
pub const AGENT_PORT_NAME: &str = "makepad.agent.v1";
/// How long [`await_host_link`] waits for a sure sign before a virtio
/// console alone counts as the soft VM.
pub const LINK_PATIENCE: Duration = Duration::from_millis(500);
/// virtio device ids (`/sys/bus/virtio/devices/*/device`).
pub const VIRTIO_ID_CONSOLE: u32 = 3;
pub const VIRTIO_ID_VSOCK: u32 = 19;

/// The virtio device ids under `root`, as the kernel probed them at boot.
fn virtio_ids(root: &Path) -> Vec<u32> {
    let Ok(devices) = fs::read_dir(root.join("sys/bus/virtio/devices")) else { return Vec::new() };
    devices
        .filter_map(|entry| {
            let text = fs::read_to_string(entry.ok()?.path().join("device")).ok()?;
            let hex = text.trim();
            u32::from_str_radix(hex.strip_prefix("0x").unwrap_or(hex), 16).ok()
        })
        .collect()
}

/// Which link the boot devices under `root` show for sure, in this order:
/// the command line's [`SOFT_VM_CMDLINE`] says soft VM; so does the agent
/// port, by its sysfs name ([`AGENT_PORT_NAME`]; a port of another name is
/// not it) or, with no name to read, by its device; a virtio-vsock device,
/// or `vsock` (the kernel has a guest-to-host vsock transport,
/// `sys::vsock_available`), says vsock. `None` when nothing says either: a
/// generic virtio console is not a sure sign (a hypervisor guest may have
/// one while its vsock transport still loads), and it is never vsock by
/// default, so a soft VM is never taken for a vsock guest that mounts its
/// workspace before the resume. The same files and `vsock` always give the
/// same answer.
pub fn host_link(root: &Path, vsock: bool) -> Option<HostLink> {
    let cmdline = fs::read_to_string(root.join("proc/cmdline")).unwrap_or_default();
    if cmdline.split_whitespace().any(|word| word == SOFT_VM_CMDLINE) {
        return Some(HostLink::SoftVm);
    }
    match fs::read_to_string(root.join(PORT_SYSFS).join("name")) {
        Ok(name) if name.trim() == AGENT_PORT_NAME => return Some(HostLink::SoftVm),
        Ok(_) => {}
        Err(_) if root.join(PORT_DEVICE).exists() => return Some(HostLink::SoftVm),
        Err(_) => {}
    }
    let ids = virtio_ids(root);
    (vsock || ids.contains(&VIRTIO_ID_VSOCK)).then_some(HostLink::Vsock)
}

/// [`host_link`], asked again every 10 ms (`vsock` too) until it answers.
/// Once `patience` ([`LINK_PATIENCE`] at boot) has passed, a virtio console
/// with vsock still unsupported is the soft VM too: it mounts nothing
/// before its host's resume and waits for its port. With no console either
/// it keeps asking, saying so every few seconds: no link is ever guessed.
pub fn await_host_link(root: &Path, vsock: impl Fn() -> bool, patience: Duration) -> HostLink {
    let start = Instant::now();
    let mut next_note = Duration::from_secs(5);
    loop {
        let waited = start.elapsed();
        let vsock = vsock();
        if let Some(link) = host_link(root, vsock) {
            return link;
        }
        if waited >= patience && !vsock && virtio_ids(root).contains(&VIRTIO_ID_CONSOLE) {
            return HostLink::SoftVm;
        }
        if waited >= next_note {
            eprintln!("agent-init: still no sign of the host link");
            next_note += Duration::from_secs(5);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Waits until `path` exists (the agent port appears once the host opens
/// it), saying so every few seconds. It has no deadline: a soft VM without
/// its port has no host to serve, and must not fall back to anything else.
pub fn wait_for_device(path: &Path) {
    let start = Instant::now();
    let mut next_note = Duration::from_secs(5);
    while !path.exists() {
        std::thread::sleep(Duration::from_millis(10));
        if start.elapsed() >= next_note {
            eprintln!("agent-init: still waiting for {}", path.display());
            next_note += Duration::from_secs(5);
        }
    }
}

/// `path` as the kernel writes it in `/proc/mounts` (space, tab, newline
/// and backslash octal-escaped).
fn mount_escape(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        match c {
            ' ' => out.push_str("\\040"),
            '\t' => out.push_str("\\011"),
            '\n' => out.push_str("\\012"),
            '\\' => out.push_str("\\134"),
            c => out.push(c),
        }
    }
    out
}

/// Whether the mount table `mounts` (`/proc/mounts`) shows the virtio-fs
/// `tag` as the topmost mount at `target`, read-only exactly when
/// `read_only`. Both are compared as the kernel escapes them.
pub fn shows_workspace_mount(mounts: &str, tag: &str, target: &str, read_only: bool) -> bool {
    let (tag, target) = (mount_escape(tag), mount_escape(target));
    let topmost = mounts
        .lines()
        .filter_map(|line| {
            let mut fields = line.split(' ');
            Some((fields.next()?, fields.next()?, fields.next()?, fields.next()?))
        })
        .filter(|(_, at, _, _)| *at == target)
        .last();
    let mode = if read_only { "ro" } else { "rw" };
    topmost.is_some_and(|(source, _, fstype, options)| {
        source == tag.as_str() && fstype == "virtiofs" && options.split(',').next() == Some(mode)
    })
}
