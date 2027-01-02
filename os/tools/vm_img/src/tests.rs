use super::*;
use fs_common::{path::resolve_path, FileKind, ReadOnlyFs};
use std::io::{Seek, SeekFrom};

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("vm-img-{}-{name}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

fn bzimage() -> Vec<u8> {
    // Default four setup sectors, 2.12 header, 64-bit entry. A 16 MiB + 1
    // preference rounds to 18 MiB, with 4 MiB reserved for decompression.
    let mut image = vec![0; 5 * 512 + 4096];
    image[0x1fe..0x208].copy_from_slice(b"\x55\xaa\xeb\x66HdrS\x0c\x02");
    image[0x211] = 1;
    image[0x22c..0x230].copy_from_slice(&0x160_0fffu32.to_le_bytes());
    image[0x236] = 1;
    image[0x238..0x23c].copy_from_slice(&2048u32.to_le_bytes());
    image[0x258..0x260].copy_from_slice(&0x100_0001u64.to_le_bytes());
    image[0x260..0x264].copy_from_slice(&0x40_0000u32.to_le_bytes());
    image[5 * 512 + 0x200] = 0xcc;
    image
}

#[test]
fn x86_bzimage_round_trips_as_vmlinux_and_limits_initrd() {
    let tmp = Scratch::new("bzimage");
    let mut inputs = fixture::inputs(&tmp.0, Arch::X86_64, true);
    let kernel = bzimage();
    inputs.kernel = tmp.0.join("bzImage");
    fs::write(&inputs.kernel, &kernel).unwrap();
    fs::write(inputs.initrd.as_ref().unwrap(), [1; 4096]).unwrap();
    let dir = tmp.0.join("bundle");
    let files = build(&inputs, &dir).unwrap();
    assert_eq!(files, [ROOT, TARGET, INITRD, "vmlinux"]);
    assert_eq!(verify(&dir).unwrap(), files);
    assert_eq!(fs::read(dir.join("vmlinux")).unwrap(), kernel);

    // The limit is inclusive. One extra byte forces the page-aligned initrd
    // into the decompression window, even with matching artifact hashes.
    fs::write(dir.join(INITRD), [1; 4097]).unwrap();
    fs::write(dir.join(SUMS), manifest(&hashes(&dir, &files).unwrap())).unwrap();
    assert!(verify(&dir).unwrap_err().to_string().contains("kernel and initrd"));
}

#[test]
fn raw_kernels_are_packed_and_plain_bundles_still_verify() {
    let tmp = Scratch::new("packed");
    for arch in [Arch::X86_64, Arch::Aarch64] {
        let base = tmp.0.join(arch.kernel());
        fs::create_dir(&base).unwrap();
        let mut inputs = fixture::inputs(&base, arch, false);
        let mut raw = fs::read(&inputs.kernel).unwrap();
        raw.resize(600 << 10, 0x90);
        fs::write(&inputs.kernel, &raw).unwrap();
        let dir = base.join("bundle");
        build(&inputs, &dir).unwrap();
        let path = dir.join(arch.kernel());
        let packed = fs::read(&path).unwrap();
        assert!(lz4_boot::is_mkplz4(&packed) && packed.len() < 4096);
        assert_eq!(lz4_boot::unpack(packed.clone(), raw.len() as u64).unwrap(), raw);
        // The manifest and the staging clients name the stored bytes.
        let verified = verified_artifacts(&dir).unwrap();
        assert!(verified.contains(&(arch.kernel().into(), Sha256::digest(&packed))));
        // A packed input gives the same bundle.
        inputs.kernel = path.clone();
        build(&inputs, &base.join("again")).unwrap();
        assert_eq!(fs::read(base.join("again").join(arch.kernel())).unwrap(), packed);

        // Even with a matching manifest, damage and a foreign payload are refused.
        let files = artifacts(arch, false);
        let reseal = |bytes: &[u8]| {
            fs::write(&path, bytes).unwrap();
            fs::write(dir.join(SUMS), manifest(&hashes(&dir, &files).unwrap())).unwrap();
            verify(&dir)
        };
        let mut bad = packed.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(reseal(&bad).unwrap_err().to_string().contains("damaged packed kernel"));
        assert!(reseal(&packed[..packed.len() - 1]).unwrap_err().to_string().contains("damaged packed kernel"));
        assert!(!reseal(&lz4_boot::pack(&[0x90; 4096]).unwrap()).unwrap_err().to_string().contains("damaged"));
        assert_eq!(reseal(&raw).unwrap(), files);
    }
}

#[test]
fn x86_bzimage_rejects_bad_headers_missing_entry_and_overflow() {
    let tmp = Scratch::new("bzimage-reject");
    let kernel = tmp.0.join("vmlinux");
    let check = |bytes: &[u8]| {
        fs::write(&kernel, bytes).unwrap();
        boot::kernel(&tmp.0, Arch::X86_64)
    };
    let image = bzimage();
    check(&image).unwrap();
    for (offset, value) in [
        (0x1f1, 255), (0x1fe, 0), (0x200, 0), (0x201, 0), (0x202, 0),
        (0x206, 11), (0x211, 0), (0x236, 0), (0x239, 0), (0x263, 255),
    ] {
        let mut bad = image.clone();
        bad[offset] = value;
        assert!(check(&bad).is_err(), "accepted invalid setup byte at {offset:#x}");
    }
    assert!(check(&image[..0x263]).is_err());
    assert!(check(&image[..5 * 512 + 0x200]).is_err());
    let mut overflow = image;
    overflow[0x258..0x260].fill(0xff);
    assert!(check(&overflow).unwrap_err().to_string().contains("pref_address wraps"));
    // The payload can exceed init_size. Check its last byte against the PCI hole.
    overflow[0x258..0x260].copy_from_slice(&0xafe0_0000u64.to_le_bytes());
    overflow[0x260..0x264].copy_from_slice(&0x10_0000u32.to_le_bytes());
    overflow.resize(5 * 512 + (2 << 20), 0);
    check(&overflow).unwrap();
    overflow.push(1);
    assert!(check(&overflow).unwrap_err().to_string().contains("low RAM"));
}

#[test]
fn x86_root_and_sparse_writable_cache_round_trip() {
    let tmp = Scratch::new("x86");
    let mut inputs = fixture::inputs(&tmp.0, Arch::X86_64, false);
    let tools = inputs.rootfs.join("tools");
    fs::create_dir(&tools).unwrap();
    for i in (0..180).rev() {
        fs::write(tools.join(format!("long-directory-member-{i:03}")), [i as u8]).unwrap();
    }
    let cache = tmp.0.join("cache");
    fs::create_dir(&cache).unwrap();
    let mut file = File::create_new(cache.join("sparse")).unwrap();
    let tail = (12 + 1024) * 4096;
    for at in [0, 12 * 4096, tail] {
        file.seek(SeekFrom::Start(at)).unwrap();
        file.write_all(b"payload").unwrap();
    }
    drop(file);
    inputs.cargo_cache = Some(cache);
    let dir = tmp.0.join("images");
    assert_eq!(build(&inputs, &dir).unwrap(), [ROOT, TARGET, "vmlinux"]);
    let mut root = verify::mount(&dir, ROOT).unwrap();
    let init = resolve_path(&mut root, "/sbin/init", true).unwrap();
    assert_eq!((init.mode, init.uid, init.gid), (0o100755, 0, 0));
    let tools = root.lookup(2, "tools").unwrap();
    assert!(tools.size > 4096);
    let mut found = Vec::new();
    assert_eq!(root.read_dir(tools.ino, 0, 200, &mut found), Ok(u64::MAX));
    assert_eq!(found.len(), 180);
    assert!(found.windows(2).all(|pair| pair[0].name < pair[1].name));
    let mut target = verify::mount(&dir, TARGET).unwrap();
    let stat = resolve_path(&mut target, "cargo-home/sparse", true).unwrap();
    assert_eq!((stat.kind, stat.size, stat.blocks_512), (FileKind::Regular, tail + 7, 6 * 8));
    let handle = target.open_file(stat.ino).unwrap();
    for at in [12 * 4096, tail] {
        let mut bytes = [0xff; 10];
        assert_eq!(target.read_file(handle, at - 3, &mut bytes), Ok(10));
        assert_eq!(&bytes, b"\0\0\0payload");
    }
    target.close_file(handle);
    let stats = target.statfs().unwrap();
    assert!(stats.free_blocks * stats.block_size >= 1 << 20 && stats.free_inodes >= 256);
}

#[test]
fn arm_image_has_reproducible_hashes_independent_of_host_path_and_order() {
    let tmp = Scratch::new("arm");
    let mut previous = None;
    for (name, order) in [("a", ["one", "two"]), ("b", ["two", "one"])] {
        let base = tmp.0.join(name);
        fs::create_dir(&base).unwrap();
        let inputs = fixture::inputs(&base, Arch::Aarch64, true);
        fs::write(inputs.initrd.as_ref().unwrap(), b"abc").unwrap();
        for file in order { fs::write(inputs.rootfs.join(file), file).unwrap(); }
        let dir = base.join("bundle");
        assert_eq!(build(&inputs, &dir).unwrap(), ["Image-arm64", ROOT, TARGET, INITRD]);
        let sums = fs::read_to_string(dir.join(SUMS)).unwrap();
        assert!(sums.ends_with("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  initrd\n"));
        if let Some(first) = previous.replace(sums.clone()) { assert_eq!(first, sums); }
    }
}

#[test]
fn verified_artifacts_bind_extents_and_reject_unlisted_files() {
    let tmp = Scratch::new("verify");
    let dir = fixture::guest(&tmp.0, Arch::Aarch64, false);
    let verified = verified_artifacts(&dir).unwrap();
    assert_eq!(verified.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["Image-arm64", ROOT, TARGET]);
    assert_eq!(verified[0].1, Sha256::digest(&fs::read(dir.join("Image-arm64")).unwrap()));
    fs::write(dir.join(INITRD), b"unexpected").unwrap();
    assert!(verify(&dir).is_err());
    fs::remove_file(dir.join(INITRD)).unwrap();
    let mut changed = File::options().write(true).open(dir.join(TARGET)).unwrap();
    changed.seek(SeekFrom::End(-1)).unwrap();
    changed.write_all(&[1]).unwrap();
    assert!(verify(&dir).unwrap_err().to_string().contains("SHA256SUMS mismatch"));
}

#[test]
fn matching_hashes_do_not_substitute_for_disk_role_checks() {
    let tmp = Scratch::new("swapped");
    let dir = fixture::guest(&tmp.0, Arch::X86_64, false);
    let root = dir.join(ROOT);
    let target = dir.join(TARGET);
    let swap = tmp.0.join("swap");
    fs::rename(&root, &swap).unwrap();
    fs::rename(&target, &root).unwrap();
    fs::rename(&swap, &target).unwrap();
    let files = artifacts(Arch::X86_64, false);
    fs::write(dir.join(SUMS), manifest(&hashes(&dir, &files).unwrap())).unwrap();
    assert!(verify(&dir).unwrap_err().to_string().contains("invalid ext2 extent"));
}

#[cfg(unix)]
#[test]
fn dynamic_init_needs_a_matching_executable_guest_interpreter() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = Scratch::new("dynamic");
    let inputs = fixture::inputs(&tmp.0, Arch::Aarch64, false);
    let dir = tmp.0.join("bundle");
    let mut init = fixture::elf(Arch::Aarch64);
    init.resize(192, 0);
    init[24] = 184; // entry follows both program headers and the path
    init[56] = 2;
    init[96] = 192;
    init[104] = 192;
    init[120] = 3; // PT_INTERP
    init[128] = 176;
    init[152] = 7;
    init[176..183].copy_from_slice(b"/ld.so\0");
    fs::write(&inputs.init, init).unwrap();
    let mount = inputs.rootfs.join("proc");
    fs::create_dir(&mount).unwrap();
    fs::set_permissions(&mount, fs::Permissions::from_mode(0o555)).unwrap();
    let loader = inputs.rootfs.join("ld.so");
    assert!(build(&inputs, &dir).unwrap_err().to_string().contains("missing interpreter /ld.so"));
    fs::write(&loader, fixture::elf(Arch::X86_64)).unwrap();
    fs::set_permissions(&loader, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(build(&inputs, &dir).unwrap_err().to_string().contains("Aarch64"));
    fs::write(&loader, fixture::elf(Arch::Aarch64)).unwrap();
    assert_eq!(build(&inputs, &dir).unwrap(), verify(&dir).unwrap());
}

#[test]
fn wrong_architecture_invalid_placement_and_oversized_target_leave_no_bundle() {
    let tmp = Scratch::new("reject");
    let mut inputs = fixture::inputs(&tmp.0, Arch::X86_64, false);
    let out = tmp.0.join("bundle");
    fs::write(&inputs.init, fixture::elf(Arch::Aarch64)).unwrap();
    assert!(build(&inputs, &out).unwrap_err().to_string().contains("agent-init"));
    assert!(!out.exists());
    fs::write(&inputs.init, fixture::elf(Arch::X86_64)).unwrap();
    let mut bad = fixture::elf(Arch::X86_64);
    bad[88..96].copy_from_slice(&0xb000_0000u64.to_le_bytes());
    fs::write(&inputs.kernel, bad).unwrap();
    assert!(build(&inputs, &out).unwrap_err().to_string().contains("physical memory"));
    fs::write(&inputs.kernel, fixture::elf(Arch::X86_64)).unwrap();
    inputs.target_mib = u64::MAX;
    assert!(build(&inputs, &out).is_err());
    assert!(!out.exists());
    assert!(build(&inputs, &inputs.rootfs.join("recursive")).is_err());
    assert!(!inputs.rootfs.join("recursive").exists());
}

#[cfg(unix)]
#[test]
fn merged_usr_exec_modes_and_long_symlinks_stay_inside_the_guest() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let tmp = Scratch::new("paths");
    let inputs = fixture::inputs(&tmp.0, Arch::X86_64, false);
    let dir = tmp.0.join("bundle");
    let root = &inputs.rootfs;
    fs::create_dir_all(root.join("usr/sbin")).unwrap();
    fs::write(root.join("usr/sbin/init"), b"old init").unwrap();
    symlink("usr/sbin", root.join("sbin")).unwrap();
    let path = format!("usr/{}", "tool".repeat(18));
    fs::write(root.join(&path), b"tool").unwrap();
    fs::set_permissions(root.join(&path), fs::Permissions::from_mode(0o6751)).unwrap();
    symlink(format!("/{path}"), root.join("absolute")).unwrap();
    symlink("../escape", root.join("bad")).unwrap();
    assert!(build(&inputs, &dir).unwrap_err().to_string().contains("escapes volume"));
    fs::remove_file(root.join("bad")).unwrap();
    let socket = std::os::unix::net::UnixListener::bind(root.join("sock")).unwrap();
    assert!(build(&inputs, &dir).unwrap_err().to_string().contains("special file"));
    drop(socket);
    fs::remove_file(root.join("sock")).unwrap();
    build(&inputs, &dir).unwrap();
    let mut fs = verify::mount(&dir, ROOT).unwrap();
    assert_eq!(resolve_path(&mut fs, "absolute", true).unwrap().mode, 0o100751);
    assert_eq!(resolve_path(&mut fs, "sbin/init", true).unwrap(), fs.lookup(2, "init").unwrap());
    assert_eq!(std::fs::read(root.join("usr/sbin/init")).unwrap(), b"old init");
}

