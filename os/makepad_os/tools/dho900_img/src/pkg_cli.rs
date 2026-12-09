//! The signed release flow: `keygen`, `pack`, `verify-pkg`, `inspect-pkg` and `install-pkg`.
//!
//! Every subcommand that uses a package's contents verifies it first against a trusted public
//! key (`--pubkey`, or `MAKEPAD_DHO900_PUBKEY`), streamed from the file: the Ed25519 signature,
//! then the layout, then every entry's SHA-256. `install-pkg` then reads the entries it uses
//! again from the open file (re-hashed), checks their content (`dho900_pkg::entries`) and hands
//! them to the same `usb_make` and `install` code as `usb-make` and `install`.
//!
//! A release never carries a scope's OTA maintenance key: `pack` refuses a recovery image whose
//! device tree has one, and an Ethernet install personalises the recovery for one scope with the
//! key (required) and, optionally, the address MakepadOS answers at.

use crate::flags::{adb_addr, Flags};
use crate::{adb_tcp, bootimg, image, install, recovery, store_img, usb_make, Result};
use dho900_pkg::ed25519::SigningKey;
use dho900_pkg::pkg::{self, names, Compression, Input, Release, VerifiedFile};
use dho900_pkg::{entries, hex, hex_key32, load_key32};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const PUBKEY_ENV: &str = "MAKEPAD_DHO900_PUBKEY";
pub const OTA_KEY_ENV: &str = "MAKEPAD_OTA_KEY";

fn read(path: &str) -> Result<Vec<u8>> {
    std::fs::read(path).map_err(|e| format!("{path}: {e}"))
}

fn say(out: &mut impl Write, text: std::fmt::Arguments<'_>) -> Result<()> {
    out.write_fmt(text).and_then(|_| out.write_all(b"\n")).map_err(|e| e.to_string())
}

/// Untrusted text for a terminal: control and bidirectional-format characters are escaped, so a
/// manifest cannot move the cursor, recolour or reorder what is printed around it.
pub fn shown(s: &str) -> String {
    s.chars()
        .map(|c| {
            let hidden = c.is_control()
                || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}');
            if hidden {
                c.escape_unicode().to_string()
            } else {
                c.to_string()
            }
        })
        .collect()
}

/// Writes a new file (never replaces one); `secret` files are created `0600` on Unix.
fn write_new(path: &Path, bytes: &[u8], secret: bool) -> Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        if secret {
            opts.mode(0o600);
        }
    }
    let mut f = opts.open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        // The umask can only clear bits at creation: pin the mode to exactly 0600.
        use std::os::unix::fs::PermissionsExt;
        if secret {
            f.set_permissions(std::fs::Permissions::from_mode(0o600)).map_err(|e| format!("{}: {e}", path.display()))?;
        }
    }
    #[cfg(not(unix))]
    let _ = secret;
    f.write_all(bytes).and_then(|_| f.sync_all()).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(unix)]
fn random_seed() -> Result<[u8; 32]> {
    use std::io::Read;
    let mut seed = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut seed))
        .map_err(|e| format!("keygen needs the system random source /dev/urandom: {e}"))?;
    if seed == [0; 32] {
        return Err("the system random source returned zeros".into());
    }
    Ok(seed)
}

/// Release keys are made where the secret can be created `0600` from `/dev/urandom`.
#[cfg(not(unix))]
fn random_seed() -> Result<[u8; 32]> {
    Err("keygen makes release keys on macOS or Linux only: it reads /dev/urandom and writes the secret key 0600".into())
}

