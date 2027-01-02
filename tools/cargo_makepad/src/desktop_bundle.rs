//! `cargo makepad desktop bundle`: a self-contained, signed macOS `.app` for
//! a desktop app, optionally installed outside the target directory so a
//! Dock entry survives `cargo clean`. On Linux and Windows the same build
//! makes a self-contained folder (see [`assemble_dir`]); installed, on Linux
//! it gets a launcher entry.
//!
//! The app is built with `MAKEPAD_PACKAGE_DIR=resources` (in its own target
//! subdirectory, so the packaged executable never replaces the plain one),
//! which makes it read its resources from inside the bundle rather than from
//! the source checkout:
//!
//! ```text
//! <Name>.app/Contents/
//!   Info.plist, PkgInfo
//!   MacOS/<bin>                              the executable
//!   MacOS/resources -> ../Resources          what MAKEPAD_PACKAGE_DIR names
//!   MacOS/<bin>.makepad-package-paths -> ../Resources/<bin>.makepad-package-paths
//!   Resources/AppIcon.icns
//!   Resources/<crate>/resources/...          every dependency's resources
//!   Resources/<crate>/fonts/...              only the fonts the binary uses
//!   Resources/<bin>.makepad-package-paths    crate name → resources/<crate>
//! ```
//!
//! The package map and its link are data, so they live in `Resources`: a
//! plain file in `MacOS` is taken for an unsigned nested code object.
//!
//! Name, identifier and icon come from `[package.metadata.makepad.desktop]`
//! in the app's `Cargo.toml`; `--name=`, `--identifier=` and `--icon=<png>` override them.
//! `--agent` makes a macOS agent app (`LSUIElement`): no Dock icon, app-switcher entry or menu
//! bar, for an app another app starts.
//! The icon override is relative to the command's working directory. The display name stays
//! intact in metadata and launcher entries; reserved filename characters become `-` on disk.
//! The bundled executable is stripped; the one in the target directory keeps its symbols for crash
//! reports (`--keep-symbols` ships them). `--lto=thin` or `--lto=fat` optimises it as a whole at
//! the link: faster on the whole, though a hot loop can come out slower, so time the app's own.
//! Fat is also the smallest, for a link several times as long.
//! Cargo arguments, including `--message-format=json-render-diagnostics`, pass through to
//! the build; `[cargo-makepad] building`, `bundling`, `installing` and `installed:` mark stages.
//!
//! ```toml
//! [package.metadata.makepad.desktop]
//! name = "Makepad Task Manager"
//! identifier = "nl.makepad.task"
//! icon = "resources/taskmanager-icon.png"   # square PNG, 1024 px is best
//!
//! # Privacy prompts, only for an app that asks for them:
//! [package.metadata.makepad.desktop.usage]
//! audio_capture = "Routes another app's sound through the equalizer."
//! ```
//!
//! `usage` takes `audio_capture`, `microphone`, `camera` and `local_network`,
//! which become the matching `NS...UsageDescription` keys; anything else is an
//! error. macOS shows the `local_network` text when the app first sends to a
//! device on the local network.
//!
//! Signing uses the one Apple Development identity in the keychain when
//! there is exactly one (or `--cert=`): macOS keys privacy grants such as
//! Full Disk Access on the signing identity, so they survive rebuilds. An
//! ad-hoc signature (`--adhoc`, or no identity found) works, but such grants
//! are tied to the exact build and are lost on the next one.

use crate::desktop::{codesign_path, resolve_codesign_identity};
use crate::font_assets::{is_font_path, FontAssetManifest, FontPackage};
use crate::makepad_shell::shell_env_cap;
use crate::utils::{get_build_crate_from_args, get_crate_dep_dirs, get_crate_dir, get_package_binary_name, get_profile_from_args, get_target_from_args, strip_shipped};
use makepad_toml_parser::{parse_toml, Toml};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Where `--install` puts bundles when no directory is given.
const DEFAULT_INSTALL_DIR: &str = ".makepad/apps";

#[derive(Debug, Default)]
struct BundleOptions {
    /// `Some(dir)` installs the finished bundle into `dir`.
    install: Option<PathBuf>,
    name: Option<String>,
    identifier: Option<String>,
    icon: Option<PathBuf>,
    cert: Option<String>,
    adhoc: bool,
    agent: bool,
    /// `--keep-symbols`: the bundled executable is the built one, symbols and all.
    keep_symbols: bool,
    /// `--lto=<off|thin|fat>`; by default the Cargo profile's own.
    lto: Option<String>,
}

/// The app's manifest metadata with any command-line overrides applied.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BundleMeta {
    name: String,
    identifier: String,
    icon: Option<PathBuf>,
    /// Privacy prompts the app declares, as (Info.plist key, text), in
    /// [`USAGE_KEYS`] order.
    usage: Vec<(&'static str, String)>,
    /// `--agent`: `LSUIElement` (macOS)
    agent: bool,
}

/// The privacy prompts an app may declare under
/// `[package.metadata.makepad.desktop.usage]`, by manifest name. Only an app
/// that names one gets its prompt: a key macOS finds in the plist is a
/// permission the app can ask for.
const USAGE_KEYS: [(&str, &str); 6] = [
    ("audio_capture", "NSAudioCaptureUsageDescription"),
    ("microphone", "NSMicrophoneUsageDescription"),
    ("speech_recognition", "NSSpeechRecognitionUsageDescription"),
    ("camera", "NSCameraUsageDescription"),
    ("screen_capture", "NSScreenCaptureUsageDescription"),
    ("local_network", "NSLocalNetworkUsageDescription"),
];