#[test]
fn sparse_target_crosses_groups_with_consistent_backup_and_free_maps() {
    let tmp = Scratch::new("groups");
    ext2::write(&tmp.0, TARGET, tree::target(None).unwrap(), 128).unwrap();
    let mut mounted = verify::mount(&tmp.0, TARGET).unwrap();
    let stat = mounted.statfs().unwrap();
    assert!(stat.free_blocks * stat.block_size >= 128 << 20);
    assert!(stat.free_inodes >= (128 << 20) / (16 << 10));
    let mut file = File::open(tmp.0.join(TARGET)).unwrap();
    let mut block = [0; 4096];
    file.read_exact(&mut block).unwrap();
    let mut primary = block[1024..2048].to_vec();
    let per_group = u32::from_le_bytes(primary[32..36].try_into().unwrap()) as u64;
    assert_eq!(stat.total_blocks, 2 * per_group);
    file.seek(SeekFrom::Start(per_group * 4096)).unwrap();
    file.read_exact(&mut block).unwrap();
    primary[90] = 1;
    assert_eq!(&block[..1024], primary);
    let mut total_free = [0u64; 2];
    file.seek(SeekFrom::Start(4096)).unwrap();
    file.read_exact(&mut block).unwrap();
    for descriptor in block[..64].chunks_exact(32) {
        for (i, total) in total_free.iter_mut().enumerate() {
            let map = u32::from_le_bytes(descriptor[i * 4..][..4].try_into().unwrap());
            let free = u16::from_le_bytes(descriptor[12 + i * 2..][..2].try_into().unwrap());
            let mut bitmap = [0u8; 4096];
            file.seek(SeekFrom::Start(u64::from(map) * 4096)).unwrap();
            file.read_exact(&mut bitmap).unwrap();
            assert_eq!(bitmap.iter().map(|b| b.count_zeros()).sum::<u32>(), u32::from(free));
            *total += u64::from(free);
        }
    }
    assert_eq!(total_free, [stat.free_blocks, stat.free_inodes]);
}