/// The signing key from its file (never from the command line, which other users can read).
/// The file is opened once; its type and, on Unix, its mode are checked on that handle, and the
/// 64 hex digits keygen writes are read from it. A key file readable by group or others is
/// refused.
fn load_secret(path: &str) -> Result<SigningKey> {
    use std::io::Read;
    let fail = |e: &dyn std::fmt::Display| format!("--sign-key {path}: {e}");
    let file = std::fs::File::open(path).map_err(|e| format!("--sign-key {path}: {e} (pass the secret key file written by keygen)"))?;
    let meta = file.metadata().map_err(|e| fail(&e))?;
    if !meta.is_file() {
        return Err(fail(&"not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(fail(&"readable by group or others; run chmod 600 on it"));
        }
    }
    let mut text = Vec::with_capacity(160);
    let read = file.take(4096).read_to_end(&mut text).map_err(|e| fail(&e));
    let seed = std::str::from_utf8(&text).ok().and_then(hex_key32);
    text.fill(0);
    read?;
    let mut seed = seed.ok_or_else(|| fail(&"does not hold the 64 hex digits keygen writes"))?;
    let key = SigningKey::from_seed(&seed);
    seed.fill(0);
    Ok(key)
}

/// `--pubkey`, else `MAKEPAD_DHO900_PUBKEY`.
fn public_key(f: &Flags<'_>) -> Result<Option<[u8; 32]>> {
    let env = std::env::var(PUBKEY_ENV).ok();
    match f.get("--pubkey").or(env.as_deref()) {
        Some(arg) => load_key32(arg, "--pubkey").map(Some),
        None => Ok(None),
    }
}

/// `--ota-key`, else `MAKEPAD_OTA_KEY`: 64 hex digits. The value never appears in errors.
fn ota_key(f: &Flags<'_>) -> Result<Option<String>> {
    let key = f.get("--ota-key").map(str::to_owned).or_else(|| std::env::var(OTA_KEY_ENV).ok());
    match key {
        Some(k) if makepad_os_core::arm64::parse_ota_key(&k).is_none() => Err("the OTA key must be exactly 64 hexadecimal digits".into()),
        k => Ok(k),
    }
}

fn created_unix() -> u64 {
    // Reproducible builds pin the date; otherwise it is now.
    std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()))
}

pub fn keygen(args: &[String], out: &mut impl Write) -> Result<()> {
    let f = Flags::parse(args, &["--out-secret", "--out-public"], &[])?;
    let (secret, public) = (Path::new(f.require("--out-secret")?), Path::new(f.require("--out-public")?));
    if secret == public {
        return Err("--out-secret and --out-public must be different files".into());
    }
    let mut seed = random_seed()?;
    let key = SigningKey::from_seed(&seed);
    seed.fill(0);
    let mut text = format!("{}\n", hex(key.seed())).into_bytes();
    let written = write_new(secret, &text, true);
    text.fill(0);
    written?;
    write_new(public, format!("{}\n", hex(&key.public_key())).as_bytes(), false)?;
    say(out, format_args!("Wrote secret key {} (0600, keep it offline)", secret.display()))?;
    say(out, format_args!("Wrote public key {}: {}", public.display(), hex(&key.public_key())))
}

pub fn pack(args: &[String], out: &mut impl Write) -> Result<()> {
    let f = Flags::parse(
        args,
        &[
            "--out", "--sign-key", "--version", "--recovery", "--kernel", "--jit-elf", "--std-bundle", "--git-pack",
            "--commercial-pack", "--notes", "--min-recovery", "--hotload-doc",
        ],
        &[],
    )?;
    let out_path = PathBuf::from(f.require("--out")?);
    let key = load_secret(f.require("--sign-key")?)?;
    let release = Release {
        version: f.require("--version")?.to_owned(),
        created_unix: created_unix(),
        min_recovery_version: f.get("--min-recovery").unwrap_or("1").to_owned(),
        release_notes: f.get("--notes").unwrap_or("").to_owned(),
    };
    let entry = |name: &str, data: Vec<u8>, compression| Input { name: name.into(), data, compression };
    let mut inputs = Vec::new();
    if let Some(path) = f.get("--recovery") {
        let img = read(path)?;
        bootimg::verify(&img).map_err(|e| format!("--recovery {path}: {e}"))?;
        if recovery::has_ota_key(&img)? {
            return Err(format!(
                "--recovery {path}: its device tree carries mkp_ota_key, one scope's OTA maintenance key, which a release \
                 never ships. Build the recovery image without --ota-key: install-pkg sets each scope's own key"
            ));
        }
        inputs.push(entry(names::RECOVERY, img, Compression::None));
    }
    if let Some(path) = f.get("--kernel") {
        let img = image::load_kernel(read(path)?)?;
        image::verify_image(&img).map_err(|e| format!("--kernel {path}: {e}"))?;
        inputs.push(entry(names::KERNEL, img, Compression::None));
    }
    let jit = read(f.require("--jit-elf")?)?;
    entries::check_jit(&jit).map_err(|e| format!("--jit-elf: {e}"))?;
    inputs.push(entry(names::JIT_ELF, store_img::maybe_compress_jit(jit, true)?, Compression::Lz4));
    inputs.push(entry(names::STD_BUNDLE, store_img::read_std_bundle(Path::new(f.require("--std-bundle")?))?, Compression::None));
    for (flag, name, required) in [("--git-pack", names::GIT_PACK, true), ("--commercial-pack", names::COMMERCIAL_PACK, false)] {
        let Some(path) = (if required { Some(f.require(flag)?) } else { f.get(flag) }) else { continue };
        let data = read(path)?;
        entries::check_entry(name, &data).map_err(|e| format!("{flag} {path}: {e}"))?;
        inputs.push(entry(name, data, Compression::None));
    }
    if let Some(path) = f.get("--hotload-doc") {
        inputs.push(entry(names::HOTLOAD_DOC, read(path)?, Compression::None));
    }
    let bytes = pkg::pack(&release, &inputs, &key)?;
    // Publish atomically: a reader never sees half a package.
    let temp = out_path.with_file_name(format!(".dho900-pkg-{}.tmp", std::process::id()));
    write_new(&temp, &bytes, false).and_then(|_| {
        std::fs::rename(&temp, &out_path).map_err(|e| {
            let _ = std::fs::remove_file(&temp);
            format!("{}: {e}", out_path.display())
        })
    })?;
    say(out, format_args!(
        "Wrote {} ({} bytes, {} entries), version {}, signed by {}",
        out_path.display(),
        bytes.len(),
        inputs.len(),
        release.version,
        hex(&key.public_key())
    ))
}

