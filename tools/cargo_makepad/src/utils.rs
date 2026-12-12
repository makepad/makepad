use crate::makepad_shell::*;
use makepad_micro_serde::{DeJson, DeJsonErr, DeJsonState, JsonValue};
use makepad_toml_parser::{parse_toml, Toml};
use std::{
    collections::{BTreeSet, HashMap},
    env,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

/// The `RUSTFLAGS` of a nightly `-Z build-std` build: the caller's, else none. Set even when empty, so that
/// the workspace config's `-Z allow-features=` (.cargo/config.toml `[build]`, there because the config's
/// RUSTC_BOOTSTRAP=1 reaches every target) stays off it: build-std compiles std, whose own crates need
/// their features.
pub fn build_std_rustflags() -> String {
    std::env::var("RUSTFLAGS").unwrap_or_default()
}

/// Ensure a rustup toolchain channel (e.g. `"stable"`, `"nightly"`) is present,
/// WITHOUT updating it if it already exists.
///
/// `rustup toolchain install <channel>` silently *updates* an already-installed
/// channel to the latest release. `install-toolchain` is run repeatedly, and we
/// don't want it to drag the user's compiler forward every time — so we first
/// check `rustup toolchain list` and only install when the channel is genuinely
/// missing.
pub fn ensure_rust_toolchain_installed(channel: &str) -> Result<(), String> {
    let cwd = std::env::current_dir().unwrap();
    let installed = shell_env_cap(&[], &cwd, "rustup", &["toolchain", "list"])?;
    // `rustup toolchain list` prints lines like `stable-aarch64-apple-darwin (default)`.
    // Match the channel as the first whitespace-delimited token, either exactly
    // or as the `<channel>-<host-triple>` prefix.
    let already_installed = installed.lines().any(|line| {
        let name = line.split_whitespace().next().unwrap_or("");
        name == channel || name.starts_with(&format!("{channel}-"))
    });
    if already_installed {
        println!("Rust '{channel}' toolchain already installed; leaving it as-is (not updating).");
        return Ok(());
    }
    println!("Rust '{channel}' toolchain not found; installing it.");
    shell_env(&[], &cwd, "rustup", &["toolchain", "install", channel])?;
    Ok(())
}

/// Strategy for resolving `android:versionCode`. `[package.metadata.makepad.android].version_code`
/// in `Cargo.toml` accepts either a positive integer (literal) or the string
/// `"auto"` (generates a fresh value at build time, derived from UTC date+hour).
#[derive(Debug, Clone)]
pub enum VersionCodeStrategy {
    Explicit(u32),
    /// `YYYYMMDDHH` in UTC, e.g. 2026050416 for 2026-05-04 16:00 UTC. Fits in
    /// u32 within Play Store's 2.1B cap until 2099, monotonically increases
    /// (assuming you don't ship more than once an hour, which Play review
    /// turnaround makes a non-issue), and stays human-readable in Play Console.
    Auto,
}

impl VersionCodeStrategy {
    pub fn resolve(&self) -> u32 {
        match self {
            Self::Explicit(v) => *v,
            Self::Auto => generate_auto_version_code(),
        }
    }
}

/// Parse a `--version-code=` CLI argument value: either a non-negative integer
/// or the literal `auto`.
pub fn parse_version_code_flag(value: &str) -> Result<VersionCodeStrategy, String> {
    if value.eq_ignore_ascii_case("auto") {
        return Ok(VersionCodeStrategy::Auto);
    }
    value
        .parse::<u32>()
        .map(VersionCodeStrategy::Explicit)
        .map_err(|_| {
            format!("--version-code must be a non-negative integer or `auto`, got {value:?}")
        })
}

/// Compute `YYYYMMDDHH` in UTC from the current wall clock. Computed via
/// proleptic-Gregorian arithmetic to avoid pulling in a date crate.
pub fn generate_auto_version_code() -> u32 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (y, m, d, h) = unix_to_utc_ymdh(secs);
    // YYYYMMDDHH: max 2099_12_31_23 = 2_099_123_123 < Play's 2.1B cap.
    let v = (y as u64) * 1_000_000 + (m as u64) * 10_000 + (d as u64) * 100 + (h as u64);
    debug_assert!(v <= u32::MAX as u64);
    v as u32
}

/// Convert unix epoch seconds (UTC) to `(year, month, day, hour)` using the
/// civil-from-days algorithm by Howard Hinnant (public domain).
fn unix_to_utc_ymdh(secs: u64) -> (u32, u32, u32, u32) {
    let days_since_epoch = (secs / 86_400) as i64;
    let secs_of_day = secs % 86_400;
    let hour = (secs_of_day / 3_600) as u32;

    // Shift epoch from 1970-01-01 to 0000-03-01 (start of a 400-year cycle).
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 {
        z / 146_097
    } else {
        (z - 146_096) / 146_097
    };
    let doe = (z - era * 146_097) as u64; // 0..146096
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // 0..399
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // 0..365
    let mp = (5 * doy + 2) / 153; // 0..11
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 {
        mp as u32 + 3
    } else {
        mp as u32 - 9
    };
    let y = if m <= 2 { y + 1 } else { y };
    (y as u32, m, d, hour)
}

