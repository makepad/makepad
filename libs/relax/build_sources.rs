//! Build-time inputs shared by native macro matching and source identity checks.
//! Reads go through super::vfs: a build script's is the disk, Relax's its mounts too.
use super::vfs;
use std::path::Path;

/// A package's manifest, build script and every source asset, by checkout-relative names. `watched`
/// takes the directories as well as the package, so additions and removals change the identity.
pub fn package(root: &Path, watched: &mut Vec<String>) -> Result<Vec<(String, Vec<u8>)>, String> {
    fn read(path: &Path) -> Result<Vec<u8>, String> {
        vfs::read(path).map_err(|e| format!("{}: {e}", path.display()))
    }
    fn collect(dir: &Path, relative: &str, watched: &mut Vec<String>, files: &mut Vec<(String, Vec<u8>)>) -> Result<(), String> {
        watched.push(dir.display().to_string());
        for (name, is_dir) in vfs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
            let (path, relative) = (dir.join(&name), format!("{relative}/{name}"));
            if is_dir {
                collect(&path, &relative, watched, files)?;
            } else {
                files.push((relative, read(&path)?));
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    watched.push(root.display().to_string());
    for name in ["Cargo.toml", "build.rs"] {
        let path = root.join(name);
        if vfs::is_file(&path) {
            files.push((name.to_string(), read(&path)?));
        }
    }
    collect(&root.join("src"), "src", watched, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(files)
}
