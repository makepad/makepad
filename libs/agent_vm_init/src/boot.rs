//! What PID 1 does before it serves the host: the guest's file systems, the
//! shared workspace and loopback. Linux only; nothing here runs on the host.
//!
//! A vsock host gets [`early_boot`]: everything, the workspace included. The
//! arm64 soft VM boots a template that must not have mounted the workspace
//! yet (Plan §4.2): [`early_boot_pre_mount`] leaves it out, and the host's
//! `MountWorkspace` mounts it later through [`mount_workspace`].

use crate::sys;
use std::fs::OpenOptions;
use std::io;
use std::path::Path;

/// The virtio-fs tag the host shares the workspace under.
pub const WORKSPACE_TAG: &str = "workspace";
/// Where the workspace is mounted in the guest.
pub const WORKSPACE_DIR: &str = "/workspace";

/// One step of the early boot and how it went.
#[derive(Debug)]
pub struct BootStep {
    pub what: String,
    pub result: io::Result<()>,
}

fn mount_step(steps: &mut Vec<BootStep>, source: &str, target: &str, fstype: &str, data: Option<&str>) {
    let result = std::fs::create_dir_all(target).and_then(|()| {
        match sys::mount_fs(source, target, fstype, data) {
            // Already mounted (an initramfs that mounted it, a second run).
            Err(err) if err.raw_os_error() == Some(16) => Ok(()),
            other => other,
        }
    });
    steps.push(BootStep { what: format!("mount {fstype} on {target}"), result });
}

/// The guest's own file systems, before any workspace.
fn system_mounts(steps: &mut Vec<BootStep>) {
    mount_step(steps, "proc", "/proc", "proc", None);
    mount_step(steps, "sysfs", "/sys", "sysfs", None);
    mount_step(steps, "devtmpfs", "/dev", "devtmpfs", None);
    mount_step(steps, "devpts", "/dev/pts", "devpts", Some("ptmxmode=0666,mode=0620"));
    mount_step(steps, "tmpfs", "/tmp", "tmpfs", Some("mode=1777"));
    mount_step(steps, "tmpfs", "/run", "tmpfs", Some("mode=0755"));
}

fn loopback_step(steps: &mut Vec<BootStep>) {
    steps.push(BootStep { what: "configure lo 127.0.0.1/8".to_string(), result: sys::configure_loopback() });
}

/// Mounts `/proc`, `/sys`, `/dev`, `/dev/pts`, `/tmp`, `/run` and the
/// workspace, and brings up `lo`. Every step is tried; the caller decides
/// what a failed one means (only the workspace is essential).
pub fn early_boot() -> Vec<BootStep> {
    let mut steps = Vec::new();
    system_mounts(&mut steps);
    mount_step(&mut steps, WORKSPACE_TAG, WORKSPACE_DIR, "virtiofs", None);
    loopback_step(&mut steps);
    steps
}

/// [`early_boot`] without the workspace: what a soft VM template boots to,
/// so its snapshot holds no mounted workspace and no cached guest inodes.
pub fn early_boot_pre_mount() -> Vec<BootStep> {
    let mut steps = Vec::new();
    system_mounts(&mut steps);
    loopback_step(&mut steps);
    steps
}

/// Re-enumerate the initially empty host bridge. Both PCI and the virtio
/// DRM driver must be built in, as PID 1 has no module loader or udev.
pub fn probe_gpu() -> io::Result<()> {
    OpenOptions::new().write(true).open("/sys/bus/pci/rescan")
        .and_then(|mut file| std::io::Write::write_all(&mut file, b"1\n"))
        .map_err(|e| io::Error::other(format!("PCI rescan: {e}")))?;
    let node = crate::boot_probe::virtio_render_node(Path::new("/"))
        .ok_or_else(|| io::Error::other("no virtio GPU render node after PCI rescan"))?;
    open_render_node(&node)
}

/// A physical GPU is assigned before boot. Its DRM driver must be built in.
pub fn probe_pci_gpu(vendor: u16, device: u16) -> io::Result<()> {
    let node = crate::boot_probe::pci_render_node(Path::new("/"), vendor, device)
        .ok_or_else(|| io::Error::other(format!("no assigned GPU render node for {vendor:04x}:{device:04x} at 0000:00:01.0")))?;
    open_render_node(&node)
}

fn open_render_node(node: &Path) -> io::Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let meta = node.symlink_metadata()?;
    if !meta.file_type().is_char_device() {
        return Err(io::Error::other("DRM render node is not a character device"));
    }
    // Linux dev_t splits the minor around the 12-bit major. Check that the
    // device opened from devtmpfs is the one DRM registered under this name.
    let name = node.file_name().ok_or_else(|| io::Error::other("missing DRM node name"))?;
    let id = std::fs::read_to_string(Path::new("/sys/class/drm").join(name).join("dev"))?;
    let dev = meta.rdev();
    let major = (dev >> 8) & 0xfff;
    let minor = (dev & 0xff) | ((dev >> 12) & 0xfff00);
    if id.trim() != format!("{major}:{minor}") {
        return Err(io::Error::other("DRM render node device number mismatch"));
    }
    let opened = OpenOptions::new().read(true).write(true).open(node)?.metadata()?;
    if !opened.file_type().is_char_device() || opened.rdev() != dev {
        return Err(io::Error::other("DRM render node changed during open"));
    }
    Ok(())
}