#[cfg(test)]
mod date_tests {
    use super::*;

    #[test]
    fn known_timestamps() {
        // 2000-01-01 00:00:00 UTC = 946684800 (Y2K).
        assert_eq!(unix_to_utc_ymdh(946_684_800), (2000, 1, 1, 0));
        // 2024-02-29 12:00:00 UTC — leap day, exercises Feb=>Mar boundary.
        assert_eq!(unix_to_utc_ymdh(1_709_208_000), (2024, 2, 29, 12));
        // 2025-01-01 00:00:00 UTC = 1735689600.
        assert_eq!(unix_to_utc_ymdh(1_735_689_600), (2025, 1, 1, 0));
    }

    #[test]
    fn auto_version_code_fits_play_store_cap() {
        let v = generate_auto_version_code();
        assert!(
            v <= 2_100_000_000,
            "auto versionCode {v} exceeds Play Store's 2.1B cap"
        );
        assert!(v > 1_900_000_000, "auto versionCode {v} suspiciously low");
    }

    #[test]
    fn metadata_parser_reads_packager_and_makepad_android() {
        // Mirrors the Robrix Cargo.toml shape; if this drifts, build-aab won't
        // pick up the auto-discovered values.
        let toml_text = r#"
[package]
name = "robrix"
version = "1.0.0-alpha.1"

[package.metadata.packager]
product_name = "Robrix"
identifier = "rs.robius.robrix"

[package.metadata.makepad.android]
version_code = "auto"
"#;
        let toml = parse_toml(toml_text).expect("parse");
        assert!(matches!(
            toml.get_path(&["package", "metadata", "packager", "identifier"]),
            Some(Toml::Str(v, _)) if v == "rs.robius.robrix"
        ));
        assert!(matches!(
            toml.get_path(&["package", "metadata", "packager", "product_name"]),
            Some(Toml::Str(v, _)) if v == "Robrix"
        ));
        assert!(matches!(
            toml.get_path(&["package", "metadata", "makepad", "android", "version_code"]),
            Some(Toml::Str(v, _)) if v.eq_ignore_ascii_case("auto")
        ));
        assert!(matches!(
            toml.get_path(&["package", "version"]),
            Some(Toml::Str(v, _)) if v == "1.0.0-alpha.1"
        ));
    }

    #[test]
    fn parse_version_code_accepts_int_and_auto() {
        assert!(matches!(
            parse_version_code_flag("42"),
            Ok(VersionCodeStrategy::Explicit(42))
        ));
        assert!(matches!(
            parse_version_code_flag("auto"),
            Ok(VersionCodeStrategy::Auto)
        ));
        assert!(matches!(
            parse_version_code_flag("AUTO"),
            Ok(VersionCodeStrategy::Auto)
        ));
        assert!(parse_version_code_flag("nope").is_err());
    }
}

pub fn extract_dependency_paths(line: &str) -> Option<(String, Option<PathBuf>)> {
    let dependency_output_start = line.find(|c: char| c.is_alphanumeric())?;
    let dependency_output = &line[dependency_output_start..];

    let mut tokens = dependency_output.split(' ');
    if let Some(name) = tokens.next() {
        for token in tokens.collect::<Vec<&str>>() {
            if token == "(*)" || token == "(proc-macro)" {
                continue;
            }
            if token.starts_with('(') {
                let path = token[1..token.len() - 1].to_owned();
                let path = Path::new(&path);
                if path.is_dir() {
                    return Some((name.to_string(), Some(path.into())));
                }
            }
        }
        return Some((name.to_string(), None));
    }
    None
}

/// Where every package in the dependency graph lives on disk, keyed by package name.
///
/// `cargo tree` only prints a directory for path dependencies, and the `<crate>.path` file a
/// build script leaves in the target dir is gone as soon as something prunes that dir, so a
/// git dependency's resources can only be found reliably by asking cargo itself.
fn crate_dirs_from_metadata(cwd: &Path) -> HashMap<String, PathBuf> {
    let dirs = HashMap::new();
    let output = match Command::new("cargo")
        .args(["metadata", "--format-version", "1"])
        .current_dir(cwd)
        .output()
    {
        Ok(output) if output.status.success() => output,
        _ => return dirs,
    };
    let Ok(json) = std::str::from_utf8(&output.stdout) else {
        return dirs;
    };
    crate_dirs_from_metadata_json(json)
}

/// The directory cargo builds into from `cwd`, as cargo itself resolves it (`cargo metadata`'s
/// `target_directory`): `CARGO_TARGET_DIR`, else `build.target-dir` of its config, else the
/// workspace's `target`. What a build reads back of cargo's output is found there: every devhub
/// run sets `CARGO_TARGET_DIR`, and a wasm build that read its module from `<cwd>/target` found
/// none (11-24).
pub fn cargo_target_dir(cwd: &Path) -> Result<PathBuf, String> {
    let json = shell_env_cap(&[], cwd, "cargo", &["metadata", "--format-version", "1", "--no-deps"])?;
    target_dir_from_metadata_json(&json).ok_or_else(|| format!("cargo metadata in {} named no target directory", cwd.display()))
}