pub fn handle_desktop_bundle(args: &[String]) -> Result<(), String> {
    let (options, mut cargo_args) = parse_options(args)?;
    if get_target_from_args(&cargo_args).is_some() {
        return Err("desktop bundle builds for this Mac; drop --target".to_string());
    }
    if !cargo_args.iter().any(|arg| arg == "--release" || arg.starts_with("--profile")) {
        cargo_args.push("--release".to_string());
    }
    let build_crate = get_build_crate_from_args(&cargo_args)?.to_string();
    let binary_name = get_package_binary_name(&build_crate).unwrap_or_else(|| build_crate.clone());
    if !cargo_args.iter().any(|arg| arg == "--bin" || arg.starts_with("--bin=")) {
        cargo_args.push("--bin".to_string());
        cargo_args.push(binary_name.clone());
    }
    let crate_dir = get_crate_dir(&build_crate)?;
    let meta = read_bundle_meta(&crate_dir, &build_crate, &binary_name, &options)?;
    let profile = get_profile_from_args(&cargo_args);
    let target_dir = bundle_target_dir();

    println!("[cargo-makepad] building {build_crate} for {} ({})", meta.name, meta.identifier);
    let status = Command::new("cargo")
        .arg("build")
        .args(&cargo_args)
        .args(lto_config(&profile, options.lto.as_deref()))
        .env("CARGO_TARGET_DIR", &target_dir)
        .env("MAKEPAD_PACKAGE_DIR", "resources")
        .env("MAKEPAD_BUNDLE_NAME", &meta.name)
        .env("MAKEPAD_BUNDLE_IDENTIFIER", &meta.identifier)
        .env_remove("MAKEPAD_BUILD")
        .env_remove("CARGO_BUILD_TARGET")
        .status()
        .map_err(|e| format!("failed to run cargo build: {e}"))?;
    if !status.success() {
        return Err(format!("cargo build failed with status {status}"));
    }
    let exe_name = if cfg!(windows) { format!("{binary_name}.exe") } else { binary_name.clone() };
    let built = target_dir.join(&profile).join(&exe_name);
    if !built.is_file() {
        return Err(format!("built binary not found at {}", built.display()));
    }
    println!("[cargo-makepad] bundling {}", meta.name);
    let file_name = file_title(&meta.name);
    if !cfg!(target_os = "macos") {
        let out_dir = target_dir.join("bundles").join(&profile);
        let app_dir = out_dir.join(&file_name);
        let stage = out_dir.join(format!(".{file_name}.staging"));
        remove_dir_if_present(&stage)?;
        assemble_dir(&stage, &built, &exe_name, &binary_name, &build_crate, &crate_dir, &target_dir, &cargo_args, &meta)?;
        if !options.keep_symbols { strip_shipped(&stage.join(&exe_name), &built, false)?; }
        replace_dir(&stage, &app_dir, &meta.identifier)?;
        println!("[cargo-makepad] app folder: {}", app_dir.display());
        if let Some(dir) = options.install {
            println!("[cargo-makepad] installing {}", meta.name);
            let installed = install_dir(&app_dir, &dir, &exe_name, &meta)?;
            println!("[cargo-makepad] installed: {}", installed.display());
        }
        return Ok(());
    }

    let out_dir = target_dir.join("bundles").join(&profile);
    let app_dir = out_dir.join(format!("{}.app", file_title(&meta.name)));
    let stage = out_dir.join(format!(".{}.app.staging", file_title(&meta.name)));
    remove_dir_if_present(&stage)?;
    assemble(&stage, &built, &binary_name, &build_crate, &crate_dir, &target_dir, &cargo_args, &meta)?;
    // Before signing: a signature covers the bytes that ship.
    if !options.keep_symbols { strip_shipped(&stage.join("Contents/MacOS").join(&binary_name), &built, false)?; }

    let identity = if options.adhoc {
        "-".to_string()
    } else {
        match resolve_codesign_identity(options.cert.as_deref()) {
            Ok(identity) => identity,
            Err(reason) if options.cert.is_none() => {
                eprintln!("warning: {reason}; signing ad hoc, so privacy grants (Full Disk Access, camera, ...) will not survive a rebuild");
                "-".to_string()
            }
            Err(reason) => return Err(reason),
        }
    };
    codesign_path(&stage.join("Contents/MacOS").join(&binary_name), &identity, None, false)?;
    codesign_path(&stage, &identity, None, false)?;
    verify_signature(&stage)?;
    replace_bundle(&stage, &app_dir, &meta.identifier)?;
    println!("[cargo-makepad] macOS app bundle: {}", app_dir.display());
    println!("[cargo-makepad] signed with: {}", if identity == "-" { "ad hoc" } else { &identity });

    if let Some(dir) = options.install {
        println!("[cargo-makepad] installing {}", meta.name);
        let installed = install(&app_dir, &dir, &meta)?;
        println!("[cargo-makepad] installed: {}", installed.display());
    }
    Ok(())
}

/// The Cargo profile's settings under `--lto=`. LTO wants whole crates: one codegen unit each,
/// not built incrementally. Panics keep unwinding: thread pools, script calls and the browser's
/// JITs catch them.
fn lto_config(profile: &str, lto: Option<&str>) -> Vec<String> {
    let Some(lto) = lto else { return Vec::new() };
    let mut settings = vec![format!("lto=\"{lto}\"")];
    if lto != "off" { settings.extend(["codegen-units=1".to_string(), "incremental=false".to_string()]); }
    settings.into_iter().flat_map(|s| ["--config".to_string(), format!("profile.{profile}.{s}")]).collect()
}

