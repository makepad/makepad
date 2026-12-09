//! What runs the guest: its state, where its kernel and root file system
//! come from, and the driver that stands in when there is no kernel yet.

use crate::supervisor::HostTransport;

/// The driver on MakepadOS's own hypervisor (SVM+NPT, VMX+EPT, EL2): a [`Isolation::HardwareVm`]
/// guest whose engine its `engine()` / `resources()` name for the status line.
pub use crate::makepados_vm::MakepadOsVmBackend;
pub use crate::softvm_backend::{HostMemoryBudget, SoftVmBackend, SoftVmLaunchConfig};
use makepad_agent_vm_init::{run_guest, GuestConfig, GuestTransport};
use std::io;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Where a VM is in its life.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VmState {
    Stopped,
    Starting,
    Running,
    Stopping,
    Error(String),
}

/// How well the guest is separated from the host. The UI shows this badge
/// beside everything the guest does, and never the stronger one for the
/// weaker driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Isolation {
    /// A real VM behind the CPU's virtualization boundary.
    HardwareVm,
    /// An AArch64 machine interpreted by the pure-Rust software VM.
    SoftVm,
    /// No VM: the guest init runs as a thread of this process and what it
    /// starts are ordinary host processes. For looking at the UI and the
    /// protocol only.
    PreviewNoIsolation,
}

impl Isolation {
    pub fn badge(self) -> &'static str {
        match self {
            Isolation::HardwareVm => "[EL2 HARDWARE VM]",
            Isolation::SoftVm => "[PURE-RUST SOFT VM]",
            Isolation::PreviewNoIsolation => "[PREVIEW: NO VM KERNEL]",
        }
    }
}

/// The guest's boot images.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmImages {
    pub kernel: PathBuf,
    pub initrd: Option<PathBuf>,
    /// A root file system image (SquashFS or ext4), attached read-only.
    pub rootfs: Option<PathBuf>,
}

pub const KERNEL_ENV: &str = "MAKEPAD_AGENT_VM_KERNEL";
pub const INITRD_ENV: &str = "MAKEPAD_AGENT_VM_INITRD";
pub const ROOTFS_ENV: &str = "MAKEPAD_AGENT_VM_ROOTFS";
/// The directory, relative to a checkout, the images are built into.
pub const IMAGE_DIR: &str = "local/agent_vm";
/// Where under it the kernel and root image builds leave their output.
const IMAGE_SUBDIRS: [&str; 3] = ["", "out", "rootfs_out"];

/// File names an image goes by, the host architecture's own among them.
#[cfg(target_arch = "aarch64")]
mod names {
    pub const KERNEL: &[&str] = &["Image", "Image-arm64", "vmlinux", "kernel"];
    pub const ROOTFS: &[&str] =
        &["rootfs.squashfs", "rootfs.sqfs", "rootfs.ext4", "rootfs.img", "rootfs-arm64.squashfs", "rootfs-arm64.ext4"];
}
#[cfg(not(target_arch = "aarch64"))]
mod names {
    pub const KERNEL: &[&str] = &["bzImage", "bzImage-x86_64", "Image", "vmlinux", "kernel"];
    pub const ROOTFS: &[&str] =
        &["rootfs.squashfs", "rootfs.sqfs", "rootfs.ext4", "rootfs.img", "rootfs-amd64.squashfs", "rootfs-amd64.ext4"];
}
const INITRD_NAMES: &[&str] = &["initramfs.cpio.gz", "initrd.img", "initrd"];

fn first_file(dir: &Path, names: &[&str]) -> Option<PathBuf> {
    IMAGE_SUBDIRS
        .iter()
        .flat_map(|sub| names.iter().map(move |name| dir.join(sub).join(name)))
        .find(|path| path.is_file())
}

