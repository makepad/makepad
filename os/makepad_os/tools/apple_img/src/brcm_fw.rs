//! `apple-img stage-brcm-fw`: copies this Mac's own Broadcom Bluetooth firmware (`.bin`) and
//! calibration (`.ptb`) for one chip, stepping and board into a MakepadOS volume's
//! `firmware/brcm/`, with a SHA-256 manifest. MakepadOS bundles no firmware and downloads none;
//! the driver (`wireless::bt::bcm_pcie`) reads these files.
//!
//! Read-only on macOS: the source folder (default `/usr/share/firmware/bluetooth`, where macOS
//! keeps `BCM4388C0_<version>_PCIE_macOS_<board..>_<vendor>_<date>.bin` and `.ptb`) is only
//! listed and read. A candidate must be a regular file inside the source folder (a symlink that
//! leads out of it is refused), non-empty and within the driver's size limits. The target must
//! be a mounted MakepadOS volume (`/Volumes/<name>`, never a macOS system volume); a target in a
//! macOS system location or inside the source is refused. Several matches for one file pick the
//! newest date; a tie (two module vendors) needs `--vendor`.
use crate::{input, installer, output, Result};
use makepad_os_core::ota::Sha256;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const DEFAULT_SOURCE: &str = "/usr/share/firmware/bluetooth";
/// Where the files go on the target, as the driver's store path `/firmware/brcm/` expects.
pub const TARGET_SUBDIR: &str = "firmware/brcm";
pub const MANIFEST: &str = "SHA256SUMS";
/// The driver's limits (`bcm_pcie_regs::FW_MAX_BYTES`, `PTB_MAX_BYTES`).
const MAX_BIN: u64 = 4 << 20;
const MAX_PTB: u64 = 64 << 10;
/// macOS locations a target may never be in.
const PROTECTED: [&str; 12] = ["/System", "/usr", "/bin", "/sbin", "/Library", "/Applications", "/etc", "/private/etc", "/private/var/db", "/opt", "/cores", "/Volumes/Macintosh HD"];

/// Which files: chip (`4388`), stepping (`c0`), board (`tokara`, the ADT's board type), and the
/// module vendor (`usi`) when the board has modules from several.
#[derive(Clone, Copy, Debug)]
pub struct Selection<'a> {
    pub chip: &'a str,
    pub rev: &'a str,
    pub board: &'a str,
    pub vendor: Option<&'a str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedFile {
    pub source: PathBuf,
    pub name: String,
    pub len: usize,
    pub sha256: [u8; 32],
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl Selection<'_> {
    fn check(&self) -> Result<()> {
        let word = |s: &str, max: usize| !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        if !["4377", "4378", "4387", "4388"].contains(&self.chip) {
            return Err(format!("unknown Broadcom Bluetooth chip {:?} (4377, 4378, 4387 or 4388)", self.chip));
        }
        let r = self.rev.as_bytes();
        if r.len() != 2 || !r[0].is_ascii_alphabetic() || !r[1].is_ascii_digit() {
            return Err(format!("stepping {:?}: a letter and a digit, as c0", self.rev));
        }
        if !word(self.board, 32) || !self.vendor.is_none_or(|v| word(v, 16)) {
            return Err("board and vendor: letters, digits and '-' only".into());
        }
        Ok(())
    }

    /// The name on the target: the driver's `<stem>-<board>.<ext>`.
    fn target_name(&self, ext: &str) -> String {
        format!("brcmbt{}{}-{}.{ext}", self.chip, self.rev.to_ascii_lowercase(), self.board.to_ascii_lowercase())
    }

    /// The date of a matching macOS file name, `None` when it is not one of ours.
    fn date_of(&self, name: &str, ext: &str) -> Option<u64> {
        let stem = name.strip_suffix(ext)?.strip_suffix('.')?;
        let mut tokens = stem.split('_');
        if !tokens.next()?.eq_ignore_ascii_case(&format!("BCM{}{}", self.chip, self.rev)) {
            return None;
        }
        let tokens: Vec<&str> = tokens.collect();
        let has = |want: &str| tokens.iter().any(|t| t.eq_ignore_ascii_case(want));
        if !has("PCIE") || !has(self.board) || !self.vendor.is_none_or(has) {
            return None;
        }
        tokens.last().and_then(|t| t.parse().ok()).or(Some(0))
    }
}

/// `target` canonical, outside every macOS system location and outside `source`.
fn check_target(target: &Path, source: &Path) -> Result<PathBuf> {
    let t = target.canonicalize().map_err(|e| format!("target {}: {e}", target.display()))?;
    let protected = t == Path::new("/") || PROTECTED.iter().any(|p| t.starts_with(p) || t.to_string_lossy().to_lowercase().starts_with(&p.to_lowercase()));
    if protected {
        return Err(format!("refusing {}: a macOS system location is never a MakepadOS target", t.display()));
    }
    if t.starts_with(source) || source.starts_with(&t) {
        return Err(format!("refusing {}: the target and the firmware source overlap", t.display()));
    }
    if !t.is_dir() {
        return Err(format!("target {} is not a folder", t.display()));
    }
    Ok(t)
}