fn parse_options(args: &[String]) -> Result<(BundleOptions, Vec<String>), String> {
    let mut options = BundleOptions::default();
    let mut cargo_args = Vec::new();
    for arg in args {
        if arg == "--install" {
            options.install = Some(default_install_dir()?);
        } else if let Some(dir) = arg.strip_prefix("--install=") {
            if dir.is_empty() {
                return Err("--install= needs a directory".to_string());
            }
            options.install = Some(expand_home(dir)?);
        } else if let Some(name) = arg.strip_prefix("--name=") {
            if name.trim().is_empty() { return Err("--name= needs a display name".to_string()); }
            options.name = Some(name.to_string());
        } else if let Some(identifier) = arg.strip_prefix("--identifier=") {
            if identifier.is_empty() || !identifier.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')) {
                return Err("--identifier= needs an identifier containing letters, digits, '.', '-' or '_'".to_string());
            }
            options.identifier = Some(identifier.to_string());
        } else if let Some(icon) = arg.strip_prefix("--icon=") {
            if icon.is_empty() { return Err("--icon= needs a PNG path".to_string()); }
            options.icon = Some(expand_home(icon)?);
        } else if let Some(cert) = arg.strip_prefix("--cert=") {
            options.cert = Some(cert.to_string());
        } else if arg == "--adhoc" {
            options.adhoc = true;
        } else if arg == "--agent" {
            options.agent = true;
        } else if arg == "--keep-symbols" {
            options.keep_symbols = true;
        } else if let Some(lto) = arg.strip_prefix("--lto=") {
            if !matches!(lto, "off" | "thin" | "fat") { return Err(format!("--lto={lto}: off, thin or fat")); }
            options.lto = Some(lto.to_string());
        } else {
            cargo_args.push(arg.clone());
        }
    }
    if options.adhoc && options.cert.is_some() {
        return Err("use either --adhoc or --cert=<identity>, not both".to_string());
    }
    Ok((options, cargo_args))
}

fn home_dir() -> Result<PathBuf, String> {
    std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| "HOME is not set".to_string())
}

fn default_install_dir() -> Result<PathBuf, String> {
    Ok(home_dir()?.join(DEFAULT_INSTALL_DIR))
}

fn expand_home(dir: &str) -> Result<PathBuf, String> {
    match dir.strip_prefix("~/") {
        Some(rest) => Ok(home_dir()?.join(rest)),
        None if dir == "~" => home_dir(),
        None => Ok(PathBuf::from(dir)),
    }
}

/// The bundle build's own target directory: `MAKEPAD_PACKAGE_DIR` is read at
/// compile time (by `app_main!`, in the app crate), so in the normal one the
/// packaged executable would replace the plain `target/<profile>/<bin>`,
/// which then looks for its resources beside itself.
fn bundle_target_dir() -> PathBuf {
    let base = match std::env::var_os("CARGO_TARGET_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from("target"),
    };
    let base = if base.is_absolute() { base } else { std::env::current_dir().unwrap_or_default().join(base) };
    base.join("makepad-bundle")
}

fn read_bundle_meta(crate_dir: &Path, build_crate: &str, binary_name: &str, options: &BundleOptions) -> Result<BundleMeta, String> {
    let manifest = crate_dir.join("Cargo.toml");
    let text = fs::read_to_string(&manifest).map_err(|e| format!("cannot read {}: {e}", manifest.display()))?;
    let toml = parse_toml(&text).map_err(|e| format!("cannot parse {}: {}", manifest.display(), e.msg))?;
    let mut meta = bundle_meta_from(&toml, crate_dir, build_crate, binary_name)?;
    apply_overrides(&mut meta, options, &std::env::current_dir().map_err(|e| e.to_string())?);
    Ok(meta)
}

fn apply_overrides(meta: &mut BundleMeta, options: &BundleOptions, cwd: &Path) {
    if let Some(name) = &options.name { meta.name = name.clone(); }
    if let Some(identifier) = &options.identifier { meta.identifier = identifier.clone(); }
    if let Some(icon) = &options.icon { meta.icon = Some(cwd.join(icon)); }
    meta.agent |= options.agent;
}

/// Keep the display name intact in metadata and use a single safe component on disk.
fn file_title(title: &str) -> String {
    let name: String = title.chars().map(|c| if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() { '-' } else { c }).collect();
    let name = name.trim().trim_matches('.');
    if name.is_empty() { "App".to_string() } else { name.to_string() }
}

/// `[package.metadata.makepad.desktop]`, then the `packager` names other
/// cargo-makepad targets read, then names made from the crate.
fn bundle_meta_from(toml: &makepad_toml_parser::TomlDocument, crate_dir: &Path, build_crate: &str, binary_name: &str) -> Result<BundleMeta, String> {
    let text = |path: &[&str]| match toml.get_path(path) {
        Some(Toml::Str(value, _)) if !value.trim().is_empty() => Some(value.trim().to_string()),
        _ => None,
    };
    let name = text(&["package", "metadata", "makepad", "desktop", "name"])
        .or_else(|| text(&["package", "metadata", "packager", "product_name"]))
        .unwrap_or_else(|| binary_name.to_string());
    let identifier = text(&["package", "metadata", "makepad", "desktop", "identifier"])
        .or_else(|| text(&["package", "metadata", "packager", "identifier"]))
        .unwrap_or_else(|| format!("dev.makepad.{build_crate}"));
    let icon = text(&["package", "metadata", "makepad", "desktop", "icon"]).map(|icon| crate_dir.join(icon));
    let mut usage = Vec::new();
    match toml.get_path(&["package", "metadata", "makepad", "desktop", "usage"]) {
        None => {}
        Some(Toml::Table(table)) => {
            for name in table.keys() {
                if !USAGE_KEYS.iter().any(|(known, _)| known == name) {
                    let known: Vec<&str> = USAGE_KEYS.iter().map(|(known, _)| *known).collect();
                    return Err(format!("unknown usage key {name:?} in [package.metadata.makepad.desktop.usage]; known: {}", known.join(", ")));
                }
            }
            for (name, key) in USAGE_KEYS {
                match table.get(name) {
                    None => {}
                    Some(Toml::Str(text, _)) if !text.trim().is_empty() => usage.push((key, text.trim().to_string())),
                    Some(_) => return Err(format!("usage.{name} must be a non-empty string")),
                }
            }
        }
        Some(_) => return Err("[package.metadata.makepad.desktop.usage] must be a table".to_string()),
    }
    Ok(BundleMeta { name, identifier, icon, usage, agent: false })
}

