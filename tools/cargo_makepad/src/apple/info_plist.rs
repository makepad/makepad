use super::AppleOs;
use crate::utils::run_command;
use makepad_micro_serde::{DeJson, DeJsonErr, DeJsonState, JsonValue};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(test)]
mod tests;

pub(super) struct InfoPlist {
    path: PathBuf,
    xml: String,
}

#[derive(DeJson)]
struct CargoMetadata {
    packages: Vec<CargoPackage>,
}

#[derive(DeJson)]
struct CargoPackage {
    name: String,
    version: String,
    id: String,
    manifest_path: String,
    metadata: JsonValue,
}

/// A table of bundle settings in the selected Cargo package's manifest.
pub(super) struct BundleSettings {
    pub(super) manifest: PathBuf,
    pub(super) key: String,
    pub(super) table: JsonValue,
}

/// Read `[package.metadata.makepad.<ios|tvos>]`. iOS and tvOS are configured separately.
pub(super) fn read_settings(cwd: &Path, build_crate: &str, os: AppleOs) -> Result<BundleSettings, String> {
    // Let Cargo parse the manifest and resolve the selected workspace member.
    // A file URL from `cargo pkgid` is not a filesystem path (e.g. `%20`).
    let output = Command::new("cargo")
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("Cannot read Cargo metadata for {}: {e}", cwd.join("Cargo.toml").display()))?;
    if !output.status.success() {
        return Err(format!("Cannot read Cargo metadata for {}: {}",
            cwd.join("Cargo.toml").display(), String::from_utf8_lossy(&output.stderr)));
    }
    let json = std::str::from_utf8(&output.stdout)
        .map_err(|e| format!("Cargo metadata is not UTF-8: {e}"))?;
    let metadata = CargoMetadata::deserialize_json_lenient(json)
        .map_err(|e| format!("Cannot parse Cargo metadata: {e:?}"))?;
    let package = metadata.packages.iter().find(|package| {
        package.name == build_crate || package.id == build_crate
            || format!("{}@{}", package.name, package.version) == build_crate
    }).ok_or_else(|| format!("Cargo metadata does not contain package {build_crate}"))?;
    let platform = match os {
        AppleOs::Ios => "ios",
        AppleOs::Tvos => "tvos",
    };
    let table = package.metadata.key("makepad")
        .and_then(|value| value.key(platform));
    Ok(BundleSettings {
        manifest: PathBuf::from(&package.manifest_path),
        key: format!("package.metadata.makepad.{platform}"),
        table: table.cloned().unwrap_or(JsonValue::Undefined),
    })
}

impl BundleSettings {
    /// The optional file that `name` configures, relative to the selected Cargo
    /// package, never the invoking workspace directory.
    pub(super) fn get_path(&self, name: &str) -> Result<Option<PathBuf>, String> {
        match self.table.key(name) {
            None => Ok(None),
            Some(JsonValue::String(path)) if !path.is_empty() => Ok(Some(self.manifest.with_file_name(path))),
            _ => Err(self.format_error(name, "must be a nonempty path string")),
        }
    }

    pub(super) fn format_error(&self, name: &str, problem: &str) -> String {
        format!("{}.{name} in {} {problem}", self.key, self.manifest.display())
    }
}

/// Load an optional app-owned plist.
pub(super) fn load(settings: &BundleSettings) -> Result<Option<InfoPlist>, String> {
    let Some(path) = settings.get_path("info_plist")? else {
        return Ok(None);
    };
    let xml = read_dictionary(&path)
        .map_err(|e| format!("Cannot read custom Info.plist {}: {e}", path.display()))?;
    Ok(Some(InfoPlist { path, xml }))
}

impl InfoPlist {
    /// Replace whole top-level values, preserving types and unspecified defaults.
    /// Bundle identity and executable stay controlled by the build's CLI inputs:
    /// changing them here would disagree with signing and simulator launch paths.
    pub(super) fn merge(&self, generated: &str) -> Result<String, String> {
        self.merge_inner(generated)
            .map_err(|e| format!("Cannot merge custom Info.plist {}: {e}", self.path.display()))
    }

    fn merge_inner(&self, generated: &str) -> Result<String, String> {
        let temporary = TemporaryDirectory::new()?;
        let defaults = temporary.0.join("defaults.plist");
        let merged = temporary.0.join("merged.plist");
        fs::write(&defaults, generated.trim_start())
            .map_err(|e| format!("Cannot write generated Info.plist: {e}"))?;
        read_dictionary(&defaults)?;
        fs::write(&merged, &self.xml)
            .map_err(|e| format!("Cannot write temporary Info.plist: {e}"))?;

        // PlistBuddy's Merge adds only missing top-level keys. Starting with the
        // app's dictionary therefore preserves whole custom values, including
        // nested dictionaries and arrays. Capture its duplicate-key notices.
        // Fixed filenames in a private directory avoid interpolating app paths
        // into PlistBuddy's command language; the source file is never modified.
        run_command(Command::new("/usr/libexec/PlistBuddy")
            .current_dir(&temporary.0)
            .args(["-c", "Merge defaults.plist", "merged.plist"]))?;

        // An app extension's `NSExtension` merges key by key, so a custom one can
        // add to the generated keys without repeating them.
        if run_command(Command::new("/usr/bin/plutil")
            .current_dir(&temporary.0)
            .args(["-extract", "NSExtension", "xml1", "-o", "extension.plist", "--", "defaults.plist"])).is_ok()
        {
            run_command(Command::new("/usr/libexec/PlistBuddy")
                .current_dir(&temporary.0)
                .args(["-c", "Merge extension.plist :NSExtension", "merged.plist"]))?;
        }

        for key in ["CFBundleIdentifier", "CFBundleExecutable"] {
            // Compare typed, canonical XML so e.g. a boolean cannot pass as a
            // string. Check after merging so absent custom keys need no special
            // handling, and all command failures remain errors.
            let extract = |path: &Path| run_command(Command::new("/usr/bin/plutil")
                .args(["-extract", key, "xml1", "-o", "-", "--"])
                .arg(path));
            if extract(&merged)? != extract(&defaults)? {
                return Err(format!(
                    "cannot change {key}; use the Apple build options and Cargo binary target instead",
                ));
            }
        }
        read_dictionary(&merged)
    }
}

/// Apple builds already require macOS and its plist utilities. Let plutil parse
/// both XML and binary input; only inspect its normalized XML to check the root
/// type, without implementing a general XML or binary plist parser.
pub(super) fn read_dictionary(path: &Path) -> Result<String, String> {
    let xml = run_command(Command::new("/usr/bin/plutil")
        .args(["-convert", "xml1", "-o", "-", "--"])
        .arg(path))?;
    let root = xml.split_once("<plist")
        .and_then(|(_, rest)| rest.split_once('>'))
        .map(|(_, rest)| rest.trim_start())
        .ok_or_else(|| "plutil did not return a plist document".to_string())?;
    if !root.starts_with("<dict>") && !root.starts_with("<dict/>") {
        return Err("it must contain a dictionary".to_string());
    }
    Ok(xml)
}

pub(super) struct TemporaryDirectory(pub(super) PathBuf);

impl TemporaryDirectory {
    pub(super) fn new() -> Result<Self, String> {
        // mktemp creates a private directory atomically, including for parallel
        // builds. Drop cleans it up on both successful and failed merges.
        let path = run_command(Command::new("/usr/bin/mktemp")
            .args(["-d", "-t", "makepad-info-plist"]))?;
        Ok(Self(PathBuf::from(path.trim_end_matches('\n'))))
    }
}

impl Drop for TemporaryDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