#[derive(DeJson)]
struct CargoTargetDir {
    target_directory: String,
}

fn target_dir_from_metadata_json(metadata_json: &str) -> Option<PathBuf> {
    CargoTargetDir::deserialize_json_lenient(metadata_json).ok().map(|m| PathBuf::from(m.target_directory))
}

fn crate_dirs_from_metadata_json(metadata_json: &str) -> HashMap<String, PathBuf> {
    let mut dirs = HashMap::new();
    let Ok(metadata) = CargoMetadata::deserialize_json_lenient(metadata_json) else {
        return dirs;
    };
    for package in metadata.packages {
        let Some(manifest_path) = package.manifest_path else {
            continue;
        };
        if let Some(dir) = Path::new(&manifest_path).parent() {
            dirs.insert(package.name, dir.to_path_buf());
        }
    }
    dirs
}

pub fn get_crate_dir(build_crate: &str) -> Result<PathBuf, String> {
    let cwd = std::env::current_dir().unwrap();
    if let Ok(output) = shell_env_cap(&[], &cwd, "cargo", &["pkgid", "-p", build_crate]) {
        #[cfg(target_os = "windows")]
        {
            let output = output.strip_prefix("file:///").unwrap_or(&output);
            let output = output.strip_prefix("path+file:///").unwrap_or(output);
            return Ok(output.split('#').next().unwrap().into());
        }
        #[cfg(not(target_os = "windows"))]
        {
            let output = output.strip_prefix("file://").unwrap_or(&output);
            let output = output.strip_prefix("path+file://").unwrap_or(output);
            return Ok(output.split('#').next().unwrap().into());
        }
    } else {
        Err(format!("Failed to get crate dir for: {}", build_crate))
    }
}

pub fn get_crate_dep_dirs(
    build_crate: &str,
    build_dir: &Path,
    target: &str,
) -> HashMap<String, PathBuf> {
    let mut dependencies = HashMap::new();
    let cwd = std::env::current_dir().unwrap();
    let metadata_dirs = crate_dirs_from_metadata(&cwd);
    let target = format!("--target={target}");
    if let Ok(cargo_tree_output) = shell_env_cap(
        &[],
        &cwd,
        "cargo",
        &["tree", "--color", "never", "-p", build_crate, &target],
    ) {
        for line in cargo_tree_output.lines().skip(1) {
            if let Some((name, path)) = extract_dependency_paths(line) {
                if let Some(path) = path {
                    dependencies.insert(name, path);
                } else if let Some(dir) = metadata_dirs.get(&name) {
                    dependencies.insert(name, dir.clone());
                } else {
                    // check in the build dir for .path files, used to find the crate dir of a crates.io crate
                    let dir_file = build_dir.join(format!("{}.path", name));
                    if let Ok(path) = std::fs::read_to_string(&dir_file) {
                        dependencies.insert(name, Path::new(&path).into());
                    }
                }
            }
        }
    }
    dependencies
}

/// A package a build links, with its `[package.metadata]` table as cargo read it.
pub struct LinkedPackage {
    pub name: String,
    metadata: Option<JsonValue>,
}

impl LinkedPackage {
    /// The lists of strings under `keys` in this package's `[package.metadata.<table>]`, or
    /// `None` if it has no such table. An unknown key or a value of another shape fails.
    pub fn get_metadata_lists<const N: usize>(
        &self,
        table: &str,
        keys: [&str; N],
    ) -> Result<Option<[Vec<String>; N]>, String> {
        let name = &self.name;
        let Some(value) = self.metadata.as_ref().and_then(|metadata| metadata.key(table)) else {
            return Ok(None);
        };
        let Some(entries) = value.object() else {
            return Err(format!("`{name}`'s [package.metadata.{table}] must be a table"));
        };
        let mut lists = std::array::from_fn(|_| Vec::new());
        for (key, value) in entries {
            let Some(index) = keys.iter().position(|known| known == key) else {
                return Err(format!(
                    "`{name}`'s [package.metadata.{table}] has `{key}`, which this cargo-makepad doesn't support (known: {})",
                    keys.join(", ")
                ));
            };
            let list = value.as_array().and_then(|items| {
                items
                    .iter()
                    .map(|item| item.as_str().map(str::to_string))
                    .collect::<Option<Vec<_>>>()
            });
            let Some(list) = list else {
                return Err(format!(
                    "`{name}`'s [package.metadata.{table}] `{key}` must be a list of strings"
                ));
            };
            lists[index] = list;
        }
        Ok(Some(lists))
    }
}

