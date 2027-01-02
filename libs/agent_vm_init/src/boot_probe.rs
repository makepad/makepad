//! What PID 1 reads to decide how it boots: which link to the host it has,
//! and whether the workspace is mounted the way the host asked. Plain file
//! reads under a root directory (`/` in the guest), so the decisions are
//! tested on any host.
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How PID 1 reaches its host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostLink {
    /// The arm64 soft VM's virtio-console agent port. The workspace waits
    /// for the host's `MountWorkspace`, after the resume handshake.
    SoftVm,
    /// virtio-vsock (a hypervisor backend); the workspace is mounted at boot.
    Vsock,
    /// MakepadOS uses vsock, but seeds each clone before mounting anything
    /// associated with the build.
    DevHub,
}

pub const DEVHUB_CMDLINE: &str = "makepad.devhub=1";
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
pub const VIRTIO_ID_GPU: u32 = 16;
pub const VIRTIO_ID_VSOCK: u32 = 19;

pub fn devhub_guest(cmdline: &str) -> bool {
    cmdline.split_whitespace().any(|word| word == DEVHUB_CMDLINE)
}

fn hex_attr(device: &Path, attr: &str) -> Option<u32> {
    let text = fs::read_to_string(device.join(attr)).ok()?;
    let hex = text.trim();
    u32::from_str_radix(hex.strip_prefix("0x").unwrap_or(hex), 16).ok()
}

fn render_node(root: &Path, parent: &Path) -> Option<PathBuf> {
    for node in fs::read_dir(parent.join("drm")).ok()?.flatten() {
        let name = node.file_name();
        let Some(minor) = name.to_str().and_then(|n| n.strip_prefix("renderD")) else { continue };
        if !minor.is_empty() && minor.bytes().all(|b| b.is_ascii_digit()) {
            let path = root.join("dev/dri").join(name);
            if path.exists() { return Some(path); }
        }
    }
    None
}

/// The assigned endpoint is present at boot at a fixed guest address. Only
/// its own DRM children can satisfy this request, even with other GPUs present.
pub fn pci_render_node(root: &Path, vendor: u16, device: u16) -> Option<PathBuf> {
    // The Venus endpoint occupies the same guest slot and also has display class.
    if matches!(vendor, 0 | 0xffff) || (vendor, device) == (0x1af4, 0x1050) { return None; }
    let pci = root.join("sys/bus/pci/devices/0000:00:01.0");
    if hex_attr(&pci, "vendor")? != u32::from(vendor)
        || hex_attr(&pci, "device")? != u32::from(device)
        || hex_attr(&pci, "class")? >> 16 != 0x03 {
        return None;
    }
    render_node(root, &pci)
}

/// Resolve the DRM node through the virtio device or its PCI parent. A
/// console framebuffer, card node or unrelated render device is insufficient.
pub fn virtio_render_node(root: &Path) -> Option<PathBuf> {
    let devices = fs::read_dir(root.join("sys/bus/virtio/devices")).ok()?;
    for entry in devices.flatten() {
        let Ok(device) = entry.path().canonicalize() else { continue };
        if hex_attr(&device, "device") != Some(VIRTIO_ID_GPU) { continue; }
        for parent in std::iter::once(device.as_path()).chain(device.parent()) {
            if let Some(node) = render_node(root, parent) { return Some(node); }
        }
    }
    None
}

/// The virtio device ids under `root`, as the kernel probed them at boot.
fn virtio_ids(root: &Path) -> Vec<u32> {
    let Ok(devices) = fs::read_dir(root.join("sys/bus/virtio/devices")) else { return Vec::new() };
    devices
        .filter_map(|entry| hex_attr(&entry.ok()?.path(), "device"))
        .collect()
}

/// Which link the boot devices under `root` show for sure, in this order:
/// the command line's [`DEVHUB_CMDLINE`] selects the isolated build guest;
/// [`SOFT_VM_CMDLINE`] says soft VM; so does the agent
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
    if devhub_guest(&cmdline) {
        return Some(HostLink::DevHub);
    }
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
        let waiting = match host_link(root, vsock) {
            Some(HostLink::DevHub) if !vsock => "a guest CID on /dev/vsock",
            Some(link) => return link,
            None if waited >= patience && !vsock && virtio_ids(root).contains(&VIRTIO_ID_CONSOLE) => return HostLink::SoftVm,
            None => "the host link",
        };
        if waited >= next_note {
            eprintln!("agent-init: still waiting for {waiting}");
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
    let mode = if read_only { "ro" } else { "rw" };
    top_mount(mounts, &target).is_some_and(|(source, fstype, options)| {
        source == tag.as_str() && fstype == "virtiofs" && options.split(',').next() == Some(mode)
    })
}

fn top_mount<'a>(mounts: &'a str, target: &str) -> Option<(&'a str, &'a str, &'a str)> {
    mounts
        .lines()
        .rev()
        .filter_map(|line| {
            let mut fields = line.split(' ');
            Some((fields.next()?, fields.next()?, fields.next()?, fields.next()?))
        })
        .find_map(|(source, at, fstype, options)| (at == target).then_some((source, fstype, options)))
}

/// A clone supplies its own tmpfs. The host can only provide the immutable
/// lower, and cannot choose either writable directory.
pub fn check_build_lower(mounts: &str) -> std::io::Result<()> {
    use makepad_agent_vm_proto::{BUILD_LOWER, BUILD_ROOT};
    if !matches!(top_mount(mounts, "/run"), Some((_, "tmpfs", opts)) if opts.split(',').next() == Some("rw")) {
        return Err(std::io::Error::other("the build overlay requires a writable tmpfs on /run"));
    }
    if !shows_workspace_mount(mounts, "workspace", BUILD_LOWER, true) {
        return Err(std::io::Error::other("the build overlay needs the read-only workspace"));
    }
    if top_mount(mounts, BUILD_ROOT).is_some() {
        return Err(std::io::Error::other("a mount already covers the build root"));
    }
    Ok(())
}

/// A pre-existing mount is valid only if it is the requested writable disk.
pub fn target_mounted(mounts: &str) -> std::io::Result<bool> {
    match top_mount(mounts, "/target") {
        Some(("/dev/vdb", "ext4" | "ext2", options)) if options.split(',').next() == Some("rw") => Ok(true),
        None => Ok(false),
        _ => Err(std::io::Error::other("/target must be the writable /dev/vdb ext2 or ext4 disk")),
    }
}

/// Whether the target disk is still mounted there, and read-only.
pub fn target_released(mounts: &str) -> std::io::Result<()> {
    match top_mount(mounts, "/target") {
        Some(("/dev/vdb", "ext4" | "ext2", options)) if options.split(',').next() == Some("ro") => Ok(()),
        _ => Err(std::io::Error::other("/target is not the read-only /dev/vdb disk")),
    }
}

pub fn devtmpfs_mounted(mounts: &str) -> bool {
    matches!(top_mount(mounts, "/dev"), Some((_, "devtmpfs", _)))
}