fn print_manifest(out: &mut impl Write, m: &pkg::Manifest) -> Result<()> {
    say(out, format_args!(
        "version {} · board {} · created_unix {} · min recovery {} (informational)",
        shown(&m.version),
        shown(&m.board),
        m.created_unix,
        shown(&m.min_recovery_version)
    ))?;
    if !m.release_notes.is_empty() {
        let notes: Vec<String> = m.release_notes.lines().map(shown).collect();
        say(out, format_args!("notes: {}", notes.join("\n       ")))?;
    }
    for e in &m.entries {
        say(out, format_args!("  {:<20} {:>10} bytes at {:>10}  {:<4}  sha256 {}", shown(&e.name), e.len, e.offset, e.compression.as_str(), hex(&e.sha256)))?;
    }
    Ok(())
}

pub fn verify_pkg(args: &[String], out: &mut impl Write) -> Result<()> {
    let (path, rest) = args.split_first().ok_or("verify-pkg <file.mkp-dho900> --pubkey HEX|PATH [--extract DIR]")?;
    let f = Flags::parse(rest, &["--pubkey", "--extract"], &[])?;
    let public = public_key(&f)?.ok_or(format!("verify-pkg needs --pubkey HEX|PATH (or {PUBKEY_ENV})"))?;
    let v = pkg::verify_file(Path::new(path), &public)?;
    print_manifest(out, v.manifest())?;
    say(out, format_args!(
        "OK: signature valid for {}, layout strict, all {} SHA-256 match; manifest SHA-256 {}",
        hex(&public),
        v.manifest().entries.len(),
        hex(&v.manifest_sha256())
    ))?;
    if let Some(dir) = f.get("--extract") {
        let written = v.extract_to(Path::new(dir))?;
        say(out, format_args!("Extracted {} verified entries into {dir}", written.len()))?;
    }
    Ok(())
}

/// Without a key, prints the untrusted manifest after saying so, and fails when the layout or a
/// hash is broken.
pub fn inspect_pkg(args: &[String], out: &mut impl Write) -> Result<()> {
    let (path, rest) = args.split_first().ok_or("inspect-pkg <file.mkp-dho900> [--pubkey HEX|PATH]")?;
    let f = Flags::parse(rest, &["--pubkey"], &[])?;
    match public_key(&f)? {
        Some(public) => {
            let v = pkg::verify_file(Path::new(path), &public)?;
            print_manifest(out, v.manifest())?;
            say(out, format_args!("signature: VALID for {}", hex(&public)))
        }
        None => {
            let i = pkg::inspect_file(Path::new(path))?;
            say(out, format_args!("signature: NOT CHECKED (no --pubkey): the manifest below is untrusted"))?;
            print_manifest(out, &i.manifest)?;
            match i.layout {
                Ok(()) => say(out, format_args!("layout and SHA-256: consistent")),
                Err(e) => {
                    say(out, format_args!("layout and SHA-256: BROKEN ({})", shown(&e)))?;
                    Err(format!("{path}: the package is broken: {}", shown(&e)))
                }
            }
        }
    }
}

/// An entry an install needs, read again from the verified file and checked by content.
fn need(v: &VerifiedFile, name: &str, why: &str) -> Result<Vec<u8>> {
    let bytes = v.read_entry(name)?.ok_or_else(|| format!("package has no {name}: {why}"))?;
    entries::check_entry(name, &bytes)?;
    Ok(bytes)
}