/// Every package `build_crate` links into a build for any of `targets`, resolved like the build.
/// Build and dev dependencies and proc macros aren't part of the app, so they're left out.
pub fn get_linked_packages(
    build_crate: &str,
    targets: &[&str],
    args: &[String],
) -> Result<Vec<LinkedPackage>, String> {
    let cwd = std::env::current_dir()
        .map_err(|err| format!("Unable to determine current directory: {err}"))?;
    // The build's flags that change what cargo resolves, or whether it may update Cargo.lock or go
    // online. `-Z` flags stay out, since we run the default toolchain here, not the build's.
    let mut resolve_args = Vec::new();
    let mut cargo_args = args.iter();
    while let Some(arg) = cargo_args.next() {
        match arg.as_str() {
            // Everything after `--` goes to rustc.
            "--" => break,
            "--all-features" | "--no-default-features" | "--locked" | "--frozen" | "--offline" => {
                resolve_args.push(arg.clone());
            }
            "--features" | "-F" => {
                resolve_args.extend(cargo_args.next().map(|list| format!("--features={list}")));
            }
            "--config" => {
                resolve_args.extend(cargo_args.next().map(|config| format!("--config={config}")));
            }
            _ if arg.starts_with("--config=") => resolve_args.push(arg.clone()),
            _ => {
                let list = arg.strip_prefix("--features=").or_else(|| {
                    arg.strip_prefix("-F")
                        .map(|list| list.strip_prefix('=').unwrap_or(list))
                });
                resolve_args.extend(list.map(|list| format!("--features={list}")));
            }
        }
    }

    let platform_args: Vec<String> =
        targets.iter().map(|target| format!("--filter-platform={target}")).collect();
    let mut metadata_args = vec!["metadata", "--format-version", "1"];
    metadata_args.extend(platform_args.iter().map(String::as_str));
    metadata_args.extend(resolve_args.iter().map(String::as_str));
    let metadata_json = run_command(Command::new("cargo").args(&metadata_args).current_dir(&cwd))?;
    let mut packages = CargoMetadata::deserialize_json_lenient(&metadata_json)
        .map_err(|err| format!("Unable to parse cargo metadata: {err:?}"))?
        .packages;

    let mut linked = Vec::new();
    let mut is_linked = vec![false; packages.len()];
    for target in targets {
        let target_arg = format!("--target={target}");
        let mut tree_args = vec![
            "tree",
            "--color",
            "never",
            "--prefix",
            "none",
            "--format",
            "{p}",
            "--edges",
            "normal,no-proc-macro",
            "-p",
            build_crate,
            &target_arg,
        ];
        tree_args.extend(resolve_args.iter().map(String::as_str));
        for line in run_command(Command::new("cargo").args(&tree_args).current_dir(&cwd))?.lines() {
            // Each line is `name vX.Y.Z`, then `(dir)` for a path package or `(url)` for a git one,
            // then `(*)` if its dependencies were listed further up.
            let line = line.trim();
            let line = line.strip_suffix(" (*)").unwrap_or(line);
            let mut parts = line.splitn(3, ' ');
            let (Some(name), Some(version)) = (parts.next(), parts.next().and_then(|v| v.strip_prefix('v')))
            else {
                continue;
            };
            let mut candidates: Vec<usize> = (0..packages.len())
                .filter(|&i| {
                    packages[i].name == name && packages[i].version.as_deref() == Some(version)
                })
                .collect();
            // No source means crates.io, otherwise it's a path package's directory or a git URL with
            // a shortened commit. Another registry's copies can't be told apart, so they all count.
            let source = parts.next().and_then(|source| source.strip_prefix('(')?.strip_suffix(')'));
            let from_source: Vec<usize> = candidates
                .iter()
                .copied()
                .filter(|&i| match (source, packages[i].source.as_deref()) {
                    (None, Some(registry)) => {
                        registry == "registry+https://github.com/rust-lang/crates.io-index"
                    }
                    (Some(dir), None) => {
                        packages[i]
                            .manifest_path
                            .as_deref()
                            .and_then(|manifest| Path::new(manifest).parent())
                            == Some(Path::new(dir))
                    }
                    // `cargo tree` URL-encodes a branch, tag or rev and metadata doesn't, so we
                    // compare just the repo and commit.
                    (Some(url), Some(git)) => url
                        .rsplit_once('#')
                        .zip(git.strip_prefix("git+").and_then(|git| git.rsplit_once('#')))
                        .is_some_and(|((url, commit), (git_url, git_commit))| {
                            url.split('?').next() == git_url.split('?').next()
                                && git_commit.starts_with(commit)
                        }),
                    _ => false,
                })
                .collect();
            if !from_source.is_empty() {
                candidates = from_source;
            }
            if candidates.is_empty() {
                return Err(format!(
                    "cargo metadata doesn't list {name} v{version}, which `cargo tree` says {build_crate} links for {target}"
                ));
            }
            for i in candidates {
                if !is_linked[i] {
                    is_linked[i] = true;
                    linked.push(LinkedPackage {
                        name: packages[i].name.clone(),
                        metadata: packages[i].metadata.take(),
                    });
                }
            }
        }
    }
    Ok(linked)
}