/// Build the whole bundle at `stage`.
fn assemble(stage: &Path, built: &Path, binary_name: &str, build_crate: &str, crate_dir: &Path, target_dir: &Path, cargo_args: &[String], meta: &BundleMeta) -> Result<(), String> {
    let contents = stage.join("Contents");
    let macos = contents.join("MacOS");
    let resources = contents.join("Resources");
    fs::create_dir_all(&macos).map_err(|e| format!("cannot create {}: {e}", macos.display()))?;
    fs::create_dir_all(&resources).map_err(|e| format!("cannot create {}: {e}", resources.display()))?;

    let exe = macos.join(binary_name);
    fs::copy(built, &exe).map_err(|e| format!("cannot copy {} into the bundle: {e}", built.display()))?;
    let map = copy_resources(&resources, built, binary_name, build_crate, crate_dir, target_dir, cargo_args)?;
    let map_name = format!("{binary_name}.makepad-package-paths");
    fs::write(resources.join(&map_name), map).map_err(|e| format!("cannot write the package map: {e}"))?;
    symlink(&format!("../Resources/{map_name}"), &macos.join(&map_name))?;
    symlink("../Resources", &macos.join("resources"))?;

    write_icon(&resources.join("AppIcon.icns"), crate_dir, meta, stage)?;
    let plist = contents.join("Info.plist");
    fs::write(&plist, info_plist(binary_name, meta)).map_err(|e| format!("cannot write Info.plist: {e}"))?;
    shell_env_cap(&[], stage, "plutil", &["-lint", &plist.to_string_lossy()])?;
    fs::write(contents.join("PkgInfo"), "APPL????").map_err(|e| format!("cannot write PkgInfo: {e}"))?;
    Ok(())
}

/// Every crate's resources (and only the fonts the binary declares) into
/// `resources/<crate>/`; returns the package map's text (crate name →
/// `resources/<crate>`, relative to the executable's folder).
fn copy_resources(resources: &Path, built: &Path, binary_name: &str, build_crate: &str, crate_dir: &Path, target_dir: &Path, cargo_args: &[String]) -> Result<String, String> {
    // Every crate's resources, and only the fonts the binary declares.
    let manifest = FontAssetManifest::from_native_file(built)?;
    let mut fonts = FontPackage::new(&manifest);
    let host = host_triple()?;
    let mut crates: Vec<(String, PathBuf)> = vec![(build_crate.to_string(), crate_dir.to_path_buf())];
    let mut deps: Vec<(String, PathBuf)> = get_crate_dep_dirs(build_crate, target_dir, &host, cargo_args).into_iter().collect();
    deps.sort();
    crates.extend(deps);
    // (the name its resource paths carry, its package's), for each crate that has resources
    let mut mapped: Vec<(String, String)> = Vec::new();
    for (package, dir) in &crates {
        let package = package.replace('-', "_");
        let name = resource_name(dir).unwrap_or_else(|| package.clone());
        if mapped.iter().any(|(n, _)| *n == name) {
            continue;
        }
        let dest = resources.join(&name);
        let resource_dir = dir.join("resources");
        fonts.copy_tree_filtered(&resource_dir, &dest.join("resources"), &format!("{name}/resources"), |relative| relative.starts_with("android"), |_| Ok(()))?;
        // A font kept under fonts/ that also sits in resources/ is already there.
        fonts.copy_tree_filtered(&dir.join("fonts"), &dest.join("fonts"), &format!("{name}/fonts"), |relative| !is_font_path(relative) || resource_dir.join(relative).is_file(), |_| Ok(()))?;
        if dest.is_dir() {
            mapped.push((name, package));
        }
    }
    fonts.finish()?.print();
    Ok(package_map(&mapped, &build_crate.replace('-', "_"), &binary_name.replace('-', "_")))
}

/// The name a crate's resource paths carry, when its `[lib] name` is not its package's: the
/// first segment of its module paths, which `crate_resource("self:...")` resolves to
/// (`makepad-story`'s lib is `story`). `None`: the package's name.
fn resource_name(crate_dir: &Path) -> Option<String> {
    let text = fs::read_to_string(crate_dir.join("Cargo.toml")).ok()?;
    match parse_toml(&text).ok()?.get_path(&["lib", "name"]) {
        Some(Toml::Str(name, _)) if !name.trim().is_empty() => Some(name.trim().replace('-', "_")),
        _ => None,
    }
}

/// The package map's text: each crate with resources by the name its resource paths carry, and by
/// its package's name where that differs; a bin target's own crate name is the binary's, which is
/// what its `crate://self` paths name, so it maps to the package's resources too. `build`: the
/// built package's name, `binary`: its binary's (both with `_`).
fn package_map(mapped: &[(String, String)], build: &str, binary: &str) -> String {
    let mut rows: Vec<(String, &str)> = mapped.iter().map(|(name, _)| (name.clone(), name.as_str())).collect();
    for (name, package) in mapped {
        if !rows.iter().any(|(n, _)| n == package) {
            rows.push((package.clone(), name));
        }
    }
    if let Some((own, _)) = mapped.iter().find(|(_, package)| package == build) {
        if !rows.iter().any(|(n, _)| n == binary) {
            rows.push((binary.to_string(), own));
        }
    }
    rows.iter().map(|(name, dir)| format!("{name}\tresources/{dir}\n")).collect()
}

