//! The Pi boots the ARM64 LSE window manager. Its producer puts the available child
//! apps in the same archive, and their CodeDB generations and prelinked slabs in bundles beside it.
use crate::{Progress, StoreFile};
use makepad_git::{Repository, StatusOptions};
use makepad_os_core::{
    hal::HalError, jit_cache_pack::{archive_key, inspect_archive, is_warm_key, CodeDb, Install, SlabsBundle, RELEASE_SELECTOR_KEY},
    jit_manifest::{PoolApp, PoolTarget},
    mkpos_img::{inspect_pool_store, seed_pool_cache_store, PoolState},
    pool_wire::NeverCancel,
    store::{self, bundle_encode, bundle_len, GitPackExtentHeader, Store, GIT_PACK_HEADER_LEN, STORE_BLOCK_SIZE as B},
};
use makepad_shared_bytes::HostBuf;
use std::{fs::{self, File}, io::Read, path::Path, process::Command};

const TARGET: PoolTarget = PoolTarget::Aarch64LinuxLse;

fn command(repo: &Path, dir: &Path) -> Command {
    let bin = std::env::var_os("MAKEPAD_JIT_PREWARM").unwrap_or_else(|| "jit-prewarm".into());
    let cache = repo.join("target/jit-prewarm");
    let mut cmd = Command::new(bin);
    cmd.current_dir(repo).args(["--target", TARGET.tag(), "--app", PoolApp::Wm.id(), "--strict"])
        .arg("--jit-elf").arg(dir.join("makepad-relax.elf"))
        .arg("--std-bundle").arg(dir.join("std.bundle"))
        .arg("--git-pack").arg(dir.join("git.pack"))
        .arg("--cache-dir").arg(&cache)
        .arg("--out").arg(dir.join("pool.v3"))
        .arg("--out-codedb").arg(dir.join("codedb.bundle"))
        .arg("--out-slabs").arg(dir.join("slabs.bundle"));
    let commercial = dir.join("apps.pack");
    if commercial.is_file() { cmd.arg("--commercial-pack").arg(commercial); }
    let startup = cache.join(TARGET.tag()).join("startup");
    if startup.is_dir() { cmd.arg("--startup-cohort").arg(startup); }
    cmd
}

fn checkout(path: &Path, pack: &Path) -> Result<(Repository, makepad_git::ObjectId), String> {
    let mut input = File::open(pack).map_err(|e| e.to_string())?;
    let mut buf = [0; GIT_PACK_HEADER_LEN];
    input.read_exact(&mut buf).map_err(|e| e.to_string())?;
    let header = GitPackExtentHeader::decode(&buf, input.metadata().map_err(|e| e.to_string())?.len())
        .map_err(|e| format!("Source header: {e:?}"))?;
    let mut repo = Repository::open(path).map_err(|e| e.to_string())?;
    if repo.head_oid().map_err(|e| e.to_string())?.as_bytes() != &header.head_commit_oid {
        return Err("Checkout changed since packing. Start a new build.".into());
    }
    let status = repo.status_with_options(StatusOptions { skip_untracked: true, ..Default::default() })
        .map_err(|e| e.to_string())?;
    if let Some(entry) = status.entries.first() {
        return Err(format!("Prewarm needs a clean checkout matching HEAD. Check {}.", entry.path));
    }
    Ok((repo, makepad_git::ObjectId::from_bytes(header.root_tree_oid)))
}

// The Pi mounts /std from the base Git pack. Give the producer the
// identical sorted set of regular files, including no untracked files.
fn std_bundle(mut repo: Repository, root: makepad_git::ObjectId) -> Result<Vec<u8>, String> {
    let tree = repo.entry_at(&root, "libs/relax/compiler/std").map_err(|e| e.to_string())?
        .ok_or("Missing /std in the packed workspace")?;
    let mut files = Vec::new();
    for (name, (oid, mode)) in repo.flatten_tree_with_mode(&tree).map_err(|e| e.to_string())? {
        if mode & 0o170000 == 0o100000 {
            files.push((name, repo.read_blob(&oid).map_err(|e| e.to_string())?));
        }
    }
    files.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let refs: Vec<_> = files.iter().map(|(name, data)| (name.as_bytes(), data.as_slice())).collect();
    let mut bytes = vec![0; bundle_len(refs.iter().map(|(p, b)| (p.len(), b.len())))];
    bundle_encode(&refs, &mut bytes).map_err(|e| format!("std bundle: {e:?}"))?;
    Ok(bytes)
}