/// Runs `command` and returns what it printed to stdout.
pub fn run_command(command: &mut Command) -> Result<String, String> {
    let output = command.output()
        .map_err(|e| format!("Cannot run {}: {e}", command.get_program().to_string_lossy()))?;
    if !output.status.success() {
        return Err(format!("{} failed ({}): {}{}",
            command.get_program().to_string_lossy(), output.status,
            String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr)));
    }
    String::from_utf8(output.stdout).map_err(|e| format!("Tool output is not UTF-8: {e}"))
}

/// Whether `name` can go as is into a manifest attribute or a tool's arguments: ASCII letters,
/// digits, `.`, `_` and `-`, and not starting with `-`.
pub fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// Prints what a merge into `file` added, as a count of each noun, and for which packages,
/// or that it had nothing to add for the packages `asking`.
pub fn print_merge_summary(
    file: &str,
    added: &[(usize, &str)],
    added_for: &BTreeSet<&str>,
    asking: &BTreeSet<&str>,
) {
    let added: Vec<String> = added
        .iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, noun)| format!("{count} {noun}{}", if *count == 1 { "" } else { "s" }))
        .collect();
    let join = |packages: &BTreeSet<&str>| packages.iter().copied().collect::<Vec<_>>().join(", ");
    if added.is_empty() {
        println!("{file}: nothing to add for {}", join(asking));
    } else {
        println!("{file}: added {} for {}", added.join(" and "), join(added_for));
    }
}

/// Result of reading Cargo.toml metadata that's relevant to Android packaging.
/// All fields are optional — callers fall back to CLI flags / built-in defaults.
#[derive(Debug, Default, Clone)]
pub struct AndroidPackageMetadata {
    /// `[package.metadata.packager].identifier` — e.g. `"rs.robius.robrix"`.
    /// Used as the Android package id when `--package-name` isn't passed.
    pub identifier: Option<String>,
    /// `[package.metadata.packager].product_name` — e.g. `"Robrix"`.
    /// Used as the launcher label when `--app-label` isn't passed.
    pub product_name: Option<String>,
    /// `[package].version` — used as `android:versionName` when no flag is passed.
    pub package_version: Option<String>,
    /// `[package.metadata.makepad.android].version_code` — used as
    /// `android:versionCode` when no flag is passed. Accepts either a positive
    /// integer literal or the string `"auto"` (generates `YYYYMMDDHH` UTC).
    pub version_code: Option<VersionCodeStrategy>,
    /// `[package.metadata.makepad.android].version_name` — overrides
    /// `[package].version` for the manifest's `android:versionName`.
    pub version_name_override: Option<String>,
    /// `[package.metadata.makepad.android].min_sdk_version` — raises the NDK
    /// clang target and `android:minSdkVersion` for this app above the
    /// cargo-makepad default (typically 26). Use this if the app requires an
    /// API > 26 feature whose graceful-fallback path is unsuitable (e.g. an
    /// app that genuinely needs MIDI, where API 29's libamidi.so must be
    /// guaranteed-present rather than runtime-loaded).
    pub min_sdk_version: Option<usize>,
    /// `[package.metadata.makepad.android].hal_backend`, `"gl"` or `"vulkan"`: the backend
    /// the app draws with on Android, written into the manifest for the HAL.
    pub hal_backend: Option<String>,
    /// `[package.metadata.makepad.android].surface_snapshots`: `false` stops the Activity
    /// from keeping snapshot bitmaps of the app's surface; unset or `true` keeps them (the default).
    pub surface_snapshots: Option<bool>,
}

