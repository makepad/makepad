//! Offline build guest images. Extent names are store IDs, never prefixes
//! in the Linux disks. The verifier is also the staging clients' allowlist.
#![forbid(unsafe_code)]

mod boot;
mod ext2;
mod tree;
mod verify;

#[cfg(test)]
extern crate self as makepad_os_vm_img;
#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod fixture;
#[cfg(test)]
mod tests;

use makepad_os_core::{lz4_boot, ota::Sha256};
use std::{fs::{self, File}, io::{self, Read, Write}, path::{Path, PathBuf}};

pub const ROOT: &str = "MKPVMRT1";
pub const TARGET: &str = "MKPVMTG1";
pub const SUMS: &str = "SHA256SUMS";
pub const INITRD: &str = "initrd";

const MOUNTS: &[&str] = &["dev", "proc", "sys", "run", "tmp", "src", "lease", "target"];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Arch { X86_64, Aarch64 }

impl Arch {
    pub fn kernel(self) -> &'static str {
        match self { Self::X86_64 => "vmlinux", Self::Aarch64 => "Image-arm64" }
    }
}

impl std::str::FromStr for Arch {
    type Err = &'static str;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "x86_64" => Ok(Self::X86_64),
            "aarch64" => Ok(Self::Aarch64),
            _ => Err("expected --arch x86_64 or aarch64"),
        }
    }
}

pub struct Build {
    pub arch: Arch,
    pub kernel: PathBuf,
    pub initrd: Option<PathBuf>,
    pub init: PathBuf,
    pub rootfs: PathBuf,
    pub cargo_cache: Option<PathBuf>,
    /// Minimum free data space after installing the Cargo cache.
    pub target_mib: u64,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn regular(path: &Path) -> io::Result<File> {
    if !path.symlink_metadata()?.is_file() {
        return Err(invalid(format!("expected a regular file at {}", path.display())));
    }
    File::open(path)
}

fn copy(source: &Path, dest: &Path) -> io::Result<()> {
    let mut input = regular(source)?;
    let size = input.metadata()?.len();
    if size == 0 || io::copy(&mut input, &mut File::create_new(dest)?)? != size {
        return Err(invalid(format!("empty or changed input {}", source.display())));
    }
    Ok(())
}

/// Store a raw kernel packed, for the host to restore before it boots. A bzImage carries its own
/// compression and stays as it is.
fn store_kernel(source: &Path, dest: &Path, arch: Arch) -> io::Result<()> {
    let raw = boot::restored(regular(source)?, arch)?;
    let bzimage = arch == Arch::X86_64 && !raw.starts_with(b"\x7fELF");
    let image = if bzimage { raw } else { lz4_boot::pack(&raw).map_err(|e| invalid(format!("pack kernel: {e:?}")))? };
    File::create_new(dest)?.write_all(&image)
}

fn artifacts(arch: Arch, initrd: bool) -> Vec<String> {
    let mut files = vec![ROOT.to_owned(), TARGET.to_owned(), arch.kernel().to_owned()];
    if initrd { files.push(INITRD.into()); }
    files.sort();
    files
}

fn digest(file: &mut File) -> io::Result<[u8; 32]> {
    let mut hash = Sha256::new();
    let mut buf = vec![0; 256 << 10];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 { break; }
        hash.update(&buf[..n]);
    }
    Ok(hash.finalize())
}

fn hashes(dir: &Path, names: &[String]) -> io::Result<Vec<(String, [u8; 32])>> {
    names.iter().map(|name| Ok((name.clone(), digest(&mut regular(&dir.join(name))?)?))).collect()
}

fn manifest(files: &[(String, [u8; 32])]) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for (name, hash) in files {
        for byte in hash { write!(out, "{byte:02x}").unwrap(); }
        writeln!(out, "  {name}").unwrap();
    }
    out
}

/// Create a new artifact directory. Never overwrite an earlier provision.
/// The manifest is the final file and can only describe a readable boot pair.
pub fn build(spec: &Build, out: &Path) -> io::Result<Vec<String>> {
    if spec.target_mib == 0 { return Err(invalid("target needs free data space")); }
    let parent = out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")).canonicalize()?;
    for input in std::iter::once(&spec.rootfs).chain(&spec.cargo_cache) {
        if parent.starts_with(input.canonicalize()?) { return Err(invalid("output inside an input tree")); }
    }
    fs::create_dir(out)?;
    let result = (|| {
        store_kernel(&spec.kernel, &out.join(spec.arch.kernel()), spec.arch)?;
        if let Some(file) = &spec.initrd { copy(file, &out.join(INITRD))?; }
        boot::kernel(out, spec.arch)?;
        let mut init = regular(&spec.init)?;
        boot::init(&mut init, spec.arch)?;
        ext2::write(out, ROOT, tree::root(&spec.rootfs, &spec.init)?, 0)?;
        ext2::write(out, TARGET, tree::target(spec.cargo_cache.as_deref())?, spec.target_mib)?;
        verify::disks(out, spec.arch)?;
        let names = artifacts(spec.arch, spec.initrd.is_some());
        let sums = manifest(&hashes(out, &names)?);
        File::create_new(out.join(SUMS))?.write_all(sums.as_bytes())?;
        Ok(names)
    })();
    if result.is_err() {
        // Only remove files in the new directory, never recurse into supplied inputs.
        for name in artifacts(spec.arch, spec.initrd.is_some()).iter().map(String::as_str).chain([SUMS]) {
            let _ = fs::remove_file(out.join(name));
        }
        let _ = fs::remove_dir(out);
    }
    result
}

/// Verify all bytes, filesystem roles, boot architecture and mandatory guest
/// paths. Returned names are fixed basenames derived here, never manifest paths.
pub fn verify(dir: &Path) -> io::Result<Vec<String>> {
    Ok(verified_artifacts(dir)?.into_iter().map(|(name, _)| name).collect())
}

/// Keep these digests and compare them with the data actually staged.
/// A subsequent manifest read cannot attest a different set of bytes.
pub fn verified_artifacts(dir: &Path) -> io::Result<Vec<(String, [u8; 32])>> {
    // At most four guest files and their manifest. One extra detects overflow.
    let mut found = fs::read_dir(dir)?.take(6).map(|e| {
        e?.file_name().into_string().map_err(|_| invalid("invalid image filename"))
    }).collect::<io::Result<Vec<_>>>()?;
    found.sort();
    let arch = if found.iter().any(|s| s == Arch::Aarch64.kernel()) { Arch::Aarch64 } else { Arch::X86_64 };
    let files = artifacts(arch, found.iter().any(|s| s == INITRD));
    let mut allowed = files.clone();
    allowed.push(SUMS.into());
    allowed.sort();
    if found != allowed { return Err(invalid("expected exactly two disks, one kernel, optional initrd and SHA256SUMS")); }
    let expected_len = files.iter().map(|name| 64 + 2 + name.len() + 1).sum::<usize>();
    let mut sums = vec![0; expected_len];
    let mut input = regular(&dir.join(SUMS))?;
    if input.metadata()?.len() != expected_len as u64 { return Err(invalid("wrong SHA256SUMS length")); }
    input.read_exact(&mut sums)?;
    let verified = hashes(dir, &files)?;
    if manifest(&verified).as_bytes() != sums { return Err(invalid("SHA256SUMS mismatch")); }
    boot::kernel(dir, arch)?;
    verify::disks(dir, arch)?;
    Ok(verified)
}