fn optional(v: &VerifiedFile, name: &str) -> Result<Option<Vec<u8>>> {
    let bytes = v.read_entry(name)?;
    if let Some(b) = &bytes {
        entries::check_entry(name, b)?;
    }
    Ok(bytes)
}

/// The `usb_make` inputs from a verified package.
pub fn usb_inputs(v: &VerifiedFile, store_mib: u64, ota_key: Option<String>) -> Result<usb_make::UsbInputs> {
    let why = "it cannot make a USB stick";
    Ok(usb_make::UsbInputs {
        store_mib,
        jit_elf: need(v, names::JIT_ELF, why)?,
        std_bundle: need(v, names::STD_BUNDLE, why)?,
        git_pack: need(v, names::GIT_PACK, why)?,
        commercial_pack: optional(v, names::COMMERCIAL_PACK)?,
        kernel: optional(v, names::KERNEL)?,
        ota_key,
        compress_jit: true,
    })
}

/// The recovery image an Ethernet install flashes: the package's, personalised for this scope
/// with its OTA key (required) and, when given, the address MakepadOS answers at.
pub fn network_recovery(v: &VerifiedFile, network: recovery::NetworkOptions<'_>) -> Result<Vec<u8>> {
    let img = need(v, names::RECOVERY, "it cannot install over Ethernet")?;
    let img = recovery::rekey(&img, network)?;
    bootimg::verify(&img)?;
    Ok(img)
}

/// The Zero-OOS transaction of `install` against `addr` (dry run: verify, back up, write
/// nothing to the scope).
pub fn network_install(addr: SocketAddr, plan: &install::InstallPlan, out: &mut impl Write) -> Result<()> {
    let timeout = Duration::from_secs(if plan.internal_store_mib > 0 { 600 } else { 60 });
    let mut adb = adb_tcp::AdbClient::connect(addr, timeout).map_err(|e| e.to_string())?;
    let s = install::run_install(&mut adb, plan).map_err(|e| e.to_string())?;
    let backup = if s.backup_kept {
        format!("kept the existing stock backup in {}", s.backup_dir.display())
    } else {
        format!("backup in {}", s.backup_dir.display())
    };
    if s.dry_run {
        say(out, format_args!(
            "Dry-run OK: verified PARM, backup KRNL interlock, and recovery SHA-256 {} (nothing written to the scope; {backup})",
            s.recovery_sha256
        ))
    } else {
        say(out, format_args!(
            "Installed Zero-OOS MakepadOS (recovery SHA-256 {}, boot flipped={}, {backup}; synced and triggered clean Android reboot so /data unmounts cleanly)",
            s.recovery_sha256, s.boot_flipped
        ))
    }
}

