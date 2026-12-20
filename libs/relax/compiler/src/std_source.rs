//! Select the binary's std from a git mount only when every path and byte matches the build.

pub const DIGEST: &str = env!("RELAX_STD_DIGEST");
static SELECTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// Automatic choices are marked so a runner's child can select against its own repositories.
/// An explicit RELAX_STD (including an empty one) always wins.
pub fn select(workspace: &str, fallback: &std::path::Path) {
    let current = std::env::var_os("RELAX_STD");
    if current.is_some() && current != std::env::var_os("RELAX_STD_AUTO") {
        return;
    }
    // Recheck an inherited automatic choice in a child (also installs the immutable std
    // overlay there). The loader and cmd_run in the same process only need one check.
    if SELECTED.set(()).is_err() {
        return;
    }
    // a build script's child has its package folder as workspace: the std is the mount root's
    let root = crate::vfs::outer_root(workspace).unwrap_or_else(|| workspace.to_string());
    let candidate = format!("{}/libs/relax/compiler/std", root.trim_end_matches(['/', '\\']));
    let chosen = if crate::vfs::is_virtual(workspace) {
        // Diagnostic hook only forces rejection; it can never approve an incompatible std.
        let expected = if std::env::var_os("RELAX_TEST_STD_MISMATCH").is_some() {
            "test-mismatch"
        } else {
            DIGEST
        };
        let result = crate::vfs::verify_std(&candidate, expected);
        match result {
            Ok(()) => std::path::PathBuf::from(candidate),
            Err(reason) => {
                // (a silent run's stderr is the program's: its parent run said it already)
                if !crate::run::silent() {
                    eprintln!("relax: using disk std {}: {reason}", fallback.display());
                }
                fallback.to_path_buf()
            }
        }
    } else {
        fallback.to_path_buf()
    };
    std::env::set_var("RELAX_STD", &chosen);
    std::env::set_var("RELAX_STD_AUTO", &chosen);
}

/// What runs a build script here (unitgraph::run_build_scripts `tool`), apart from where this
/// program lies: this build's codegen identity (the compiler that compiles and runs the script,
/// and its answers to the script's RUSTC questions: rustc_answer, RUSTC_VERSION) and the std the
/// script compiles against (`std_stamp`), which a run takes from its tree or RELAX_STD, not from
/// its build. Read at each resolve that runs scripts, kept for the process only under a source
/// fence that moves with every edit: a run that ends in place and starts again after a std edit
/// keys its scripts by the std it now compiles against (the walk of ~400 entries is a millisecond
/// on a disk; restart_statics).
pub fn script_tool() -> u128 {
    let mut h = crate::sip::Sip128::new();
    h.str("relax-script-tool");
    h.u128(crate::codegen_id::id());
    h.str(&std_stamp(&crate::std_dir()));
    h.finish128()
}

/// The std tree at `dir` as a key: its mount's commit when a repository serves it (vfs identity),
/// else, below it in order, each entry's path, kind, length and modification time (an edit and an
/// added, removed or replaced file change it: cargo's rule for a package's files, per file).
/// Under a host's source fence over the folder (resolve::set_source_fence) the last walk's key
/// while the fence has not moved: a store image shows every file at one fixed time, so only the
/// fence says its tree is unchanged, and each entry's stat there can inflate a packed object.
fn std_stamp(dir: &str) -> String {
    if let Some(id) = crate::vfs::identity(dir) {
        return format!("mount {id}");
    }
    let disk = crate::vfs::on_disk(dir).into_owned();
    let fence = crate::resolve::source_fence(&disk);
    let kept = WALKED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref()
        .filter(|w| fence.is_some_and(|f| w.0 == disk && w.1 == f)).map(|w| w.2.clone());
    if let Some(stamp) = kept {
        return stamp;
    }
    fn walk(p: &std::path::Path, rel: &str, h: &mut crate::sip::Sip128) {
        let Ok(rd) = std::fs::read_dir(p) else { return };
        let mut entries: Vec<std::fs::DirEntry> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let name = format!("{rel}/{}", e.file_name().to_string_lossy());
            let Ok(m) = e.path().symlink_metadata() else { continue };
            let time = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
            h.str(&name);
            h.u8(if m.is_dir() { 1 } else if m.is_symlink() { 2 } else { 0 });
            h.u64(m.len());
            h.u128(time);
            if m.is_dir() {
                walk(&e.path(), &name, h);
            }
        }
    }
    let mut h = crate::sip::Sip128::new();
    h.str("relax-std-stamp");
    walk(std::path::Path::new(&disk), "", &mut h);
    let stamp = format!("disk {:032x}", h.finish128());
    // the fence unmoved across the walk: the tree it covers is the one walked
    if let Some(f) = fence.filter(|&f| crate::resolve::source_fence(&disk) == Some(f)) {
        let _k = crate::zone_alloc::kept();
        *WALKED.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((disk, f, stamp.clone()));
    }
    stamp
}

/// The last std walk under a source fence: (folder, the fence's revision, key).
type StdWalk = (String, (u64, (u64, u64)), String);
static WALKED: std::sync::Mutex<Option<StdWalk>> = std::sync::Mutex::new(None);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_mounted_std_tracks_disk_edits() {
        let dir = std::env::temp_dir().join(format!("relax-std-source-{}", std::process::id()));
        let disk = dir.join("checkout");
        let root = crate::vfs::normalize_path(&dir.join("mounted").to_string_lossy());
        std::fs::create_dir_all(&disk).unwrap();
        crate::vfs::mount_folder(&root, &disk);
        let before = std_stamp(&root);
        std::fs::write(disk.join("lib.rs"), "#![no_std]").unwrap();
        let after = std_stamp(&root);
        assert_ne!(before, after);
        assert_eq!(after, std_stamp(&disk.to_string_lossy()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Under a host's source fence the walk is kept while the fence holds (the host's revision moves
    /// with every edit of the folder), and walked again once it moves or without a fence.
    #[test]
    fn source_fenced_std_is_walked_once_per_revision() {
        static FENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!("relax-std-fence-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("core")).unwrap();
        std::fs::write(dir.join("core/lib.rs"), "#![no_std]").unwrap();
        let root = crate::vfs::normalize_path(&dir.to_string_lossy());
        crate::resolve::set_source_fence(&[&root], || Some((1, FENCE.load(std::sync::atomic::Ordering::SeqCst))));
        let before = std_stamp(&root);
        // an in-place edit (its folder's time unchanged) the revision has not counted yet: the kept
        // key shows the walk was skipped
        std::fs::write(dir.join("core/lib.rs"), "#![no_std] ").unwrap();
        assert_eq!(std_stamp(&root), before, "the fence holds: the walk is kept");
        FENCE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let after = std_stamp(&root);
        assert_ne!(after, before, "the fence moved: walked again, the edit seen");
        crate::resolve::set_source_fence(&[], || None);
        assert_eq!(std_stamp(&root), after, "without a fence: walked, the same tree");
        std::fs::write(dir.join("core/lib.rs"), "#![no_std]  ").unwrap();
        assert_ne!(std_stamp(&root), after, "without a fence every walk sees an edit");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