pub fn read_android_package_metadata(build_crate: &str) -> AndroidPackageMetadata {
    let mut out = AndroidPackageMetadata::default();
    let Ok(crate_dir) = get_crate_dir(build_crate) else {
        return out;
    };
    let Ok(cargo_toml) = std::fs::read_to_string(crate_dir.join("Cargo.toml")) else {
        return out;
    };
    let Ok(toml) = parse_toml(&cargo_toml) else {
        return out;
    };
    if let Some(Toml::Str(v, _)) = toml.get_path(&["package", "version"]) {
        out.package_version = Some(v.clone());
    }
    if let Some(Toml::Str(v, _)) = toml.get_path(&["package", "metadata", "packager", "identifier"]) {
        out.identifier = Some(v.clone());
    }
    if let Some(Toml::Str(v, _)) = toml.get_path(&["package", "metadata", "packager", "product_name"]) {
        out.product_name = Some(v.clone());
    }
    match toml.get_path(&["package", "metadata", "makepad", "android", "version_code"]) {
        Some(Toml::Num(n, _)) if *n >= 0.0 && *n <= u32::MAX as f64 => {
            out.version_code = Some(VersionCodeStrategy::Explicit(*n as u32));
        }
        Some(Toml::Str(s, _)) if s.eq_ignore_ascii_case("auto") => {
            out.version_code = Some(VersionCodeStrategy::Auto);
        }
        Some(Toml::Str(s, _)) => {
            eprintln!(
                "warning: ignoring [package.metadata.makepad.android].version_code = \"{s}\"; expected a positive integer or \"auto\""
            );
        }
        _ => {}
    }
    if let Some(Toml::Str(v, _)) = toml.get_path(&["package", "metadata", "makepad", "android", "version_name"]) {
        out.version_name_override = Some(v.clone());
    }
    if let Some(Toml::Num(n, _)) = toml.get_path(&["package", "metadata", "makepad", "android", "min_sdk_version"]) {
        if *n >= 1.0 && *n <= 100.0 && n.fract() == 0.0 {
            out.min_sdk_version = Some(*n as usize);
        } else {
            eprintln!(
                "warning: ignoring [package.metadata.makepad.android].min_sdk_version = {n}; expected a positive integer API level"
            );
        }
    }
    match toml.get_path(&["package", "metadata", "makepad", "android", "hal_backend"]) {
        Some(Toml::Str(v, _)) if v == "gl" || v == "vulkan" => out.hal_backend = Some(v.clone()),
        Some(v) => eprintln!("warning: ignoring [package.metadata.makepad.android].hal_backend = {v:?}; expected \"gl\" or \"vulkan\""),
        None => {}
    }
    match toml.get_path(&["package", "metadata", "makepad", "android", "surface_snapshots"]) {
        Some(Toml::Bool(v, _)) => out.surface_snapshots = Some(*v),
        Some(v) => eprintln!("warning: ignoring [package.metadata.makepad.android].surface_snapshots = {v:?}; expected true or false"),
        None => {}
    }
    out
}

pub fn get_package_binary_name(build_crate: &str) -> Option<String> {
    let crate_dir = get_crate_dir(build_crate).ok()?;
    let cargo_toml = std::fs::read_to_string(crate_dir.join("Cargo.toml")).ok()?;
    let toml = parse_toml(&cargo_toml).ok()?;
    // The first `[[bin]]` with a name wins, in manifest order.
    if let Some(Toml::ArrayOfTables(bins)) = toml.get_path(&["bin"]) {
        for bin in bins {
            if let Some(Toml::Str(name, _)) = bin.get("name") {
                if !name.is_empty() {
                    return Some(name.clone());
                }
            }
        }
    }
    if let Some(Toml::Str(pkg_name, _)) = toml.get_path(&["package", "name"]) {
        return Some(pkg_name.clone());
    }
    None
}

#[derive(DeJson)]
struct CargoMetadata {
    packages: Vec<CargoMetadataPackage>,
}

#[derive(DeJson)]
struct CargoMetadataPackage {
    name: String,
    version: Option<String>,
    source: Option<String>,
    manifest_path: Option<String>,
    default_run: Option<String>,
    targets: Vec<CargoMetadataTarget>,
    metadata: Option<JsonValue>,
}

#[derive(DeJson)]
struct CargoMetadataTarget {
    name: String,
    kind: Vec<String>,
}

fn requested_bin_from_args<'a>(args: &'a [String]) -> Result<Option<&'a str>, String> {
    let mut requested = None;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let value = if arg == "--bin" {
            i += 1;
            Some(
                args.get(i)
                    .map(String::as_str)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| "Missing binary name after --bin".to_string())?,
            )
        } else {
            arg.strip_prefix("--bin=")
                .map(|value| {
                    if value.is_empty() {
                        Err("Missing binary name in --bin=<name>".to_string())
                    } else {
                        Ok(value)
                    }
                })
                .transpose()?
        };

        if let Some(value) = value {
            if requested.replace(value).is_some() {
                return Err(
                    "Multiple --bin targets were requested; wasm packaging supports one binary"
                        .to_string(),
                );
            }
        }
        i += 1;
    }
    Ok(requested)
}

fn resolve_wasm_binary_name_from_metadata(
    metadata_json: &str,
    build_crate: &str,
    args: &[String],
) -> Result<String, String> {
    let metadata = CargoMetadata::deserialize_json_lenient(metadata_json)
        .map_err(|err| format!("Unable to parse cargo metadata: {err:?}"))?;
    let package = metadata
        .packages
        .iter()
        .find(|package| package.name == build_crate)
        .ok_or_else(|| format!("Package `{build_crate}` was not found in cargo metadata"))?;
    let bins = package
        .targets
        .iter()
        .filter(|target| target.kind.iter().any(|kind| kind == "bin"))
        .map(|target| target.name.as_str())
        .collect::<Vec<_>>();
    let available = bins.join(", ");

    if let Some(requested) = requested_bin_from_args(args)? {
        if bins.contains(&requested) {
            return Ok(requested.to_string());
        }
        return Err(format!(
            "Package `{build_crate}` has no binary target `{requested}`; available binaries: {available}"
        ));
    }
    if let Some(default_run) = package.default_run.as_deref() {
        if bins.contains(&default_run) {
            return Ok(default_run.to_string());
        }
        return Err(format!(
            "Package `{build_crate}` default-run `{default_run}` is not a binary target; available binaries: {available}"
        ));
    }
    match bins.as_slice() {
        [only] => Ok((*only).to_string()),
        [] => Err(format!("Package `{build_crate}` has no binary targets")),
        _ => Err(format!(
            "Package `{build_crate}` has multiple binary targets: {available}. Pass --bin <name> or set package.default-run"
        )),
    }
}