pub fn install_pkg(args: &[String], out: &mut impl Write) -> Result<()> {
    let f = Flags::parse(
        args,
        &[
            "--pkg", "--pubkey", "--manifest-sha256", "--usb-out", "--size-mib", "--ip", "--port", "--backup-dir", "--ota-key",
            "--max-strikes", "--internal-store-mib", "--net-ip", "--net-gw", "--net-mac",
        ],
        &["--dry-run"],
    )?;
    let dry = f.get("--dry-run").is_some();
    let ip_only = ["--backup-dir", "--port", "--max-strikes", "--internal-store-mib", "--net-ip", "--net-gw", "--net-mac"];
    let target = match (f.get("--usb-out"), f.get("--ip")) {
        (Some(usb), None) => {
            if let Some(k) = ip_only.into_iter().find(|k| f.get(k).is_some()) {
                return Err(format!("{k} applies to --ip installs only"));
            }
            Ok(usb)
        }
        (None, Some(ip)) => {
            if f.get("--size-mib").is_some() {
                return Err("--size-mib applies to --usb-out only".into());
            }
            Err(ip)
        }
        _ => return Err("choose exactly one target: --usb-out IMAGE or --ip IP --backup-dir DIR --ota-key HEX".into()),
    };
    // Everything that can be refused offline is refused before the package is even read.
    let ota_key = ota_key(&f)?;
    let public = public_key(&f)?.ok_or(format!("install-pkg needs --pubkey HEX|PATH (or {PUBKEY_ENV})"))?;
    let reviewed = match f.get("--manifest-sha256") {
        Some(h) => Some(hex_key32(h).ok_or("--manifest-sha256 must be 64 hex digits")?),
        None => None,
    };
    let net = recovery::NetworkOptions { ip: f.get("--net-ip"), gw: f.get("--net-gw"), mac: f.get("--net-mac"), ota_key: ota_key.as_deref() };
    let network = match target {
        Err(ip) => Some((adb_addr(ip, f.get("--port"))?, PathBuf::from(f.require("--backup-dir")?), f.max_strikes()?, f.internal_store_mib()?)),
        Ok(_) => None,
    };
    if network.is_some() {
        if ota_key.is_none() {
            return Err(format!(
                "an Ethernet install needs this scope's OTA key: --ota-key or {OTA_KEY_ENV} (64 hex digits, one per scope, kept private)"
            ));
        }
        recovery::check_network(&net).map_err(|e| format!("--net-ip/--net-gw/--net-mac: {e}"))?;
    }
    let store_mib = if network.is_none() { f.mib("--size-mib", 512)? } else { 0 };
    let pkg_path = f.require("--pkg")?;
    let v = pkg::verify_file(Path::new(pkg_path), &public)?;
    if let Some(want) = reviewed.filter(|want| *want != v.manifest_sha256()) {
        return Err(format!(
            "{pkg_path} is not the release that was reviewed: manifest SHA-256 {} instead of {}",
            hex(&v.manifest_sha256()),
            hex(&want)
        ));
    }
    say(out, format_args!(
        "Verified {pkg_path}: version {}, {} entries, signed by {}, manifest SHA-256 {}",
        shown(&v.manifest().version),
        v.manifest().entries.len(),
        hex(&public),
        hex(&v.manifest_sha256())
    ))?;
    match (target, network) {
        (Ok(dest), _) => {
            if std::fs::symlink_metadata(dest).is_ok_and(|m| !m.is_file()) {
                return Err(format!(
                    "{dest} is not a regular file: write the image to a file, then copy it to the stick with a disk-imaging tool"
                ));
            }
            let inputs = usb_inputs(&v, store_mib, ota_key)?;
            let key_note = if inputs.ota_key.is_some() { "set (the image is written 0600)" } else { "not set" };
            if dry {
                return say(out, format_args!(
                    "Dry run: would write a USB image to {dest} ({store_mib} MiB store) with makepad-jit.elf {} B, std-bundle {} B, makepad.pack {} B{}{}, OTA key {key_note}. Nothing written.",
                    inputs.jit_elf.len(),
                    inputs.std_bundle.len(),
                    inputs.git_pack.len(),
                    inputs.commercial_pack.as_ref().map_or(String::new(), |p| format!(", commercial.pack {} B", p.len())),
                    inputs.kernel.as_ref().map_or(String::new(), |k| format!(", stage2-kernel.img {} B", k.len())),
                ));
            }
            usb_make::build(Path::new(dest), inputs)?;
            say(out, format_args!("Wrote USB image {dest} (OTA key {key_note})"))
        }
        (Err(_), Some((addr, backup_dir, max_strikes, internal_store_mib))) => {
            let recovery_img = network_recovery(&v, net)?;
            let plan = install::InstallPlan { recovery_img, backup_dir, max_strikes, internal_store_mib, dry_run: dry };
            network_install(addr, &plan, out)
        }
        (Err(_), None) => unreachable!("an --ip target always has its network plan"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::store::GitPackExtentHeader;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn run(f: fn(&[String], &mut Vec<u8>) -> Result<()>, list: &[&str]) -> Result<String> {
        let mut out = Vec::new();
        f(&args(list), &mut out).map(|_| String::from_utf8(out).unwrap())
    }

    struct Fixture {
        dir: PathBuf,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("dho900-pkg-cli-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self { dir }
        }
        fn path(&self, name: &str) -> String {
            self.dir.join(name).to_string_lossy().into_owned()
        }
        fn write(&self, name: &str, bytes: &[u8]) -> String {
            std::fs::write(self.dir.join(name), bytes).unwrap();
            self.path(name)
        }
        /// keygen, then pack a package without a recovery image.
        fn package(&self) -> (String, String) {
            run(keygen, &["--out-secret", &self.path("release.key"), "--out-public", &self.path("release.pub")]).unwrap();
            let h = GitPackExtentHeader::new([1; 20], [2; 20], 0, 32, 1072, "refs/heads/work").unwrap();
            let mut git = vec![0; h.total_len().unwrap() as usize];
            h.encode(&mut git).unwrap();
            let std = store_img::encode_std_bundle(&[("core/lib.rs".into(), vec![3; 777])]).unwrap();
            let pkg = self.path("release.mkp-dho900");
            let said = run(pack, &[
                "--out", &pkg, "--sign-key", &self.path("release.key"), "--version", "1.0.0",
                "--jit-elf", &self.write("jit.elf", &entries::test_elf(&[0x5a; 2400])),
                "--std-bundle", &self.write("std.bundle", &std), "--git-pack", &self.write("git.pack", &git),
                "--kernel", &self.write("kernel.Image", &crate::test_kernel(4096)),
                "--notes", "first release\n\x1b[31mred\u{202e}", "--hotload-doc", &self.write("live.md", b"# live"),
            ])
            .unwrap();
            assert!(said.contains("5 entries"), "{said}");
            (pkg, self.path("release.pub"))
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn keygen_writes_a_private_secret_and_never_overwrites() {
        let fx = Fixture::new("keygen");
        let (secret, public) = (fx.path("a.key"), fx.path("a.pub"));
        let said = run(keygen, &["--out-secret", &secret, "--out-public", &public]).unwrap();
        let seed = load_key32(&secret, "secret").unwrap();
        let pubkey = load_key32(&public, "public").unwrap();
        assert_eq!(SigningKey::from_seed(&seed).public_key(), pubkey);
        assert!(said.contains(&hex(&pubkey)) && !said.contains(&hex(&seed)), "the secret is never printed");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&secret).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert!(run(keygen, &["--out-secret", &secret, "--out-public", &fx.path("b.pub")]).unwrap_err().contains("exists"));
        assert!(run(keygen, &["--out-secret", &secret, "--out-public", &secret]).is_err());
        assert!(run(keygen, &["--out-secret", &fx.path("c.key")]).unwrap_err().contains("--out-public is required"));
        // A second key is a different key.
        run(keygen, &["--out-secret", &fx.path("d.key"), "--out-public", &fx.path("d.pub")]).unwrap();
        assert_ne!(load_key32(&fx.path("d.pub"), "public").unwrap(), pubkey);
    }

    #[test]
    fn pack_verify_inspect_and_extract_through_the_cli() {
        let fx = Fixture::new("pack");
        let (pkg, public) = fx.package();
        let said = run(verify_pkg, &[&pkg, "--pubkey", &public, "--extract", &fx.path("out")]).unwrap();
        assert!(said.contains("OK: signature valid") && said.contains("Extracted 5 verified entries"), "{said}");
        assert_eq!(std::fs::read(fx.dir.join("out").join(names::HOTLOAD_DOC)).unwrap(), b"# live");
        let jit = std::fs::read(fx.dir.join("out").join(names::JIT_ELF)).unwrap();
        assert!(makepad_os_core::lz4_boot::is_mkplz4(&jit), "the JIT ELF is stored as MKPLZ401");
        let hex_key = std::fs::read_to_string(&public).unwrap();
        assert!(run(inspect_pkg, &[&pkg, "--pubkey", hex_key.trim()]).unwrap().contains("signature: VALID"));
        let untrusted = run(inspect_pkg, &[&pkg]).unwrap();
        assert!(untrusted.contains("NOT CHECKED") && untrusted.contains("consistent") && untrusted.contains("first release"));
        assert!(untrusted.find("NOT CHECKED") < untrusted.find("first release"), "the warning comes first");
        assert!(untrusted.contains("\\u{1b}[31mred\\u{202e}") && !untrusted.contains('\x1b'), "terminal controls are escaped: {untrusted}");
        assert!(run(verify_pkg, &[&pkg]).unwrap_err().contains("--pubkey"), "verify never passes without a key");
        // A tampered copy fails verify-pkg and shows as broken in inspect-pkg.
        let mut bytes = std::fs::read(&pkg).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x80;
        let bad = fx.write("bad.mkp-dho900", &bytes);
        assert!(run(verify_pkg, &[&bad, "--pubkey", &public]).unwrap_err().contains("SHA-256"));
        assert!(run(inspect_pkg, &[&bad]).unwrap_err().contains("broken"), "a broken package fails inspect");
        // A different key's package does not verify against this public key.
        run(keygen, &["--out-secret", &fx.path("other.key"), "--out-public", &fx.path("other.pub")]).unwrap();
        assert!(run(verify_pkg, &[&pkg, "--pubkey", &fx.path("other.pub")]).unwrap_err().contains("signature"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(fx.path("other.key"), std::fs::Permissions::from_mode(0o644)).unwrap();
            let err = run(pack, &["--out", &fx.path("x.mkp-dho900"), "--sign-key", &fx.path("other.key"), "--version", "1", "--jit-elf", &fx.path("jit.elf"), "--std-bundle", &fx.path("std.bundle"), "--git-pack", &fx.path("git.pack")]).unwrap_err();
            assert!(err.contains("chmod 600"), "{err}");
        }
        assert!(run(pack, &["--out", &fx.path("y.mkp-dho900"), "--sign-key", &fx.path("release.key"), "--version", "1", "--jit-elf", &fx.path("jit.elf"), "--std-bundle", &fx.path("std.bundle"), "--git-pack", &fx.path("jit.elf")]).unwrap_err().contains("not a MakepadOS git pack"));
    }

    #[test]
    fn install_pkg_validates_offline_and_dry_runs_the_usb_stick() {
        let fx = Fixture::new("install");
        let (pkg, public) = fx.package();
        let (pkg, public) = (pkg.as_str(), public.as_str());
        let usb = fx.path("stick.img");
        let usb = usb.as_str();
        let dir = fx.dir.to_string_lossy().into_owned();
        let (key, other_sha) = ("c3".repeat(32), "0".repeat(64));
        let (key, other_sha) = (key.as_str(), other_sha.as_str());
        let v = pkg::verify_file(Path::new(pkg), &load_key32(public, "public").unwrap()).unwrap();
        let sha = hex(&v.manifest_sha256());
        let said = run(install_pkg, &["--pkg", pkg, "--pubkey", public, "--manifest-sha256", &sha, "--usb-out", usb, "--dry-run"]).unwrap();
        assert!(said.contains(&format!("manifest SHA-256 {sha}")), "{said}");
        assert!(said.contains("Dry run: would write") && said.contains("stage2-kernel.img") && said.contains("OTA key not set"), "{said}");
        assert!(!Path::new(usb).exists(), "a dry run writes nothing");
        let refused = [
            (vec!["--pkg", pkg, "--pubkey", public], "exactly one target"),
            (vec!["--pkg", pkg, "--pubkey", public, "--usb-out", usb, "--ip", "192.0.2.10"], "exactly one target"),
            (vec!["--pkg", pkg, "--pubkey", public, "--usb-out", usb, "--backup-dir", "b"], "--ip installs only"),
            (vec!["--pkg", pkg, "--pubkey", public, "--ip", "192.0.2.10", "--size-mib", "600"], "--usb-out only"),
            (vec!["--pkg", pkg, "--pubkey", public, "--ip", "192.0.2.10"], "--backup-dir is required"),
            (vec!["--pkg", pkg, "--pubkey", public, "--ip", "192.0.2.999", "--backup-dir", "b"], "invalid IPv4"),
            (vec!["--pkg", pkg, "--pubkey", public, "--ip", "192.0.2.10", "--backup-dir", "b", "--max-strikes", "9"], "2..=5"),
            (vec!["--pkg", pkg, "--pubkey", public, "--ip", "192.0.2.10", "--backup-dir", "b", "--internal-store-mib", "100"], ">= 1024"),
            (vec!["--pkg", pkg, "--pubkey", public, "--ip", "192.0.2.10", "--backup-dir", "b", "--ota-key", "abc"], "64 hexadecimal"),
            (vec!["--pkg", pkg, "--pubkey", public, "--usb-out", usb, "--size-mib", "64"], "at least 512"),
            (vec!["--pkg", pkg, "--pubkey", public, "--ip", "192.0.2.10", "--backup-dir", "b", "--dry-run"], "needs this scope's OTA key"),
            (vec!["--pkg", pkg, "--pubkey", public, "--ip", "192.0.2.10", "--backup-dir", "b", "--dry-run", "--ota-key", key], "no stage1-recovery.img"),
            (vec!["--pkg", pkg, "--pubkey", public, "--ip", "192.0.2.10", "--backup-dir", "b", "--ota-key", key, "--net-gw", "192.0.2.1"], "--net-ip"),
            (vec!["--pkg", pkg, "--pubkey", public, "--ip", "192.0.2.10", "--backup-dir", "b", "--ota-key", key, "--net-ip", "192.0.2.20"], "A.B.C.D/PREFIX"),
            (vec!["--pkg", pkg, "--pubkey", public, "--usb-out", usb, "--net-ip", "192.0.2.20/24"], "--ip installs only"),
            (vec!["--pkg", pkg, "--pubkey", public, "--usb-out", usb, "--manifest-sha256", "abc"], "64 hex digits"),
            (vec!["--pkg", pkg, "--pubkey", public, "--usb-out", usb, "--manifest-sha256", other_sha], "not the release that was reviewed"),
            (vec!["--pkg", pkg, "--pubkey", public, "--usb-out", &dir], "not a regular file"),
            (vec!["--pkg", pkg, "--usb-out", usb, "--bogus"], "unknown option"),
        ];
        for (list, want) in refused {
            let err = run(install_pkg, &list).err().unwrap_or_else(|| panic!("{list:?} accepted"));
            assert!(err.contains(want), "{list:?}: {err}");
        }
        // The verified package makes a real (small) stick through usb_make; with a key it is 0600.
        usb_make::build(Path::new(usb), usb_inputs(&v, 16, Some(key.to_string())).unwrap()).unwrap();
        assert_eq!(std::fs::metadata(usb).unwrap().len(), 54 << 20);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(usb).unwrap().permissions().mode() & 0o777, 0o600, "the stick image holds the OTA key");
        }
    }

    fn stock_dtb() -> Vec<u8> {
        let mut dtb = Vec::new();
        for n in [0xd00dfeedu32, 72, 56, 72, 40, 17, 16, 0, 0, 16] {
            dtb.extend(n.to_be_bytes());
        }
        dtb.extend([0; 16]);
        for n in [1u32, 0, 2, 9] {
            dtb.extend(n.to_be_bytes());
        }
        dtb
    }

    #[test]
    fn releases_never_carry_an_ota_key_and_installs_personalise_the_recovery() {
        let fx = Fixture::new("recovery");
        fx.package();
        let release = recovery::build(crate::test_kernel(8192), crate::test_kernel(2048), &stock_dtb(), recovery::NetworkOptions::default()).unwrap();
        let key = "d5".repeat(32);
        let keyed = recovery::rekey(&release, recovery::NetworkOptions { ota_key: Some(&key), ..Default::default() }).unwrap();
        let base = |rec: &str, jit: &str| {
            vec![
                "--out".to_string(), fx.path("r.mkp-dho900"), "--sign-key".into(), fx.path("release.key"), "--version".into(), "2.0.0".into(),
                "--recovery".into(), rec.into(), "--jit-elf".into(), jit.into(), "--std-bundle".into(), fx.path("std.bundle"),
                "--git-pack".into(), fx.path("git.pack"),
            ]
        };
        let jit = fx.path("jit.elf");
        let pack_err = |list: Vec<String>| pack(&list, &mut Vec::new()).unwrap_err();
        assert!(pack_err(base(&fx.write("keyed.img", &keyed), &jit)).contains("mkp_ota_key"), "a keyed recovery is never packed");
        let x86 = {
            let mut e = entries::test_elf(&[1; 100]);
            e[18] = 62;
            e
        };
        let release_img = fx.write("release.img", &release);
        assert!(pack_err(base(&release_img, &fx.write("x86.elf", &x86))).contains("not AArch64"));
        let packed = crate::lz4_pack::compress_mkplz4_verified(&entries::test_elf(&[2; 5000])).unwrap();
        assert!(pack_err(base(&release_img, &fx.write("cut.lz4", &packed[..packed.len() - 3]))).contains("MKPLZ401"));
        // A 64-hex --sign-key is a file name, never the key itself.
        let seed_hex = std::fs::read_to_string(fx.path("release.key")).unwrap().trim().to_string();
        let mut list = base(&release_img, &jit);
        list[3] = seed_hex;
        assert!(pack_err(list).contains("--sign-key"));
        pack(&base(&release_img, &fx.write("packed.lz4", &packed)), &mut Vec::new()).unwrap();
        // install-pkg personalises the release's recovery: key and address, nothing else.
        let v = pkg::verify_file(Path::new(&fx.path("r.mkp-dho900")), &load_key32(&fx.path("release.pub"), "public").unwrap()).unwrap();
        let net = recovery::NetworkOptions { ip: Some("192.0.2.30/24"), gw: Some("192.0.2.1"), mac: Some("02:00:00:00:00:30"), ota_key: Some(&key) };
        let img = network_recovery(&v, net).unwrap();
        assert!(recovery::has_ota_key(&img).unwrap() && recovery::is_makepados(&img));
        assert_eq!(bootimg::unpack(&img).unwrap().kernel, bootimg::unpack(&release).unwrap().kernel);
        assert!(network_recovery(&v, recovery::NetworkOptions::default()).unwrap_err().contains("OTA key"));
    }
}