/// The Linux / Windows layout: one folder the app runs from wherever it is.
///
/// ```text
/// <Name>/
///   <bin>[.exe]                         the executable
///   <bin>[.exe].makepad-package-paths   crate name → resources/<crate>
///   resources/<crate>/resources/...     every dependency's resources
///   resources/<crate>/fonts/...         only the fonts the binary uses
///   icon.png                            the manifest's icon (a launcher entry's)
///   .makepad-bundle                     the identifier (a reinstall replaces only its own)
/// ```
#[allow(clippy::too_many_arguments)]
fn assemble_dir(stage: &Path, built: &Path, exe_name: &str, binary_name: &str, build_crate: &str, crate_dir: &Path, target_dir: &Path, cargo_args: &[String], meta: &BundleMeta) -> Result<(), String> {
    let resources = stage.join("resources");
    fs::create_dir_all(&resources).map_err(|e| format!("cannot create {}: {e}", resources.display()))?;
    let exe = stage.join(exe_name);
    fs::copy(built, &exe).map_err(|e| format!("cannot copy {} into the folder: {e}", built.display()))?;
    let map = copy_resources(&resources, built, binary_name, build_crate, crate_dir, target_dir, cargo_args)?;
    fs::write(stage.join(format!("{exe_name}.makepad-package-paths")), map).map_err(|e| format!("cannot write the package map: {e}"))?;
    if let Some(icon) = &meta.icon {
        if !icon.is_file() { return Err(format!("icon {} does not exist", icon.display())); }
    }
    let icon = meta.icon.clone().or_else(|| {
        ["icon_1024.png", "icon_512.png", "icon_256.png"].iter().map(|n| crate_dir.join("resources").join(n)).find(|p| p.is_file())
    });
    if let Some(icon) = icon {
        fs::copy(&icon, stage.join("icon.png")).map_err(|e| format!("cannot copy {}: {e}", icon.display()))?;
    }
    fs::write(stage.join(".makepad-bundle"), &meta.identifier).map_err(|e| format!("cannot write .makepad-bundle: {e}"))?;
    Ok(())
}

/// [`replace_bundle`] for a folder: refuses to replace a folder that is not
/// this app's (its `.makepad-bundle` names another identifier, or none).
fn replace_dir(stage: &Path, dest: &Path, identifier: &str) -> Result<(), String> {
    if dest.exists() {
        let existing = fs::read_to_string(dest.join(".makepad-bundle")).ok();
        if existing.as_deref() != Some(identifier) {
            return Err(format!("refusing to replace {} (not a folder of {identifier})", dest.display()));
        }
    }
    let Some(parent) = dest.parent() else { return Err(format!("{} has no parent directory", dest.display())) };
    let Some(file_name) = dest.file_name() else { return Err(format!("{} has no file name", dest.display())) };
    let previous = parent.join(format!(".{}.previous", file_name.to_string_lossy()));
    remove_dir_if_present(&previous)?;
    if dest.exists() {
        fs::rename(dest, &previous).map_err(|e| format!("cannot move {} aside: {e}", dest.display()))?;
        if let Err(error) = fs::rename(stage, dest) {
            let _ = fs::rename(&previous, dest);
            return Err(format!("cannot put the new folder at {}: {error}; the previous one is back", dest.display()));
        }
        remove_dir_if_present(&previous)?;
    } else {
        fs::rename(stage, dest).map_err(|e| format!("cannot put the new folder at {}: {e}", dest.display()))?;
    }
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> Result<(), String> {
    fs::create_dir_all(to).map_err(|e| format!("cannot create {}: {e}", to.display()))?;
    for entry in fs::read_dir(from).map_err(|e| format!("cannot read {}: {e}", from.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
            copy_tree(&src, &dst)?;
        } else {
            fs::copy(&src, &dst).map_err(|e| format!("cannot copy {}: {e}", src.display()))?;
        }
    }
    Ok(())
}

/// The folder copied into `dir` (staged, then swapped in); on Linux also its
/// launcher entry, `~/.local/share/applications/<identifier>.desktop`.
fn install_dir(app_dir: &Path, dir: &Path, exe_name: &str, meta: &BundleMeta) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let file_name = file_title(&meta.name);
    let dest = dir.join(&file_name);
    let stage = dir.join(format!(".{file_name}.staging"));
    remove_dir_if_present(&stage)?;
    copy_tree(app_dir, &stage)?;
    replace_dir(&stage, &dest, &meta.identifier)?;
    if cfg!(target_os = "linux") {
        let apps = std::env::var_os("XDG_DATA_HOME").filter(|d| !d.is_empty()).map(PathBuf::from).map_or_else(|| home_dir().map(|h| h.join(".local/share")), Ok)?.join("applications");
        fs::create_dir_all(&apps).map_err(|e| format!("cannot create {}: {e}", apps.display()))?;
        let entry = apps.join(format!("{}.desktop", meta.identifier));
        fs::write(&entry, desktop_entry(&dest, exe_name, meta)).map_err(|e| format!("cannot write {}: {e}", entry.display()))?;
    }
    Ok(dest)
}

/// A freedesktop launcher entry for an installed folder.
fn desktop_entry(dest: &Path, exe_name: &str, meta: &BundleMeta) -> String {
    // the Exec value's quoting (desktop entry spec): a word in double quotes, with ", `, $ and \ escaped
    let quote = |p: &Path| format!("\"{}\"", p.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"").replace('`', "\\`").replace('$', "\\$"));
    let line = |s: &str| s.replace(['\n', '\r'], " ");
    let mut text = format!("[Desktop Entry]\nType=Application\nName={}\nExec={}\nPath={}\nStartupWMClass={}\nTerminal=false\n", line(&meta.name), quote(&dest.join(exe_name)), line(&dest.to_string_lossy()), line(&meta.identifier));
    if dest.join("icon.png").is_file() {
        text.push_str(&format!("Icon={}\n", line(&dest.join("icon.png").to_string_lossy())));
    }
    text
}