// The SD writer takes individual key/value files. Import into a private
// store first so the shared installer checks the archive and derives the
// receiving selector. Write that selector last.
fn store_files(dir: &Path) -> Result<Vec<StoreFile>, String> {
    let out = dir.join("cache");
    fs::create_dir(&out).map_err(|e| e.to_string())?;
    let mut files = Vec::new();
    let mut add = |key: &str, data: &[u8]| -> Result<(), String> {
        if !is_warm_key(key) { return Err(format!("invalid prewarm key {key}")); }
        let path = out.join(files.len().to_string());
        fs::write(&path, data).map_err(|e| e.to_string())?;
        files.push(StoreFile { path, key: key.into() });
        Ok(())
    };
    {
        let db = CodeDb::open(crate::read_input(&dir.join("codedb.bundle"))?.to_vec())?;
        for (key, data) in db.files() { add(&key, data)?; }
    }
    // A producer that could prelink no app leaves none.
    let slabs = dir.join("slabs.bundle");
    let slabs = slabs.is_file().then(|| SlabsBundle::open(crate::read_input(&slabs)?.to_vec())).transpose()?;
    let archive = HostBuf::from_file_mmap_or_read(&dir.join("pool.v3")).map_err(|e| e.to_string())?;
    if let Some(slabs) = &slabs {
        let info = inspect_archive(archive.as_slice(), TARGET, None, &mut vec![0; 1 << 16], &NeverCancel).map_err(|e| format!("invalid Pi archive: {e}"))?;
        slabs.check_archive(&info)?;
    }
    for (key, data) in slabs.iter().flat_map(SlabsBundle::files) { add(&key, data)?; }
    let mut blocks = archive.len().div_ceil(B) + store::STORE_MIN_BLOCKS as usize;
    let disk = loop {
        let size = blocks.checked_mul(B).ok_or("pool too large")?;
        let mut disk = Vec::new();
        disk.try_reserve_exact(size).map_err(|e| e.to_string())?;
        disk.resize(size, 0);
        match seed_pool_cache_store(&mut disk, archive.as_slice(), Install::new(TARGET)) {
            Ok(_) => break disk,
            Err(HalError::NoSpace) => blocks = blocks.checked_mul(2).ok_or("pool too large")?,
            Err(e) => return Err(format!("invalid Pi archive: {e:?}")),
        }
    };
    let mut work = vec![0; store::workspace_len(blocks as u64)];
    let mut store = Store::mount(disk.as_slice(), &mut work).map_err(|e| format!("mount pool: {e:?}"))?;
    let state = inspect_pool_store(&mut store, TARGET.tag(), PoolApp::Wm.id()).map_err(|e| e.to_string())?;
    let PoolState::Warm { current, .. } = state else { return Err("Missing archive in the Pi pool".into()) };
    if current.app.is_none() { return Err("Missing WM in the Pi archive".into()); }
    for key in [archive_key(&current.tuple).as_str(), RELEASE_SELECTOR_KEY] {
        let rec = store.stat_kv(key.as_bytes()).ok().flatten().ok_or_else(|| format!("{key}: missing from the pool"))?;
        let start = rec.start_block as usize * B;
        add(key, &disk[start..start + rec.byte_len as usize])?;
    }
    Ok(files)
}

