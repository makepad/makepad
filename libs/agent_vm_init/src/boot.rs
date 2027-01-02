//! What PID 1 does before it serves the host: the guest's file systems, the
//! shared workspace and loopback. Linux only; nothing here runs on the host.
//!
//! A vsock host gets [`early_boot`]: everything, the workspace included. The
//! arm64 soft VM boots a template that must not have mounted the workspace
//! yet (Plan §4.2): [`early_boot_pre_mount`] leaves it out, and the host's
//! `MountWorkspace` mounts it later through [`mount_workspace`].

use crate::{sys, BUILD_TARGET};
use makepad_agent_vm_proto::BUILD_TMP;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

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
        .and_then(|mut file| file.write_all(b"1\n"))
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

/// Mount the clone's private data disk after its seed, and make the folder for
/// temporary files on it. A template must never retain an ext filesystem's
/// journal or dirty buffers across forks.
pub fn mount_target() -> io::Result<()> {
    std::fs::create_dir_all(BUILD_TARGET)?;
    mount_target_with(
        || std::fs::read_to_string("/proc/mounts"),
        |driver| {
            match File::open("/dev/vdb") {
                Ok(disk) => forget_template(&disk)?,
                // The mount says so.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            sys::mount_fs("/dev/vdb", BUILD_TARGET, driver, None)
        },
    )?;
    // Per clone, like the disk above: a template that swapped would share its slots with all of them.
    // A guest without swap has its RAM and works.
    match enable_swap(Path::new("/")) {
        Ok(Some((disk, bytes))) => eprintln!("agent-init: {} MiB of swap on {}", bytes >> 20, disk.display()),
        Ok(None) => eprintln!("agent-init: no swap disk"),
        Err(err) => eprintln!("agent-init: no swap: {err}"),
    }
    // A disk that served another lease still has that one's temporary files.
    match std::fs::remove_dir_all(BUILD_TMP) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    std::fs::create_dir_all(BUILD_TMP)?;
    std::fs::set_permissions(BUILD_TMP, std::os::unix::fs::PermissionsExt::from_mode(0o1777))
}

/// Has the kernel read `disk` anew. A template's kernel looked for partitions on its disks, and its
/// clones wake with those pages in RAM, but with other disks. Nothing for a regular file.
fn forget_template(disk: &File) -> io::Result<()> {
    use std::os::unix::fs::FileTypeExt;
    if !disk.metadata()?.file_type().is_block_device() { return Ok(()); }
    sys::flush_block_cache(disk).map_err(|e| io::Error::new(e.kind(), format!("BLKFLSBUF: {e}")))
}

/// What the host starts a swap disk with, before the bytes of it that the guest may use. A disk that
/// does not start so is none: a template's has nothing behind it, and one in use was formatted.
pub const SWAP_LABEL: u64 = u64::from_le_bytes(*b"MKPSWAP1");

/// The bytes that the `head` of a disk of `len` bytes offers as swap.
fn swap_offered(head: &[u8; 16], len: u64) -> Option<u64> {
    let [label, bytes] = [0, 8].map(|at| u64::from_le_bytes(head[at..at + 8].try_into().unwrap()));
    (label == SWAP_LABEL && bytes != 0).then_some(bytes.min(len))
}

/// The first page of a Linux swap area (version 1) over `bytes` bytes, as `mkswap` writes it. The
/// kernel reads it by its own page size. `None` for no such page size or fewer than ten pages.
fn swap_header(bytes: u64, page: usize) -> Option<Vec<u8>> {
    const MAGIC: &[u8; 10] = b"SWAPSPACE2";
    let pages = bytes.checked_div(page as u64)?;
    if !page.is_power_of_two() || !(4096..=65536).contains(&page) || pages < 10 { return None; }
    let last = u32::try_from(pages - 1).unwrap_or(u32::MAX);
    let mut header = vec![0; page];
    // After 1 KiB for a boot loader: the version, the last page and the number of bad ones.
    for (field, at) in [1u32, last, 0].into_iter().zip((1024..).step_by(4)) { header[at..at + 4].copy_from_slice(&field.to_le_bytes()); }
    header[page - MAGIC.len()..].copy_from_slice(MAGIC);
    Some(header)
}

/// The block device under `root` that the host named `serial`.
fn disk_named(root: &Path, serial: &str) -> io::Result<Option<PathBuf>> {
    for entry in std::fs::read_dir(root.join("sys/block"))? {
        let entry = entry?;
        if std::fs::read_to_string(entry.path().join("serial")).is_ok_and(|s| s.trim_end_matches(['\n', '\0']) == serial) {
            return Ok(Some(root.join("dev").join(entry.file_name())));
        }
    }
    Ok(None)
}

/// Formats what the host offers as swap. Returns how much that is, and `None` for a disk without an offer.
fn format_swap(disk: &Path, page: usize) -> io::Result<Option<u64>> {
    let mut file = OpenOptions::new().read(true).write(true).open(disk)?;
    forget_template(&file)?;
    let len = file.seek(SeekFrom::End(0))?;
    let mut head = [0; 16];
    file.rewind()?;
    file.read_exact(&mut head)?;
    let Some(bytes) = swap_offered(&head, len) else { return Ok(None) };
    let header = swap_header(bytes, page).ok_or_else(|| io::Error::other(format!("{bytes} bytes in pages of {page} make no swap area")))?;
    file.rewind()?;
    file.write_all(&header)?;
    // The kernel reads the header from the disk.
    file.sync_all()?;
    Ok(Some(bytes))
}

fn enable_swap(root: &Path) -> io::Result<Option<(PathBuf, u64)>> {
    let Some(disk) = disk_named(root, "swap")? else { return Ok(None) };
    let Some(bytes) = format_swap(&disk, sys::page_size()?)? else { return Ok(None) };
    let path = disk.to_str().ok_or_else(|| io::Error::other("a device name that is not UTF-8"))?;
    sys::swap_on(path).map_err(|e| io::Error::new(e.kind(), format!("swapon {path}: {e}")))?;
    Ok(Some((disk, bytes)))
}

/// Names an empty OpenSSL configuration in the agents' `env` where the image has none: programs that
/// load one fail without. A command's own `OPENSSL_CONF` still counts.
pub fn default_openssl_conf(root: &Path, env: &mut Vec<(String, String)>) {
    const NAME: &str = "OPENSSL_CONF";
    if !root.join("etc/ssl/openssl.cnf").exists() && !env.iter().any(|(name, _)| name == NAME) {
        env.push((NAME.into(), "/dev/null".into()));
    }
}

/// PID 1's part of [`release`](crate::release): ends every process but itself and `worker`, writes
/// out what they left and turns the target disk read-only. An error means that the disk may lack
/// something it was given.
pub fn release_target(worker: i32) -> io::Result<()> {
    // Reports the writes that failed while it is open, and those nobody was told of before.
    let disk = std::fs::File::open(BUILD_TARGET)?;
    crate::release::release(|| crate::release::strays(Path::new("/proc"), worker), sys::end_process, || {
        sys::syncfs(&disk)?;
        sys::mount_fs_with_flags("/dev/vdb", BUILD_TARGET, "", sys::MS_REMOUNT | sys::MS_RDONLY, None)?;
        sys::syncfs(&disk)?;
        crate::boot_probe::target_released(&std::fs::read_to_string("/proc/mounts")?)
    })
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
    fn a_swap_area_is_laid_out_in_the_kernels_pages() {
        const GIB: u64 = 1 << 30;
        let word = |h: &[u8], at: usize| u32::from_le_bytes(h[at..at + 4].try_into().unwrap());
        for (page, last) in [(4096, 2 * 1024 * 1024 - 1), (16384, 512 * 1024 - 1)] {
            let header = swap_header(8 * GIB, page).unwrap();
            assert_eq!(header.len(), page);
            assert_eq!([1024, 1028, 1032].map(|at| word(&header, at)), [1, last, 0], "version, last page, bad pages");
            assert_eq!(&header[page - 10..], b"SWAPSPACE2");
            assert!(header[..1024].iter().chain(&header[1036..page - 10]).all(|&b| b == 0));
            // Only whole pages count, and mkswap makes no area of fewer than ten.
            let bytes = page as u64;
            assert_eq!(word(&swap_header(10 * bytes, page).unwrap(), 1028), 9);
            assert_eq!(word(&swap_header(12 * bytes - 1, page).unwrap(), 1028), 10);
            for small in [0, bytes, 10 * bytes - 1] { assert!(swap_header(small, page).is_none(), "{small}"); }
            assert_eq!(word(&swap_header(u64::MAX, page).unwrap(), 1028), u32::MAX);
        }
        for page in [0, 512, 5000, 1 << 17] { assert!(swap_header(8 * GIB, page).is_none(), "{page}"); }
    }

    #[test]
    fn only_the_disk_the_host_offers_is_formatted_and_only_as_far() {
        let root = std::env::temp_dir().join(format!("agent-vm-swap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("dev")).unwrap();
        for (disk, serial) in [("vda", "rootfs"), ("vdb", "data"), ("vdc", "swap")] {
            std::fs::create_dir_all(root.join("sys/block").join(disk)).unwrap();
            assert!(disk_named(&root, "swap").unwrap().is_none());
            std::fs::write(root.join("sys/block").join(disk).join("serial"), serial).unwrap();
        }
        std::fs::create_dir_all(root.join("sys/block/loop0")).unwrap();
        let disk = disk_named(&root, "swap").unwrap().unwrap();
        assert_eq!(disk, root.join("dev/vdc"));
        // Nothing behind it, as in a template.
        std::fs::write(&disk, vec![0; 1 << 20]).unwrap();
        assert_eq!(format_swap(&disk, 16384).unwrap(), None);
        assert!(std::fs::read(&disk).unwrap().iter().all(|&b| b == 0));
        // Half of the disk is backed, all of it, and more than there is.
        for (offered, usable) in [(1u64 << 19, 1 << 19), (1 << 20, 1 << 20), (1 << 30, 1 << 20)] {
            let mut image = vec![0; 1 << 20];
            image[..8].copy_from_slice(&SWAP_LABEL.to_le_bytes());
            image[8..16].copy_from_slice(&offered.to_le_bytes());
            std::fs::write(&disk, image).unwrap();
            assert_eq!(format_swap(&disk, 16384).unwrap(), Some(usable));
            assert_eq!(std::fs::read(&disk).unwrap()[..16384], swap_header(usable, 16384).unwrap());
            assert_eq!(format_swap(&disk, 16384).unwrap(), None, "formatted once");
        }
        std::fs::remove_dir_all(root).unwrap();
        assert!(sys::page_size().unwrap().is_power_of_two());
        assert!(sys::swap_on("/no/such/disk").is_err());
        // Neither a block device, and only one of them is asked.
        let null = File::open("/dev/null").unwrap();
        assert!(sys::flush_block_cache(&null).is_err() && forget_template(&null).is_ok());
    }

    #[test]
    fn an_image_without_an_openssl_configuration_names_an_empty_one() {
        let root = std::env::temp_dir().join(format!("agent-vm-openssl-{}", std::process::id()));
        std::fs::create_dir_all(root.join("etc/ssl")).unwrap();
        let env = |of: &[&str]| of.iter().map(|v| ("OPENSSL_CONF".to_string(), v.to_string())).collect::<Vec<_>>();
        let set = |mut env: Vec<_>| { default_openssl_conf(&root, &mut env); env };
        assert_eq!(set(env(&[])), env(&["/dev/null"]));
        assert_eq!(set(env(&["/lease/own.cnf"])), env(&["/lease/own.cnf"]));
        std::fs::write(root.join("etc/ssl/openssl.cnf"), "").unwrap();
        assert!(set(env(&[])).is_empty());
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
        use crate::boot_probe::target_released;
        target_released("/dev/vdb /target ext4 rw 0 0\n/dev/vdb /target ext4 ro,relatime 0 0\n").unwrap();
        for kept in ["", "/dev/vdb /target ext4 rw,relatime 0 0", "tmpfs /target tmpfs ro 0 0"] { assert!(target_released(kept).is_err()); }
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