/// Cargo writes its lockfile alongside the workspace manifest, even
/// with a separate target directory. Keep generated source-tree files in
/// this guest's RAM and keep host source inodes strictly read-only.
pub fn mount_build_root() -> io::Result<()> {
    use makepad_agent_vm_proto::{BUILD_LOWER, BUILD_ROOT};
    crate::boot_probe::check_build_lower(&std::fs::read_to_string("/proc/mounts")?)?;
    let upper = "/run/devhub/upper";
    let work = "/run/devhub/work";
    for dir in [upper, work, BUILD_ROOT] { std::fs::create_dir_all(dir)?; }
    let opts = format!("lowerdir={BUILD_LOWER},upperdir={upper},workdir={work},index=off");
    sys::mount_fs("overlay", BUILD_ROOT, "overlay", Some(&opts))
        .map_err(|e| io::Error::other(format!("mount private {BUILD_ROOT} overlay (CONFIG_OVERLAY_FS and tmpfs xattrs required): {e}")))
}

/// Mount the clone's private data disk after its seed. A template must
/// never retain an ext filesystem's journal or dirty buffers across forks.
pub fn mount_target() -> io::Result<()> {
    std::fs::create_dir_all("/target")?;
    mount_target_with(
        || std::fs::read_to_string("/proc/mounts"),
        |driver| sys::mount_fs("/dev/vdb", "/target", driver, None),
    )
}

fn mount_target_with(
    mut mounts: impl FnMut() -> io::Result<String>,
    mut mount: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<()> {
    use crate::boot_probe::target_mounted;
    if target_mounted(&mounts()?)? {
        return Ok(());
    }
    // The ext4 driver can mount ext2 images. Kernels with only ext2 built
    // in need the explicit ext2 name.
    if let Err(ext4) = mount("ext4") {
        mount("ext2").map_err(|ext2| io::Error::other(format!("mount /dev/vdb on /target failed (ext4: {ext4}, ext2: {ext2})")))?;
    }
    if !target_mounted(&mounts()?)? {
        return Err(io::Error::other("missing /dev/vdb mount on /target"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_node_open_rejects_regular_files_and_symlinks() {
        let root = std::env::temp_dir().join(format!("agent-vm-render-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir(&root).unwrap();
        let node = root.join("renderD128");
        std::fs::write(&node, "").unwrap();
        assert!(open_render_node(&node).unwrap_err().to_string().contains("character device"));
        std::fs::remove_file(&node).unwrap();
        std::os::unix::fs::symlink("/dev/null", &node).unwrap();
        assert!(open_render_node(&node).unwrap_err().to_string().contains("character device"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn target_mount_checks_writable_disk_and_reports_both_driver_failures() {
        for driver in ["ext4", "ext2"] {
            let mut attempts = Vec::new();
            let mut tables = [String::new(), format!("/dev/vdb /target {driver} rw,relatime 0 0\n")].into_iter();
            mount_target_with(|| Ok(tables.next().unwrap()), |fs| {
                attempts.push(fs.to_string());
                if fs == driver { Ok(()) } else { Err(io::Error::other("driver unavailable")) }
            }).unwrap();
            assert_eq!(attempts, if driver == "ext4" { vec!["ext4"] } else { vec!["ext4", "ext2"] });
        }
        let err = mount_target_with(|| Ok(String::new()), |fs| Err(io::Error::other(format!("missing {fs}")))).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("/dev/vdb") && msg.contains("missing ext4") && msg.contains("missing ext2"));
        assert!(mount_target_with(|| Ok(String::new()), |_| Ok(())).is_err());
        assert!(mount_target_with(|| Ok("/dev/vda /target ext4 rw 0 0".into()), |_| panic!("unexpected mount")).is_err());
        assert!(mount_target_with(|| Ok("/dev/vdb /target ext4 ro 0 0".into()), |_| panic!("unexpected mount")).is_err());
        mount_target_with(|| Ok("/dev/vdb /target ext4 rw 0 0".into()), |_| panic!("unexpected remount")).unwrap();
    }
}

/// Mounts the virtio-fs `tag` at the absolute `target` (created if
/// missing), read-only when asked: the host's `MountWorkspace`. When the
/// kernel says busy, it counts as mounted only if `/proc/mounts` shows this
/// very mount: `tag` on `target`, virtio-fs, read-only exactly as asked.
pub fn mount_workspace(tag: &str, target: &str, read_only: bool) -> io::Result<()> {
    let invalid = |what: &str| io::Error::new(io::ErrorKind::InvalidInput, what.to_string());
    if tag.is_empty() || tag.len() > 36 {
        // virtio-fs tags are at most 36 bytes.
        return Err(invalid("bad virtio-fs tag"));
    }
    let path = std::path::Path::new(target);
    if !path.is_absolute() || path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return Err(invalid("the mount target must be an absolute path without `..`"));
    }
    std::fs::create_dir_all(path)?;
    let flags = if read_only { sys::MS_RDONLY } else { 0 };
    match sys::mount_fs_with_flags(tag, target, "virtiofs", flags, None) {
        Err(err) if err.raw_os_error() == Some(16) => {
            let mounts = std::fs::read_to_string("/proc/mounts")?;
            if crate::boot_probe::shows_workspace_mount(&mounts, tag, target, read_only) {
                Ok(())
            } else {
                Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{target}: busy, and not with this mount")))
            }
        }
        other => other,
    }
}

/// Powers the guest off; PID 1 must never return.
pub fn power_off() -> io::Error {
    sys::power_off()
}