fn host_triple() -> Result<String, String> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let info = shell_env_cap(&[], &cwd, "rustc", &["-vV"])?;
    info.lines()
        .find_map(|line| line.strip_prefix("host: "))
        .map(|host| host.trim().to_string())
        .ok_or_else(|| "rustc -vV names no host".to_string())
}

fn symlink(target: &str, link: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).map_err(|e| format!("cannot link {} -> {target}: {e}", link.display()))
    }
    #[cfg(not(unix))]
    {
        let _ = (target, link);
        Err("bundles need symbolic links".to_string())
    }
}

/// The icon: the override or manifest's PNG resampled to an `.icns`, else a ready
/// `resources/icon.icns`, else cargo-makepad's own icon files.
fn write_icon(dest: &Path, crate_dir: &Path, meta: &BundleMeta, stage: &Path) -> Result<(), String> {
    if let Some(source) = &meta.icon {
        if !source.is_file() {
            return Err(format!("icon {} (from --icon or [package.metadata.makepad.desktop]) does not exist", source.display()));
        }
        return icns_from_png(source, dest, stage);
    }
    let ready = crate_dir.join("resources/icon.icns");
    if ready.is_file() {
        return fs::copy(&ready, dest).map(|_| ()).map_err(|e| format!("cannot copy {}: {e}", ready.display()));
    }
    for name in ["icon_1024.png", "icon_512.png", "icon_256.png"] {
        let png = crate_dir.join("resources").join(name);
        if png.is_file() {
            return icns_from_png(&png, dest, stage);
        }
    }
    eprintln!("warning: no icon: set icon in [package.metadata.makepad.desktop] or add resources/icon.icns");
    Ok(())
}

/// Every size an `.icns` carries, resampled from one PNG with `sips`, then
/// packed with `iconutil`. The source file is only read.
fn icns_from_png(source: &Path, dest: &Path, stage: &Path) -> Result<(), String> {
    let set = stage.join("AppIcon.iconset");
    fs::create_dir_all(&set).map_err(|e| format!("cannot create {}: {e}", set.display()))?;
    let source = source.to_string_lossy().to_string();
    for (name, size) in [
        ("icon_16x16.png", 16),
        ("icon_16x16@2x.png", 32),
        ("icon_32x32.png", 32),
        ("icon_32x32@2x.png", 64),
        ("icon_128x128.png", 128),
        ("icon_128x128@2x.png", 256),
        ("icon_256x256.png", 256),
        ("icon_256x256@2x.png", 512),
        ("icon_512x512.png", 512),
        ("icon_512x512@2x.png", 1024),
    ] {
        let size = size.to_string();
        let out = set.join(name).to_string_lossy().to_string();
        shell_env_cap(&[], stage, "sips", &["-s", "format", "png", "-z", &size, &size, &source, "--out", &out])?;
    }
    shell_env_cap(&[], stage, "iconutil", &["-c", "icns", &set.to_string_lossy(), "-o", &dest.to_string_lossy()])?;
    fs::remove_dir_all(&set).map_err(|e| format!("cannot remove {}: {e}", set.display()))
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn info_plist(binary_name: &str, meta: &BundleMeta) -> String {
    let exe = xml_escape(binary_name);
    let id = xml_escape(&meta.identifier);
    let name = xml_escape(&meta.name);
    let usage: String = meta.usage.iter().map(|(key, text)| format!("    <key>{key}</key>\n    <string>{}</string>\n", xml_escape(text))).collect();
    let agent = meta.agent;
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">
<plist version=\"1.0\">
<dict>
    <key>CFBundleExecutable</key>
    <string>{exe}</string>
    <key>CFBundleIdentifier</key>
    <string>{id}</string>
    <key>CFBundleName</key>
    <string>{name}</string>
    <key>CFBundleDisplayName</key>
    <string>{name}</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon.icns</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleShortVersionString</key>
    <string>1.0</string>
    <key>CFBundleVersion</key>
    <string>1.0</string>
    <key>LSUIElement</key>
    <{agent}/>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSPrincipalClass</key>
    <string>NSApplication</string>
{usage}</dict>
</plist>
"
    )
}

fn verify_signature(bundle: &Path) -> Result<(), String> {
    let cwd = std::env::current_dir().unwrap_or_default();
    shell_env_cap(&[], &cwd, "codesign", &["--verify", "--deep", "--strict", &bundle.to_string_lossy()]).map(|_| ())
}

fn bundle_identifier(bundle: &Path) -> Option<String> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let plist = bundle.join("Contents/Info.plist");
    shell_env_cap(&[], &cwd, "plutil", &["-extract", "CFBundleIdentifier", "raw", "-o", "-", &plist.to_string_lossy()])
        .ok()
        .map(|id| id.trim().to_string())
}