pub(crate) fn run(repo: &Path, dir: &Path, progress: &mut dyn FnMut(Progress)) -> Result<Vec<StoreFile>, String> {
    // Kernel-only EEPROM and SSH probes have no resident to seal against.
    if !dir.join("makepad-relax.elf").is_file() {
        progress(Progress { stage: "Kernel only, no JIT prewarm", done: 1, total: 1, bytes: 0 });
        return Ok(Vec::new());
    }
    let stage = "Prewarm ARM64 pool and CodeDB";
    progress(Progress { stage, done: 0, total: 1, bytes: 0 });
    let base = dir.join("git.pack");
    let apps = dir.join("apps.pack");
    let (src, root) = checkout(repo, &base)?;
    if apps.is_file() { checkout(&repo.join("apps/commercial"), &apps)?; }
    fs::write(dir.join("std.bundle"), std_bundle(src, root)?).map_err(|e| e.to_string())?;
    let result = command(repo, dir).output()
        .map_err(|e| format!("Cannot run jit-prewarm ({e}). Set MAKEPAD_JIT_PREWARM to its executable."))?;
    if !result.status.success() {
        return Err(format!("jit-prewarm failed ({}): {}", result.status, String::from_utf8_lossy(&result.stderr)));
    }
    checkout(repo, &base)?;
    if apps.is_file() { checkout(&repo.join("apps/commercial"), &apps)?; }
    let files = store_files(dir)?;
    let mut bytes = 0;
    for file in &files { bytes += fs::metadata(&file.path).map_err(|e| e.to_string())?.len(); }
    progress(Progress { stage, done: 1, total: 1, bytes });
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_git::test_support::{commit_files, init_repo, tempdir};

    #[test]
    fn prewarms_the_resident_and_both_packs_with_the_packed_std() {
        let src = tempdir().unwrap();
        let dir = tempdir().unwrap();
        let mut repo = init_repo(src.path());
        commit_files(&mut repo, "base", &[("libs/relax/compiler/std/core/lib.rs", Some("fn example() {}")),
            ("libs/relax/compiler/std/alloc/lib.rs", Some("fn alloc() {}"))]);
        fs::write(src.path().join("libs/relax/compiler/std/untracked.rs"), b"untracked").unwrap();
        crate::pack::pack_repo(src.path(), dir.path(), &mut |_| {}).unwrap();
        let (src, root) = checkout(src.path(), &dir.path().join("git.pack")).unwrap();
        let bytes = std_bundle(src, root).unwrap();
        let std = store::Bundle::parse(&bytes).unwrap();
        assert_eq!(std.len(), 2);
        assert_eq!((std.path(0), std.path(1)), (&b"alloc/lib.rs"[..], &b"core/lib.rs"[..]));
        assert_eq!(std.data(1), b"fn example() {}");
        let path = dir.path();
        fs::write(path.join("apps.pack"), []).unwrap();
        let startup = path.join("target/jit-prewarm").join(TARGET.tag()).join("startup");
        fs::create_dir_all(&startup).unwrap();
        let cmd = command(path, path);
        let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();
        assert_eq!(&args[..5], &["--target", "aarch64-linux-lse", "--app", "wm", "--strict"]);
        assert!(args.windows(2).any(|pair| pair[0] == "--startup-cohort" && Path::new(pair[1]) == startup));
        for (flag, name) in [("--jit-elf", "makepad-relax.elf"), ("--std-bundle", "std.bundle"),
            ("--git-pack", "git.pack"), ("--commercial-pack", "apps.pack"), ("--out", "pool.v3"),
            ("--out-codedb", "codedb.bundle"), ("--out-slabs", "slabs.bundle")] {
            assert!(args.windows(2).any(|pair| pair[0] == flag && Path::new(pair[1]) == path.join(name)), "{flag}");
        }
    }

    #[test]
    fn kernel_only_probe_needs_no_producer() {
        let dir = tempdir().unwrap();
        let files = run(dir.path(), dir.path(), &mut |_| {}).unwrap();
        assert!(files.is_empty());
    }

    #[test]
    fn refuses_changed_sources_and_head_after_packing() {
        let src = tempdir().unwrap();
        let dir = tempdir().unwrap();
        let mut repo = init_repo(src.path());
        commit_files(&mut repo, "base", &[("lib.rs", Some("fn example() {}"))]);
        crate::pack::pack_repo(src.path(), dir.path(), &mut |_| {}).unwrap();
        let check = || checkout(src.path(), &dir.path().join("git.pack"));
        check().unwrap();
        fs::write(src.path().join("lib.rs"), "changed").unwrap();
        assert!(check().is_err());
        commit_files(&mut repo, "other", &[("lib.rs", Some("fn other() {}"))]);
        assert!(check().err().unwrap().contains("changed since packing"));
    }
}