/// The command line the guest kernel boots with: the console on `hvc0`, the
/// root image on the first virtio disk, read-only, and a power-off instead
/// of a reboot loop when init dies.
pub const DEFAULT_CMDLINE: &str = "console=hvc0 root=/dev/vda ro quiet panic=-1";
pub const MIN_CPUS: u32 = 1;
pub const MAX_CPUS: u32 = 4;
pub const MIN_MEMORY: u64 = 256 << 20;
pub const MAX_MEMORY: u64 = 2 << 30;

/// What a VM is built from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmConfig {
    pub images: VmImages,
    /// The one host directory the guest sees, at `/workspace`.
    pub workspace: PathBuf,
    pub workspace_read_only: bool,
    /// Asked-for vCPUs and memory; [`cpu_count`](Self::cpu_count) and
    /// [`memory_size`](Self::memory_size) are what the VM gets.
    pub cpus: u32,
    pub memory_bytes: u64,
    pub cmdline: String,
}

impl VmConfig {
    /// Two vCPUs and 1 GiB around `workspace`.
    pub fn new(images: VmImages, workspace: PathBuf) -> Self {
        Self { images, workspace, workspace_read_only: false, cpus: 2, memory_bytes: 1 << 30, cmdline: DEFAULT_CMDLINE.into() }
    }

    /// The vCPUs the VM gets: 1 to 4.
    pub fn cpu_count(&self) -> u32 {
        self.cpus.clamp(MIN_CPUS, MAX_CPUS)
    }

    /// The memory the VM gets: 256 MiB to 2 GiB, in whole mebibytes.
    pub fn memory_size(&self) -> u64 {
        self.memory_bytes.clamp(MIN_MEMORY, MAX_MEMORY) & !((1 << 20) - 1)
    }
}

/// The images in one directory (or the build output folders in it), `None`
/// without a kernel there.
pub fn images_in(dir: &Path) -> Option<VmImages> {
    Some(VmImages {
        kernel: first_file(dir, names::KERNEL)?,
        initrd: first_file(dir, INITRD_NAMES),
        rootfs: first_file(dir, names::ROOTFS),
    })
}

/// Finds the boot images: the environment variables when the kernel one is
/// set, else `local/agent_vm/` in `start` or the nearest directory above it
/// that has one. `get_env` reads a variable (the process environment in the
/// app, a table in tests).
pub fn find_images(start: &Path, get_env: &dyn Fn(&str) -> Option<PathBuf>) -> Option<VmImages> {
    if let Some(kernel) = get_env(KERNEL_ENV).filter(|path| path.is_file()) {
        let optional = |name: &str| get_env(name).filter(|path| path.is_file());
        return Some(VmImages { kernel, initrd: optional(INITRD_ENV), rootfs: optional(ROOTFS_ENV) });
    }
    start.ancestors().find_map(|dir| images_in(&dir.join(IMAGE_DIR)))
}

/// [`find_images`] from the current directory and the process environment.
pub fn find_images_here() -> Option<VmImages> {
    let start = std::env::current_dir().ok()?;
    find_images(&start, &|name| std::env::var_os(name).map(PathBuf::from))
}

/// The programs the preview driver starts. Agents are not among them: with
/// no VM around it an agent would run with the user's own rights, which is
/// what this whole stack exists to prevent.
pub fn preview_allows(bin: &str) -> bool {
    matches!(bin, "sh" | "/bin/sh")
}

/// The stand-in for a VM while no kernel image exists: the guest init runs
/// on a thread of this process, joined to the supervisor by a socket pair.
/// The protocol, the proxy path and the UI are the real ones; the isolation
/// is absent, and [`isolation`](Self::isolation) says so.
pub struct ProcessFallbackBackend {
    guest: Option<JoinHandle<io::Result<()>>>,
    closer: Option<Box<dyn Fn() + Send + Sync>>,
}