/// Put `stage` at `dest`, replacing a previous bundle of the same app and
/// refusing to replace anything else. The old bundle is only removed once
/// the new one is in place, and is put back if the swap fails.
fn replace_bundle(stage: &Path, dest: &Path, identifier: &str) -> Result<(), String> {
    if dest.exists() {
        let existing = bundle_identifier(dest);
        if existing.as_deref() != Some(identifier) {
            return Err(format!(
                "refusing to replace {} (identifier {}, expected {identifier})",
                dest.display(),
                existing.unwrap_or_else(|| "unreadable".to_string())
            ));
        }
    }
    let Some(parent) = dest.parent() else { return Err(format!("{} has no parent directory", dest.display())) };
    let Some(file_name) = dest.file_name() else { return Err(format!("{} has no file name", dest.display())) };
    let previous = parent.join(format!(".{}.previous", file_name.to_string_lossy()));
    remove_dir_if_present(&previous)?;
    if dest.exists() {
        fs::rename(dest, &previous).map_err(|e| format!("cannot move {} aside: {e}", dest.display()))?;
        if let Err(error) = fs::rename(stage, dest) {
            let _ = fs::rename(&previous, dest);
            return Err(format!("cannot put the new bundle at {}: {error}; the previous one is back", dest.display()));
        }
        remove_dir_if_present(&previous)?;
    } else {
        fs::rename(stage, dest).map_err(|e| format!("cannot put the new bundle at {}: {e}", dest.display()))?;
    }
    Ok(())
}

/// Copy the signed bundle into `dir` with `ditto`, which keeps the links,
/// modes and signature, then swap it in like a fresh build.
fn install(app_dir: &Path, dir: &Path, meta: &BundleMeta) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let dest = dir.join(format!("{}.app", file_title(&meta.name)));
    let stage = dir.join(format!(".{}.app.staging", file_title(&meta.name)));
    remove_dir_if_present(&stage)?;
    let cwd = std::env::current_dir().unwrap_or_default();
    shell_env_cap(&[], &cwd, "ditto", &[&app_dir.to_string_lossy(), &stage.to_string_lossy()])?;
    verify_signature(&stage)?;
    replace_bundle(&stage, &dest, &meta.identifier)?;
    Ok(dest)
}