pub fn get_wasm_binary_name(build_crate: &str, args: &[String]) -> Result<String, String> {
    let cwd = std::env::current_dir()
        .map_err(|err| format!("Unable to determine current directory: {err}"))?;
    let metadata_json = run_command(
        Command::new("cargo")
            .args(["metadata", "--format-version", "1", "--no-deps"])
            .current_dir(cwd),
    )?;
    resolve_wasm_binary_name_from_metadata(&metadata_json, build_crate, args)
}

#[cfg(test)]
mod crate_dir_tests {
    use super::*;

    #[test]
    fn crate_dirs_come_from_manifest_paths() {
        // Trimmed `cargo metadata --format-version 1`: a workspace member and a git dependency,
        // with the keys we don't read left in so the lenient parse is exercised.
        let json = r#"{
            "packages": [
                {
                    "name": "robrix",
                    "version": "1.0.0",
                    "id": "path+file:///work/robrix#1.0.0",
                    "source": null,
                    "manifest_path": "/work/robrix/Cargo.toml",
                    "default_run": null,
                    "dependencies": [],
                    "targets": [{"name": "robrix", "kind": ["bin"], "src_path": "/work/robrix/src/main.rs"}]
                },
                {
                    "name": "makepad-widgets",
                    "version": "2.0.0",
                    "source": "git+https://github.com/kevinaboos/makepad?branch=linux_drm_optional#9a1d1ccd",
                    "manifest_path": "/home/u/.cargo/git/checkouts/makepad-69d78fae/9a1d1cc/widgets/Cargo.toml",
                    "default_run": null,
                    "dependencies": [],
                    "targets": [{"name": "makepad-widgets", "kind": ["lib"], "src_path": "/x/lib.rs"}]
                }
            ],
            "workspace_members": [],
            "resolve": null,
            "target_directory": "/work/robrix/target",
            "version": 1
        }"#;
        let dirs = crate_dirs_from_metadata_json(json);
        assert_eq!(
            dirs.get("makepad-widgets").map(|p| p.as_path()),
            Some(Path::new(
                "/home/u/.cargo/git/checkouts/makepad-69d78fae/9a1d1cc/widgets"
            )),
            "a git dependency must resolve to its checkout dir, not be dropped"
        );
        assert_eq!(
            dirs.get("robrix").map(|p| p.as_path()),
            Some(Path::new("/work/robrix"))
        );
        assert_eq!(
            target_dir_from_metadata_json(json).as_deref(),
            Some(Path::new("/work/robrix/target")),
            "cargo's own target directory, wherever it put it"
        );
    }

    #[test]
    fn unparseable_metadata_yields_no_dirs() {
        assert!(crate_dirs_from_metadata_json("not json").is_empty());
        assert_eq!(target_dir_from_metadata_json("not json"), None);
    }
}

#[cfg(test)]
mod wasm_binary_name_tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn resolves_bin_matching_package() {
        let fixture = r#"{
            "packages": [{
                "name": "same-name",
                "default_run": null,
                "targets": [{"name": "same-name", "kind": ["bin"]}]
            }]
        }"#;
        assert_eq!(
            resolve_wasm_binary_name_from_metadata(fixture, "same-name", &args(&["-p", "same-name"])),
            Ok("same-name".to_string())
        );
    }

    #[test]
    fn resolves_single_differing_bin() {
        let fixture = r#"{
            "packages": [{
                "name": "package-name",
                "default_run": null,
                "targets": [{"name": "app", "kind": ["bin"]}]
            }]
        }"#;
        assert_eq!(
            resolve_wasm_binary_name_from_metadata(fixture, "package-name", &args(&["-p", "package-name"])),
            Ok("app".to_string())
        );
    }

    #[test]
    fn resolves_default_run_among_multiple_bins() {
        let fixture = r#"{
            "packages": [{
                "name": "package-name",
                "default_run": "second",
                "targets": [
                    {"name": "first", "kind": ["bin"]},
                    {"name": "second", "kind": ["bin"]}
                ]
            }]
        }"#;
        assert_eq!(
            resolve_wasm_binary_name_from_metadata(fixture, "package-name", &args(&["-p", "package-name"])),
            Ok("second".to_string())
        );
    }

    #[test]
    fn bin_arg_overrides_default_run() {
        let fixture = r#"{
            "packages": [{
                "name": "package-name",
                "default_run": "first",
                "targets": [
                    {"name": "first", "kind": ["bin"]},
                    {"name": "second", "kind": ["bin"]}
                ]
            }]
        }"#;
        assert_eq!(
            resolve_wasm_binary_name_from_metadata(
                fixture,
                "package-name",
                &args(&["-p", "package-name", "--bin", "second"]),
            ),
            Ok("second".to_string())
        );
    }

    #[test]
    fn multiple_bins_without_selection_lists_targets() {
        let fixture = r#"{
            "packages": [{
                "name": "package-name",
                "default_run": null,
                "targets": [
                    {"name": "first", "kind": ["bin"]},
                    {"name": "second", "kind": ["bin"]}
                ]
            }]
        }"#;
        let error = resolve_wasm_binary_name_from_metadata(
            fixture,
            "package-name",
            &args(&["-p", "package-name"]),
        )
        .unwrap_err();
        assert!(error.contains("multiple binary targets"));
        assert!(error.contains("first"));
        assert!(error.contains("second"));
    }
}