impl ProcessFallbackBackend {
    /// Starts the guest init and returns the host's end of its transport.
    #[cfg(unix)]
    pub fn start(config: GuestConfig) -> io::Result<(Self, HostTransport)> {
        let (host_end, guest_end) = std::os::unix::net::UnixStream::pair()?;
        let closer_end = host_end.try_clone()?;
        let guest = std::thread::Builder::new()
            .name("agent-vm-preview-guest".to_string())
            .spawn(move || run_guest(GuestTransport::Unix(guest_end), config))?;
        let closer: Box<dyn Fn() + Send + Sync> = Box::new(move || {
            let _ = closer_end.shutdown(std::net::Shutdown::Both);
        });
        Ok((Self { guest: Some(guest), closer: Some(closer) }, HostTransport::from_unix(host_end)?))
    }

    #[cfg(not(unix))]
    pub fn start(_config: GuestConfig) -> io::Result<(Self, HostTransport)> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "the preview driver needs a Unix host"))
    }

    pub fn isolation(&self) -> Isolation {
        Isolation::PreviewNoIsolation
    }

    pub fn state(&self) -> VmState {
        match &self.guest {
            Some(guest) if !guest.is_finished() => VmState::Running,
            _ => VmState::Stopped,
        }
    }

    /// Cuts the transport, which makes the guest init kill every agent, and
    /// waits for it to finish. Returns how long that took.
    pub fn stop_force(&mut self) -> Duration {
        let started = Instant::now();
        if let Some(closer) = self.closer.take() {
            closer();
        }
        if let Some(guest) = self.guest.take() {
            let _ = guest.join();
        }
        started.elapsed()
    }
}

impl Drop for ProcessFallbackBackend {
    fn drop(&mut self) {
        self.stop_force();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn images_come_from_the_environment_or_the_nearest_local_dir() {
        let root = std::env::temp_dir().join(format!("agent-vm-images-{}", std::process::id()));
        let images = root.join("checkout").join(IMAGE_DIR);
        let deep = root.join("checkout/apps/agent_vm");
        std::fs::create_dir_all(&images).unwrap();
        std::fs::create_dir_all(&deep).unwrap();
        let no_env = |_: &str| None;

        assert_eq!(find_images(&deep, &no_env), None, "no kernel, no images");
        std::fs::write(images.join("rootfs.squashfs"), b"fs").unwrap();
        assert_eq!(find_images(&deep, &no_env), None, "a root file system alone boots nothing");
        std::fs::write(images.join("Image"), b"kernel").unwrap();
        assert_eq!(
            find_images(&deep, &no_env),
            Some(VmImages {
                kernel: images.join("Image"),
                initrd: None,
                rootfs: Some(images.join("rootfs.squashfs")),
            }),
            "found from a directory below the checkout"
        );

        // The environment wins, and only names files that exist.
        let other = root.join("other-kernel");
        std::fs::write(&other, b"kernel").unwrap();
        let env: HashMap<&str, PathBuf> = HashMap::from([
            (KERNEL_ENV, other.clone()),
            (ROOTFS_ENV, root.join("missing.squashfs")),
        ]);
        let get = |name: &str| env.get(name).cloned();
        assert_eq!(
            find_images(&deep, &get),
            Some(VmImages { kernel: other, initrd: None, rootfs: None })
        );
        let stale: HashMap<&str, PathBuf> = HashMap::from([(KERNEL_ENV, root.join("gone"))]);
        let get = |name: &str| stale.get(name).cloned();
        assert_eq!(find_images(&deep, &get).map(|i| i.kernel), Some(images.join("Image")), "a stale variable falls back");

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_preview_is_labelled_and_runs_no_agents() {
        assert_eq!(Isolation::HardwareVm.badge(), "[EL2 HARDWARE VM]");
        assert_eq!(Isolation::SoftVm.badge(), "[PURE-RUST SOFT VM]");
        assert_eq!(Isolation::PreviewNoIsolation.badge(), "[PREVIEW: NO VM KERNEL]");
        assert!(preview_allows("sh") && preview_allows("/bin/sh"));
        for agent in ["agy", "codex", "claude", "/usr/local/bin/codex", "bash -c claude", ""] {
            assert!(!preview_allows(agent), "{agent:?} must not run without a VM");
        }
    }
}