/// The one source file for `ext`: newest date wins, a tie is ambiguous.
fn pick(source: &Path, sel: &Selection, ext: &str) -> Result<Option<PathBuf>> {
    let mut best: Vec<(u64, PathBuf)> = Vec::new();
    for entry in fs::read_dir(source).map_err(|e| format!("{}: {e}", source.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
        let Some(date) = sel.date_of(&name, ext) else { continue };
        if name.contains("..") || name.contains('/') {
            return Err(format!("refusing source name {name:?}"));
        }
        let path = source.join(&name);
        let real = path.canonicalize().map_err(|e| format!("{}: {e}", path.display()))?;
        if !real.starts_with(source) || !real.is_file() {
            return Err(format!("refusing {}: it leads outside the source folder or is not a file", path.display()));
        }
        match best.first().map(|b| b.0) {
            Some(d) if d > date => {}
            Some(d) if d == date => best.push((date, real)),
            _ => best = vec![(date, real)],
        }
    }
    match best.len() {
        0 => Ok(None),
        1 => Ok(best.pop().map(|b| b.1)),
        n => Err(format!("{n} .{ext} files match {}{} {} equally; pass --vendor to choose a module vendor", sel.chip, sel.rev, sel.board)),
    }
}

/// Copies the selected `.bin` and `.ptb` from `source` into `<target>/firmware/brcm/` and
/// writes `SHA256SUMS` beside them. Nothing is written unless every check passes.
pub fn stage(source: &Path, target: &Path, sel: &Selection) -> Result<Vec<StagedFile>> {
    sel.check()?;
    let source = source.canonicalize().map_err(|e| format!("source {}: {e}", source.display()))?;
    if !source.is_dir() {
        return Err(format!("source {} is not a folder", source.display()));
    }
    let target = check_target(target, &source)?;
    let mut staged = Vec::new();
    for (ext, max, required) in [("bin", MAX_BIN, true), ("ptb", MAX_PTB, sel.chip != "4377")] {
        let Some(path) = pick(&source, sel, ext)? else {
            if required {
                return Err(format!("no .{ext} for BCM{}{} board {} in {}", sel.chip, sel.rev.to_uppercase(), sel.board, source.display()));
            }
            continue;
        };
        let (path, bytes) = input(&path)?;
        if bytes.is_empty() || bytes.len() as u64 > max {
            return Err(format!("{}: {} bytes is not a {ext} file the driver takes", path.display(), bytes.len()));
        }
        staged.push((StagedFile { source: path, name: sel.target_name(ext), len: bytes.len(), sha256: Sha256::digest(&bytes) }, bytes));
    }
    let dir = target.join(TARGET_SUBDIR);
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let sources: Vec<PathBuf> = staged.iter().map(|(f, _)| f.source.clone()).collect();
    let mut sums = String::new();
    for (f, bytes) in &staged {
        output(&dir.join(&f.name), &sources, bytes)?;
        sums.push_str(&format!("{}  {}\n", hex(&f.sha256), f.name));
    }
    output(&dir.join(MANIFEST), &sources, sums.as_bytes())?;
    Ok(staged.into_iter().map(|(f, _)| f).collect())
}

pub const USAGE: &str = "stage-brcm-fw --chip <4377|4378|4387|4388> --rev <c0> --board <board> [--vendor <usi>]
                     [--source <dir>] --target-volume /Volumes/<name>";

/// The command line: options as in [`USAGE`].
pub fn run(args: &[OsString], out: &mut impl Write) -> Result<()> {
    let mut opts: Vec<(&str, String)> = Vec::new();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let key = flag.to_str().and_then(|f| f.strip_prefix("--")).filter(|k| ["chip", "rev", "board", "vendor", "source", "target-volume"].contains(k));
        let (Some(key), Some(value)) = (key, it.next().and_then(|v| v.to_str())) else { return Err(format!("usage: apple-img {USAGE}")) };
        opts.push((key, value.to_string()));
    }
    let get = |k: &str| opts.iter().rev().find(|o| o.0 == k).map(|o| o.1.as_str());
    let need = |k: &str| get(k).ok_or_else(|| format!("missing --{k}; usage: apple-img {USAGE}"));
    let volume = installer::check_target_path(need("target-volume")?)?;
    let sel = Selection { chip: need("chip")?, rev: need("rev")?, board: need("board")?, vendor: get("vendor") };
    let staged = stage(Path::new(get("source").unwrap_or(DEFAULT_SOURCE)), &Path::new("/Volumes").join(&volume), &sel)?;
    for f in &staged {
        writeln!(out, "{}  {} ({} bytes) <- {}", hex(&f.sha256), f.name, f.len, f.source.display()).map_err(|e| e.to_string())?;
    }
    writeln!(out, "staged {} file(s) and {MANIFEST} into /Volumes/{volume}/{TARGET_SUBDIR}", staged.len()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apple_img_brcm_fw_stages_matching_bin_and_ptb_only_with_sha256() {
        let root = std::env::temp_dir().join(format!("apple-img-brcm-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        struct Temp(PathBuf);
        impl Drop for Temp {
            fn drop(&mut self) {
                fs::remove_dir_all(&self.0).unwrap();
            }
        }
        let _dir = Temp(root.clone());
        let (src, vol) = (root.join("bluetooth"), root.join("vol"));
        fs::create_dir(&src).unwrap();
        fs::create_dir(&vol).unwrap();
        let files: [(&str, &[u8]); 9] = [
            ("BCM4388C0_24.2.586.4856_PCIE_macOS_Willamette_Tokara_CLPC_3ANT_OS_USI_20260811.bin", b"tokara usi image"),
            ("BCM4388C0_24.2.586.4800_PCIE_macOS_Willamette_Tokara_CLPC_3ANT_OS_MUR_20260811.bin", b"tokara mur image"),
            ("BCM4388C0_P1_PCIE_macOS_Willamette_Tokara_CLPC_3ANT_OS_USI_K_R_20211117.ptb", b"old calibration"),
            ("BCM4388C0_Final_PCIE_macOS_Willamette_Tokara_CLPC_3ANT_OS_USI_K_R_20230101.ptb", b"new calibration"),
            ("BCM4388C0_24.2.586.4855_PCIE_macOS_Willamette_Miyake_CLPC_3ANT_OS_USI_20260811.bin", b"another board"),
            ("BCM4388C2_24.2.600.1_PCIE_macOS_Tokara_OS_USI_20260811.bin", b"another stepping"),
            ("BCM4387C2_24.2.643.5967_PCIE_macOS_Tokara_CLPC_OS_USI_20260715.bin", b"another chip"),
            ("BCM4388C0_Tokara_OS_USI_20260811.hex", b"not a PCIe image"),
            ("BCM4388C0_Tokara_UART_OS_USI_20260811.bin", b"not PCIe"),
        ];
        for (name, bytes) in files {
            fs::write(src.join(name), bytes).unwrap();
        }
        let tokara = Selection { chip: "4388", rev: "c0", board: "tokara", vendor: None };

        // Two module vendors' images for the board: no guessing.
        let err = stage(&src, &vol, &tokara).unwrap_err();
        assert!(err.contains("--vendor"), "{err}");
        assert!(!vol.join(TARGET_SUBDIR).exists(), "nothing written before every check passes");

        let usi = Selection { vendor: Some("usi"), ..tokara };
        let staged = stage(&src, &vol, &usi).unwrap();
        let names: Vec<&str> = staged.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["brcmbt4388c0-tokara.bin", "brcmbt4388c0-tokara.ptb"]);
        let out = vol.join(TARGET_SUBDIR);
        assert_eq!(fs::read(out.join(names[0])).unwrap(), b"tokara usi image");
        assert_eq!(fs::read(out.join(names[1])).unwrap(), b"new calibration", "the newest calibration");
        let sums = fs::read_to_string(out.join(MANIFEST)).unwrap();
        let want = format!("{}  brcmbt4388c0-tokara.bin\n{}  brcmbt4388c0-tokara.ptb\n", hex(&Sha256::digest(b"tokara usi image")), hex(&Sha256::digest(b"new calibration")));
        assert_eq!(sums, want);
        let mut written: Vec<String> = fs::read_dir(&out).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        written.sort();
        assert_eq!(written, ["SHA256SUMS", "brcmbt4388c0-tokara.bin", "brcmbt4388c0-tokara.ptb"], "only the matched pair and the manifest");
        assert_eq!(fs::read(src.join(files[0].0)).unwrap(), files[0].1, "the source is only read");

        // Path checks: no `..` in a selection, no symlink out of the source, no overlap.
        let bad = Selection { board: "../tokara", ..usi };
        assert!(stage(&src, &vol, &bad).is_err());
        assert!(stage(&src, &src, &usi).is_err(), "target inside the source");
        let outside = root.join("outside.bin");
        fs::write(&outside, b"not macOS firmware").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, src.join("BCM4388C0_9_PCIE_macOS_Tokara_OS_USI_20990101.bin")).unwrap();
            let err = stage(&src, &vol, &usi).unwrap_err();
            assert!(err.contains("outside the source"), "{err}");
        }

        // Protected macOS targets, directly and through the command line.
        for target in ["/", "/System", "/usr/share/firmware", "/Library"] {
            assert!(stage(&src, Path::new(target), &usi).is_err(), "{target}");
        }
        for volume in ["/Volumes/Macintosh HD", "/", "/Volumes/Preboot", "/tmp"] {
            let args: Vec<OsString> = ["--chip", "4388", "--rev", "c0", "--board", "tokara", "--vendor", "usi", "--source", src.to_str().unwrap(), "--target-volume", volume].iter().map(OsString::from).collect();
            assert!(run(&args, &mut Vec::new()).is_err(), "{volume}");
        }
        assert!(run(&["--chip".into()], &mut Vec::new()).is_err(), "usage");
    }
}
