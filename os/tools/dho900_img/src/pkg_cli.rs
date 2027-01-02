//! The signed release flow: `keygen`, `pack`, `verify-pkg`, `inspect-pkg` and `install-pkg`,
//! and `export-jit-cache`, which takes a store's warm JIT cache for `pack --jit-cache`.
//!
//! Every subcommand that uses a package's contents verifies it first against a trusted public
//! key (`--pubkey`, or `MAKEPAD_DHO900_PUBKEY`), streamed from the file: the Ed25519 signature,
//! then the layout, then every entry's SHA-256. `install-pkg` then reads the entries it uses
//! again from the open file (re-hashed), checks their content (`dho900_pkg::entries`) and hands
//! them to the same `usb_make` and `install` code as `usb-make` and `install`.
//!
//! A release never carries a scope's OTA maintenance key: `pack` refuses a recovery image whose
//! device tree has one, and an Ethernet install personalises the recovery for one scope with the
//! key and the address MakepadOS answers at, both optional: a scope without a key makes its own.
//!
//! `boot-select` switches an installed scope's next boot between MakepadOS and the stock
//! firmware without reinstalling: over ADB while the stock firmware runs, or, from a running
//! MakepadOS back to stock, as a signed OTA `reboot-stock`.

use crate::flags::{adb_addr, Flags};
use crate::{adb_tcp, bootimg, image, install, ota_key::{self, Provisioned}, recovery, store_img, usb_make, wifi_fw, Result};
use dho900_pkg::ed25519::SigningKey;
use crate::store_img::CacheSeed;
use makepad_os_core::jit_manifest::ReleaseQualification;
use dho900_pkg::pkg::{self, names, Compression, Input, Release, VerifiedFile};
use dho900_pkg::{entries, hex, hex_key32, load_key32};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const PUBKEY_ENV: &str = "MAKEPAD_DHO900_PUBKEY";
pub const OTA_KEY_ENV: &str = "MAKEPAD_OTA_KEY";
/// What a provisioning command says when it was given no key.
pub const UNSET_NOTE: &str = "no --ota-key set: the scope will generate its own 6-word key on first boot (view/rotate in System -> Remote)";
/// The variables that hold the operator's OTA key, the first set one counting.
pub const OTA_KEY_ENVS: [&str; 2] = [OTA_KEY_ENV, "MKP_OTA_KEY"];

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

/// Publishes `bytes` at `path` atomically: a reader never sees half a file.
fn publish(path: &Path, bytes: &[u8]) -> Result<()> {
    let temp = path.with_file_name(format!(".dho900-pkg-{}.tmp", std::process::id()));
    write_new(&temp, bytes, false).and_then(|_| {
        std::fs::rename(&temp, path).map_err(|e| {
            let _ = std::fs::remove_file(&temp);
            format!("{}: {e}", path.display())
        })
    })
}

fn qualifications(f: &Flags<'_>) -> Result<Vec<ReleaseQualification>> {
    let Some(path) = f.get("--qualification") else { return Ok(Vec::new()) };
    entries::qualifications(&read(path)?).map_err(|e| format!("{path}: {e}"))
}

