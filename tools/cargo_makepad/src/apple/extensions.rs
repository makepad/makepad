//! What `[package.metadata.makepad.<ios|tvos>]` configures: the app's own bundle, and its app
//! extensions, which are other `[[bin]]`s of the package bundled as `PlugIns/<name>.appex`.

use super::entitlements;
use super::info_plist::{self, BundleSettings, InfoPlist};
use super::plist::Plist;
use super::AppleOs;
use crate::makepad_shell::*;
use crate::utils::{get_package_binary_name, is_plain_name};
use makepad_micro_serde::JsonValue;
use std::path::{Path, PathBuf};

pub(super) struct BundleConfig {
    /// The `[[bin]]` that is the app itself.
    pub(super) app_bin: String,
    pub(super) info_plist: Option<InfoPlist>,
    pub(super) entitlements: Option<Plist>,
    pub(super) extensions: Vec<Extension>,
}

/// One `[[package.metadata.makepad.<ios|tvos>.extensions]]`.
pub(super) struct Extension {
    pub(super) bin: String,
    /// Names both the bundle and its executable: the App Store refuses an extension
    /// where they differ.
    name: String,
    /// Follows the app's bundle ID and a dot.
    pub(super) bundle_id_suffix: String,
    extension_point: String,
    principal_class: String,
    info_plist: Option<InfoPlist>,
    pub(super) entitlements: Option<Plist>,
}

impl BundleConfig {
    pub(super) fn load(cwd: &Path, build_crate: &str, os: AppleOs) -> Result<Self, String> {
        let settings = info_plist::read_settings(cwd, build_crate, os)?;
        let app_bin = get_package_binary_name(build_crate).unwrap_or_else(|| build_crate.to_string());
        let tables = match settings.table.key("extensions") {
            None => &[],
            Some(JsonValue::Array(tables)) => tables.as_slice(),
            Some(_) => return Err(settings.format_error("extensions", "must be an array of tables")),
        };
        let mut extensions = Vec::<Extension>::new();
        for (index, table) in tables.iter().enumerate() {
            let settings = BundleSettings {
                manifest: settings.manifest.clone(),
                key: format!("{}.extensions[{index}]", settings.key),
                table: table.clone(),
            };
            let extension = Extension::load(&settings)?;
            if extension.bin == app_bin {
                return Err(settings.format_error("bin", "must not be the app's binary, which is the first [[bin]]"));
            }
            if extensions.iter().any(|other| {
                other.bin == extension.bin
                    || other.name == extension.name
                    || other.bundle_id_suffix == extension.bundle_id_suffix
            }) {
                return Err(settings.format_error("name", "must be unique, like its bin and bundle_id_suffix"));
            }
            extensions.push(extension);
        }
        Ok(Self {
            app_bin,
            info_plist: info_plist::load(&settings)?,
            entitlements: entitlements::load(&settings)?,
            extensions,
        })
    }

    pub(super) fn has_entitlements_or_extensions(&self) -> bool {
        self.entitlements.is_some() || !self.extensions.is_empty()
    }
}

impl Extension {
    fn load(settings: &BundleSettings) -> Result<Self, String> {
        let name = |key: &str| match settings.table.key(key) {
            Some(JsonValue::String(name)) if is_plain_name(name) => Ok(name.clone()),
            _ => Err(settings.format_error(key, "must be a name of ASCII letters, digits, `.`, `_` and `-`")),
        };
        Ok(Self {
            bin: name("bin")?,
            name: name("name")?,
            bundle_id_suffix: name("bundle_id_suffix")?,
            extension_point: name("extension_point")?,
            principal_class: name("principal_class")?,
            info_plist: info_plist::load(settings)?,
            entitlements: entitlements::load(settings)?,
        })
    }

    pub(super) fn bundle_id(&self, app_bundle_id: &str) -> String {
        format!("{app_bundle_id}.{}", self.bundle_id_suffix)
    }

    pub(super) fn appex_dir(&self, app_dir: &Path) -> PathBuf {
        app_dir.join(format!("PlugIns/{}.appex", self.name))
    }

    /// Bundles the extension's binary `src_bin` into the app that has the Info.plist `app_plist`.
    pub(super) fn bundle(
        &self,
        app_dir: &Path,
        app_bundle_id: &str,
        app_plist: &str,
        src_bin: &Path,
    ) -> Result<(), String> {
        let app_plist = Plist::parse(app_plist).ok_or("Cannot parse the app's Info.plist")?;
        let string = |text: &str| Plist::String(text.to_string());
        let own = [
            ("CFBundleDevelopmentRegion", string("en")),
            ("CFBundleDisplayName", string(&self.name)),
            ("CFBundleExecutable", string(&self.name)),
            ("CFBundleIdentifier", string(&self.bundle_id(app_bundle_id))),
            ("CFBundleInfoDictionaryVersion", string("6.0")),
            ("CFBundleName", string(&self.name)),
            ("CFBundlePackageType", string("XPC!")),
            (
                "NSExtension",
                Plist::Dict(vec![
                    ("NSExtensionPointIdentifier".to_string(), string(&self.extension_point)),
                    ("NSExtensionPrincipalClass".to_string(), string(&self.principal_class)),
                ]),
            ),
        ];
        // The App Store wants these to be the same as the app's.
        let shared = app_plist.entries().iter().filter(|(key, _)| {
            key.starts_with("DT")
                || [
                    "CFBundleShortVersionString",
                    "CFBundleSupportedPlatforms",
                    "CFBundleVersion",
                    "MinimumOSVersion",
                    "UIDeviceFamily",
                    "UIRequiredDeviceCapabilities",
                ]
                .contains(&key.as_str())
        });
        let entries = own.into_iter().map(|(key, value)| (key.to_string(), value));
        let generated = Plist::Dict(entries.chain(shared.cloned()).collect()).to_xml();
        let plist = match &self.info_plist {
            Some(custom) => custom.merge(&generated)?,
            None => generated,
        };

        let appex_dir = self.appex_dir(app_dir);
        write_text(&appex_dir.join("Info.plist"), &plist)?;
        cp(src_bin, &appex_dir.join(&self.name), true)
    }
}