/// Remove one of our own staging or previous bundles: only a path this
/// module named, ending in `.staging` or `.previous`.
fn remove_dir_if_present(path: &Path) -> Result<(), String> {
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    if !(name.ends_with(".staging") || name.ends_with(".previous")) {
        return Err(format!("refusing to remove {}", path.display()));
    }
    match fs::symlink_metadata(path) {
        Ok(_) => fs::remove_dir_all(path).map_err(|e| format!("cannot remove {}: {e}", path.display())),
        Err(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_crate_whose_lib_has_its_own_name_finds_its_resources_by_it() {
        let dir = std::env::temp_dir().join(format!("makepad-resource-name-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Cargo.toml"), "[package]\nname = \"makepad-story\"\n\n[lib]\nname = \"story\"\npath = \"src/lib.rs\"\n").unwrap();
        assert_eq!(resource_name(&dir).as_deref(), Some("story"), "its module paths start with its lib's name");
        fs::write(dir.join("Cargo.toml"), "[package]\nname = \"makepad-demo\"\n").unwrap();
        assert_eq!(resource_name(&dir), None);
        fs::remove_dir_all(&dir).unwrap();
        let mapped = [("story".to_string(), "makepad_story".to_string()), ("makepad_widgets".to_string(), "makepad_widgets".to_string())];
        assert_eq!(
            package_map(&mapped, "makepad_story", "makepad_story"),
            "story\tresources/story\nmakepad_widgets\tresources/makepad_widgets\nmakepad_story\tresources/story\n",
            "the lib's name and the package's (and so the binary's) all reach its resources"
        );
        let mapped = [("makepad_demo".to_string(), "makepad_demo".to_string())];
        assert_eq!(package_map(&mapped, "makepad_demo", "demo"), "makepad_demo\tresources/makepad_demo\ndemo\tresources/makepad_demo\n");
    }

    fn meta_of(manifest: &str) -> BundleMeta {
        let toml = parse_toml(manifest).unwrap();
        bundle_meta_from(&toml, Path::new("/src/app"), "makepad-demo", "demo").unwrap()
    }

    #[test]
    fn the_desktop_table_names_the_bundle() {
        let meta = meta_of(
            "[package]\nname = \"makepad-demo\"\n\n[package.metadata.makepad.desktop]\nname = \"Makepad Demo\"\nidentifier = \"nl.makepad.demo\"\nicon = \"resources/demo.png\"\n",
        );
        assert_eq!(meta, BundleMeta { name: "Makepad Demo".into(), identifier: "nl.makepad.demo".into(), icon: Some(PathBuf::from("/src/app/resources/demo.png")), usage: Vec::new(), agent: false });
    }

    #[test]
    fn without_a_desktop_table_the_packager_names_or_the_crate_are_used() {
        let meta = meta_of("[package]\nname = \"makepad-demo\"\n\n[package.metadata.packager]\nproduct_name = \"Demo\"\nidentifier = \"rs.demo\"\n");
        assert_eq!(meta, BundleMeta { name: "Demo".into(), identifier: "rs.demo".into(), icon: None, usage: Vec::new(), agent: false });
        let meta = meta_of("[package]\nname = \"makepad-demo\"\n");
        assert_eq!(meta, BundleMeta { name: "demo".into(), identifier: "dev.makepad.makepad-demo".into(), icon: None, usage: Vec::new(), agent: false });
    }

    #[test]
    fn options_split_from_cargo_args() {
        let args: Vec<String> = ["-p", "makepad-app-task", "--install=/tmp/apps", "--adhoc"].iter().map(|s| s.to_string()).collect();
        let (options, cargo) = parse_options(&args).unwrap();
        assert_eq!(options.install, Some(PathBuf::from("/tmp/apps")));
        assert!(options.adhoc);
        assert_eq!(cargo, vec!["-p".to_string(), "makepad-app-task".to_string()]);
        let args: Vec<String> = ["--adhoc", "--cert=X"].iter().map(|s| s.to_string()).collect();
        assert!(parse_options(&args).is_err());
    }

    #[test]
    fn lto_is_asked_for_and_builds_whole_crates() {
        let args: Vec<String> = ["-p", "clock", "--lto=thin", "--keep-symbols"].iter().map(|s| s.to_string()).collect();
        let (options, cargo) = parse_options(&args).unwrap();
        assert!(options.keep_symbols);
        assert_eq!(cargo, ["-p", "clock"]);
        assert_eq!(lto_config("release", options.lto.as_deref()), ["--config", "profile.release.lto=\"thin\"", "--config", "profile.release.codegen-units=1", "--config", "profile.release.incremental=false"]);
        assert_eq!(lto_config("small", Some("off")), ["--config", "profile.small.lto=\"off\""]);
        assert!(lto_config("release", None).is_empty());
        assert!(parse_options(&["--lto=max".to_string()]).is_err());
    }

    #[test]
    fn bundle_overrides_and_cargo_json_option() {
        let args: Vec<String> = ["--name=Clock / Timer: native", "--identifier=nl.makepad.clock.native", "--icon=icons/clock.png", "--agent", "--message-format=json-render-diagnostics", "-p", "clock"].iter().map(|s| s.to_string()).collect();
        let (options, cargo) = parse_options(&args).unwrap();
        assert_eq!(options.name.as_deref(), Some("Clock / Timer: native"));
        assert_eq!(options.identifier.as_deref(), Some("nl.makepad.clock.native"));
        assert_eq!(options.icon, Some(PathBuf::from("icons/clock.png")));
        assert_eq!(cargo, ["--message-format=json-render-diagnostics", "-p", "clock"]);
        let mut meta = meta_of("[package.metadata.makepad.desktop]\nname = \"Old\"\nidentifier = \"old.id\"\nicon = \"old.png\"\n");
        apply_overrides(&mut meta, &options, Path::new("workspace"));
        assert_eq!(meta.name, "Clock / Timer: native");
        assert_eq!(meta.identifier, "nl.makepad.clock.native");
        assert_eq!(meta.icon, Some(PathBuf::from("workspace/icons/clock.png")));
        assert_eq!(file_title(&meta.name), "Clock - Timer- native");
        assert!(info_plist("clock", &meta).contains("<string>Clock / Timer: native</string>"));
        assert!(info_plist("clock", &meta).contains("<key>LSUIElement</key>\n    <true/>"), "--agent: an agent app");
        assert!(info_plist("clock", &meta_of("[package]\nname = \"clock\"\n")).contains("<key>LSUIElement</key>\n    <false/>"));
        assert!(desktop_entry(Path::new("apps/clock"), "clock", &meta).contains("Name=Clock / Timer: native\n"));
        for option in ["--name=", "--identifier=", "--identifier=../clock", "--icon="] {
            assert!(parse_options(&[option.to_string()]).is_err(), "{option}");
        }
    }

    #[test]
    fn usage_prompts_are_opt_in_and_allowlisted() {
        let meta = meta_of("[package]\nname = \"makepad-demo\"\n\n[package.metadata.makepad.desktop.usage]\nlocal_network = \"Links on this network\"\naudio_capture = \"Routes <sound> & more\"\n");
        assert_eq!(meta.usage, vec![
            ("NSAudioCaptureUsageDescription", "Routes <sound> & more".to_string()),
            ("NSLocalNetworkUsageDescription", "Links on this network".to_string()),
        ], "keys follow USAGE_KEYS order, whatever the manifest order");
        let plist = info_plist("demo", &meta);
        assert!(plist.contains("<key>NSAudioCaptureUsageDescription</key>\n    <string>Routes &lt;sound&gt; &amp; more</string>"));
        // No table, no prompt.
        let plain = meta_of("[package]\nname = \"makepad-demo\"\n");
        assert!(!info_plist("demo", &plain).contains("UsageDescription"));
        // A key outside the allowlist, or one that is not text, is refused.
        let bad = parse_toml("[package.metadata.makepad.desktop.usage]\nlocation = \"x\"\n").unwrap();
        assert!(bundle_meta_from(&bad, Path::new("/src"), "d", "d").is_err());
        let bad = parse_toml("[package.metadata.makepad.desktop.usage]\ncamera = 1\n").unwrap();
        assert!(bundle_meta_from(&bad, Path::new("/src"), "d", "d").is_err());
    }

    #[test]
    fn desktop_bundle_usage_keys_include_screen_capture() {
        let meta = meta_of("[package]\nname = \"makepad-demo\"\n[package.metadata.makepad.desktop.usage]\nscreen_capture = \"Share a window\"\n");
        assert!(info_plist("demo", &meta).contains("<key>NSScreenCaptureUsageDescription</key>\n    <string>Share a window</string>"));
    }

    #[test]
    fn plist_text_is_escaped() {
        let meta = BundleMeta { name: "A & B <C>".into(), identifier: "x.y".into(), icon: None, usage: Vec::new(), agent: false };
        let plist = info_plist("demo", &meta);
        assert!(plist.contains("<string>A &amp; B &lt;C&gt;</string>"));
    }

    #[test]
    fn a_folder_install_gets_a_launcher_entry() {
        let meta = BundleMeta { name: "Demo".into(), identifier: "nl.makepad.demo".into(), icon: None, usage: Vec::new(), agent: false };
        let text = desktop_entry(Path::new("/home/x/apps/De$mo"), "demo", &meta);
        assert!(text.contains("Exec=\"/home/x/apps/De\\$mo/demo\"\n"), "{text}");
        assert!(text.contains("StartupWMClass=nl.makepad.demo\n"));
        assert!(!text.contains("Icon="));
    }

    #[test]
    fn only_our_own_staging_directories_are_removed() {
        assert!(remove_dir_if_present(Path::new("/Applications")).is_err());
        assert!(remove_dir_if_present(Path::new("/nonexistent/.X.app.staging")).is_ok());
    }
}