pub fn get_build_crate_from_args(args: &[String]) -> Result<&str, String> {
    if args.is_empty() {
        return Err(
            "Not enough arguments to determine crate. Pass -p <crate> or --package <crate>.".into(),
        );
    }

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "-p" || arg == "--package" {
            if i + 1 >= args.len() {
                return Err("Missing crate name after -p/--package".into());
            }
            return Ok(&args[i + 1]);
        }
        if let Some(pkg) = arg.strip_prefix("--package=") {
            if pkg.is_empty() {
                return Err("Missing crate name in --package=<crate>".into());
            }
            return Ok(pkg);
        }
        i += 1;
    }

    if let Some(first_positional) = args.iter().find(|a| !a.starts_with('-')) {
        return Ok(first_positional);
    }

    Err("No build crate specified. Pass -p <crate> or --package <crate>.".into())
}

pub fn get_target_from_args(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--target" {
            if i + 1 < args.len() {
                return Some(args[i + 1].clone());
            }
            return None;
        }
        if let Some(t) = arg.strip_prefix("--target=") {
            if !t.is_empty() {
                return Some(t.to_string());
            }
            return None;
        }
        i += 1;
    }
    None
}

pub fn get_profile_from_args(args: &[String]) -> String {
    for arg in args {
        if let Some(opt) = arg.strip_prefix("--profile=") {
            return opt.to_string();
        }
        if arg == "--release" {
            return "release".to_string();
        }
    }
    return "debug".to_string();
}

pub const APP_ICON_COUNT: usize = 7;
pub const APP_ICON_IDX_512: usize = 4;
pub const APP_ICON_IDX_1024: usize = 5;

pub type AppIconEnv = [String; APP_ICON_COUNT];

pub const APP_ICON_ENV_VARS: [&str; APP_ICON_COUNT] = [
    "MAKEPAD_APP_ICON_32",
    "MAKEPAD_APP_ICON_64",
    "MAKEPAD_APP_ICON_128",
    "MAKEPAD_APP_ICON_256",
    "MAKEPAD_APP_ICON_512",
    "MAKEPAD_APP_ICON_1024",
    "MAKEPAD_APP_ICON_ICO",
];

pub fn no_icon_requested() -> bool {
    env::var_os("MAKEPAD_NO_ICON").is_some()
}

pub fn set_no_icon_requested(no_icon: bool) {
    if no_icon {
        env::set_var("MAKEPAD_NO_ICON", "1");
    } else {
        env::remove_var("MAKEPAD_NO_ICON");
    }
}

pub fn resolve_app_icon_env(build_crate: &str) -> Result<Option<AppIconEnv>, String> {
    if no_icon_requested() {
        return Ok(None);
    }

    let resources_dir = get_crate_dir(build_crate)?.join("resources");
    let required_paths = [
        resources_dir.join("icon_32.png"),
        resources_dir.join("icon_64.png"),
        resources_dir.join("icon_128.png"),
        resources_dir.join("icon.ico"),
    ];

    if !required_paths.iter().all(|p| p.is_file()) {
        eprintln!(
            "warning: missing custom app icons in {}. Add icon_32.png, icon_64.png, icon_128.png, and icon.ico, or pass --no-icon to suppress this check.",
            resources_dir.display()
        );
        return Ok(None);
    }

    let optional = |name: &str, fallback: &Path| {
        let path = resources_dir.join(name);
        if path.is_file() {
            path
        } else {
            fallback.to_path_buf()
        }
    };

    let icon_256 = optional("icon_256.png", &required_paths[2]);
    let icon_512 = optional("icon_512.png", &icon_256);
    let icon_1024 = optional("icon_1024.png", &icon_512);

    Ok(Some([
        required_paths[0].to_string_lossy().to_string(),
        required_paths[1].to_string_lossy().to_string(),
        required_paths[2].to_string_lossy().to_string(),
        icon_256.to_string_lossy().to_string(),
        icon_512.to_string_lossy().to_string(),
        icon_1024.to_string_lossy().to_string(),
        required_paths[3].to_string_lossy().to_string(),
    ]))
}