#[cfg(unix)]
fn random_seed() -> Result<[u8; 32]> {
    let mut seed = [0u8; 32];
    ota_key::system_random(&mut seed).map_err(|e| format!("keygen: {e}"))?;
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

/// The key a scope is set up with: `--ota-key` (`random` makes one), else the environment's.
pub fn given_key(f: &Flags<'_>) -> Result<Option<Provisioned>> {
    let given = f.get("--ota-key").map(Into::into).or_else(|| ota_key::from_env(OTA_KEY_ENVS));
    given.map(|given| Provisioned::take(&given)).transpose()
}

/// The canonical text of `key`, on its way to a scope: new words are shown, unless this is a
/// `dry` run. Without a key, says what the scope does then.
pub fn provisioning_key(key: Option<Provisioned>, dry: bool, out: &mut impl Write) -> Result<Option<String>> {
    let Some(key) = key else {
        say(out, format_args!("{UNSET_NOTE}"))?;
        return Ok(None);
    };
    if !dry { key.announce(out)?; }
    Ok(Some(key.text.as_str().to_owned()))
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
            "--commercial-pack", "--notes", "--min-recovery", "--hotload-doc", "--jit-cache", "--warm-store", "--qualification",
            "--web-client",
        ],
        &["--pool", "--strict"],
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
    if let Some(path) = f.get("--web-client") {
        let clients = store_img::read_web_clients(Path::new(path))?;
        for (key, data) in entries::web_client_files(&clients)? { say(out, format_args!("Web client {key}: {} bytes", data.len()))?; }
        inputs.push(entry(names::WEB_CLIENTS, clients, Compression::None));
    }
    let strict = f.get("--strict").is_some();
    let pooled = strict || f.get("--pool").is_some();
    let receipts = qualifications(&f)?;
    let seed = if let Some(path) = f.get("--warm-store") {
        if f.get("--jit-cache").is_some() { return Err("use only one of --warm-store and --jit-cache".into()); }
        let store = Path::new(path);
        Some(if pooled {
            CacheSeed::Pool(store_img::export_pool(store, &receipts, Some(&inputs)).map_err(|e| format!("--warm-store {path}: {e}"))?)
        } else {
            CacheSeed::CodeDb(store_img::export_codedb(store, Some(&inputs)).map_err(|e| format!("--warm-store {path}: {e}"))?)
        })
    } else if let Some(path) = f.get("--jit-cache") {
        Some(CacheSeed::decode(read(path)?, &receipts, strict).map_err(|e| format!("--jit-cache {path}: {e}"))?)
    } else { None };
    match seed {
        Some(CacheSeed::Pool(pool)) => {
            let data = |name| inputs.iter().find(|i| i.name == name).map(|i| i.data.as_slice());
            pool.check_inputs(data(names::JIT_ELF).ok_or("missing JIT")?, data(names::STD_BUNDLE).ok_or("missing std")?,
                data(names::GIT_PACK).ok_or("missing git pack")?, data(names::COMMERCIAL_PACK))?;
            say(out, format_args!("Verified {}", pool.summary()))?;
            inputs.push(entry(names::JIT_CACHE, pool.into_bytes(), Compression::None));
            if let Some(path) = f.get("--qualification") { inputs.push(entry(names::QUALIFICATION, read(path)?, Compression::None)); }
        }
        _ if pooled => return Err("--pool and --strict require an MKPPOOL3 archive from --jit-cache or --warm-store".into()),
        _ if !receipts.is_empty() => return Err("--qualification requires an MKPPOOL3 archive".into()),
        Some(CacheSeed::CodeDb(db)) => {
            say(out, format_args!("Warm JIT cache: {} /cache keys, {} bytes", db.len(), db.value_bytes()))?;
            inputs.push(entry(names::JIT_CACHE, db.bytes().to_vec(), Compression::None));
        }
        None => {}
    }
    let bytes = pkg::pack(&release, &inputs, &key)?;
    publish(&out_path, &bytes)?;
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
    let f = Flags::parse(rest, &["--pubkey", "--extract"], &["--strict"])?;
    let public = public_key(&f)?.ok_or(format!("verify-pkg needs --pubkey HEX|PATH (or {PUBKEY_ENV})"))?;
    let v = pkg::verify_file(Path::new(path), &public)?;
    if let Some(pool) = entries::verified_pool(&v, f.get("--strict").is_some())? {
        say(out, format_args!("Verified {}", pool.summary()))?;
    }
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
            if let Some(pool) = entries::verified_pool(&v, false)? {
                say(out, format_args!("Verified {}", pool.summary()))?;
            }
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

/// `export-jit-cache --store IMAGE --out FILE`: the warm JIT cache of a store image (an internal
/// `makepad_store.img` or a `usb-make` stick image) for `pack --jit-cache`.
pub fn export_jit_cache(args: &[String], out: &mut impl Write) -> Result<()> {
    let f = Flags::parse(args, &["--store", "--out", "--qualification"], &["--pool"])?;
    let (store, out_path) = (f.require("--store")?, PathBuf::from(f.require("--out")?));
    if f.get("--pool").is_some() {
        let pool = store_img::export_pool(Path::new(store), &qualifications(&f)?, None)?;
        publish(&out_path, pool.bytes())?;
        return say(out, format_args!("Wrote {} from {store}: {}", out_path.display(), pool.summary()));
    }
    if f.get("--qualification").is_some() { return Err("--qualification requires --pool".into()); }
    let db = store_img::export_codedb(Path::new(store), None)?;
    publish(&out_path, db.bytes())?;
    say(out, format_args!("Wrote {}: {} /cache keys, {} bytes from {store}", out_path.display(), db.len(), db.value_bytes()))
}

/// `export-cohort --store IMAGE [--out DIR]`: the startup cohorts a reference boot recorded, into
/// the folder `jit-prewarm --cache-dir target/jit-prewarm` reads for the scope's partition, so the
/// next pool links that boot's interactive closure before the first frame. Reads only.
pub fn export_cohort(args: &[String], out: &mut impl Write) -> Result<()> {
    let f = Flags::parse(args, &["--store", "--out"], &[])?;
    let store = f.require("--store")?;
    let dir = f.get("--out").map_or_else(|| Path::new("target/jit-prewarm").join(entries::RIGOL_TARGET.tag()).join("startup"), PathBuf::from);
    let cohorts = store_img::export_cohorts(Path::new(store))?;
    if cohorts.is_empty() { return Err(format!("{store} holds no startup cohort: run the app on it first")); }
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for (name, bytes) in &cohorts { publish(&dir.join(name), bytes)?; }
    say(out, format_args!("Wrote {} startup cohorts from {store} to {}", cohorts.len(), dir.display()))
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

/// The `usb_make` inputs from a verified package: a stick's store, or an internal store's seed.
pub fn usb_inputs(v: &VerifiedFile, store_mib: u64, ota_key: Option<String>) -> Result<usb_make::UsbInputs> {
    checked_usb_inputs(v, store_mib, ota_key, false)
}

fn checked_usb_inputs(v: &VerifiedFile, store_mib: u64, ota_key: Option<String>, strict: bool) -> Result<usb_make::UsbInputs> {
    let why = "it cannot fill a MakepadOS store";
    let jit_elf = need(v, names::JIT_ELF, why)?;
    let std_bundle = need(v, names::STD_BUNDLE, why)?;
    let git_pack = need(v, names::GIT_PACK, why)?;
    let commercial_pack = optional(v, names::COMMERCIAL_PACK)?;
    let receipts = entries::verified_receipts(v)?;
    let jit_cache = v.read_entry(names::JIT_CACHE)?.map(|bytes| CacheSeed::decode(bytes, &receipts, strict))
        .transpose().map_err(|e| format!("{}: {e}", names::JIT_CACHE))?;
    if let Some(CacheSeed::Pool(pool)) = &jit_cache {
        pool.check_inputs(&jit_elf, &std_bundle, &git_pack, commercial_pack.as_deref())?;
    } else if strict {
        return Err("strict release requires an MKPPOOL3 archive".into());
    }
    Ok(usb_make::UsbInputs {
        store_mib, jit_elf, std_bundle, git_pack, commercial_pack,
        kernel: optional(v, names::KERNEL)?,
        ota_key,
        compress_jit: true,
        jit_cache,
        slabs: None,
        web_clients: optional(v, names::WEB_CLIENTS)?,
        wifi_fw: None,
    })
}

/// A store's inputs, `store_mib` MiB or (`None`) 2048 MiB or what the package needs, whichever
/// is larger. A stick and an Ethernet install's internal store are filled alike, `ota_key` included.
fn sized_store_inputs(v: &VerifiedFile, store_mib: Option<u64>, ota_key: Option<String>, strict: bool, wifi_fw: Option<wifi_fw::WifiFirmware>) -> Result<usb_make::UsbInputs> {
    let mut inputs = checked_usb_inputs(v, 0, ota_key, strict)?;
    inputs.wifi_fw = wifi_fw;
    inputs.store_mib = store_mib.unwrap_or_else(|| inputs.min_store_mib().max(2048));
    Ok(inputs)
}

/// The recovery image an Ethernet install flashes: the package's, personalised for this scope
/// with its OTA key and the address MakepadOS answers at, where given.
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

/// How `boot-select` reaches the scope, decided offline from its flags.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BootSelectPlan {
    /// The scope runs its stock firmware: the boot selector is switched over ADB.
    Adb { addr: SocketAddr, target: install::BootTarget, dry_run: bool },
    /// The scope runs MakepadOS: it is asked over the signed OTA link to revert to stock
    /// (`ota reboot-stock`); a dry run only pings it (unsigned, read-only).
    Ota { ip: String, dry_run: bool },
}

/// `boot-select`'s flags to a plan, refusing what cannot run before any network I/O.
/// `ota_key` is the environment's: the live OTA path needs it.
pub fn plan_boot_select(args: &[String], ota_key: Option<&str>) -> Result<BootSelectPlan> {
    let f = Flags::parse(args, &["--ip", "--port", "--target", "--from"], &["--dry-run"])?;
    let ip = f.require("--ip")?;
    let target = f.get("--target").and_then(install::BootTarget::parse).ok_or("--target must be makepados or stock")?;
    let dry_run = f.get("--dry-run").is_some();
    match f.get("--from").unwrap_or("stock") {
        "stock" => Ok(BootSelectPlan::Adb { addr: adb_addr(ip, f.get("--port"))?, target, dry_run }),
        "makepados" => {
            if target == install::BootTarget::MakepadOs {
                return Err("the scope already runs MakepadOS: `dho900-img ota reboot <ip>` warm-restarts it".into());
            }
            if f.get("--port").is_some() {
                return Err("--port is the stock firmware's ADB port: it does not apply with --from makepados".into());
            }
            ip.parse::<std::net::Ipv4Addr>().map_err(|_| format!("invalid IPv4 address {ip:?}"))?;
            if !dry_run && !ota_key.is_some_and(makepad_os_core::ota_phrase::is_valid_ota_key_text) {
                return Err(format!(
                    "switching a running MakepadOS to stock is a signed OTA request: set {OTA_KEY_ENV} to this scope's key, {}", ota_key::EXPECTED
                ));
            }
            Ok(BootSelectPlan::Ota { ip: ip.to_string(), dry_run })
        }
        _ => Err("--from must be stock (the scope runs its stock firmware) or makepados".into()),
    }
}

/// `dho900-img boot-select`: switch an installed scope between MakepadOS and the stock firmware.
pub fn boot_select(args: &[String], out: &mut impl Write) -> Result<()> {
    match plan_boot_select(args, ota_key::from_env(OTA_KEY_ENVS).as_deref().and_then(|k| k.to_str()))? {
        BootSelectPlan::Adb { addr, target, dry_run } => {
            let mut adb = adb_tcp::AdbClient::connect(addr, Duration::from_secs(60)).map_err(|e| e.to_string())?;
            let s = install::run_boot_select(&mut adb, target, dry_run).map_err(|e| e.to_string())?;
            say(out, format_args!("{}", boot_select_line(&s)))
        }
        BootSelectPlan::Ota { ip, dry_run: true } => {
            crate::ota::run(&["ping".to_string(), ip.clone()], out)?;
            say(out, format_args!(
                "Dry run: MakepadOS answers at {ip}; would send a signed OTA reboot-stock (boot selector MKPB -> KRNL, strikes reset, recovery kept). Nothing sent."
            ))
        }
        BootSelectPlan::Ota { ip, dry_run: false } => {
            crate::ota::run(&["reboot-stock".to_string(), ip.clone()], out)?;
            say(out, format_args!(
                "Boot selector set to KRNL (stock Rigol firmware) by MakepadOS at {ip}; strikes reset; recovery kept; restarting into the stock firmware"
            ))
        }
    }
}

/// The last line `boot-select` prints over ADB (the installer shows it).
pub fn boot_select_line(s: &install::BootSelectSummary) -> String {
    let (magic, name) = (String::from_utf8_lossy(&s.target.magic()).into_owned(), s.target.label());
    let loader = s.recovery_sha256.as_deref().map_or(String::new(), |h| format!(", MakepadOS loader in recovery SHA-256 {h}"));
    match (s.dry_run, s.flipped) {
        (true, true) => format!(
            "Dry-run OK: verified PARM, backup KRNL interlock{loader}; would flip boot {} -> {magic} ({name}) and reset strikes. Nothing written to the scope",
            String::from_utf8_lossy(&s.before)
        ),
        (true, false) => format!("Dry-run OK: verified PARM, backup KRNL interlock{loader}; boot already {magic} ({name}): would reset strikes. Nothing written to the scope"),
        (false, true) => format!("Boot selector set to {magic} ({name}); strikes reset; clean Android reboot triggered"),
        (false, false) => format!("Boot selector already {magic} ({name}); strikes reset; clean Android reboot triggered"),
    }
}

pub fn install_pkg(args: &[String], out: &mut impl Write) -> Result<()> {
    let f = Flags::parse(
        args,
        &[
            "--pkg", "--pubkey", "--manifest-sha256", "--usb-out", "--size-mib", "--ip", "--port", "--backup-dir", "--ota-key",
            "--max-strikes", "--internal-store-mib", "--net-ip", "--net-gw", "--net-mac", "--wifi-fw-dir",
        ],
        &["--dry-run", "--strict", "--fetch-wifi-fw"],
    )?;
    let strict = f.get("--strict").is_some();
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
        _ => return Err("choose exactly one target: --usb-out IMAGE or --ip IP --backup-dir DIR".into()),
    };
    // Everything that can be refused offline is refused before the package is even read.
    let ota_key = given_key(&f)?;
    let public = public_key(&f)?.ok_or(format!("install-pkg needs --pubkey HEX|PATH (or {PUBKEY_ENV})"))?;
    let reviewed = match f.get("--manifest-sha256") {
        Some(h) => Some(hex_key32(h).ok_or("--manifest-sha256 must be 64 hex digits")?),
        None => None,
    };
    let net = recovery::NetworkOptions { ip: f.get("--net-ip"), gw: f.get("--net-gw"), mac: f.get("--net-mac"), ota_key: None };
    // The internal store: `auto` sizes it as a stick's store, else 0 (none) or a fixed size.
    let internal_store = match f.get("--internal-store-mib") {
        Some("auto") => None,
        _ => Some(f.internal_store_mib().map_err(|_| "--internal-store-mib must be auto, 0 or >= 1024".to_string())?),
    };
    let network = match target {
        Err(ip) => Some((adb_addr(ip, f.get("--port"))?, PathBuf::from(f.require("--backup-dir")?), f.max_strikes()?, internal_store)),
        Ok(_) => None,
    };
    let wifi_fw = wifi_fw::Source::from_flags(&f)?;
    if wifi_fw.is_some() && matches!(network, Some((_, _, _, Some(0)))) {
        return Err("the Wi-Fi firmware goes into a store: add --internal-store-mib auto, or put it on an installed scope with ota put-wifi-fw".into());
    }
    if network.is_some() {
        recovery::check_network(&net).map_err(|e| format!("--net-ip/--net-gw/--net-mac: {e}"))?;
    }
    // The stick store: --size-mib, else 2048 MiB or what a large warm JIT cache needs.
    let store_mib = match (&network, f.get("--size-mib")) {
        (None, Some(_)) => Some(f.mib("--size-mib", 512)?),
        _ => None,
    };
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
    if let Ok(dest) = target {
        if std::fs::symlink_metadata(dest).is_ok_and(|m| !m.is_file()) {
            return Err(format!(
                "{dest} is not a regular file: write the image to a file, then copy it to the stick with a disk-imaging tool"
            ));
        }
    }
    let wifi_fw = wifi_fw.map(|source| source.load(out)).transpose()?;
    let ota_key = provisioning_key(ota_key, dry, out)?;
    let net = recovery::NetworkOptions { ota_key: ota_key.as_deref(), ..net };
    match (target, network) {
        (Ok(dest), _) => {
            let inputs = sized_store_inputs(&v, store_mib, ota_key, strict, wifi_fw)?;
            let store_mib = inputs.store_mib;
            let key_note = if inputs.ota_key.is_some() { "set (the image is written 0600)" } else { "not set" };
            if dry {
                inputs.disk_len()?;
                return say(out, format_args!(
                    "Dry run: would write a USB image to {dest} ({store_mib} MiB store) with makepad-jit.elf {} B, std-bundle {} B, makepad.pack {} B{}{}{}{}{}, OTA key {key_note}. Nothing written.",
                    inputs.jit_elf.len(),
                    inputs.std_bundle.len(),
                    inputs.git_pack.len(),
                    inputs.commercial_pack.as_ref().map_or(String::new(), |p| format!(", commercial.pack {} B", p.len())),
                    inputs.kernel.as_ref().map_or(String::new(), |k| format!(", stage2-kernel.img {} B", k.len())),
                    inputs.jit_cache.as_ref().map_or(String::new(), |c| format!(", warm JIT cache ({})", c.summary())),
                    inputs.web_clients.as_ref().map_or(String::new(), |w| format!(", web clients {} B", w.len())),
                    inputs.wifi_fw.as_ref().map_or(String::new(), |w| format!(", Wi-Fi firmware {} B", w.len())),
                ));
            }
            if let Some(CacheSeed::Pool(pool)) = &inputs.jit_cache {
                say(out, format_args!("Seeding USB store with {}", pool.summary()))?;
            }
            usb_make::build(Path::new(dest), inputs)?;
            say(out, format_args!("Wrote USB image {dest} (OTA key {key_note})"))
        }
        (Err(_), Some((addr, backup_dir, max_strikes, internal_store))) => {
            let recovery_img = network_recovery(&v, net)?;
            let (internal_store_mib, internal_store_seed) = match internal_store {
                Some(0) => {
                    if let Some(pool) = entries::verified_pool(&v, strict)? {
                        say(out, format_args!("Recovery only. {} will not be seeded.", pool.summary()))?;
                    }
                    say(out, format_args!("{}", if ota_key.is_some() {
                        "A MakepadOS store already on the scope keeps its own /etc/ota.key, which counts before this key."
                    } else {
                        "The scope generates its key once it has a store: --internal-store-mib auto, or a stick."
                    }))?;
                    (0, None)
                }
                want => {
                    let inputs = sized_store_inputs(&v, want.map(u64::from), ota_key.clone(), strict, wifi_fw)?;
                    let mib = u32::try_from(inputs.store_mib).map_err(|_| format!("an internal store of {} MiB is too large", inputs.store_mib))?;
                    let seed = install::InternalStoreSeed::new(inputs).map_err(|e| format!("--internal-store-mib {mib}: {e}"))?;
                    say(out, format_args!(
                        "Internal store {mib} MiB laid out{} ({} bytes to upload): {}",
                        if ota_key.is_some() { " with the OTA key" } else { "" },
                        seed.upload_bytes(),
                        seed.manifest().trim_end().replace("\r\n", "; ")
                    ))?;
                    (mib, Some(seed))
                }
            };
            let plan = install::InstallPlan { recovery_img, backup_dir, max_strikes, internal_store_mib, internal_store_seed, dry_run: dry };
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
            (vec!["--pkg", pkg, "--pubkey", public, "--ip", "192.0.2.10", "--backup-dir", "b", "--internal-store-mib", "Auto"], "auto, 0 or >= 1024"),
            (vec!["--pkg", pkg, "--pubkey", public, "--usb-out", usb, "--internal-store-mib", "auto"], "--ip installs only"),
            (vec!["--pkg", pkg, "--pubkey", public, "--ip", "192.0.2.10", "--backup-dir", "b", "--internal-store-mib", "auto", "--dry-run", "--ota-key", key], "no stage1-recovery.img"),
            (vec!["--pkg", pkg, "--pubkey", public, "--ip", "192.0.2.10", "--backup-dir", "b", "--ota-key", "abc"], "64 hexadecimal"),
            (vec!["--pkg", pkg, "--pubkey", public, "--usb-out", usb, "--ota-key", "abacus ability above"], "six words"),
            (vec!["--pkg", pkg, "--pubkey", public, "--usb-out", usb, "--size-mib", "64"], "at least 512"),
            (vec!["--pkg", pkg, "--pubkey", public, "--ip", "192.0.2.10", "--backup-dir", "b", "--dry-run"], "no stage1-recovery.img"),
            (vec!["--pkg", pkg, "--pubkey", public, "--ip", "192.0.2.10", "--backup-dir", "b", "--dry-run", "--ota-key", key], "no stage1-recovery.img"),
            (vec!["--pkg", pkg, "--pubkey", public, "--ip", "192.0.2.10", "--backup-dir", "b", "--ota-key", key, "--net-gw", "192.0.2.1"], "--net-ip"),
            (vec!["--pkg", pkg, "--pubkey", public, "--ip", "192.0.2.10", "--backup-dir", "b", "--ota-key", key, "--net-ip", "192.0.2.20"], "A.B.C.D/PREFIX"),
            (vec!["--pkg", pkg, "--pubkey", public, "--usb-out", usb, "--net-ip", "192.0.2.20/24"], "--ip installs only"),
            (vec!["--pkg", pkg, "--pubkey", public, "--usb-out", usb, "--manifest-sha256", "abc"], "64 hex digits"),
            (vec!["--pkg", pkg, "--pubkey", public, "--usb-out", usb, "--manifest-sha256", other_sha], "not the release that was reviewed"),
            (vec!["--pkg", pkg, "--pubkey", public, "--usb-out", &dir], "not a regular file"),
            (vec!["--pkg", pkg, "--usb-out", usb, "--bogus"], "unknown option"),
            (vec!["--pkg", pkg, "--pubkey", public, "--usb-out", usb, "--wifi-fw-dir", &dir, "--fetch-wifi-fw"], "not both"),
            (vec!["--pkg", pkg, "--pubkey", public, "--usb-out", usb, "--wifi-fw-dir", &dir], "rtw8822b_fw.bin"),
            (vec!["--pkg", pkg, "--pubkey", public, "--ip", "192.0.2.10", "--backup-dir", "b", "--fetch-wifi-fw"], "goes into a store"),
        ];
        for (list, want) in refused {
            let err = run(install_pkg, &list).err().unwrap_or_else(|| panic!("{list:?} accepted"));
            assert!(err.contains(want), "{list:?}: {err}");
        }
        // The Wi-Fi adapter's files, from a folder: checked before anything is written.
        let wifi = fx.path("wifi");
        let made = args(&["fetch", "--out-dir", &wifi, "--fw-file", &fx.write("fw", &wifi_fw::tests::test_fw(false)), "--table-file", &fx.write("table.c", wifi_fw::tests::TABLES.as_bytes()), "--chip-file", &fx.write("chip.c", wifi_fw::tests::chip_source().as_bytes())]);
        wifi_fw::run(&made, &mut std::io::sink()).unwrap();
        let list = ["--pkg", pkg, "--pubkey", public, "--usb-out", usb, "--dry-run", "--wifi-fw-dir", &wifi];
        let with_wifi = run(install_pkg, &list).unwrap();
        assert!(with_wifi.contains("rtw8822b_phy.bin: ") && with_wifi.contains(", Wi-Fi firmware "), "{with_wifi}");
        assert!(!said.contains("Wi-Fi"), "only when asked for");
        // Without a key the scope makes its own; `random` shows one, and only when it is used.
        assert!(said.contains(UNSET_NOTE), "{said}");
        #[cfg(unix)]
        {
            let list = ["--pkg", pkg, "--pubkey", public, "--usb-out", usb, "--ota-key", "random", "--dry-run"];
            let said = run(install_pkg, &list).unwrap();
            assert!(said.contains("OTA key set") && !said.contains("New OTA key") && !said.contains(UNSET_NOTE), "{said}");
            let mut said = Vec::new();
            let list = args(&list[6..8]);
            let made = provisioning_key(given_key(&Flags::parse(&list, &["--ota-key"], &[]).unwrap()).unwrap(), false, &mut said).unwrap().unwrap();
            assert_eq!(String::from_utf8(said).unwrap().matches(&made).count(), 1);
        }
        // An Ethernet install's internal store is sized and filled as a stick's, OTA key included.
        let auto = sized_store_inputs(&v, None, Some(key.to_string()), false, None).unwrap();
        assert_eq!((auto.store_mib, auto.ota_key.as_deref()), (2048, Some(key)));
        let seed = install::InternalStoreSeed::new(auto).unwrap();
        assert!(seed.manifest().contains("store_mib=2048") && !seed.manifest().contains(key), "{}", seed.manifest());
        assert_eq!(sized_store_inputs(&v, Some(1024), None, false, None).unwrap().store_mib, 1024);
        // The verified package makes a real (small) stick through usb_make; with a key it is 0600.
        usb_make::build(Path::new(usb), usb_inputs(&v, 16, Some(key.to_string())).unwrap()).unwrap();
        assert_eq!(std::fs::metadata(usb).unwrap().len(), 54 << 20);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(usb).unwrap().permissions().mode() & 0o777, 0o600, "the stick image holds the OTA key");
        }
    }

    #[test]
    fn boot_select_plans_offline_and_refuses_before_any_network_io() {
        use install::BootTarget;
        let key = "c3".repeat(32);
        let plan = |list: &[&str], key: Option<&str>| plan_boot_select(&args(list), key);
        assert_eq!(
            plan(&["--ip", "192.0.2.10", "--target", "makepados"], None).unwrap(),
            BootSelectPlan::Adb { addr: "192.0.2.10:55555".parse().unwrap(), target: BootTarget::MakepadOs, dry_run: false }
        );
        assert_eq!(
            plan(&["--ip", "192.0.2.10", "--target", "stock", "--port", "5555", "--from", "stock", "--dry-run"], None).unwrap(),
            BootSelectPlan::Adb { addr: "192.0.2.10:5555".parse().unwrap(), target: BootTarget::Stock, dry_run: true }
        );
        assert_eq!(
            plan(&["--ip", "192.0.2.10", "--target", "stock", "--from", "makepados"], Some(&key)).unwrap(),
            BootSelectPlan::Ota { ip: "192.0.2.10".into(), dry_run: false }
        );
        assert_eq!(
            plan(&["--ip", "192.0.2.10", "--target", "stock", "--from", "makepados", "--dry-run"], None).unwrap(),
            BootSelectPlan::Ota { ip: "192.0.2.10".into(), dry_run: true },
            "a dry run only pings, which needs no key"
        );
        assert!(plan(&["--ip", "192.0.2.10", "--target", "stock", "--from", "makepados"], Some("Abacus ability above absorb zoology zucchini")).is_ok());
        let refused = [
            (vec!["--target", "stock"], None, "--ip is required"),
            (vec!["--ip", "192.0.2.10"], None, "makepados or stock"),
            (vec!["--ip", "192.0.2.10", "--target", "android"], None, "makepados or stock"),
            (vec!["--ip", "192.0.2.999", "--target", "stock"], None, "invalid IPv4"),
            (vec!["--ip", "192.0.2.10", "--target", "stock", "--port", "x"], None, "valid TCP port"),
            (vec!["--ip", "192.0.2.10", "--target", "stock", "--from", "linux"], None, "--from must be"),
            (vec!["--ip", "192.0.2.10", "--target", "makepados", "--from", "makepados"], Some(key.as_str()), "already runs MakepadOS"),
            (vec!["--ip", "192.0.2.10", "--target", "stock", "--from", "makepados", "--port", "55555"], Some(key.as_str()), "does not apply"),
            (vec!["--ip", "192.0.2.10", "--target", "stock", "--from", "makepados"], None, "MAKEPAD_OTA_KEY"),
            (vec!["--ip", "192.0.2.10", "--target", "stock", "--from", "makepados"], Some("abc"), "MAKEPAD_OTA_KEY"),
            (vec!["--ip", "nope", "--target", "stock", "--from", "makepados"], Some(key.as_str()), "invalid IPv4"),
            (vec!["--ip", "192.0.2.10", "--target", "stock", "--key", "x"], None, "unknown option --key"),
        ];
        for (list, key, want) in refused {
            let err = plan(&list, key).err().unwrap_or_else(|| panic!("{list:?} accepted"));
            assert!(err.contains(want), "{list:?}: {err}");
            assert!(!err.contains(&"c3".repeat(32)), "the key never appears in an error");
        }
        // The installer shows the last line: what changed, or what a dry run would change.
        let summary = |target, before: &[u8; 4], flipped, dry_run| install::BootSelectSummary {
            target,
            before: *before,
            flipped,
            recovery_sha256: (target == BootTarget::MakepadOs).then(|| "ab".repeat(32)),
            dry_run,
        };
        assert_eq!(
            boot_select_line(&summary(BootTarget::MakepadOs, b"KRNL", true, false)),
            "Boot selector set to MKPB (MakepadOS); strikes reset; clean Android reboot triggered"
        );
        assert_eq!(
            boot_select_line(&summary(BootTarget::Stock, b"MKPB", true, false)),
            "Boot selector set to KRNL (the stock Rigol firmware); strikes reset; clean Android reboot triggered"
        );
        assert!(boot_select_line(&summary(BootTarget::Stock, b"KRNL", false, false)).starts_with("Boot selector already KRNL"));
        let dry = boot_select_line(&summary(BootTarget::MakepadOs, b"KRNL", true, true));
        assert!(dry.starts_with("Dry-run OK") && dry.contains("would flip boot KRNL -> MKPB") && dry.contains(&"ab".repeat(32)) && dry.ends_with("Nothing written to the scope"), "{dry}");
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
        let unkeyed = network_recovery(&v, recovery::NetworkOptions { ota_key: None, ..net }).unwrap();
        assert!(!recovery::has_ota_key(&unkeyed).unwrap() && recovery::is_makepados(&unkeyed), "the scope makes its own key");
    }

    #[test]
    fn a_web_client_folder_rides_a_package_into_the_store() {
        let fx = Fixture::new("web-client");
        let (_, public) = fx.package();
        let dir = fx.dir.join("clients");
        std::fs::create_dir_all(dir.join("app")).unwrap();
        std::fs::write(dir.join("app/app.mtwb.br"), [6; 9000]).unwrap();
        let (pkg, clients) = (fx.path("web.mkp-dho900"), dir.to_string_lossy().into_owned());
        let pack_it = || run(pack, &["--out", &pkg, "--sign-key", &fx.path("release.key"), "--version", "1.1.0", "--jit-elf", &fx.path("jit.elf"),
            "--std-bundle", &fx.path("std.bundle"), "--git-pack", &fx.path("git.pack"), "--web-client", &clients]);
        assert!(pack_it().unwrap_err().contains("no .meta.json"), "a folder without its manifest is no client");
        std::fs::write(dir.join("app/app.meta.json"), b"{}").unwrap();
        assert!(pack_it().unwrap().contains("Web client /cache/wasm/app/app.mtwb.br: 9000 bytes"));
        let v = pkg::verify_file(Path::new(&pkg), &load_key32(&public, "public").unwrap()).unwrap();
        let bytes = v.read_entry(names::WEB_CLIENTS).unwrap().unwrap();
        let keys: Vec<_> = entries::web_client_files(&bytes).unwrap().into_iter().map(|(key, _)| key).collect();
        assert_eq!(keys, ["/cache/wasm/app/app.mtwb.br", "/cache/wasm/app/app.meta.json"], "the manifest goes in last");
        let disk = store_img::MemDisk::new(64 * 256);
        let (device, version) = usb_make::populate_boot_store(disk, usb_inputs(&v, 64, None).unwrap()).unwrap();
        assert!(version.contains("/cache/wasm keys=2 bytes=9002"), "{version}");
        let mut ws = vec![0; makepad_os_core::store::workspace_len(64 * 256)];
        let mut store = makepad_os_core::store::Store::mount(device, &mut ws).unwrap();
        let mut out = vec![0; 9000];
        assert_eq!((store.get_kv(b"/cache/wasm/app/app.mtwb.br", &mut out).unwrap(), &out[..]), (9000, &[6; 9000][..]));
        let bad = store_img::encode_std_bundle(&[("../sys/x.meta.json".into(), vec![1])]).unwrap();
        assert!(entries::check_entry(names::WEB_CLIENTS, &bad).is_err());
    }

    #[test]
    fn a_warm_jit_cache_rides_pack_verify_and_install_pkg_onto_the_stick_and_exports_back() {
        use dho900_pkg::jit_cache::CodeDb;
        let fx = Fixture::new("jit-cache");
        let (_, public) = fx.package();
        let (seal, other) = ("ab".repeat(32), "cd".repeat(32));
        let bundle = CodeDb::encode(&[
            (format!("/cache/codedb/{seal}/{seal}.meta"), vec![8; 30_000]),
            (format!("/cache/codedb/{seal}/{other}.meta"), vec![9; 5000]),
            (format!("/cache/codedb/{seal}/root"), vec![7; 192]),
        ]).unwrap();
        let cache = fx.write("jit-cache.pack", &bundle);
        let pkg = fx.path("warm.mkp-dho900");
        let pack_with = |cache: &str| {
            run(pack, &[
                "--out", &pkg, "--sign-key", &fx.path("release.key"), "--version", "1.1.0", "--jit-elf", &fx.path("jit.elf"),
                "--std-bundle", &fx.path("std.bundle"), "--git-pack", &fx.path("git.pack"), "--jit-cache", cache,
            ])
        };
        let retired = store_img::encode_std_bundle(&[("jit_code_snap.bin".into(), vec![9; 100])]).unwrap();
        assert!(pack_with(&fx.write("old.pack", &retired)).unwrap_err().contains("not a CodeDB file"));
        assert!(pack_with(&fx.write("v2.pack", b"MKPJCP02")).unwrap_err().contains("--jit-cache"));
        let said = pack_with(&cache).unwrap();
        assert!(said.contains("3 /cache keys, 35192 bytes") && said.contains("4 entries"), "{said}");
        assert!(run(verify_pkg, &[&pkg, "--pubkey", &public]).unwrap().contains(names::JIT_CACHE));
        let usb = fx.path("warm-stick.img");
        let dry = run(install_pkg, &["--pkg", &pkg, "--pubkey", &public, "--usb-out", &usb, "--dry-run"]).unwrap();
        assert!(dry.contains("(2048 MiB store)") && dry.contains("warm JIT cache (3 /cache keys, 35192 bytes)"), "{dry}");
        run(install_pkg, &["--pkg", &pkg, "--pubkey", &public, "--usb-out", &usb, "--size-mib", "512"]).unwrap();
        let exported = fx.path("exported.pack");
        assert!(run(export_jit_cache, &["--store", &usb, "--out", &exported]).unwrap().contains("3 /cache keys, 35192 bytes"));
        assert_eq!(std::fs::read(&exported).unwrap(), bundle, "the stick's /cache is the packed cache");
        let repacked = fx.path("from-reference.mkp-dho900");
        let from_store = |jit: &str, git: &str, extra: &[&str]| {
            let key = fx.path("release.key");
            let std = fx.path("std.bundle");
            let mut args = vec!["--out", &repacked, "--sign-key", &key, "--version", "1.1.1",
                "--jit-elf", jit, "--std-bundle", &std, "--git-pack", git, "--warm-store", &usb];
            args.extend_from_slice(extra);
            run(pack, &args)
        };
        let (jit, git) = (fx.path("jit.elf"), fx.path("git.pack"));
        assert!(from_store(&jit, &git, &["--jit-cache", &cache]).unwrap_err().contains("only one"));
        let other_jit = fx.write("other.elf", &entries::test_elf(&[0x5b; 2400]));
        assert!(from_store(&other_jit, &git, &[]).unwrap_err().contains("different JIT"));
        let mut sparse = std::fs::read(&git).unwrap();
        *sparse.last_mut().unwrap() ^= 1;
        assert!(from_store(&jit, &fx.write("sparse.pack", &sparse), &[]).unwrap_err().contains("different"));
        assert!(from_store(&jit, &git, &["--commercial-pack", &git]).unwrap_err().contains("different"));
        assert!(!Path::new(&repacked).exists());
        assert!(from_store(&jit, &git, &[]).unwrap().contains("3 /cache keys, 35192 bytes"));
        let checked = pkg::verify_file(Path::new(&repacked), &load_key32(&public, "public").unwrap()).unwrap();
        let bytes = checked.read_entry(names::JIT_CACHE).unwrap().unwrap();
        assert_eq!(bytes, bundle);
        let empty = fx.path("empty-stick.img");
        usb_make::build(Path::new(&empty), usb_inputs(&pkg::verify_file(Path::new(&fx.path("release.mkp-dho900")),
            &load_key32(&public, "public").unwrap()).unwrap(), 16, None).unwrap()).unwrap();
        assert!(run(export_jit_cache, &["--store", &empty, "--out", &fx.path("none.pack")]).unwrap_err().contains("no warm JIT cache"));
        assert!(run(export_jit_cache, &["--store", &fx.path("jit.elf"), "--out", &fx.path("none.pack")]).unwrap_err().contains("mount store"));
    }
}
