//! Download provenance kept beside a file as `.makepad.quarantine/<file name>`,
//! the layout `makepad-file-preview` reads. It travels with its payload into,
//! within and out of Trash. Extended attributes need no help: they follow a
//! rename by themselves.

use crate::paths::sync_dir;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

pub(crate) const SIDECAR_DIR: &str = ".makepad.quarantine";

fn sidecar(payload: &Path) -> Option<PathBuf> {
    Some(payload.with_file_name(SIDECAR_DIR).join(payload.file_name()?))
}

// Neither the directory nor the sidecar may redirect through a link.
fn existing(payload: &Path) -> Option<PathBuf> {
    let sidecar = sidecar(payload)?;
    let is_dir = fs::symlink_metadata(sidecar.parent()?).is_ok_and(|m| m.is_dir());
    (is_dir && fs::symlink_metadata(&sidecar).is_ok_and(|m| m.is_file())).then_some(sidecar)
}

/// Remove the sidecar of `payload`, and its directory once that is empty.
/// The payload has already moved or gone, so a failure is only reported.
pub(crate) fn discard(payload: &Path) {
    let Some(sidecar) = existing(payload) else { return };
    if let Err(error) = fs::remove_file(&sidecar) {
        eprintln!("trash: could not remove download provenance {}: {error}", sidecar.display());
    } else if let Some(directory) = sidecar.parent() {
        // Fails, as intended, while other files keep their marks there.
        let _ = fs::remove_dir(directory);
    }
}

/// Give `to` a copy of the mark of `from` before the payload is renamed. The
/// original stays until the rename succeeds, so an interruption never leaves
/// the payload unmarked. A leftover sidecar at `to` never attaches to it.
pub(crate) fn carry(from: &Path, to: &Path) -> io::Result<()> {
    discard(to);
    let Some(source) = existing(from) else { return Ok(()) };
    // Not `AlreadyExists`: that would read as an occupied payload name.
    let blocked = || io::Error::other("Download provenance is blocked");
    let target = sidecar(to).ok_or_else(blocked)?;
    let directory = target.parent().ok_or_else(blocked)?;
    let mut input = File::open(source)?;
    let mut output = loop {
        match fs::create_dir(directory) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        // Another worker may remove the directory as soon as it is empty.
        match fs::symlink_metadata(directory) {
            Ok(meta) if meta.is_dir() => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            _ => return Err(blocked()),
        }
        match File::create_new(&target) {
            Ok(file) => break file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(blocked()),
            Err(e) => return Err(e),
        }
    };
    let written = io::copy(&mut input, &mut output).and_then(|_| output.sync_all()).and_then(|()| {
        sync_dir(directory).map_err(io::Error::other)?;
        directory.parent().map_or(Ok(()), |parent| sync_dir(parent).map_err(io::Error::other))
    });
    if written.is_err() {
        discard(to);
    }
    written
}
