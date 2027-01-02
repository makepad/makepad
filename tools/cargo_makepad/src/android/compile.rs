use super::sdk::{AndroidSDKUrls, BUILD_TOOLS_DIR, BUNDLETOOL_JAR_REL, PLATFORMS_DIR};
use crate::android::{AndroidConfig, AndroidTarget, AndroidVariant, HostOs, ManifestArgs};
use crate::font_assets::{is_font_path, remove_existing_fonts, FontAssetManifest, FontPackage, FONT_EXTENSIONS};
use crate::makepad_shell::*;
use crate::utils::*;
use makepad_zip_file::*;
use std::{
    collections::{hash_map::DefaultHasher, HashSet},
    fs,
    fs::File,
    hash::{Hash, Hasher},
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::Duration,
};

// Prefer the active checkout when the packaging tool was built on a build node or in
// another worktree. Its Java, resources and signing assets must match the app's sources.
fn android_tool_sources() -> PathBuf {
    if let Ok(cwd) = std::env::current_dir() {
        for root in cwd.ancestors() {
            let tool = root.join("tools/cargo_makepad");
            if tool.join("src/android/java/dev/makepad/android/MakepadActivity.java").is_file() {
                return tool;
            }
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn aapt_path(sdk_dir: &Path, urls: &AndroidSDKUrls) -> PathBuf {
    sdk_dir
        .join(BUILD_TOOLS_DIR)
        .join(urls.build_tools_version)
        .join("aapt")
}

fn aapt2_path(sdk_dir: &Path, urls: &AndroidSDKUrls) -> PathBuf {
    sdk_dir
        .join(BUILD_TOOLS_DIR)
        .join(urls.build_tools_version)
        .join("aapt2")
}

fn bundletool_jar_path(sdk_dir: &Path) -> PathBuf {
    sdk_dir.join(BUNDLETOOL_JAR_REL)
}

fn keytool_path(sdk_dir: &Path) -> PathBuf {
    let bundled = sdk_dir.join("openjdk/bin/keytool");
    if bundled.is_file() {
        return bundled;
    }
    let bundled_exe = sdk_dir.join("openjdk/bin/keytool.exe");
    if bundled_exe.is_file() {
        return bundled_exe;
    }
    // Fall back to bundled path even if missing — caller will surface the error
    // when keytool is invoked. We don't search PATH here because creating a
    // keystore is a one-time setup; a clear error pointing at install-toolchain
    // is better than silently using whatever the user has.
    bundled
}

/// Path to the `<keystore>.makepad` metadata file written next to a keystore by
/// `keystore-create`. Plain `key = value` text, intentionally password-free.
pub fn keystore_sidecar_path(keystore: &Path) -> PathBuf {
    let mut name = keystore
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".makepad");
    keystore.with_file_name(name)
}

#[derive(Debug, Default)]
pub struct KeystoreSidecar {
    pub alias: Option<String>,
    pub store_type: Option<String>,
}

pub fn read_keystore_sidecar(keystore: &Path) -> Option<KeystoreSidecar> {
    let path = keystore_sidecar_path(keystore);
    let text = fs::read_to_string(&path).ok()?;
    let mut sc = KeystoreSidecar::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim().trim_matches('"').to_string();
        match key {
            "alias" => sc.alias = Some(val),
            "store_type" => sc.store_type = Some(val),
            _ => {}
        }
    }
    Some(sc)
}

fn write_keystore_sidecar(keystore: &Path, sc: &KeystoreSidecar) -> Result<(), String> {
    let path = keystore_sidecar_path(keystore);
    let mut body = String::from(
        "# Keystore metadata written by `cargo makepad android keystore-create`.\n\
         # Safe to commit: contains no passwords. `cargo makepad android build-aab` reads this\n\
         # next to the keystore so you only need to pass --keystore + password on each build.\n",
    );
    if let Some(alias) = &sc.alias {
        body.push_str(&format!("alias = {alias}\n"));
    }
    if let Some(store_type) = &sc.store_type {
        body.push_str(&format!("store_type = {store_type}\n"));
    }
    fs::write(&path, body).map_err(|e| format!("Cant write {:?}: {e}", path))
}

pub struct KeystoreCreateOpts {
    pub keystore_path: PathBuf,
    pub alias: String,
    pub validity_days: u32,
    pub key_size: u32,
    pub key_alg: String,
    pub store_type: String,
    pub dname: Option<String>,
}

pub fn keystore_create(sdk_dir: &Path, opts: &KeystoreCreateOpts) -> Result<(), String> {
    if opts.keystore_path.exists() {
        return Err(format!(
            "Refusing to overwrite existing file {:?}. Pick a new path or delete the existing keystore first.",
            opts.keystore_path
        ));
    }
    let keytool = keytool_path(sdk_dir);
    if !keytool.is_file() {
        return Err(format!(
            "keytool not found at {:?}. Run `cargo makepad android install-toolchain` to download it.",
            keytool
        ));
    }
    if let Some(parent) = opts.keystore_path.parent() {
        if !parent.as_os_str().is_empty() {
            mkdir(parent)?;
        }
    }

    println!("================================================================================");
    println!("CREATING ANDROID UPLOAD KEYSTORE");
    println!("================================================================================");
    println!();
    println!("  This keystore is your *upload key* for the Google Play Store.");
    println!();
    println!("  CRITICAL — you MUST keep this file and its password forever:");
    println!("    * If you lose either, you cannot push updates to your Play Store listing");
    println!("      without going through Google's manual key-recovery process.");
    println!("    * Back up the keystore file AND the password somewhere safe");
    println!("      (password manager, offline copy, secret manager).");
    println!("    * Do not commit the keystore to a public git repository.");
    println!();
    println!("  keytool will now prompt you for:");
    println!("    1. A keystore password (you'll need this on every build).");
    println!("    2. Your name / org / city / country (goes into the certificate; permanent).");
    println!("    3. A key password — press Enter to reuse the keystore password (recommended).");
    println!();
    println!("================================================================================");
    println!();

    let java_home = sdk_dir.join("openjdk");
    let cwd = std::env::current_dir().unwrap();

    let validity = opts.validity_days.to_string();
    let keysize = opts.key_size.to_string();
    let keystore_str = opts.keystore_path.to_str().unwrap().to_string();

    let mut args: Vec<String> = vec![
        "-genkeypair".to_string(),
        "-v".to_string(),
        "-keystore".to_string(),
        keystore_str,
        "-alias".to_string(),
        opts.alias.clone(),
        "-keyalg".to_string(),
        opts.key_alg.clone(),
        "-keysize".to_string(),
        keysize,
        "-validity".to_string(),
        validity,
        "-storetype".to_string(),
        opts.store_type.clone(),
    ];
    if let Some(dname) = &opts.dname {
        args.push("-dname".to_string());
        args.push(dname.clone());
    }
    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();

    // Use shell_env (interactive, not _cap) so keytool's prompts go straight
    // to the terminal and the user can type passwords without echo.
    shell_env(
        &[("JAVA_HOME", java_home.to_str().unwrap())],
        &cwd,
        keytool.to_str().unwrap(),
        &arg_refs,
    )?;

    write_keystore_sidecar(
        &opts.keystore_path,
        &KeystoreSidecar {
            alias: Some(opts.alias.clone()),
            store_type: Some(opts.store_type.clone()),
        },
    )?;

    println!();
    println!("================================================================================");
    println!("KEYSTORE CREATED SUCCESSFULLY");
    println!("================================================================================");
    println!();
    println!("  Keystore: {}", opts.keystore_path.display());
    println!(
        "  Metadata: {}  (alias auto-discovered by build-aab; safe to commit)",
        keystore_sidecar_path(&opts.keystore_path).display()
    );
    println!();
    println!("  BACK UP THE KEYSTORE FILE AND ITS PASSWORD NOW. Suggested locations:");
    println!("    * 1Password / Bitwarden / your team's password manager");
    println!("    * An offline encrypted backup (USB drive in a safe)");
    println!("    * Your CI's secret store (GitHub Actions secrets, etc.) for automation");
    println!();
    println!("  Build a signed AAB with:");
    println!(
        "    cargo makepad android --keystore={} \\",
        opts.keystore_path.display()
    );
    println!("        --keystore-pass=<password> \\");
    println!("        build-aab -p <your-app> --release");
    println!();
    println!("  Or set MAKEPAD_KEYSTORE_PASS in your environment to skip the password flag:");
    println!("    export MAKEPAD_KEYSTORE_PASS=<password>");
    println!(
        "    cargo makepad android --keystore={} build-aab -p <your-app> --release",
        opts.keystore_path.display()
    );
    println!();
    println!("================================================================================");

    Ok(())
}

fn d8_jar_path(sdk_dir: &Path, urls: &AndroidSDKUrls) -> PathBuf {
    sdk_dir
        .join(BUILD_TOOLS_DIR)
        .join(urls.build_tools_version)
        .join("lib/d8.jar")
}

fn apksigner_jar_path(sdk_dir: &Path, urls: &AndroidSDKUrls) -> PathBuf {
    sdk_dir
        .join(BUILD_TOOLS_DIR)
        .join(urls.build_tools_version)
        .join("lib/apksigner.jar")
}

fn zipalign_path(sdk_dir: &Path, urls: &AndroidSDKUrls) -> PathBuf {
    sdk_dir
        .join(BUILD_TOOLS_DIR)
        .join(urls.build_tools_version)
        .join("zipalign")
}

fn android_jar_path(sdk_dir: &Path, urls: &AndroidSDKUrls) -> PathBuf {
    sdk_dir
        .join(PLATFORMS_DIR)
        .join(urls.platform)
        .join("android.jar")
}

#[derive(Debug)]
struct BuildPaths {
    tmp_dir: PathBuf,
    out_dir: PathBuf,
    java_out_dir: PathBuf,
    res_dir: PathBuf,
    manifest_file: PathBuf,
    java_file: PathBuf,
    xr_file: PathBuf,
    dst_unaligned_apk: PathBuf,
    dst_apk: PathBuf,
}

pub struct BuildResult {
    dst_apk: PathBuf,
    java_url: String,
}

impl BuildResult {
    /// The signed, zipaligned APK the build produced (run-host prints it).
    pub fn apk(&self) -> &Path {
        &self.dst_apk
    }
}

/// The NDK clang cargo links `android_target` with: the value of the
/// target's `CARGO_TARGET_<TRIPLE>_LINKER`. cargo hashes this string into
/// every fingerprint.
pub fn android_linker_path(
    sdk_dir: &Path,
    host_os: HostOs,
    urls: &AndroidSDKUrls,
    android_target: &AndroidTarget,
) -> Result<PathBuf, String> {
    let (_ndk_version, ndk_prebuilt_root) =
        resolve_ndk_prebuilt_root(sdk_dir, host_os, urls.ndk_version_full)?;
    let clang_filename = format!("{}{}-clang", android_target.clang(), urls.sdk_version);
    Ok(ndk_prebuilt_root
        .join("bin")
        .join(host_bin_name(host_os, &clang_filename, "cmd")))
}

fn host_bin_name(host_os: HostOs, bin_filename: &str, windows_extension: &str) -> String {
    match host_os {
        HostOs::WindowsX64 => format!("{bin_filename}.{windows_extension}"),
        HostOs::MacosX64 | HostOs::MacosAarch64 | HostOs::LinuxX64 => bin_filename.to_string(),
        HostOs::Unsupported => panic!("unsupported host os"),
    }
}

/// The `RUSTFLAGS` an Android `cargo rustc` for `android_target` runs with: our defaults
/// (a build ID, NEON on armv7), the caller's flags, which come later and win, `-C prefer-dynamic` when asked, the
/// `--cfg android_target="<arch>"` the platform crate reads, and, when
/// `allow_features`, `-Z allow-features=`: under the workspace's `RUSTC_BOOTSTRAP=1`
/// (.cargo/config.toml) RUSTFLAGS replaces the config's flags, so the build adds it
/// itself. A stable rustc without the bootstrap refuses every `-Z` flag.
pub fn android_rustflags(
    existing: Option<&str>,
    android_target: &AndroidTarget,
    prefer_dynamic: bool,
    allow_features: bool,
) -> String {
    let cfg_flag = format!("--cfg android_target=\"{}\"", android_target.to_str());
    let mut flags = vec![BUILD_ID_FLAG];
    // armeabi-v7a: every device of the ABI has NEON, and the NDK's C and C++ builds use it by
    // default, but rustc's armv7-linux-androideabi target turns it off. (rustc may note that
    // `neon` is not a stable target feature on 32-bit Arm; the flag applies.)
    if matches!(android_target, AndroidTarget::armv7) {
        flags.push(ARMV7_NEON_FLAG);
    }
    flags.extend(existing.map(str::trim).filter(|flags| !flags.is_empty()));
    compose_android_rustflags(Some(&flags.join(" ")), &cfg_flag, prefer_dynamic, allow_features)
}

/// The NDK's clang links no build ID on its own. A crash report names a library by it, and the
/// Play Console finds the library's symbols with it.
const BUILD_ID_FLAG: &str = "-C link-arg=-Wl,--build-id=sha1";

/// The JIT host's library (`makepad-run-android`): packaged as linked.
const JIT_HOST_LIB: &str = "makepad";

const ARMV7_NEON_FLAG: &str = "-C target-feature=+neon";

fn main_java(url: &str, host: bool) -> String {
    // Restored activities must load the HAL before super.onCreate delivers native callbacks.
    let host_hooks = if host {
        r#"
            static { System.loadLibrary("makepad"); }
            @Override
            public void onCreate(android.os.Bundle state){
                super.onCreate(state);
                dev.makepad.run.RunActivity.ensureBoot(this);
                showBootScreen();
            }
            // Until the program's first frame (or a failure) the person sees what the phone is doing,
            // never a blank surface.
            private void showBootScreen(){
                final android.widget.LinearLayout box = new android.widget.LinearLayout(this);
                box.setOrientation(android.widget.LinearLayout.VERTICAL);
                box.setGravity(android.view.Gravity.CENTER);
                box.setBackgroundColor(0xFF14161F);
                // No indeterminate spinner: its animated vector invalidated the window every vsync,
                // and this window draws in software -- a full-screen buffer lock, clear and draw per
                // frame took a whole core from the loader's compiles on a Snapdragon 685 (the
                // Android main thread was busy 16.7 s of a 17 s warm start). The bar below and the
                // text change only when the loader's status does, four times a second.
                final android.widget.ProgressBar bar = new android.widget.ProgressBar(this, null, android.R.attr.progressBarStyleHorizontal);
                bar.setMax(1000);
                bar.setProgressTintList(android.content.res.ColorStateList.valueOf(0xFFFF8C1A));
                bar.setProgressBackgroundTintList(android.content.res.ColorStateList.valueOf(0x22FFFFFF));
                android.widget.LinearLayout.LayoutParams bp = new android.widget.LinearLayout.LayoutParams(520, 12);
                bp.topMargin = 60;
                box.addView(bar, bp);
                final android.widget.TextView l1 = new android.widget.TextView(this);
                final android.widget.TextView l2 = new android.widget.TextView(this);
                for (android.widget.TextView t : new android.widget.TextView[]{l1, l2}) {
                    t.setTextColor(0xFF8E93A8); t.setGravity(android.view.Gravity.CENTER);
                    t.setTextSize(android.util.TypedValue.COMPLEX_UNIT_SP, 13);
                    box.addView(t);
                }
                l1.setTextColor(0xFFC9CCDA); l1.setTextSize(android.util.TypedValue.COMPLEX_UNIT_SP, 15);
                l1.setPadding(0, 30, 0, 6);
                addContentView(box, new android.view.ViewGroup.LayoutParams(-1, -1));
                final android.os.Handler h = new android.os.Handler(android.os.Looper.getMainLooper());
                l2.setVisibility(android.view.View.GONE);
                h.post(new Runnable(){
                    String shown = ""; int progress = -1;
                    public void run(){
                    String[] s = dev.makepad.run.RunActivity.status().split("\\|", 6);
                    if (s[0].equals("ready")) { ((android.view.ViewGroup) box.getParent()).removeView(box); return; }
                    if (s[0].equals("failed")) { l1.setText("could not start"); l2.setText(s.length > 5 ? s[5] : ""); l2.setVisibility(android.view.View.VISIBLE); return; }
                    String phase = s.length > 1 && !s[1].isEmpty() ? s[1] : "starting";
                    long done = s.length > 2 ? Long.parseLong(s[2]) : 0, total = s.length > 3 ? Long.parseLong(s[3]) : 0;
                    String fns = s.length > 4 ? s[4] : "0";
                    long f = Long.parseLong(fns);
                    String text = f > 0 ? phase + " \u00b7 " + java.text.NumberFormat.getIntegerInstance(java.util.Locale.US).format(f) + " fns" : phase;
                    // (a view set to what it shows still invalidates the window)
                    if (!text.equals(shown)) { shown = text; l1.setText(text); }
                    int p = total > 0 ? (int)(1000 * done / total) : 0;
                    if (p != progress) { progress = p; bar.setProgress(p); }
                    h.postDelayed(this, 250);
                }});
            }
        "#
    } else {
        ""
    };
    format!(
        r#"
        package {url};
        import dev.makepad.android.MakepadActivity;
        public class MakepadApp extends MakepadActivity{{{host_hooks}
            public void switchActivity(){{
                switchActivityClass(MakepadAppXr.class);
            }}
        }}
    "#
    )
}

fn xr_java(url: &str) -> String {
    format!(
        r#"
        package {url};
        import dev.makepad.android.MakepadActivity;
        public class MakepadAppXr extends MakepadActivity{{
            public void switchActivity(){{
                switchActivityClass(MakepadApp.class);
            }}
        }}
    "#
    )
}

fn has_explicit_lib_target(cargo_toml: &str, crate_dir: &Path) -> bool {
    crate_dir.join("src/lib.rs").is_file()
        || cargo_toml
            .lines()
            .any(|line| line.trim_start().starts_with("[lib]"))
}

/// Turn a filesystem path into a Cargo.toml-friendly string.
///
/// On Windows, `Path::canonicalize()` often returns extended/verbatim paths
/// (`\\?\C:\...`, `\\?\D:\...`, or `\\?\UNC\server\share\...`). Those prefixes
/// are for Win32 APIs (bypass MAX_PATH); Cargo/TOML `path = "..."` does not
/// accept them. Strip the prefix (any drive letter is left intact), keep UNC as
/// `\\server\...`, then use forward slashes.
fn normalize_toml_path(path: &Path) -> String {
    let lossy = path.to_string_lossy();
    let path = if let Some(rest) = lossy.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = lossy.strip_prefix(r"\\?\") {
        // e.g. \\?\D:\foo -> D:\foo (C/D/E/... all use this branch)
        rest.to_string()
    } else {
        lossy.into_owned()
    };
    path.replace('\\', "/")
}

fn absolutize_manifest_path(crate_dir: &Path, value: &str) -> String {
    if value.contains("://") || Path::new(value).is_absolute() {
        return value.to_string();
    }
    let joined = crate_dir.join(value);
    normalize_toml_path(&joined.canonicalize().unwrap_or(joined))
}

fn rewrite_relative_toml_value(line: &mut String, key: &str, crate_dir: &Path) {
    for needle in [format!("{key} ="), format!("{key}=")] {
        let mut search_from = 0;
        loop {
            let Some(rel_pos) = line[search_from..].find(&needle) else {
                break;
            };
            let value_key_start = search_from + rel_pos;
            let mut quote_pos = value_key_start + needle.len();
            while line
                .as_bytes()
                .get(quote_pos)
                .is_some_and(|v| v.is_ascii_whitespace())
            {
                quote_pos += 1;
            }
            let Some(&quote) = line.as_bytes().get(quote_pos) else {
                break;
            };
            if quote != b'"' && quote != b'\'' {
                search_from = quote_pos.saturating_add(1);
                continue;
            }
            let mut value_end = quote_pos + 1;
            while let Some(&ch) = line.as_bytes().get(value_end) {
                if ch == quote && line.as_bytes().get(value_end.saturating_sub(1)) != Some(&b'\\') {
                    break;
                }
                value_end += 1;
            }
            if value_end >= line.len() {
                break;
            }

            let value = line[quote_pos + 1..value_end].to_string();
            let replacement = absolutize_manifest_path(crate_dir, &value);
            line.replace_range(quote_pos + 1..value_end, &replacement);
            search_from = quote_pos + replacement.len() + 2;
        }
    }
}

pub(crate) fn rewrite_wrapper_manifest_paths(cargo_toml: &str, crate_dir: &Path) -> String {
    let mut out = String::with_capacity(cargo_toml.len() + 256);
    for raw_line in cargo_toml.lines() {
        let mut line = raw_line.to_string();
        for key in ["path", "build", "readme", "license-file"] {
            rewrite_relative_toml_value(&mut line, key, crate_dir);
        }
        out.push_str(&line);
        out.push('\n');
    }
    out
}

pub(crate) fn extract_workspace_patch_sections(workspace_manifest: &str) -> String {
    let mut out = String::new();
    let mut current_section: Option<String> = None;
    let mut current_body = Vec::new();

    let flush_section =
        |out: &mut String, current_section: &mut Option<String>, current_body: &mut Vec<String>| {
            let Some(section) = current_section.take() else {
                current_body.clear();
                return;
            };
            if !section.starts_with("[patch.") {
                current_body.clear();
                return;
            }

            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&section);
            out.push('\n');
            for line in current_body.iter() {
                out.push_str(line);
                out.push('\n');
            }
            current_body.clear();
        };

    for raw_line in workspace_manifest.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') && !raw_line.starts_with(' ') {
            flush_section(&mut out, &mut current_section, &mut current_body);
            current_section = Some(trimmed.to_string());
            continue;
        }

        if current_section.is_some() {
            current_body.push(raw_line.to_string());
        }
    }

    flush_section(&mut out, &mut current_section, &mut current_body);
    out
}

fn strip_generated_wrapper_args(args: &[String], build_crate: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip_next = false;
    let mut removed_positional = false;

    for arg in args {
        if skip_next {
            skip_next = false;
            continue;
        }

        let skip_arg = matches!(
            arg.as_str(),
            "-p" | "--package"
                | "--manifest-path"
                | "--exclude"
                | "--bin"
                | "--example"
                | "--test"
                | "--bench"
        );
        if skip_arg {
            skip_next = true;
            continue;
        }

        let skip_prefixed = arg.starts_with("--package=")
            || arg.starts_with("--manifest-path=")
            || arg.starts_with("--exclude=")
            || arg.starts_with("--bin=")
            || arg.starts_with("--example=")
            || arg.starts_with("--test=")
            || arg.starts_with("--bench=");
        if skip_prefixed
            || matches!(
                arg.as_str(),
                "--workspace"
                    | "--all-targets"
                    | "--bins"
                    | "--examples"
                    | "--tests"
                    | "--benches"
                    | "--lib"
            )
        {
            continue;
        }

        if !removed_positional && !arg.starts_with('-') && arg == build_crate {
            removed_positional = true;
            continue;
        }

        out.push(arg.clone());
    }

    out
}

fn generate_android_wrapper_manifest(
    build_crate: &str,
    target_root: &Path,
) -> Result<Option<PathBuf>, String> {
    let workspace_root = std::env::current_dir().unwrap();
    let crate_dir = get_crate_dir(build_crate)?;
    let cargo_toml_path = crate_dir.join("Cargo.toml");
    let cargo_toml = fs::read_to_string(&cargo_toml_path)
        .map_err(|e| format!("Can't read {:?}: {:?}", cargo_toml_path, e))?;

    if has_explicit_lib_target(&cargo_toml, &crate_dir) {
        return Ok(None);
    }

    let main_rs = crate_dir.join("src/main.rs");
    if !main_rs.is_file() {
        return Err(format!(
            "Package {build_crate} has no library target and no src/main.rs to wrap for Android"
        ));
    }

    let wrapper_dir = target_root
        .join("makepad-android-wrapper")
        .join(build_crate.replace('-', "_"));
    let _ = rmdir(&wrapper_dir);
    mkdir(&wrapper_dir)?;

    let mut wrapper_manifest = rewrite_wrapper_manifest_paths(&cargo_toml, &crate_dir);
    wrapper_manifest.push_str("\n[lib]\n");
    wrapper_manifest.push_str(&format!("path = \"{}\"\n", normalize_toml_path(&main_rs)));
    wrapper_manifest.push_str("\n[workspace]\n");
    wrapper_manifest.push_str("resolver = \"2\"\n");

    let workspace_manifest_path = workspace_root.join("Cargo.toml");
    if let Ok(workspace_manifest) = fs::read_to_string(&workspace_manifest_path) {
        let workspace_patches = extract_workspace_patch_sections(&workspace_manifest);
        if !workspace_patches.trim().is_empty() {
            wrapper_manifest.push('\n');
            wrapper_manifest.push_str(&rewrite_wrapper_manifest_paths(
                &workspace_patches,
                &workspace_root,
            ));
        }
    }

    let wrapper_manifest_path = wrapper_dir.join("Cargo.toml");
    fs::write(&wrapper_manifest_path, wrapper_manifest)
        .map_err(|e| format!("Can't write {:?}: {:?}", wrapper_manifest_path, e))?;

    if let Ok(lock_data) = fs::read(crate_dir.join("Cargo.lock"))
        .or_else(|_| fs::read(std::env::current_dir().unwrap().join("Cargo.lock")))
    {
        let _ = fs::write(wrapper_dir.join("Cargo.lock"), lock_data);
    }

    Ok(Some(wrapper_manifest_path))
}

/// The environment cargo builds `android_target` with: the NDK's clang as linker and C compiler,
/// the SDK's locations, the `android_target` cfg in RUSTFLAGS.
fn android_cargo_env(
    sdk_dir: &Path,
    host_os: HostOs,
    android_target: &AndroidTarget,
    variant: &AndroidVariant,
    urls: &AndroidSDKUrls,
    prefer_dynamic: bool,
) -> Result<Vec<(String, String)>, String> {
    let _ = variant;
    let (_ndk_version, ndk_prebuilt_root) =
        resolve_ndk_prebuilt_root(sdk_dir, host_os, urls.ndk_version_full)?;
    // Derive ndk_root from ndk_prebuilt_root by going up through
    // `toolchains/llvm/prebuilt/<host>/` (4 levels).
    let ndk_root = ndk_prebuilt_root
        .parent()
        .unwrap() // prebuilt/
        .parent()
        .unwrap() // llvm/
        .parent()
        .unwrap() // toolchains/
        .parent()
        .unwrap() // ndk root
        .to_path_buf();
    let clangpp_filename = format!("{}{}-clang++", android_target.clang(), urls.sdk_version);

    let bin_name = |bin_filename: &str, windows_extension: &str| {
        host_bin_name(host_os, bin_filename, windows_extension)
    };
    let full_clang_path = android_linker_path(sdk_dir, host_os, urls, android_target)?;
    let full_clangpp_path = ndk_prebuilt_root
        .join("bin")
        .join(bin_name(&clangpp_filename, "cmd"));
    let full_llvm_ar_path = ndk_prebuilt_root
        .join("bin")
        .join(bin_name("llvm-ar", "exe"));
    let full_llvm_ranlib_path = ndk_prebuilt_root
        .join("bin")
        .join(bin_name("llvm-ranlib", "exe"));
    let toolchain = android_target.toolchain();

    // only `1` lifts the gate for every crate; `-1` forces stable and a crate list lifts it for those alone
    let bootstrap = std::env::var_os("RUSTC_BOOTSTRAP").is_some_and(|value| value == "1");
    let rustflags = android_rustflags(
        std::env::var("RUSTFLAGS").ok().as_deref(),
        android_target,
        prefer_dynamic,
        bootstrap,
    );

    let makepad_env = std::env::var("MAKEPAD_BUILD").ok().filter(|value| !value.is_empty());

    let android_sdk_version = urls.sdk_version.to_string();
    let java_home = sdk_dir.join("openjdk").to_string_lossy().to_string();
    let mut env: Vec<(String, String)> = vec![
        (
            android_target.linker_env_var().to_string(),
            full_clang_path.to_string_lossy().to_string(),
        ),
        (
            "ANDROID_HOME".to_string(),
            sdk_dir.to_string_lossy().to_string(),
        ),
        (
            "ANDROID_SDK_ROOT".to_string(),
            sdk_dir.to_string_lossy().to_string(),
        ),
        (
            "ANDROID_BUILD_TOOLS_VERSION".to_string(),
            urls.build_tools_version.to_string(),
        ),
        ("ANDROID_PLATFORM".to_string(), urls.platform.to_string()),
        (
            "ANDROID_SDK_VERSION".to_string(),
            android_sdk_version.clone(),
        ),
        ("ANDROID_API_LEVEL".to_string(), android_sdk_version),
        (
            "ANDROID_SDK_EXTENSION".to_string(),
            urls.sdk_extension.to_string(),
        ),
        ("JAVA_HOME".to_string(), java_home),
        (
            "ANDROID_NDK_ROOT".to_string(),
            ndk_root.to_string_lossy().to_string(),
        ),
        (
            format!("CC_{toolchain}"),
            full_clang_path.to_string_lossy().to_string(),
        ),
        (
            format!("CXX_{toolchain}"),
            full_clangpp_path.to_string_lossy().to_string(),
        ),
        (
            format!("AR_{toolchain}"),
            full_llvm_ar_path.to_string_lossy().to_string(),
        ),
        (
            format!("RANLIB_{toolchain}"),
            full_llvm_ranlib_path.to_string_lossy().to_string(),
        ),
        // The aws-lc-sys crate requires the cmake builder (not the cc builder)
        // for Android cross-compilation targets. With ANDROID_NDK_ROOT set
        // and the full NDK installed (via --full-ndk), cmake's built-in
        // Android module handles the cross-compilation setup automatically.
        ("AWS_LC_SYS_CMAKE_BUILDER".to_string(), "1".to_string()),
        ("RUSTFLAGS".to_string(), rustflags),
    ];
    if let Some(makepad_env) = makepad_env {
        env.push(("MAKEPAD_BUILD".to_string(), makepad_env));
    }
    Ok(env)
}

fn rust_build(
    sdk_dir: &Path,
    host_os: HostOs,
    build_crate: &str,
    args: &[String],
    android_targets: &[AndroidTarget],
    variant: &AndroidVariant,
    urls: &AndroidSDKUrls,
    prefer_dynamic: bool,
) -> Result<FontAssetManifest, String> {
    let cwd = std::env::current_dir().unwrap();
    let target_root = cargo_target_root(&cwd);
    let target_dir = cargo_target_dir(&cwd);
    let target_dir_str = target_dir.to_string_lossy().to_string();
    let wrapper_manifest = generate_android_wrapper_manifest(build_crate, &target_root)?;
    let cargo_cwd = wrapper_manifest
        .as_ref()
        .and_then(|path| path.parent())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| cwd.clone());
    let cargo_args = if let Some(wrapper_manifest) = &wrapper_manifest {
        let mut cargo_args = vec![format!(
            "--manifest-path={}",
            normalize_toml_path(wrapper_manifest)
        )];
        cargo_args.extend(strip_generated_wrapper_args(args, build_crate));
        cargo_args
    } else {
        args.to_vec()
    };
    let mut font_manifest = None;
    for android_target in android_targets {
        let toolchain = android_target.toolchain();
        let target_opt = format!("--target={toolchain}");
        let target_dir_arg = format!("--target-dir={target_dir_str}");

        // Android builds on stable: all android targets are tier-2 and the
        // build uses no nightly-only cargo/rustc features. `rustup run stable`
        // pins the channel explicitly so it doesn't matter what the build
        // crate's rust-toolchain.toml (if any) selects.
        let base_args = &[
            "run",
            "stable",
            "cargo",
            "rustc",
            "--lib",
            "--crate-type=cdylib",
            &target_opt,
            &target_dir_arg,
        ];
        let mut args_out = Vec::new();
        args_out.extend_from_slice(base_args);
        for arg in &cargo_args {
            args_out.push(arg);
        }

        let env = android_cargo_env(sdk_dir, host_os, android_target, variant, urls, prefer_dynamic)?;
        let env_refs = env
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect::<Vec<_>>();

        shell_env(&env_refs, &cargo_cwd, "rustup", &args_out)?;

        // Consume the native metadata immediately after each Cargo link, before any packaging
        // step can transform or discard the artifact.
        let profile = get_profile_from_args(args);
        let artifact = target_dir.join(format!(
            "{toolchain}/{profile}/lib{}.so",
            build_crate.replace('-', "_")
        ));
        let current = FontAssetManifest::from_native_file(&artifact)?;
        if let Some(previous) = &font_manifest {
            if previous != &current {
                return Err(format!(
                    "font manifests differ between Android targets; {toolchain} does not match the first target"
                ));
            }
        } else {
            font_manifest = Some(current);
        }
    }

    font_manifest.ok_or_else(|| "cannot package Android resources without a target font manifest".to_string())
}

/// Builds the `RUSTFLAGS` value for an Android `cargo rustc` invocation.
///
/// `prefer_dynamic`: debug builds pass `true` (dynamically linked `std` keeps
/// incremental relinks fast). Release and AAB builds pass `false` — `prefer-dynamic`
/// makes Rust ship `std` as a separate `libstd-<hash>.so`, and the toolchain's
/// prebuilt copy of that library is only 4 KB-page aligned, which fails Google
/// Play's 16 KB page-size requirement for apps targeting Android 15+. Static
/// `std` keeps the app a single self-contained, NDK-linked (16 KB-aligned) `.so`.
fn compose_android_rustflags(existing: Option<&str>, cfg_flag: &str, prefer_dynamic: bool, allow_features: bool) -> String {
    let mut rustflags = existing.unwrap_or_default().trim().to_string();
    if prefer_dynamic {
        let has_prefer_dynamic = rustflags
            .split_whitespace()
            .collect::<Vec<_>>()
            .windows(2)
            .any(|pair| pair == ["-C", "prefer-dynamic"])
            || rustflags
                .split_whitespace()
                .any(|token| token == "-Cprefer-dynamic");

        if !has_prefer_dynamic {
            if !rustflags.is_empty() {
                rustflags.push(' ');
            }
            rustflags.push_str("-C prefer-dynamic");
        }
    }
    if !cfg_flag.trim().is_empty() {
        if !rustflags.is_empty() {
            rustflags.push(' ');
        }
        rustflags.push_str(cfg_flag.trim());
    }
    // the caller's own allow list (`-Z allow-features=a,b` or `-Zallow-features=..`) stands
    if allow_features && !rustflags.split_whitespace().any(|token| token.starts_with("allow-features=") || token.starts_with("-Zallow-features=")) {
        if !rustflags.is_empty() {
            rustflags.push(' ');
        }
        rustflags.push_str("-Z allow-features=");
    }
    rustflags
}

/// Resolve the cargo target directory for android builds.
/// Defaults to `target/android` to avoid invalidating desktop build caches.
fn cargo_target_root(cwd: &Path) -> PathBuf {
    if let Some(target_dir) = std::env::var_os("CARGO_TARGET_DIR") {
        let target_dir = PathBuf::from(target_dir);
        if target_dir.is_absolute() {
            target_dir
        } else {
            cwd.join(target_dir)
        }
    } else {
        cwd.join("target")
    }
}

pub fn cargo_target_dir(cwd: &Path) -> PathBuf {
    if std::env::var_os("CARGO_TARGET_DIR").is_some() {
        cargo_target_root(cwd)
    } else {
        cargo_target_root(cwd).join("android")
    }
}

/// Final, resolved values for the manifest + APK/AAB packaging inputs.
/// Produced by `resolve_packaging_inputs` from CLI flags + Cargo.toml metadata
/// + sensible defaults, then consumed by both `build` and `build_aab`.
struct ResolvedPackagingInputs {
    /// Android package id (`com.foo.bar`). Becomes both the manifest `package=`
    /// attribute and the Java module path.
    java_url: String,
    /// Launcher label (`<application android:label="...">`).
    app_label: String,
    /// `android:versionCode` — monotonic integer, required by Play Store.
    version_code: u32,
    /// `android:versionName` — human-readable, e.g. "1.0.0".
    version_name: String,
    /// Effective NDK target / `android:minSdkVersion` for this build. None
    /// means use the cargo-makepad default from `urls.sdk_version`. Validated
    /// to be ≥ 21 (NDK floor) and ≤ `urls.target_sdk_version` (Android rule).
    min_sdk_version_override: Option<usize>,
    /// `<meta-data android:name="dev.makepad.hal_backend">`: the backend the app picked.
    hal_backend: Option<String>,
    /// `<meta-data android:name="dev.makepad.surface_snapshots">`: whether the app keeps surface snapshots.
    surface_snapshots: Option<bool>,
}

/// Resolve packaging inputs with priority: CLI flag > Cargo.toml metadata > built-in default.
///
/// Cargo.toml fields read:
///   `[package].version`                                  -> default `version_name`
///   `[package.metadata.packager].identifier`             -> default `package_name`
///   `[package.metadata.packager].product_name`           -> default `app_label`
///   `[package.metadata.makepad.android].version_code`    -> default `version_code`
///   `[package.metadata.makepad.android].version_name`    -> overrides `[package].version`
///   `[package.metadata.makepad.android].hal_backend`     -> the manifest's `dev.makepad.hal_backend`
///   `[package.metadata.makepad.android].surface_snapshots` -> the manifest's `dev.makepad.surface_snapshots`
fn resolve_packaging_inputs(
    build_crate: &str,
    binary_name: &str,
    package_name_flag: Option<String>,
    app_label_flag: Option<String>,
    version_code_flag: Option<VersionCodeStrategy>,
    version_name_flag: Option<String>,
    min_sdk_version_flag: Option<usize>,
    urls: &AndroidSDKUrls,
) -> Result<ResolvedPackagingInputs, String> {
    let underscore_binary = binary_name.replace('-', "_");
    let metadata = read_android_package_metadata(build_crate);

    let java_url = package_name_flag
        .or(metadata.identifier.clone())
        .unwrap_or_else(|| format!("dev.makepad.{underscore_binary}"));

    let app_label = app_label_flag
        .or(metadata.product_name.clone())
        .unwrap_or_else(|| {
            let mut chars = underscore_binary.chars();
            match chars.next() {
                Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        });

    let version_code_strategy = version_code_flag
        .or(metadata.version_code)
        .unwrap_or(VersionCodeStrategy::Explicit(1));
    let version_code = version_code_strategy.resolve();

    let version_name = version_name_flag
        .or(metadata.version_name_override.clone())
        .or(metadata.package_version.clone())
        .unwrap_or_else(|| "1.0".to_string());

    // Resolve and validate the per-app min SDK override. Default = unset,
    // meaning the build uses `urls.sdk_version` as before. When set, must be:
    //   - >= 21 (the NDK r28 floor for arm64; lower targets fail to build)
    //   - <= `urls.target_sdk_version` (Android rule: minSdk <= targetSdk)
    //   - >= `urls.sdk_version` (going *below* the cargo-makepad floor would
    //     require knowing for sure that all NDK extern fns Makepad uses still
    //     link cleanly at that lower API; we don't audit that automatically)
    let min_sdk_version_override =
        resolve_min_sdk_override(min_sdk_version_flag, metadata.min_sdk_version, urls)?;

    Ok(ResolvedPackagingInputs {
        java_url,
        app_label,
        version_code,
        version_name,
        min_sdk_version_override,
        hal_backend: metadata.hal_backend,
        surface_snapshots: metadata.surface_snapshots,
    })
}

/// The validated per-app min SDK override: the flag, else the package
/// metadata, else none. When set it must be ≥ 21 (the NDK r28 floor for
/// arm64), ≤ `urls.target_sdk_version` (Android rule: minSdk <= targetSdk)
/// and ≥ `urls.sdk_version` (going below the audited floor would require
/// knowing every NDK extern fn still links at that API).
pub fn resolve_min_sdk_override(
    min_sdk_version_flag: Option<usize>,
    metadata_min_sdk_version: Option<usize>,
    urls: &AndroidSDKUrls,
) -> Result<Option<usize>, String> {
    let min_sdk_version_override = min_sdk_version_flag.or(metadata_min_sdk_version);
    if let Some(min) = min_sdk_version_override {
        if min < 21 {
            return Err(format!(
                "min_sdk_version = {min} is below the NDK r28 arm64 floor of 21"
            ));
        }
        if min > urls.target_sdk_version {
            return Err(format!(
                "min_sdk_version = {min} cannot exceed targetSdkVersion = {} (Android rule: minSdk <= targetSdk)",
                urls.target_sdk_version
            ));
        }
        if min < urls.sdk_version {
            return Err(format!(
                "min_sdk_version = {min} is below cargo-makepad's audited floor of {}. Lowering further requires verifying all NDK extern fns still link at API {min}; if you've done that audit, raise cargo-makepad's `urls.sdk_version` instead.",
                urls.sdk_version
            ));
        }
    }
    Ok(min_sdk_version_override)
}

/// Inputs to `prepare_build`. Covers everything that influences the staged
/// `tmp_dir/AndroidManifest.xml` so the file can vary per build mode (release
/// APK vs debug APK vs Play Store AAB).
pub struct PrepareBuildOpts<'a> {
    pub build_crate: &'a str,
    /// The crate whose `resources/android/res` (launcher icon and the like) the
    /// APK carries: the app itself, or for the host APK the host crate.
    pub res_crate: &'a str,
    pub java_url: &'a str,
    pub app_label: &'a str,
    pub variant: &'a AndroidVariant,
    pub urls: &'a AndroidSDKUrls,
    pub version_code: u32,
    pub version_name: &'a str,
    pub debuggable: bool,
    /// The launcher activity's class (`MakepadApp`; the host APK's RunActivity), declared in the
    /// manifest as `.<launcher_class>`
    pub launcher_class: &'a str,
    pub extra_activities: &'a str,
    /// The app's `[package.metadata.makepad.android] hal_backend`.
    pub hal_backend: Option<&'a str>,
    /// The app's `[package.metadata.makepad.android] surface_snapshots`.
    pub surface_snapshots: Option<bool>,
}

/// The app's `[package.metadata.makepad.android]` keys that the Activity or the HAL read as
/// application meta-data, put before the manifest's first `</application>`. Without any, the
/// manifest is unchanged.
fn with_app_meta_data(manifest_xml: String, hal_backend: Option<&str>, surface_snapshots: Option<bool>) -> Result<String, String> {
    let mut meta = Vec::new();
    if let Some(backend) = hal_backend {
        meta.push(format!("<meta-data android:name=\"dev.makepad.hal_backend\" android:value=\"{backend}\" />"));
    }
    if surface_snapshots == Some(false) {
        meta.push("<meta-data android:name=\"dev.makepad.surface_snapshots\" android:value=\"false\" />".to_string());
    }
    if meta.is_empty() {
        return Ok(manifest_xml);
    }
    if !manifest_xml.contains("</application>") {
        return Err("[package.metadata.makepad.android]: the manifest has no </application> to put meta-data in".into());
    }
    Ok(manifest_xml.replacen("</application>", &format!("{}\n    </application>", meta.join("\n    ")), 1))
}

/// Replace `{key}` placeholders in a custom AndroidManifest template with the
/// values cargo-makepad always knows. Used when the app crate ships its own
/// `resources/android/AndroidManifest.xml.template`.
fn substitute_manifest_template(template: &str, args: &ManifestArgs<'_>) -> String {
    template
        .replace("{label}", args.label)
        .replace("{class_name}", args.class_name)
        .replace("{package_id}", args.url)
        .replace("{url}", args.url)
        .replace("{min_sdk_version}", &args.sdk_version.to_string())
        // `{sdk_version}` historically meant "the one SDK number" — alias to min
        // so older templates keep compiling. New templates should prefer
        // `{min_sdk_version}` / `{target_sdk_version}`.
        .replace("{sdk_version}", &args.sdk_version.to_string())
        .replace("{target_sdk_version}", &args.target_sdk_version.to_string())
        .replace("{version_code}", &args.version_code.to_string())
        .replace("{version_name}", args.version_name)
        .replace(
            "{debuggable}",
            if args.debuggable { "true" } else { "false" },
        )
}

fn prepare_build(opts: &PrepareBuildOpts<'_>) -> Result<BuildPaths, String> {
    let cwd = std::env::current_dir().unwrap();
    let target_dir = cargo_target_dir(&cwd);
    let underscore_build_crate = opts.build_crate.replace('-', "_");

    let tmp_dir = target_dir
        .join("makepad-android-apk")
        .join(&underscore_build_crate)
        .join("tmp");
    let out_dir = target_dir
        .join("makepad-android-apk")
        .join(&underscore_build_crate)
        .join("apk");
    let java_out_dir = target_dir
        .join("makepad-android-apk")
        .join(&underscore_build_crate)
        .join("java");
    let res_dir = tmp_dir.join("res");

    let _ = rmdir(&tmp_dir);
    let _ = rmdir(&out_dir);
    mkdir(&tmp_dir)?;
    mkdir(&out_dir)?;
    mkdir(&java_out_dir)?;

    let cargo_manifest_dir = android_tool_sources();
    cp_all(&cargo_manifest_dir.join("src/android/res"), &res_dir, false)?;

    let build_crate_dir = get_crate_dir(opts.build_crate)?;
    let app_android_res = get_crate_dir(opts.res_crate)?.join("resources/android/res");
    if app_android_res.is_dir() {
        cp_all(&app_android_res, &res_dir, false)?;
    }

    let android_icon_targets = [
        "mipmap-mdpi",
        "mipmap-hdpi",
        "mipmap-xhdpi",
        "mipmap-xxhdpi",
        "mipmap-xxxhdpi",
    ];
    let has_android_icon = android_icon_targets
        .iter()
        .all(|d| res_dir.join(d).join("ic_launcher.png").is_file());
    if !has_android_icon && !no_icon_requested() {
        eprintln!(
            "warning: missing Android launcher icons under {}. Add mipmap-*/ic_launcher.png files, or pass --no-icon to suppress this check.",
            res_dir.display()
        );
    }

    let manifest_args = ManifestArgs {
        label: opts.app_label,
        class_name: opts.launcher_class,
        url: opts.java_url,
        sdk_version: opts.urls.sdk_version,
        target_sdk_version: opts.urls.target_sdk_version,
        has_icon: has_android_icon,
        version_code: opts.version_code,
        version_name: opts.version_name,
        debuggable: opts.debuggable,
        extra_activities: opts.extra_activities,
    };

    // Custom manifest override: if `<crate>/resources/android/AndroidManifest.xml.template`
    // exists, use it after substituting `{key}` placeholders. Useful for declaring a
    // permissions/features set tailored to the app (Play Store rejects most of the
    // default kitchen-sink permission list without justification).
    let custom_template = build_crate_dir.join("resources/android/AndroidManifest.xml.template");
    let manifest_xml = if custom_template.is_file() {
        let template = fs::read_to_string(&custom_template)
            .map_err(|e| format!("Cant read custom manifest {:?}: {e}", custom_template))?;
        println!(
            "Using custom AndroidManifest template: {}",
            custom_template.display()
        );
        substitute_manifest_template(&template, &manifest_args)
    } else {
        opts.variant.manifest_xml(&manifest_args)
    };
    // a custom template gets them too, so the Cargo.toml lines are all an app needs
    let manifest_xml = with_app_meta_data(manifest_xml, opts.hal_backend, opts.surface_snapshots)?;
    let manifest_file = tmp_dir.join("AndroidManifest.xml");
    write_text(&manifest_file, &manifest_xml)?;

    let main_java = main_java(opts.java_url, opts.launcher_class != "MakepadApp");
    let java_path = opts.java_url.replace('.', "/");
    let java_file = tmp_dir.join(&java_path).join("MakepadApp.java");
    write_text(&java_file, &main_java)?;

    let xr_java = xr_java(opts.java_url);
    let xr_file = tmp_dir.join(&java_path).join("MakepadAppXr.java");
    write_text(&xr_file, &xr_java)?;

    let apk_filename = to_snakecase(opts.app_label);
    let dst_unaligned_apk = out_dir.join(format!("{apk_filename}.unaligned.apk"));
    let dst_apk = out_dir.join(format!("{apk_filename}.apk"));

    let _ = rm(&dst_unaligned_apk);
    let _ = rm(&dst_apk);

    Ok(BuildPaths {
        tmp_dir,
        out_dir,
        java_out_dir,
        res_dir,
        manifest_file,
        java_file,
        xr_file,
        dst_unaligned_apk,
        dst_apk,
    })
}

fn build_r_class(
    sdk_dir: &Path,
    build_paths: &BuildPaths,
    urls: &AndroidSDKUrls,
) -> Result<(), String> {
    let java_home = sdk_dir.join("openjdk");
    let cwd = std::env::current_dir().unwrap();

    shell_env(
        &[("JAVA_HOME", (java_home.to_str().unwrap()))],
        &cwd,
        &aapt_path(sdk_dir, urls).to_str().unwrap(),
        &[
            "package",
            "-f",
            "-m",
            "-I",
            (android_jar_path(sdk_dir, urls).to_str().unwrap()),
            "-S",
            (build_paths.res_dir.to_str().unwrap()),
            "-M",
            (build_paths.manifest_file.to_str().unwrap()),
            "-J",
            (build_paths.tmp_dir.to_str().unwrap()),
            "--custom-package",
            "dev.makepad.android",
            (build_paths.out_dir.to_str().unwrap()),
        ],
    )?;

    Ok(())
}

/// Makepad's own Java classes, each in `<class>.java`, compiled into every app.
const MAKEPAD_JAVA_CLASSES: &[&str] = &[
    "MakepadNative",
    "MakepadA11yProvider",
    "MakepadActivity",
    "NativeLayerContainer",
    "MakepadInputConnection",
    "MakepadNetwork",
    "MakepadSpeech",
    "MakepadSocketStream",
    "MakepadWebSocket",
    "MakepadWebSocketReader",
    "ByteArrayMediaDataSource",
    "VideoPlayer",
    "VideoPlayerRunnable",
    "OesDecodeSurface",
    "H264Encoder",
    // makepad-network's P-256 and TLS server (fleet identity) over Java security, for every app
    "FleetTls",
    "MakepadFileProvider",
    // components that run the app's Rust without its Activity (an app declares the ones it uses)
    "MakepadBackground",
    "MakepadReceiver",
    "MakepadIntentActivity",
    "MakepadJobService",
    "MakepadKeepAliveService",
];

fn compile_java(
    sdk_dir: &Path,
    build_paths: &BuildPaths,
    urls: &AndroidSDKUrls,
    extra_sources: &[PathBuf],
) -> Result<(), String> {
    let makepad_package_path = "dev/makepad/android";
    let cargo_manifest_dir = android_tool_sources();
    let java_home = sdk_dir.join("openjdk");
    let cwd = std::env::current_dir().unwrap();
    let javac_stamp = build_paths.java_out_dir.join("javac.inputs");

    let r_class_path = build_paths
        .tmp_dir
        .join(makepad_package_path)
        .join("R.java");
    let makepad_java_classes_dir = &cargo_manifest_dir
        .join("src/android/java/")
        .join(makepad_package_path);
    let mut java_sources = vec![r_class_path];
    java_sources.extend(MAKEPAD_JAVA_CLASSES.iter().map(|class| makepad_java_classes_dir.join(format!("{class}.java"))));
    java_sources.extend([build_paths.java_file.clone(), build_paths.xr_file.clone()]);
    java_sources.extend(extra_sources.iter().cloned());

    let mut hasher = DefaultHasher::new();
    for source in &java_sources {
        source.to_string_lossy().hash(&mut hasher);
        fs::read(source)
            .map_err(|e| format!("failed to read Java source {:?}: {e}", source))?
            .hash(&mut hasher);
    }
    let java_inputs_hash = format!("{:016x}", hasher.finish());

    let app_class_dir = build_paths
        .java_file
        .parent()
        .and_then(|path| path.strip_prefix(&build_paths.tmp_dir).ok())
        .ok_or_else(|| {
            format!(
                "failed to resolve Java output package for {:?}",
                build_paths.java_file
            )
        })?;
    let expected_outputs = [
        build_paths.java_out_dir.join("dev/makepad/android/R.class"),
        build_paths
            .java_out_dir
            .join("dev/makepad/android/MakepadActivity.class"),
        build_paths
            .java_out_dir
            .join(app_class_dir)
            .join("MakepadApp.class"),
        build_paths
            .java_out_dir
            .join(app_class_dir)
            .join("MakepadAppXr.class"),
    ];

    if fs::read_to_string(&javac_stamp)
        .map(|cached| cached.trim() == java_inputs_hash)
        .unwrap_or(false)
        && expected_outputs.iter().all(|path| path.is_file())
    {
        return Ok(());
    }

    let android_jar = android_jar_path(sdk_dir, urls);
    let _ = rmdir(&build_paths.java_out_dir);
    mkdir(&build_paths.java_out_dir)?;
    // Force UTF-8: Chinese Windows defaults javac to GBK, and UTF-8 comments
    // (e.g. em dashes) then fail with "unmappable character".
    let mut javac_args = vec![
        "-encoding",
        "UTF-8",
        "-source",
        "1.8",
        "-target",
        "1.8",
        "-Xlint:-options",
        "-classpath",
        android_jar.to_str().unwrap(),
        "-Xlint:deprecation",
        "-d",
        build_paths.java_out_dir.to_str().unwrap(),
    ];
    for source in &java_sources {
        javac_args.push(source.to_str().unwrap());
    }

    shell_env(
        &[("JAVA_HOME", (java_home.to_str().unwrap()))],
        &cwd,
        java_home.join("bin/javac").to_str().unwrap(),
        &javac_args,
    )?;
    write_text(&javac_stamp, &java_inputs_hash)?;

    Ok(())
}

fn build_dex(
    sdk_dir: &Path,
    build_paths: &BuildPaths,
    urls: &AndroidSDKUrls,
) -> Result<(), String> {
    let java_home = sdk_dir.join("openjdk");
    let cwd = std::env::current_dir().unwrap();

    let mut class_files: Vec<PathBuf> = ls(&build_paths.java_out_dir)?
        .into_iter()
        .filter(|rel| rel.extension().and_then(|ext| ext.to_str()) == Some("class"))
        .map(|rel| build_paths.java_out_dir.join(rel))
        .collect();

    class_files.sort();

    if class_files.is_empty() {
        return Err(format!(
            "No compiled Java class files found in {:?}",
            build_paths.java_out_dir
        ));
    }

    let _ = rmdir(&build_paths.out_dir);
    mkdir(&build_paths.out_dir)?;

    let d8_jar = d8_jar_path(sdk_dir, urls);
    let android_jar = android_jar_path(sdk_dir, urls);

    // Without --min-api, D8 defaults to API 1 and desugars interface DEFAULT
    // methods into `<Interface>$-CC` companion classes — which it cannot emit
    // for platform (android.jar) interfaces like LocationListener, so the
    // first GPS fix on Android 14+ crashes with NoClassDefFoundError
    // (LocationListener$-CC). Pass the effective minSdkVersion (`urls` already
    // carries any per-app override) so the dex matches the manifest; from API
    // 24 the runtime dispatches interface defaults natively and D8 skips the
    // desugaring altogether.
    let min_api = urls.sdk_version.to_string();
    let mut args: Vec<&str> = vec![
        "-cp",
        d8_jar.to_str().unwrap(),
        "com.android.tools.r8.D8",
        "--min-api",
        &min_api,
        "--classpath",
        android_jar.to_str().unwrap(),
        "--output",
        build_paths.out_dir.to_str().unwrap(),
    ];

    for class_file in &class_files {
        args.push(class_file.to_str().unwrap());
    }

    shell_env_cap(
        &[("JAVA_HOME", (java_home.to_str().unwrap()))],
        &cwd,
        java_home.join("bin/java").to_str().unwrap(),
        &args,
    )?;

    Ok(())
}

fn build_unaligned_apk(
    sdk_dir: &Path,
    build_paths: &BuildPaths,
    urls: &AndroidSDKUrls,
) -> Result<(), String> {
    let cwd = std::env::current_dir().unwrap();
    let java_home = sdk_dir.join("openjdk");

    shell_env(
        &[("JAVA_HOME", (java_home.to_str().unwrap()))],
        &cwd,
        aapt_path(sdk_dir, urls).to_str().unwrap(),
        &[
            "package",
            "-f",
            "-F",
            (build_paths.dst_unaligned_apk.to_str().unwrap()),
            "-I",
            (android_jar_path(sdk_dir, urls).to_str().unwrap()),
            "-M",
            (build_paths.manifest_file.to_str().unwrap()),
            "-S",
            (build_paths.res_dir.to_str().unwrap()),
            (build_paths.out_dir.to_str().unwrap()),
        ],
    )?;

    Ok(())
}

/// Returns the NDK prebuilt host directory name for the given host OS.
fn ndk_prebuilt_dir_candidates(host_os: HostOs) -> &'static [&'static str] {
    match host_os {
        HostOs::MacosX64 => &["darwin-x86_64"],
        // On Apple Silicon, older NDKs only ship darwin-x86_64 prebuilts.
        HostOs::MacosAarch64 => &["darwin-aarch64", "darwin-x86_64"],
        HostOs::WindowsX64 => &["windows-x86_64"],
        HostOs::LinuxX64 => &["linux-x86_64"],
        _ => panic!("Unsupported host OS"),
    }
}

fn ndk_version_sort_key(version: &str) -> Vec<u64> {
    version
        .split('.')
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect()
}

pub fn resolve_ndk_prebuilt_root(
    sdk_dir: &Path,
    host_os: HostOs,
    preferred_version: &str,
) -> Result<(String, PathBuf), String> {
    let prebuilt_candidates = ndk_prebuilt_dir_candidates(host_os);
    let ndk_root = sdk_dir.join("ndk");
    if !ndk_root.is_dir() {
        return Err(format!(
            "Android NDK directory not found: {:?}. Run `cargo makepad android install-toolchain` or copy an NDK into `ndk/<version>`.",
            ndk_root
        ));
    }

    let mut versions = Vec::new();
    for entry in
        std::fs::read_dir(&ndk_root).map_err(|e| format!("failed to read {:?}: {e}", ndk_root))?
    {
        let entry =
            entry.map_err(|e| format!("failed to read NDK entry in {:?}: {e}", ndk_root))?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(version) = path.file_name().and_then(|v| v.to_str()) else {
            continue;
        };
        for prebuilt in prebuilt_candidates {
            let prebuilt_root = path.join("toolchains/llvm/prebuilt").join(prebuilt);
            if prebuilt_root.is_dir() {
                versions.push((version.to_string(), prebuilt_root));
                break;
            }
        }
    }

    if versions.is_empty() {
        return Err(format!(
            "No compatible NDK toolchain found under {:?} for host prebuilts {:?}",
            ndk_root, prebuilt_candidates
        ));
    }

    if let Some((version, root)) = versions
        .iter()
        .find(|(version, _)| version == preferred_version)
    {
        return Ok((version.clone(), root.clone()));
    }

    versions.sort_by(|(a, _), (b, _)| ndk_version_sort_key(b).cmp(&ndk_version_sort_key(a)));
    Ok(versions.remove(0))
}

/// NDK host-prebuilt `llvm-readelf` path (`.exe` on Windows).
pub fn llvm_readelf_path(ndk_prebuilt_root: &Path) -> Option<PathBuf> {
    let bin = ndk_prebuilt_root.join("bin");
    for name in ["llvm-readelf", "llvm-readelf.exe"] {
        let candidate = bin.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Scan an ELF shared library for NEEDED entries using the NDK's llvm-readelf,
/// then bundle any non-system shared libraries found in the NDK sysroot.
///
/// System libraries (libc.so, libm.so, libdl.so, liblog.so, etc.) live on the
/// device and must NOT be bundled.  We detect "NDK-provided, non-system" libs by
/// checking whether the file exists in the sysroot's `usr/lib/<triple>/` directory
/// (the base dir, not the API-level sub-directory which only contains OS stubs).
fn bundle_ndk_shared_deps(
    sdk_dir: &Path,
    host_os: HostOs,
    urls: &AndroidSDKUrls,
    android_target: &AndroidTarget,
    so_path: &Path,
    abi: &str,
    build_paths: &BuildPaths,
) -> Result<(), String> {
    let (_ndk_version, ndk_prebuilt_root) =
        resolve_ndk_prebuilt_root(sdk_dir, host_os, urls.ndk_version_full)?;

    let Some(readelf_path) = llvm_readelf_path(&ndk_prebuilt_root) else {
        // Gracefully skip when the NDK toolchain doesn't include llvm-readelf
        // (e.g. a stripped SDK install).
        return Ok(());
    };

    // Run `llvm-readelf -d <so>` to list dynamic section entries.
    let cwd = std::env::current_dir().unwrap();
    let output = shell_env_cap(
        &[],
        &cwd,
        readelf_path.to_str().unwrap(),
        &["-d", so_path.to_str().unwrap()],
    )?;

    // The NDK sysroot lib directory for this target triple (base dir, NOT the
    // API-level subdirectory).  Files here that are real .so's (not linker
    // scripts / stubs) are NDK-provided and must be shipped inside the APK.
    let sysroot_lib_dir = ndk_prebuilt_root.join("sysroot/usr/lib").join(android_target.sys_dir());

    // Parse NEEDED entries from readelf output.  Each relevant line looks like:
    //   0x0000000000000001 (NEEDED) Shared library: [libc++_shared.so]
    for line in output.lines() {
        if !line.contains("(NEEDED)") {
            continue;
        }
        // Extract the library name between square brackets.
        let lib_name = match line.find('[').and_then(|start| {
            line[start + 1..]
                .find(']')
                .map(|end| &line[start + 1..start + 1 + end])
        }) {
            Some(name) => name,
            None => continue,
        };

        let candidate = sysroot_lib_dir.join(lib_name);
        if !candidate.exists() || !candidate.is_file() {
            // Either a system lib (only present on device) or not a real file —
            // nothing to bundle.
            continue;
        }

        // Extra guard: if the same filename also exists in the API-level
        // subdirectory it is an OS-provided stub and should NOT be bundled.
        let api_level_stub = sysroot_lib_dir
            .join(urls.sdk_version.to_string())
            .join(lib_name);
        if api_level_stub.exists() {
            continue;
        }

        // Copy the NDK-provided shared library into the APK.
        let binary_path = format!("lib/{abi}/{lib_name}");
        let dst_lib = build_paths.out_dir.join(&binary_path);
        cp(&candidate, &dst_lib, false)?;

        shell_env_cap(
            &[],
            &build_paths.out_dir,
            aapt_path(sdk_dir, urls).to_str().unwrap(),
            &[
                "add",
                build_paths.dst_unaligned_apk.to_str().unwrap(),
                &binary_path,
            ],
        )?;

        println!("  Bundled NDK shared dep: {lib_name} (for {abi})");
    }
    Ok(())
}

pub fn read_needed_shared_libs(
    sdk_dir: &Path,
    host_os: HostOs,
    urls: &AndroidSDKUrls,
    so_path: &Path,
) -> Result<Vec<String>, String> {
    let (_ndk_version, ndk_prebuilt_root) =
        resolve_ndk_prebuilt_root(sdk_dir, host_os, urls.ndk_version_full)?;

    let Some(readelf_path) = llvm_readelf_path(&ndk_prebuilt_root) else {
        return Ok(Vec::new());
    };

    let cwd = std::env::current_dir().unwrap();
    let output = shell_env_cap(
        &[],
        &cwd,
        readelf_path.to_str().unwrap(),
        &["-d", so_path.to_str().unwrap()],
    )?;

    let mut libs = Vec::new();
    for line in output.lines() {
        if !line.contains("(NEEDED)") {
            continue;
        }
        let Some(lib_name) = line.find('[').and_then(|start| {
            line[start + 1..]
                .find(']')
                .map(|end| &line[start + 1..start + 1 + end])
        }) else {
            continue;
        };
        libs.push(lib_name.to_string());
    }
    Ok(libs)
}

fn bundle_local_shared_deps(
    sdk_dir: &Path,
    host_os: HostOs,
    urls: &AndroidSDKUrls,
    android_target: &AndroidTarget,
    so_path: &Path,
    abi: &str,
    build_paths: &BuildPaths,
    build_dir: &Path,
) -> Result<(), String> {
    let mut pending = vec![so_path.to_path_buf()];
    let mut visited = HashSet::<String>::new();
    let search_dirs = [build_dir.to_path_buf(), build_dir.join("deps")];

    while let Some(current_so) = pending.pop() {
        for lib_name in read_needed_shared_libs(sdk_dir, host_os, urls, &current_so)? {
            if !visited.insert(lib_name.clone()) {
                continue;
            }

            let binary_path = format!("lib/{abi}/{lib_name}");
            let dst_lib = build_paths.out_dir.join(&binary_path);
            if dst_lib.exists() {
                continue;
            }

            let candidate = search_dirs
                .iter()
                .map(|dir| dir.join(&lib_name))
                .find(|path| path.is_file())
                .or_else(|| find_rustup_shared_lib(android_target, &lib_name));
            let Some(candidate) = candidate else {
                continue;
            };

            cp(&candidate, &dst_lib, false)?;
            shell_env_cap(
                &[],
                &build_paths.out_dir,
                aapt_path(sdk_dir, urls).to_str().unwrap(),
                &[
                    "add",
                    build_paths.dst_unaligned_apk.to_str().unwrap(),
                    &binary_path,
                ],
            )?;

            // A local Rust dylib can still depend on NDK-provided shared libs.
            bundle_ndk_shared_deps(
                sdk_dir,
                host_os,
                urls,
                android_target,
                &dst_lib,
                abi,
                build_paths,
            )?;

            println!("  Bundled local shared dep: {lib_name} (for {abi})");
            pending.push(candidate);
        }
    }

    Ok(())
}

fn find_rustup_shared_lib(android_target: &AndroidTarget, lib_name: &str) -> Option<PathBuf> {
    let rustup_home = std::env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            // Windows installs default to `%USERPROFILE%\.rustup`; Unix uses `$HOME`.
            std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map(|home| PathBuf::from(home).join(".rustup"))
        })?;
    let toolchains_dir = rustup_home.join("toolchains");
    let tail = Path::new("lib")
        .join("rustlib")
        .join(android_target.toolchain())
        .join("lib")
        .join(lib_name);

    for entry in fs::read_dir(toolchains_dir).ok()? {
        let Ok(entry) = entry else {
            continue;
        };
        let candidate = entry.path().join(&tail);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn add_rust_library(
    sdk_dir: &Path,
    host_os: HostOs,
    underscore_target: &str,
    build_paths: &BuildPaths,
    android_targets: &[AndroidTarget],
    args: &[String],
    variant: &AndroidVariant,
    urls: &AndroidSDKUrls,
) -> Result<PathBuf, String> {
    let cwd = std::env::current_dir().unwrap();
    let target_dir = cargo_target_dir(&cwd);
    let profile = get_profile_from_args(args);
    let mut build_dir = None;
    for android_target in android_targets {
        let abi = android_target.abi_identifier();
        mkdir(&build_paths.out_dir.join(format!("lib/{abi}")))?;

        let android_target_dir = android_target.toolchain();
        let binary_path = format!("lib/{abi}/libmakepad.so");
        if profile == "debug" {
            println!("WARNING - compiling a DEBUG build of the application, this creates a very slow and big app. Try adding --release for a fast, or --profile=small for a small build.");
        }
        let src_lib = target_dir.join(format!(
            "{android_target_dir}/{profile}/lib{underscore_target}.so"
        ));
        let current_build_dir = target_dir.join(format!("{android_target_dir}/{profile}"));
        build_dir = Some(current_build_dir.clone());
        let dst_lib = build_paths.out_dir.join(binary_path.clone());
        cp(&src_lib, &dst_lib, false)?;
        if profile != "debug" && underscore_target != JIT_HOST_LIB {
            strip_shipped(&dst_lib, &src_lib, true)?;
        }

        shell_env_cap(
            &[],
            &build_paths.out_dir,
            aapt_path(sdk_dir, urls).to_str().unwrap(),
            &[
                "add",
                (build_paths.dst_unaligned_apk.to_str().unwrap()),
                &binary_path,
            ],
        )?;

        // Scan libmakepad.so for NEEDED shared library dependencies and bundle
        // any that come from the NDK sysroot (e.g. libc++_shared.so).
        bundle_ndk_shared_deps(
            sdk_dir,
            host_os,
            urls,
            android_target,
            &dst_lib,
            abi,
            build_paths,
        )?;
        bundle_local_shared_deps(
            sdk_dir,
            host_os,
            urls,
            android_target,
            &src_lib,
            abi,
            build_paths,
            &current_build_dir,
        )?;

        // Bundle extra native-lib binaries named by the
        // `MAKEPAD_ANDROID_EXTRA_LIBS` env var (format: `name=path` entries
        // separated by `;`). Each `path` is copied into `lib/<abi>/<name>` and
        // added to the APK exactly like `libmakepad.so`. Intended for shipping
        // a helper *executable* as a `lib*.so` so it lands in the app's
        // nativeLibraryDir — the only location an Android `untrusted_app` may
        // exec a binary from. The bundled path must be the matching-ABI binary.
        if let Ok(extra) = std::env::var("MAKEPAD_ANDROID_EXTRA_LIBS") {
            for entry in extra.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                let (name, src) = entry.split_once('=').ok_or_else(|| {
                    format!("MAKEPAD_ANDROID_EXTRA_LIBS: bad entry {entry:?} (want name=path)")
                })?;
                let binary_path = format!("lib/{abi}/{}", name.trim());
                let dst_lib = build_paths.out_dir.join(&binary_path);
                cp(Path::new(src.trim()), &dst_lib, false)?;
                shell_env_cap(
                    &[],
                    &build_paths.out_dir,
                    aapt_path(sdk_dir, urls).to_str().unwrap(),
                    &[
                        "add",
                        build_paths.dst_unaligned_apk.to_str().unwrap(),
                        &binary_path,
                    ],
                )?;
                println!("  Bundled extra native lib: {} (for {abi})", name.trim());
            }
        }
    }
    // a Quest build carries the Khronos OpenXR loader: the HAL finds it and runs immersive
    if let AndroidVariant::Quest = variant {
        let binary_path = "lib/arm64-v8a/libopenxr_loader.so";
        cp(&quest_openxr_loader(), &build_paths.out_dir.join(binary_path), false)?;
        shell_env_cap(&[], &build_paths.out_dir, aapt_path(sdk_dir, urls).to_str().unwrap(),
            &["add", build_paths.dst_unaligned_apk.to_str().unwrap(), binary_path])?;
    }

    Ok(build_dir.unwrap())
}

/// The Khronos OpenXR loader for Android arm64, kept in-tree (`tools/cargo_makepad/quest`).
fn quest_openxr_loader() -> PathBuf {
    android_tool_sources().join("quest/libopenxr_loader.so")
}

fn add_resources(
    sdk_dir: &Path,
    build_crates: &[&str],
    build_paths: &BuildPaths,
    build_dir: &Path,
    android_targets: &[AndroidTarget],
    variant: &AndroidVariant,
    font_manifest: &FontAssetManifest,
    urls: &AndroidSDKUrls,
    args: &[String],
) -> Result<(), String> {
    let mut assets_to_add: Vec<String> = Vec::new();
    let package_root = build_paths.out_dir.join("assets/makepad");
    remove_existing_fonts(&package_root)?;
    let mut font_package = FontPackage::new(font_manifest);

    // each crate and the dependencies of each, once (the host APK carries several apps)
    let mut done: HashSet<String> = HashSet::new();
    for build_crate in build_crates {
        let build_crate = *build_crate;
        if done.insert(build_crate.to_string()) {
            let build_crate_dir = get_crate_dir(build_crate)?;
            add_assets_dir_to_apk(
                &build_paths.out_dir,
                &mut assets_to_add,
                build_crate,
                &build_crate_dir.join("resources"),
                "resources",
                &mut font_package,
            )?;
            add_font_assets_dir_to_apk(
                &build_paths.out_dir,
                &mut assets_to_add,
                build_crate,
                &build_crate_dir.join("fonts"),
                &build_crate_dir.join("resources"),
                &mut font_package,
            )?;
        }
        let deps = get_crate_dep_dirs(build_crate, &build_dir, &android_targets[0].toolchain(), args);
        for (name, dep_dir) in deps.iter() {
            if !done.insert(name.clone()) {
                continue;
            }
            add_assets_dir_to_apk(
                &build_paths.out_dir,
                &mut assets_to_add,
                name,
                &dep_dir.join("resources"),
                "resources",
                &mut font_package,
            )?;
            add_font_assets_dir_to_apk(
                &build_paths.out_dir,
                &mut assets_to_add,
                name,
                &dep_dir.join("fonts"),
                &dep_dir.join("resources"),
                &mut font_package,
            )?;
        }
    }
    let _ = variant;
    font_package.finish()?.print();

    // aapt add uses one compression method for all arguments. Store fonts separately so
    // AAsset_openFileDescriptor64 can map them; both APK paths zipalign after adding assets.
    for store_fonts in [false, true] {
        let mut aapt_args = vec!["add"];
        if store_fonts {
            aapt_args.extend(["-0", ""]);
        }
        aapt_args.push(build_paths.dst_unaligned_apk.to_str().unwrap());
        let first_asset = aapt_args.len();
        for asset in &assets_to_add {
            if is_font_path(Path::new(asset)) == store_fonts {
                aapt_args.push(asset);
            }
        }
        if aapt_args.len() == first_asset {
            continue;
        }
        shell_env_cap(
            &[],
            &build_paths.out_dir,
            aapt_path(sdk_dir, urls).to_str().unwrap(),
            &aapt_args,
        )?;
    }

    Ok(())
}

// resources/ios is iOS-only; resources/android ships as runtime assets minus
// the packaging inputs (manifest template, res/) already compiled into the package
fn is_supported_font_asset(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "ttf" | "otf" | "ttc" | "woff" | "woff2"
            )
        })
        .unwrap_or(false)
}

fn cp_android_runtime_assets(
    source_dir: &Path,
    dst_dir: &Path,
    logical_prefix: &str,
    font_package: &mut FontPackage<'_>,
) -> Result<(), String> {
    font_package.copy_tree_filtered(
        source_dir,
        dst_dir,
        logical_prefix,
        |relative| relative.starts_with("android") || relative.starts_with("ios"),
        |_| Ok(()),
    )?;
    let android_src = source_dir.join("android");
    if android_src.is_dir() {
        font_package.copy_tree_filtered(
            &android_src,
            &dst_dir.join("android"),
            &format!("{logical_prefix}/android"),
            |relative| {
                relative.starts_with("AndroidManifest.xml.template") || relative.starts_with("res")
            },
            |_| Ok(()),
        )?;
    }
    Ok(())
}

fn add_assets_dir_to_apk(
    out_dir: &Path,
    assets_to_add: &mut Vec<String>,
    crate_name: &str,
    source_dir: &Path,
    asset_subdir: &str,
    font_package: &mut FontPackage<'_>,
) -> Result<(), String> {
    if !source_dir.is_dir() {
        return Ok(());
    }

    let crate_name = crate_name.replace('-', "_");
    let dst_dir = out_dir.join(format!("assets/makepad/{crate_name}/{asset_subdir}"));
    cp_android_runtime_assets(
        source_dir,
        &dst_dir,
        &format!("{crate_name}/{asset_subdir}"),
        font_package,
    )?;

    let assets = ls(&dst_dir)?;
    for path in &assets {
        let path = path.display().to_string().replace("\\", "/");
        assets_to_add.push(format!("assets/makepad/{crate_name}/{asset_subdir}/{path}"));
    }
    Ok(())
}

fn add_font_assets_dir_to_apk(
    out_dir: &Path,
    assets_to_add: &mut Vec<String>,
    crate_name: &str,
    source_dir: &Path,
    resource_dir: &Path,
    font_package: &mut FontPackage<'_>,
) -> Result<(), String> {
    if !source_dir.is_dir() {
        return Ok(());
    }

    let crate_name = crate_name.replace('-', "_");
    let dst_dir = out_dir.join(format!("assets/makepad/{crate_name}/fonts"));
    font_package.copy_tree_filtered(
        source_dir,
        &dst_dir,
        &format!("{crate_name}/fonts"),
        |relative| {
            !is_supported_font_asset(relative)
                || (!is_font_path(relative) && resource_dir.join(relative).is_file())
        },
        |_| Ok(()),
    )?;
    for path in ls(&dst_dir)? {
        let path = path.display().to_string().replace("\\", "/");
        assets_to_add.push(format!("assets/makepad/{crate_name}/fonts/{path}"));
    }
    Ok(())
}

fn build_zipaligned_apk(
    sdk_dir: &Path,
    build_paths: &BuildPaths,
    urls: &AndroidSDKUrls,
) -> Result<(), String> {
    zipalign_apk(sdk_dir, urls, &build_paths.dst_unaligned_apk, &build_paths.dst_apk)
}

/// `zipalign -f 4 <unaligned> <aligned>` with the SDK's build tools.
pub fn zipalign_apk(
    sdk_dir: &Path,
    urls: &AndroidSDKUrls,
    unaligned: &Path,
    aligned: &Path,
) -> Result<(), String> {
    let cwd = unaligned
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| std::env::current_dir().unwrap());
    shell_env_cap(
        &[],
        &cwd,
        zipalign_path(sdk_dir, urls).to_str().unwrap(),
        &[
            "-v",
            "-f",
            "4",
            (unaligned.to_str().unwrap()),
            (aligned.to_str().unwrap()),
        ],
    )?;

    Ok(())
}

fn sign_apk(sdk_dir: &Path, build_paths: &BuildPaths, urls: &AndroidSDKUrls) -> Result<(), String> {
    sign_apk_debug(sdk_dir, urls, &build_paths.dst_apk)
}

/// Sign `apk` in place with the bundled debug keystore (apksigner).
pub fn sign_apk_debug(sdk_dir: &Path, urls: &AndroidSDKUrls, apk: &Path) -> Result<(), String> {
    let cwd = std::env::current_dir().unwrap();
    let cargo_manifest_dir = android_tool_sources();
    let java_home = sdk_dir.join("openjdk");

    shell_env_cap(
        &[("JAVA_HOME", (java_home.to_str().unwrap()))],
        &cwd,
        java_home.join("bin/java").to_str().unwrap(),
        &[
            "-jar",
            (apksigner_jar_path(sdk_dir, urls).to_str().unwrap()),
            "sign",
            "-v",
            "-ks",
            (cargo_manifest_dir.join("debug.keystore").to_str().unwrap()),
            "--ks-key-alias",
            "androiddebugkey",
            "--ks-pass",
            "pass:android",
            (apk.to_str().unwrap()),
        ],
    )?;

    Ok(())
}

// ============================================================================
// AAB (Android App Bundle) build pipeline.
//
// Unlike the legacy APK pipeline which uses aapt v1 + apksigner, AABs require:
//   1. aapt2 compile + aapt2 link --proto-format  -> proto-format base APK
//   2. Repackage into the bundletool "module zip" layout
//      (manifest/, dex/, res/, lib/, assets/, resources.pb)
//   3. bundletool build-bundle -> .aab
//   4. jarsigner               -> signed .aab
//
// The Play Store rejects debug-signed AABs, so the keystore is configurable.
// ============================================================================

/// Where to place the AAB-specific intermediate and output files.
struct AabPaths {
    staged_assets_dir: PathBuf,
    staged_libs_dir: PathBuf,
    symbols_dir: PathBuf,
    compiled_res_zip: PathBuf,
    proto_apk: PathBuf,
    base_module_dir: PathBuf,
    base_module_zip: PathBuf,
    dst_aab: PathBuf,
}

fn prepare_aab_paths(build_crate: &str, app_label: &str) -> Result<AabPaths, String> {
    let cwd = std::env::current_dir().unwrap();
    let target_dir = cargo_target_dir(&cwd);
    let underscore_build_crate = build_crate.replace('-', "_");
    let aab_dir = target_dir
        .join("makepad-android-aab")
        .join(&underscore_build_crate);
    let _ = rmdir(&aab_dir);
    mkdir(&aab_dir)?;

    let staged_assets_dir = aab_dir.join("assets");
    let staged_libs_dir = aab_dir.join("lib");
    let symbols_dir = aab_dir.join("symbols");
    let compiled_res_zip = aab_dir.join("compiled_res.zip");
    let proto_apk = aab_dir.join("base_proto.apk");
    let base_module_dir = aab_dir.join("base");
    let base_module_zip = aab_dir.join("base.zip");
    let dst_aab = aab_dir.join(format!("{}.aab", to_snakecase(app_label)));

    mkdir(&staged_assets_dir)?;
    mkdir(&staged_libs_dir)?;

    Ok(AabPaths {
        staged_assets_dir,
        staged_libs_dir,
        symbols_dir,
        compiled_res_zip,
        proto_apk,
        base_module_dir,
        base_module_zip,
        dst_aab,
    })
}

/// Mirror of `add_assets_dir_to_apk` that only stages files into a directory tree
/// (no aapt invocation). Output structure: `<assets_root>/makepad/<crate>/<asset_subdir>/...`.
fn stage_makepad_assets_subdir(
    assets_root: &Path,
    crate_name: &str,
    source_dir: &Path,
    asset_subdir: &str,
    font_package: &mut FontPackage<'_>,
) -> Result<(), String> {
    if !source_dir.is_dir() {
        return Ok(());
    }
    let crate_name = crate_name.replace('-', "_");
    let dst_dir = assets_root.join(format!("makepad/{crate_name}/{asset_subdir}"));
    cp_android_runtime_assets(
        source_dir,
        &dst_dir,
        &format!("{crate_name}/{asset_subdir}"),
        font_package,
    )
}

/// Mirror of `add_font_assets_dir_to_apk` that only stages files into a directory tree.
fn stage_makepad_font_subdir(
    assets_root: &Path,
    crate_name: &str,
    source_dir: &Path,
    resource_dir: &Path,
    font_package: &mut FontPackage<'_>,
) -> Result<(), String> {
    if !source_dir.is_dir() {
        return Ok(());
    }
    let crate_name = crate_name.replace('-', "_");
    let dst_dir = assets_root.join(format!("makepad/{crate_name}/fonts"));
    font_package.copy_tree_filtered(
        source_dir,
        &dst_dir,
        &format!("{crate_name}/fonts"),
        |relative| {
            !is_supported_font_asset(relative)
                || (!is_font_path(relative) && resource_dir.join(relative).is_file())
        },
        |_| Ok(()),
    )
}

fn stage_aab_assets(
    build_crate: &str,
    assets_root: &Path,
    build_dir: &Path,
    android_targets: &[AndroidTarget],
    variant: &AndroidVariant,
    font_manifest: &FontAssetManifest,
    args: &[String],
) -> Result<(), String> {
    remove_existing_fonts(&assets_root.join("makepad"))?;
    let mut font_package = FontPackage::new(font_manifest);
    let build_crate_dir = get_crate_dir(build_crate)?;
    stage_makepad_assets_subdir(
        assets_root,
        build_crate,
        &build_crate_dir.join("resources"),
        "resources",
        &mut font_package,
    )?;
    stage_makepad_font_subdir(
        assets_root,
        build_crate,
        &build_crate_dir.join("fonts"),
        &build_crate_dir.join("resources"),
        &mut font_package,
    )?;

    let deps = get_crate_dep_dirs(build_crate, build_dir, &android_targets[0].toolchain(), args);
    for (name, dep_dir) in deps.iter() {
        stage_makepad_assets_subdir(
            assets_root,
            name,
            &dep_dir.join("resources"),
            "resources",
            &mut font_package,
        )?;
        stage_makepad_font_subdir(
            assets_root,
            name,
            &dep_dir.join("fonts"),
            &dep_dir.join("resources"),
            &mut font_package,
        )?;
    }
    let _ = variant;
    font_package.finish()?.print();
    Ok(())
}

/// Mirror of `bundle_ndk_shared_deps` that only stages files into `libs_root/<abi>/`.
fn stage_ndk_shared_deps_for_so(
    sdk_dir: &Path,
    host_os: HostOs,
    urls: &AndroidSDKUrls,
    android_target: &AndroidTarget,
    so_path: &Path,
    abi: &str,
    libs_root: &Path,
) -> Result<(), String> {
    let (_ndk_version, ndk_prebuilt_root) =
        resolve_ndk_prebuilt_root(sdk_dir, host_os, urls.ndk_version_full)?;
    let Some(readelf_path) = llvm_readelf_path(&ndk_prebuilt_root) else {
        return Ok(());
    };
    let cwd = std::env::current_dir().unwrap();
    let output = shell_env_cap(
        &[],
        &cwd,
        readelf_path.to_str().unwrap(),
        &["-d", so_path.to_str().unwrap()],
    )?;
    let sysroot_lib_dir = ndk_prebuilt_root.join("sysroot/usr/lib").join(android_target.sys_dir());
    for line in output.lines() {
        if !line.contains("(NEEDED)") {
            continue;
        }
        let lib_name = match line.find('[').and_then(|start| {
            line[start + 1..]
                .find(']')
                .map(|end| &line[start + 1..start + 1 + end])
        }) {
            Some(name) => name,
            None => continue,
        };
        let candidate = sysroot_lib_dir.join(lib_name);
        if !candidate.exists() || !candidate.is_file() {
            continue;
        }
        let api_level_stub = sysroot_lib_dir
            .join(urls.sdk_version.to_string())
            .join(lib_name);
        if api_level_stub.exists() {
            continue;
        }
        let dst_lib = libs_root.join(abi).join(lib_name);
        if dst_lib.exists() {
            continue;
        }
        cp(&candidate, &dst_lib, false)?;
        println!("  Bundled NDK shared dep: {lib_name} (for {abi})");
    }
    Ok(())
}

/// Mirror of `bundle_local_shared_deps` that only stages into `libs_root/<abi>/`.
fn stage_local_shared_deps(
    sdk_dir: &Path,
    host_os: HostOs,
    urls: &AndroidSDKUrls,
    android_target: &AndroidTarget,
    so_path: &Path,
    abi: &str,
    libs_root: &Path,
    build_dir: &Path,
) -> Result<(), String> {
    let mut pending = vec![so_path.to_path_buf()];
    let mut visited = HashSet::<String>::new();
    let search_dirs = [build_dir.to_path_buf(), build_dir.join("deps")];
    while let Some(current_so) = pending.pop() {
        for lib_name in read_needed_shared_libs(sdk_dir, host_os, urls, &current_so)? {
            if !visited.insert(lib_name.clone()) {
                continue;
            }
            let dst_lib = libs_root.join(abi).join(&lib_name);
            if dst_lib.exists() {
                continue;
            }
            let candidate = search_dirs
                .iter()
                .map(|dir| dir.join(&lib_name))
                .find(|path| path.is_file())
                .or_else(|| find_rustup_shared_lib(android_target, &lib_name));
            let Some(candidate) = candidate else {
                continue;
            };
            cp(&candidate, &dst_lib, false)?;
            stage_ndk_shared_deps_for_so(
                sdk_dir,
                host_os,
                urls,
                android_target,
                &dst_lib,
                abi,
                libs_root,
            )?;
            println!("  Bundled local shared dep: {lib_name} (for {abi})");
            pending.push(candidate);
        }
    }
    Ok(())
}

fn stage_aab_native_libs(
    sdk_dir: &Path,
    host_os: HostOs,
    underscore_target: &str,
    libs_root: &Path,
    android_targets: &[AndroidTarget],
    args: &[String],
    variant: &AndroidVariant,
    urls: &AndroidSDKUrls,
) -> Result<PathBuf, String> {
    let cwd = std::env::current_dir().unwrap();
    let target_dir = cargo_target_dir(&cwd);
    let profile = get_profile_from_args(args);
    let mut build_dir = None;
    for android_target in android_targets {
        let abi = android_target.abi_identifier();
        mkdir(&libs_root.join(abi))?;

        let android_target_dir = android_target.toolchain();
        if profile == "debug" {
            println!("WARNING - compiling a DEBUG build of the application, this creates a very slow and big app. Try adding --release for a fast, or --profile=small for a small build.");
        }
        let src_lib = target_dir.join(format!(
            "{android_target_dir}/{profile}/lib{underscore_target}.so"
        ));
        let current_build_dir = target_dir.join(format!("{android_target_dir}/{profile}"));
        build_dir = Some(current_build_dir.clone());
        let dst_lib = libs_root.join(abi).join("libmakepad.so");
        cp(&src_lib, &dst_lib, false)?;
        if profile != "debug" && underscore_target != JIT_HOST_LIB {
            strip_shipped(&dst_lib, &src_lib, true)?;
        }

        stage_ndk_shared_deps_for_so(
            sdk_dir,
            host_os,
            urls,
            android_target,
            &dst_lib,
            abi,
            libs_root,
        )?;
        stage_local_shared_deps(
            sdk_dir,
            host_os,
            urls,
            android_target,
            &src_lib,
            abi,
            libs_root,
            &current_build_dir,
        )?;
    }
    if let AndroidVariant::Quest = variant {
        cp(&quest_openxr_loader(), &libs_root.join("arm64-v8a/libopenxr_loader.so"), false)?;
    }
    Ok(build_dir.unwrap())
}

/// Whether an ELF file has the full symbol table (`SHT_SYMTAB`), which stripping takes out.
fn has_symbol_table(elf: &[u8]) -> bool {
    fn number(elf: &[u8], at: usize, len: usize) -> Option<usize> {
        let bytes = elf.get(at..at.checked_add(len)?)?;
        usize::try_from(bytes.iter().rev().fold(0u64, |value, byte| value << 8 | u64::from(*byte))).ok()
    }
    const SHT_SYMTAB: usize = 2;
    let search = || {
        // where the section headers start, their size and their count, in ELF32 and in ELF64
        let (start, stride, count) = match elf.get(..6)? {
            b"\x7fELF\x01\x01" => (number(elf, 0x20, 4)?, number(elf, 0x2e, 2)?, number(elf, 0x30, 2)?),
            b"\x7fELF\x02\x01" => (number(elf, 0x28, 8)?, number(elf, 0x3a, 2)?, number(elf, 0x3c, 2)?),
            _ => return None,
        };
        (0..count).find(|i| start.checked_add(i * stride + 4).and_then(|at| number(elf, at, 4)) == Some(SHT_SYMTAB))
    };
    search().is_some()
}

/// The symbols of the bundle's app library for each ABI, as (path in the bundle's metadata, file).
/// The Play Console names the frames of native crashes with them; no device downloads them.
fn collect_aab_symbols(
    underscore_target: &str,
    symbols_root: &Path,
    android_targets: &[AndroidTarget],
    args: &[String],
) -> Result<Vec<(String, PathBuf)>, String> {
    let profile = get_profile_from_args(args);
    // a debug build ships its symbols in the library
    if profile == "debug" {
        return Ok(Vec::new());
    }
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let target_dir = cargo_target_dir(&cwd);
    let mut symbols = Vec::new();
    for android_target in android_targets {
        let abi = android_target.abi_identifier();
        let built = target_dir.join(format!("{}/{profile}/lib{underscore_target}.so", android_target.toolchain()));
        let elf = fs::read(&built).map_err(|e| format!("Can't read {built:?}: {e}"))?;
        if !has_symbol_table(&elf) {
            println!("  No native symbols for {abi}: profile {profile} strips them");
            continue;
        }
        let dir = symbols_root.join(abi);
        mkdir(&dir)?;
        let file = dir.join("libmakepad.so.sym");
        if !copy_symbols(&built, &file)? {
            println!("  No native symbols for {abi}: this toolchain has no rust-objcopy");
            continue;
        }
        symbols.push((format!("com.android.tools.build.debugsymbols/{abi}/libmakepad.so.sym"), file));
    }
    Ok(symbols)
}

fn aapt2_compile_resources(
    sdk_dir: &Path,
    res_dir: &Path,
    out_zip: &Path,
    urls: &AndroidSDKUrls,
) -> Result<(), String> {
    let cwd = std::env::current_dir().unwrap();
    shell_env_cap(
        &[],
        &cwd,
        aapt2_path(sdk_dir, urls).to_str().unwrap(),
        &[
            "compile",
            "--dir",
            res_dir.to_str().unwrap(),
            "-o",
            out_zip.to_str().unwrap(),
        ],
    )?;
    Ok(())
}

fn aapt2_link_proto_apk(
    sdk_dir: &Path,
    manifest_xml: &Path,
    compiled_res_zip: &Path,
    assets_dir: &Path,
    out_apk: &Path,
    r_java_dir: &Path,
    urls: &AndroidSDKUrls,
) -> Result<(), String> {
    let cwd = std::env::current_dir().unwrap();
    let android_jar = android_jar_path(sdk_dir, urls);
    let android_jar_str = android_jar.to_str().unwrap().to_string();
    let manifest_str = manifest_xml.to_str().unwrap().to_string();
    let out_str = out_apk.to_str().unwrap().to_string();
    let r_java_dir_str = r_java_dir.to_str().unwrap().to_string();
    let res_zip_str = compiled_res_zip.to_str().unwrap().to_string();
    let assets_str = assets_dir.to_str().unwrap().to_string();

    let has_assets = assets_dir.is_dir() && ls(assets_dir).map(|v| !v.is_empty()).unwrap_or(false);

    let mut args: Vec<&str> = vec![
        "link",
        "--proto-format",
        "--auto-add-overlay",
        "-I",
        &android_jar_str,
        "--manifest",
        &manifest_str,
        "-o",
        &out_str,
        "--java",
        &r_java_dir_str,
        "--custom-package",
        "dev.makepad.android",
    ];
    if has_assets {
        args.push("-A");
        args.push(&assets_str);
    }
    args.push(&res_zip_str);
    shell_env_cap(
        &[],
        &cwd,
        aapt2_path(sdk_dir, urls).to_str().unwrap(),
        &args,
    )?;
    Ok(())
}

/// Repackage a proto-format APK produced by `aapt2 link --proto-format` into
/// the bundle module layout that bundletool expects, then zip it.
///
/// Layout produced under `base_dir`:
///   manifest/AndroidManifest.xml   <- moved from APK root
///   dex/classes.dex                <- copied from d8 output
///   res/...                        <- carried from proto APK as-is
///   resources.pb                   <- carried from proto APK
///   assets/...                     <- carried from proto APK (added via aapt2 -A)
///   lib/<abi>/*.so                 <- copied from staged libs dir
fn assemble_aab_base_module(
    sdk_dir: &Path,
    proto_apk: &Path,
    classes_dex: &Path,
    libs_root: &Path,
    base_dir: &Path,
    base_zip: &Path,
) -> Result<(), String> {
    let _ = rmdir(base_dir);
    mkdir(base_dir)?;

    // Extract proto APK entries into the base dir, rewriting the manifest path.
    let mut zip_file =
        File::open(proto_apk).map_err(|e| format!("Cant open proto APK {:?}: {e}", proto_apk))?;
    let directory = zip_read_central_directory(&mut zip_file)
        .map_err(|e| format!("Cant read proto APK {:?}: {:?}", proto_apk, e))?;

    for header in &directory.file_headers {
        let entry_name = &header.file_name;
        if entry_name.ends_with('/') {
            continue;
        }
        let data = header
            .extract(&mut zip_file)
            .map_err(|e| format!("Failed to extract {entry_name} from proto APK: {:?}", e))?;
        let dst_rel = if entry_name == "AndroidManifest.xml" {
            "manifest/AndroidManifest.xml".to_string()
        } else {
            entry_name.clone()
        };
        let dst_path = base_dir.join(&dst_rel);
        mkdir(dst_path.parent().unwrap())?;
        let mut f =
            File::create(&dst_path).map_err(|e| format!("Cant write {:?}: {e}", dst_path))?;
        f.write_all(&data)
            .map_err(|e| format!("Cant write to {:?}: {e}", dst_path))?;
    }

    // dex/classes.dex
    cp(classes_dex, &base_dir.join("dex/classes.dex"), false)?;

    // lib/<abi>/*.so (only if the staged libs dir actually has anything).
    if libs_root.is_dir() && ls(libs_root).map(|v| !v.is_empty()).unwrap_or(false) {
        cp_all(libs_root, &base_dir.join("lib"), false)?;
    }

    // Zip the base module using the bundled `jar` tool. `M` flag suppresses
    // META-INF/MANIFEST.MF; bundletool rejects modules with an unexpected
    // META-INF entry.
    let java_home = sdk_dir.join("openjdk");
    let jar_bin = java_home.join("bin/jar");
    if base_zip.is_file() {
        rm(base_zip)?;
    }
    shell_env_cap(
        &[("JAVA_HOME", java_home.to_str().unwrap())],
        base_dir,
        jar_bin.to_str().unwrap(),
        &["cMf", base_zip.to_str().unwrap(), "."],
    )?;

    Ok(())
}

/// The bundle's `BundleConfig.json`: the APKs made from it store fonts uncompressed, as our own
/// APKs do, so the app maps them from the APK. The globs are case-sensitive.
fn aab_bundle_config() -> String {
    let globs = FONT_EXTENSIONS.iter()
        .flat_map(|extension| [extension.to_string(), extension.to_ascii_uppercase()])
        .map(|extension| format!("\"assets/**.{extension}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{{\"compression\": {{\"uncompressedGlob\": [{globs}]}}}}\n")
}

fn run_bundletool_build_bundle(
    sdk_dir: &Path,
    base_zip: &Path,
    symbols: &[(String, PathBuf)],
    aab_path: &Path,
) -> Result<(), String> {
    let java_home = sdk_dir.join("openjdk");
    let bundletool = bundletool_jar_path(sdk_dir);
    if !bundletool.is_file() {
        return Err(format!(
            "bundletool jar not found at {:?}. Re-run `cargo makepad android install-toolchain` to download it.",
            bundletool
        ));
    }
    if aab_path.is_file() {
        rm(aab_path)?;
    }
    let cwd = std::env::current_dir().unwrap();
    let modules_arg = format!("--modules={}", base_zip.display());
    let output_arg = format!("--output={}", aab_path.display());
    let config = base_zip.with_file_name("BundleConfig.json");
    write_text(&config, &aab_bundle_config())?;
    let config_arg = format!("--config={}", config.display());
    let metadata_args: Vec<String> = symbols.iter()
        .map(|(bundle_path, file)| format!("--metadata-file={bundle_path}:{}", file.display()))
        .collect();
    let mut args = vec![
        "-jar",
        bundletool.to_str().unwrap(),
        "build-bundle",
        &modules_arg,
        &config_arg,
        &output_arg,
    ];
    args.extend(metadata_args.iter().map(String::as_str));
    shell_env_cap(
        &[("JAVA_HOME", java_home.to_str().unwrap())],
        &cwd,
        java_home.join("bin/java").to_str().unwrap(),
        &args,
    )?;
    Ok(())
}

/// Pick a jarsigner binary from (in order): the bundled JDK, JAVA_HOME, PATH.
fn resolve_jarsigner(sdk_dir: &Path) -> Option<PathBuf> {
    let bundled = sdk_dir.join("openjdk/bin/jarsigner");
    let bundled_exe = sdk_dir.join("openjdk/bin/jarsigner.exe");
    if bundled.is_file() {
        return Some(bundled);
    }
    if bundled_exe.is_file() {
        return Some(bundled_exe);
    }
    if let Some(java_home) = std::env::var_os("JAVA_HOME") {
        let from_home = PathBuf::from(&java_home).join("bin/jarsigner");
        let from_home_exe = PathBuf::from(&java_home).join("bin/jarsigner.exe");
        if from_home.is_file() {
            return Some(from_home);
        }
        if from_home_exe.is_file() {
            return Some(from_home_exe);
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            for name in ["jarsigner", "jarsigner.exe"] {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

#[derive(Debug)]
pub struct AabSigningOpts {
    pub keystore: PathBuf,
    pub storepass: String,
    pub key_alias: String,
    pub keypass: String,
}

fn sign_aab(sdk_dir: &Path, aab_path: &Path, opts: &AabSigningOpts) -> Result<(), String> {
    let jarsigner = resolve_jarsigner(sdk_dir).ok_or_else(|| {
        "jarsigner not found. Re-run `cargo makepad android install-toolchain` to extract it, or set JAVA_HOME to a full JDK install."
            .to_string()
    })?;
    let java_home = sdk_dir.join("openjdk");
    let cwd = std::env::current_dir().unwrap();
    shell_env_cap(
        &[("JAVA_HOME", java_home.to_str().unwrap())],
        &cwd,
        jarsigner.to_str().unwrap(),
        &[
            "-keystore",
            opts.keystore.to_str().unwrap(),
            "-storepass",
            &opts.storepass,
            "-keypass",
            &opts.keypass,
            aab_path.to_str().unwrap(),
            &opts.key_alias,
        ],
    )?;
    Ok(())
}

pub struct BuildAabResult {
    #[allow(dead_code)]
    pub dst_aab: PathBuf,
}

pub fn build_aab(
    sdk_dir: &Path,
    host_os: HostOs,
    package_name: Option<String>,
    app_label: Option<String>,
    version_code: Option<VersionCodeStrategy>,
    version_name: Option<String>,
    min_sdk_version: Option<usize>,
    args: &[String],
    android_targets: &[AndroidTarget],
    variant: &AndroidVariant,
    _config: &AndroidConfig,
    urls: &AndroidSDKUrls,
    signing: Option<AabSigningOpts>,
) -> Result<BuildAabResult, String> {
    let build_crate = get_build_crate_from_args(args)?;
    let binary_name =
        get_package_binary_name(build_crate).unwrap_or_else(|| build_crate.to_string());
    let underscore_build_crate = build_crate.replace('-', "_");

    let resolved = resolve_packaging_inputs(
        build_crate,
        &binary_name,
        package_name,
        app_label,
        version_code,
        version_name,
        min_sdk_version,
        urls,
    )?;
    // Apply the per-app min SDK override by mutating a copy of urls. Downstream
    // code (NDK clang triple, sysroot stub lookup, manifest emission) reads
    // `urls.sdk_version`, so this single point of override propagates cleanly.
    let mut effective_urls = *urls;
    if let Some(min) = resolved.min_sdk_version_override {
        effective_urls.sdk_version = min;
    }
    let urls = &effective_urls;

    if let Some(icon) = resolve_app_icon_env(build_crate)? {
        for (var, value) in APP_ICON_ENV_VARS.iter().zip(icon.iter()) {
            std::env::set_var(var, value);
        }
    }

    let font_manifest = rust_build(
        sdk_dir,
        host_os,
        build_crate,
        args,
        android_targets,
        variant,
        urls,
        // AAB: statically link `std` so the bundle has no separate libstd.so
        // (the toolchain's prebuilt one is only 4 KB-page aligned, which fails
        // Play's 16 KB page-size requirement).
        false,
    )?;
    // AABs uploaded to Play Store must have `android:debuggable="false"`. Force
    // it here regardless of cargo profile so we never produce an unshippable AAB.
    let prep_opts = PrepareBuildOpts {
        build_crate,
        res_crate: build_crate,
        java_url: &resolved.java_url,
        app_label: &resolved.app_label,
        variant,
        urls,
        version_code: resolved.version_code,
        version_name: &resolved.version_name,
        debuggable: false,
        launcher_class: "MakepadApp",
        extra_activities: "",
        hal_backend: resolved.hal_backend.as_deref(),
        surface_snapshots: resolved.surface_snapshots,
    };
    let build_paths = prepare_build(&prep_opts)?;
    let aab_paths = prepare_aab_paths(build_crate, &resolved.app_label)?;

    println!(
        "Building AAB (package={}, label={}, versionCode={}, versionName={})",
        resolved.java_url, resolved.app_label, resolved.version_code, resolved.version_name
    );

    // Stage native libs.
    let build_dir = stage_aab_native_libs(
        sdk_dir,
        host_os,
        &underscore_build_crate,
        &aab_paths.staged_libs_dir,
        android_targets,
        args,
        variant,
        urls,
    )?;

    let symbols = collect_aab_symbols(
        &underscore_build_crate,
        &aab_paths.symbols_dir,
        android_targets,
        args,
    )?;

    // Stage assets (mirrors `add_resources` / `add_assets_dir_to_apk` / font logic).
    stage_aab_assets(
        build_crate,
        &aab_paths.staged_assets_dir,
        &build_dir,
        android_targets,
        variant,
        &font_manifest,
        args,
    )?;

    // aapt2 compile + link --proto-format. Assets are picked up via -A. The link
    // also writes R.java, so the IDs javac bakes in match the bundle's resources.
    aapt2_compile_resources(
        sdk_dir,
        &build_paths.res_dir,
        &aab_paths.compiled_res_zip,
        urls,
    )?;
    aapt2_link_proto_apk(
        sdk_dir,
        &build_paths.manifest_file,
        &aab_paths.compiled_res_zip,
        &aab_paths.staged_assets_dir,
        &aab_paths.proto_apk,
        &build_paths.tmp_dir,
        urls,
    )?;

    // Reuse the existing javac / d8 pipeline; outputs `classes.dex` into
    // `build_paths.out_dir`.
    compile_java(sdk_dir, &build_paths, urls, &[])?;
    build_dex(sdk_dir, &build_paths, urls)?;
    let classes_dex = build_paths.out_dir.join("classes.dex");
    if !classes_dex.is_file() {
        return Err(format!(
            "d8 did not produce classes.dex at {:?}",
            classes_dex
        ));
    }

    // Repackage proto APK into the bundle module layout, then zip it.
    assemble_aab_base_module(
        sdk_dir,
        &aab_paths.proto_apk,
        &classes_dex,
        &aab_paths.staged_libs_dir,
        &aab_paths.base_module_dir,
        &aab_paths.base_module_zip,
    )?;

    // bundletool build-bundle
    run_bundletool_build_bundle(sdk_dir, &aab_paths.base_module_zip, &symbols, &aab_paths.dst_aab)?;

    // Sign with jarsigner if a keystore was provided (or default).
    if let Some(opts) = &signing {
        sign_aab(sdk_dir, &aab_paths.dst_aab, opts)?;
    } else {
        println!("Skipping signing (--no-sign). The AAB is unsigned and will not be accepted by the Play Store as-is.");
    }

    println!("AAB Build completed: {}", aab_paths.dst_aab.display());
    if let Some(opts) = &signing {
        let cargo_manifest_dir = android_tool_sources();
        if opts.keystore == cargo_manifest_dir.join("debug.keystore") {
            println!(
                "NOTE: signed with the bundled debug keystore. The Play Store will reject this AAB. Pass --keystore=<path> --keystore-pass=<pw> --keystore-key-alias=<alias> --keystore-key-pass=<pw> to sign with a release keystore."
            );
        }
    }

    Ok(BuildAabResult {
        dst_aab: aab_paths.dst_aab,
    })
}

pub fn build(
    sdk_dir: &Path,
    host_os: HostOs,
    package_name: Option<String>,
    app_label: Option<String>,
    version_code: Option<VersionCodeStrategy>,
    version_name: Option<String>,
    min_sdk_version: Option<usize>,
    args: &[String],
    android_targets: &[AndroidTarget],
    variant: &AndroidVariant,
    _config: &AndroidConfig,
    urls: &AndroidSDKUrls,
) -> Result<BuildResult, String> {
    let build_crate = get_build_crate_from_args(args)?;
    let binary_name =
        get_package_binary_name(build_crate).unwrap_or_else(|| build_crate.to_string());
    let underscore_build_crate = build_crate.replace('-', "_");

    let resolved = resolve_packaging_inputs(
        build_crate,
        &binary_name,
        package_name,
        app_label,
        version_code,
        version_name,
        min_sdk_version,
        urls,
    )?;
    // Apply the per-app min SDK override; see the same pattern in `build_aab`.
    let mut effective_urls = *urls;
    if let Some(min) = resolved.min_sdk_version_override {
        effective_urls.sdk_version = min;
    }
    let urls = &effective_urls;

    if let Some(icon) = resolve_app_icon_env(build_crate)? {
        for (var, value) in APP_ICON_ENV_VARS.iter().zip(icon.iter()) {
            std::env::set_var(var, value);
        }
    }

    let font_manifest = rust_build(
        sdk_dir,
        host_os,
        build_crate,
        args,
        android_targets,
        variant,
        urls,
        // Only debug builds keep `-C prefer-dynamic`, for faster incremental
        // relinks. Nobody ships a debug apk, and anything else might be shipped.
        get_profile_from_args(args) == "debug",
    )?;
    // For APK builds, debuggable matches the cargo profile: release -> false,
    // anything else -> true (matches the historical behavior of `cargo makepad
    // android run`).
    let debuggable = get_profile_from_args(args) != "release";
    let prep_opts = PrepareBuildOpts {
        build_crate,
        res_crate: build_crate,
        java_url: &resolved.java_url,
        app_label: &resolved.app_label,
        variant,
        urls,
        version_code: resolved.version_code,
        version_name: &resolved.version_name,
        debuggable,
        launcher_class: "MakepadApp",
        extra_activities: "",
        hal_backend: resolved.hal_backend.as_deref(),
        surface_snapshots: resolved.surface_snapshots,
    };
    let build_paths = prepare_build(&prep_opts)?;

    println!(
        "Building APK (package={}, label={}, versionCode={}, versionName={}, debuggable={})",
        resolved.java_url,
        resolved.app_label,
        resolved.version_code,
        resolved.version_name,
        debuggable
    );
    build_r_class(sdk_dir, &build_paths, urls)?;
    compile_java(sdk_dir, &build_paths, urls, &[])?;
    build_dex(sdk_dir, &build_paths, urls)?;
    build_unaligned_apk(sdk_dir, &build_paths, urls)?;
    let build_dir = add_rust_library(
        sdk_dir,
        host_os,
        &underscore_build_crate,
        &build_paths,
        android_targets,
        args,
        variant,
        urls,
    )?;
    add_resources(
        sdk_dir,
        &[build_crate],
        &build_paths,
        &build_dir,
        android_targets,
        variant,
        &font_manifest,
        urls,
        args,
    )?;
    build_zipaligned_apk(sdk_dir, &build_paths, urls)?;
    sign_apk(sdk_dir, &build_paths, urls)?;

    println!("APK Build completed");
    Ok(BuildResult {
        dst_apk: build_paths.dst_apk,
        java_url: resolved.java_url,
    })
}

// ============================================================================
// The makepad run host APK (`cargo makepad android run-host`).
//
// Not a build of the app: the APK carries the makepad run host (libmakepad.so + the executable
// libmakepad_exe.so that build scripts run as) and the app's source as a packed store
// (`makepad pack-src`, stored uncompressed so the host reads it by byte range from the APK file).
// The phone compiles the app on its first start and keeps the compiled code for the next.
// ============================================================================

/// One app of the host APK.
pub struct HostApp {
    pub package: String,
    pub cargo_flags: Vec<String>,
}

/// What the host APK runs.
pub struct HostOpts {
    /// the apps the APK carries, each a cargo package with the cargo flags it is packed and
    /// compiled with (`--no-default-features`); the first is the default, the launch intent's
    /// `app` string extra picks another (`am start --es app <package>`)
    pub apps: Vec<HostApp>,
    /// environment variables of the app's process on the phone (`--env=KEY=VALUE`)
    pub env: Vec<String>,
    /// `Latin` or `International`: the app's `app_main!` font set (which fonts go in the APK)
    pub font_set: String,
    /// the first app is the window manager (`relax run --privileged`): it starts the other apps
    /// as domains of the same process
    pub privileged: bool,
    /// font files beyond the set that the packed apps declare in their `app_main!` (`--font-asset=`)
    pub font_assets: Vec<String>,
    /// Start the embedded devhub node (on by default).
    pub devhub: bool,
    /// the embedded devhub node's machine name (`--devhub-name=`; default: the device's LAN octet)
    pub devhub_name: Option<String>,
    /// a debuggable APK (`--debuggable`: `adb shell run-as` reads the app's files, e.g. session logs)
    pub debuggable: bool,
    /// the host's Desk Link endpoint starts switched on (`--desk-link=on|off`; on in a debuggable
    /// APK): the host conf's `desk_link=`, switched later by devhub or `files/deskhost.conf`
    pub desk_link: bool,
    /// a compile cache to ship in the APK (`--cache-seed=<dir>`): a copy of a device's relax home
    /// of this very build (`adb pull` of `files/relax`: `target/<run dir>/cache/<stores>`),
    /// laid down by the host at the first start, so the first launch is a warm one (the loader
    /// keys stores by codegen identity, arch and atomics class: a seed of another build or CPU
    /// class is ignored)
    pub cache_seed: Option<PathBuf>,
    /// The loader to run for `pack-src` when supplied by the caller.
    pub loader: Option<PathBuf>,
}

/// `rev=<repo> <sha>` for the host conf: each repo's HEAD, the base the device's devhub store
/// starts from (the master pushes the files changed since). A dirty tree packs files that differ
/// from that commit: said, not refused.
fn host_store_revs(cwd: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for (repo, dir) in [("makepad", cwd.to_path_buf()), ("commercial", cwd.join("apps/commercial"))] {
        let head = std::process::Command::new("git").current_dir(&dir).args(["rev-parse", "HEAD"]).output();
        let Ok(head) = head else { continue };
        let sha = String::from_utf8_lossy(&head.stdout).trim().to_string();
        if !head.status.success() || sha.len() != 40 {
            continue;
        }
        let dirty = std::process::Command::new("git").current_dir(&dir).args(["status", "--porcelain", "-uno"]).output().map(|o| !o.stdout.is_empty()).unwrap_or(false);
        if dirty {
            println!("  note: {repo} has uncommitted changes; the device's devhub store starts from {} all the same", &sha[..10]);
        }
        out.push(format!("rev={repo} {sha}\n"));
    }
    out
}

/// The run host's lowest Android API: Relax keeps each thread's block pointer in bionic's
/// TLS_SLOT_APP (libs/relax/compiler/src/os/tls.rs), which is the app's from API 29; below it
/// that slot held bionic's errno pointer.
const HOST_MIN_SDK: usize = 29;

/// The run host's minSdk: the app's override when it has one, else `HOST_MIN_SDK`; an override
/// below `HOST_MIN_SDK` is an error.
fn host_min_sdk(min_sdk_version_override: Option<usize>) -> Result<usize, String> {
    let min_sdk = min_sdk_version_override.unwrap_or(HOST_MIN_SDK);
    if min_sdk < HOST_MIN_SDK {
        return Err(format!("the run host needs Android API {HOST_MIN_SDK} or later (Relax uses bionic's TLS_SLOT_APP), but min_sdk_version is {min_sdk}"));
    }
    Ok(min_sdk)
}

/// The crate that declares a thread-local storage static, from its mangled symbol name.
fn thread_local_owner(symbol: &str) -> Result<&str, String> {
    fn skip_disambiguator(path: &str) -> Result<&str, String> {
        let Some(rest) = path.strip_prefix('s') else { return Ok(path) };
        let (digits, tail) = rest.split_once('_').ok_or("unterminated v0 disambiguator")?;
        if !digits.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err("invalid v0 disambiguator".into());
        }
        Ok(tail)
    }

    let (root, v0) = if let Some(path) = symbol.strip_prefix("_R") {
        let mut path = path.trim_start_matches(|c: char| c.is_ascii_digit());
        loop {
            path = match path.as_bytes() {
                [b'N', ns, ..] if ns.is_ascii_alphabetic() => &path[2..],
                [b'M' | b'X', ..] => skip_disambiguator(&path[1..])?,
                [b'C', ..] => break (skip_disambiguator(&path[1..])?, true),
                _ => return Err("missing or unsupported v0 crate path".into()),
            };
        }
    } else if let Some(root) = symbol.strip_prefix("_ZN") {
        (root, false)
    } else {
        return Err("unknown Rust symbol mangling".into());
    };

    let digits = root.bytes().take_while(u8::is_ascii_digit).count();
    let (len, name) = root.split_at(digits);
    let len: usize = len.parse().map_err(|_| "invalid crate name length")?;
    let name = if v0 { name.strip_prefix('_').unwrap_or(name) } else { name };
    let owner = name.get(..len).ok_or("truncated crate name")?;
    // legacy writes an impl's segment as `_$LT$..$GT$`, which names no crate
    if owner.is_empty() || owner.contains('$') {
        return Err("missing or unattributable crate name".into());
    }
    if v0 && !owner.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err("invalid v0 crate name".into());
    }
    Ok(owner)
}

/// The key-based thread-local statics in a linked Android library: count std's, fail on any other.
fn host_key_statics_check(elf: &[u8]) -> Result<usize, String> {
    fn field<const N: usize>(data: &[u8], offset: usize) -> Result<[u8; N], String> {
        data.get(offset..)
            .and_then(|tail| tail.first_chunk())
            .copied()
            .ok_or_else(|| "truncated ELF field".into())
    }

    fn region(elf: &[u8], offset: u64, size: u64) -> Result<&[u8], String> {
        let offset = usize::try_from(offset).map_err(|_| "ELF offset too large")?;
        let size = usize::try_from(size).map_err(|_| "ELF size too large")?;
        elf.get(offset..).and_then(|tail| tail.get(..size))
            .ok_or_else(|| "ELF section outside the library".into())
    }

    fn section_data<'a>(elf: &'a [u8], header: &[u8]) -> Result<&'a [u8], String> {
        let offset = u64::from_le_bytes(field(header, 0x18)?);
        let size = u64::from_le_bytes(field(header, 0x20)?);
        region(elf, offset, size)
    }

    if !elf.starts_with(b"\x7fELF\x02\x01") {
        return Err("expected a little-endian ELF64 library".into());
    }
    const NO_SYMTAB: &str = "no SHT_SYMTAB (stripped? the guard needs the unstripped library)";
    let section_offset = u64::from_le_bytes(field(elf, 0x28)?);
    let stride = u16::from_le_bytes(field(elf, 0x3a)?);
    let count = u16::from_le_bytes(field(elf, 0x3c)?);
    if count == 0 {
        return Err(NO_SYMTAB.into());
    }
    if stride < 64 {
        return Err("short ELF64 section header".into());
    }
    let headers = region(elf, section_offset, u64::from(stride) * u64::from(count))?;
    let mut sections = headers.chunks_exact(usize::from(stride));
    let mut symtab = None;
    for header in sections.clone() {
        if u32::from_le_bytes(field(header, 4)?) == 2 {
            if symtab.is_some() {
                return Err("multiple SHT_SYMTAB sections".into());
            }
            symtab = Some(header);
        }
    }
    let symtab = symtab.ok_or(NO_SYMTAB)?;
    let link = u32::from_le_bytes(field(symtab, 0x28)?) as usize;
    let strtab = sections.nth(link).ok_or("invalid SHT_SYMTAB string table index")?;
    if u32::from_le_bytes(field(strtab, 4)?) != 3 {
        return Err("SHT_SYMTAB link does not name a string table".into());
    }
    let strings = section_data(elf, strtab)?;
    let symbols = section_data(elf, symtab)?;
    if u64::from_le_bytes(field(symtab, 0x38)?) != 24 || symbols.len() % 24 != 0 {
        return Err("invalid ELF64 symbol table entry size".into());
    }

    const MARKER: &[u8] = b"RUST_STD_INTERNAL_VAL";
    let mut std_count = 0;
    let mut errors = Vec::new();
    for entry in symbols.chunks_exact(24) {
        let offset = u32::from_le_bytes(field(entry, 0)?) as usize;
        let tail = strings.get(offset..).ok_or("symbol name outside the string table")?;
        let name = std::ffi::CStr::from_bytes_until_nul(tail).map_err(|_| "unterminated symbol name")?;
        if !name.to_bytes().windows(MARKER.len()).any(|part| part == MARKER) {
            continue;
        }
        let Ok(symbol) = name.to_str() else {
            errors.push(format!("invalid UTF-8 in symbol {name:?}"));
            continue;
        };
        match thread_local_owner(symbol) {
            Ok("std" | "proc_macro" | "test") => std_count += 1,
            Ok(owner) => errors.push(format!("{owner}: {symbol}")),
            Err(e) => errors.push(format!("{symbol}: {e}")),
        }
    }
    if std_count == 0 {
        errors.push("no std key-based statics: std always links some; zero means the check cannot see them".into());
    }
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    Ok(std_count)
}

/// The name of the packed source archive in the APK's assets (jni.rs ARCHIVE_ASSET).
const HOST_ARCHIVE_ASSET: &str = "assets/relax-src.pack";
/// The host's configuration asset (jni.rs CONF_ASSET).
const HOST_CONF_ASSET: &str = "assets/relax-host.conf";
/// The cache seed's assets: `index.txt` (one relax-home-relative path per line) and the files.
const HOST_SEED_ASSET_DIR: &str = "assets/relax-seed";

fn host_font_manifest(font_set: &str, extra: &[String]) -> Result<FontAssetManifest, String> {
    let mut text = crate::font_assets::font_set_manifest_text(font_set)?;
    for asset in extra { text.extend_from_slice(format!("asset={asset}\n").as_bytes()); }
    FontAssetManifest::parse(&text)
}

/// The files of a cache seed folder: (path relative to the relax home with `/` separators, file),
/// store files only (no live locks, no temporaries).
fn cache_seed_files(dir: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<(), String> {
        for e in fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
            let e = e.map_err(|e| e.to_string())?;
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if p.is_dir() {
                if name != "live" {
                    walk(root, &p, out)?;
                }
            } else if !name.starts_with('.') {
                let rel = p.strip_prefix(root).map_err(|e| e.to_string())?.to_string_lossy().replace('\\', "/");
                out.push((rel, p));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out)?;
    out.sort();
    if !out.iter().any(|(r, _)| r.contains("/cache/")) {
        return Err(format!("{}: no `target/<run dir>/cache/` stores in the cache seed", dir.display()));
    }
    Ok(out)
}

/// Re-zips `unaligned` into `out` with the source archive (stored: AAsset hands the host a file
/// descriptor range only for an uncompressed entry), the configuration and the cache seed added.
fn add_host_payload(unaligned: &Path, out: &Path, archive: &Path, conf: &str, seed: &[(String, PathBuf)]) -> Result<(), String> {
    let mut zin = File::open(unaligned).map_err(|e| format!("{}: {e}", unaligned.display()))?;
    let dir = zip_read_central_directory(&mut zin).map_err(|e| format!("{}: {e:?}", unaligned.display()))?;
    let file = File::create(out).map_err(|e| format!("{}: {e}", out.display()))?;
    let mut zout = ZipWriter::to(std::io::BufWriter::with_capacity(1 << 20, file));
    for h in &dir.file_headers {
        if h.file_name.starts_with("META-INF/") {
            continue;
        }
        let data = h.extract(&mut zin).map_err(|e| format!("{}: {e:?}", h.file_name))?;
        let method = if h.compression_method == COMPRESS_METHOD_UNCOMPRESSED { ZipMethod::Store } else { ZipMethod::Deflate };
        zout.add(&h.file_name, &data, method).map_err(|e| format!("{}: {e}", h.file_name))?;
    }
    let bytes = fs::read(archive).map_err(|e| format!("{}: {e}", archive.display()))?;
    zout.add(HOST_ARCHIVE_ASSET, &bytes, ZipMethod::Store).map_err(|e| format!("{HOST_ARCHIVE_ASSET}: {e}"))?;
    println!("  source archive: {:.1} MB (stored)", bytes.len() as f64 / 1e6);
    zout.add(HOST_CONF_ASSET, conf.as_bytes(), ZipMethod::Deflate).map_err(|e| format!("{HOST_CONF_ASSET}: {e}"))?;
    if !seed.is_empty() {
        let index: String = seed.iter().map(|(r, _)| format!("{r}\n")).collect();
        zout.add(&format!("{HOST_SEED_ASSET_DIR}/index.txt"), index.as_bytes(), ZipMethod::Deflate).map_err(|e| format!("cache seed index: {e}"))?;
        let mut total = 0usize;
        for (rel, path) in seed {
            let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
            total += bytes.len();
            zout.add(&format!("{HOST_SEED_ASSET_DIR}/{rel}"), &bytes, ZipMethod::Deflate).map_err(|e| format!("{rel}: {e}"))?;
        }
        println!("  cache seed: {} files, {:.1} MB (deflated)", seed.len(), total as f64 / 1e6);
    }
    zout.finish().map_err(|e| format!("{}: {e}", out.display()))?;
    Ok(())
}

fn host_pack_command(loader: Option<&Path>, archive: &Path, apps: &[HostApp]) -> Command {
    let mut cmd = if let Some(loader) = loader {
        Command::new(loader)
    } else {
        let mut cargo = Command::new("cargo");
        cargo.args(["run", "--release", "--offline", "-p", "makepad-run", "--bin", "makepad", "--"]);
        cargo
    };
    cmd.args(["pack-src", "--target", "aarch64-linux-android"]).arg(archive);
    for app in apps {
        cmd.arg(&app.package).args(&app.cargo_flags);
    }
    cmd
}

#[allow(clippy::too_many_arguments)]
pub fn build_host(
    sdk_dir: &Path,
    host_os: HostOs,
    package_name: Option<String>,
    app_label: Option<String>,
    version_code: Option<VersionCodeStrategy>,
    version_name: Option<String>,
    min_sdk_version: Option<usize>,
    host: &HostOpts,
    android_targets: &[AndroidTarget],
    variant: &AndroidVariant,
    urls: &AndroidSDKUrls,
) -> Result<BuildResult, String> {
    let [android_target] = android_targets else {
        return Err("run-host builds one ABI at a time: pass --abi=aarch64".to_string());
    };
    let build_crate = host.apps[0].package.as_str();
    let binary_name = get_package_binary_name(build_crate).unwrap_or_else(|| build_crate.to_string());
    let resolved = resolve_packaging_inputs(
        build_crate,
        &binary_name,
        Some(package_name.unwrap_or_else(|| "dev.makepad.run".to_string())),
        app_label,
        version_code,
        version_name,
        min_sdk_version,
        urls,
    )?;
    // the manifest's minSdkVersion and the NDK clang both read `urls.sdk_version`
    let mut effective_urls = *urls;
    effective_urls.sdk_version = host_min_sdk(resolved.min_sdk_version_override)?;
    let urls = &effective_urls;
    let cwd = std::env::current_dir().unwrap();
    let target_dir = cargo_target_dir(&cwd);
    let target_dir_arg = format!("--target-dir={}", target_dir.display());
    let toolchain = android_target.toolchain();
    let target_opt = format!("--target={toolchain}");
    let abi = android_target.abi_identifier();

    // 1. libmakepad.so links the HAL shell and Vulkan device; the packed app uses its HAL ops.
    println!("[cargo-makepad] stage compile");
    let env = android_cargo_env(sdk_dir, host_os, android_target, variant, urls, false)?;
    let env_refs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    shell_env(
        &env_refs,
        &cwd,
        "rustup",
        &["run", "stable", "cargo", "rustc", "--release", "--lib", "--crate-type=cdylib", "-p", "makepad-run-android", &target_opt, &target_dir_arg],
    )?;
    let release_dir = target_dir.join(format!("{toolchain}/release"));
    let std_count = {
        let library = release_dir.join("libmakepad.so");
        let elf = fs::read(&library).map_err(|e| format!("{}: {e}", library.display()))?;
        host_key_statics_check(&elf).map_err(|e| format!(
            "libmakepad.so takes pthread keys for thread-locals: {e}\nThe crate must use makepad_thread_local::thread_local! (libs/thread_local)."
        ))?
    };
    println!("[cargo-makepad] host thread-locals: none key-based outside std (std's own: {std_count})");
    shell_env(
        &env_refs,
        &cwd,
        "rustup",
        &["run", "stable", "cargo", "build", "--release", "--bin", "makepad_exe", "-p", "makepad-run-android-exe", &target_opt, &target_dir_arg],
    )?;

    // 2. the app's source as a packed store for the phone's target
    println!("[cargo-makepad] stage pack {}", host.apps.len());
    let archive = target_dir.join("makepad-android-apk").join("relax-src.pack");
    fs::create_dir_all(archive.parent().unwrap()).map_err(|e| format!("{}: {e}", archive.display()))?;
    let _ = fs::remove_file(&archive);
    let mut pack = host_pack_command(host.loader.as_deref(), &archive, &host.apps);
    let status = pack.current_dir(&cwd).status()
        .map_err(|e| format!("could not start {:?} for pack-src: {e}", pack.get_program()))?;
    if !status.success() {
        return Err(format!("{:?} pack-src failed: {status}", pack.get_program()));
    }

    // 3. the APK of the host: RunActivity first, MakepadApp behind it
    println!("[cargo-makepad] stage apk");
    let font_manifest = host_font_manifest(&host.font_set, &host.font_assets)?;
    let custom_template = get_crate_dir(build_crate)?.join("resources/android/AndroidManifest.xml.template");
    if custom_template.is_file() {
        return Err(format!("{} has its own AndroidManifest template; the host APK needs RunActivity in it", build_crate));
    }
    // Quest: MakepadApp is the Activity that shows, so it is the immersive one (Horizon OS reads
    // the VR category off the Activity it starts; without it MakepadApp opened as a 2D panel
    // app whose XR session never rendered: a black view)
    let extra_activities = if *variant == AndroidVariant::Quest {
        r#"<activity
                    android:name=".MakepadApp"
                    android:configChanges="orientation|screenSize|keyboardHidden|uiMode"
                    android:exported="false"
                    android:launchMode="singleTask"
                    android:windowSoftInputMode="adjustNothing|stateUnchanged"
                    android:theme="@style/MakepadLaunchTheme">
                    <intent-filter>
                        <action android:name="android.intent.action.MAIN" />
                        <category android:name="com.oculus.intent.category.VR" />
                    </intent-filter>
                    </activity>"#
    } else {
        r#"<activity
                    android:name=".MakepadApp"
                    android:configChanges="orientation|screenSize|keyboardHidden|uiMode"
                    android:exported="false"
                    android:launchMode="singleTask"
                    android:windowSoftInputMode="adjustNothing|stateUnchanged"
                    android:theme="@style/MakepadLaunchTheme" />"#
    };
    let prep_opts = PrepareBuildOpts {
        build_crate,
        res_crate: "makepad-run-android",
        java_url: &resolved.java_url,
        app_label: &resolved.app_label,
        variant,
        urls,
        version_code: resolved.version_code,
        version_name: &resolved.version_name,
        // a release APK unless asked: the phone's JIT needs nothing a debuggable one adds
        debuggable: host.debuggable,
        launcher_class: "RunActivity",
        extra_activities,
        hal_backend: resolved.hal_backend.as_deref(),
        surface_snapshots: resolved.surface_snapshots,
    };
    let build_paths = prepare_build(&prep_opts)?;
    println!(
        "Building host APK (package={}, label={}, versionCode={}, versionName={}, app={})",
        resolved.java_url, resolved.app_label, resolved.version_code, resolved.version_name, build_crate
    );
    build_r_class(sdk_dir, &build_paths, urls)?;
    let run_java = android_tool_sources().join("src/android/java/dev/makepad/run/RunActivity.java");
    compile_java(sdk_dir, &build_paths, urls, &[run_java])?;
    build_dex(sdk_dir, &build_paths, urls)?;
    build_unaligned_apk(sdk_dir, &build_paths, urls)?;
    let build_args = vec!["--release".to_string()];
    let build_dir = add_rust_library(sdk_dir, host_os, JIT_HOST_LIB, &build_paths, android_targets, &build_args, variant, urls)?;
    // the executable build scripts run as: only an app may exec from its native-library directory
    let exe_path = format!("lib/{abi}/libmakepad_exe.so");
    cp(&release_dir.join("makepad_exe"), &build_paths.out_dir.join(&exe_path), false)?;
    shell_env_cap(&[], &build_paths.out_dir, aapt_path(sdk_dir, urls).to_str().unwrap(), &["add", build_paths.dst_unaligned_apk.to_str().unwrap(), &exe_path])?;
    let packages: Vec<&str> = host.apps.iter().map(|a| a.package.as_str()).collect();
    add_resources(sdk_dir, &packages, &build_paths, &build_dir, android_targets, variant, &font_manifest, urls, &[])?;

    // 4. the source archive and what to run, then align and sign
    let mut conf = String::new();
    for app in &host.apps {
        conf.push_str(&format!("app={}\n", app.package));
        for flag in &app.cargo_flags {
            conf.push_str(&format!("flag={flag}\n"));
        }
    }
    for e in &host.env {
        conf.push_str(&format!("env={e}\n"));
    }
    if host.privileged {
        conf.push_str("privileged=1\n");
    }
    if !host.devhub {
        conf.push_str("devhub=off\n");
    }
    if let Some(name) = &host.devhub_name {
        conf.push_str(&format!("devhub_name={name}\n"));
    }
    conf.push_str(if host.desk_link { "desk_link=on\n" } else { "desk_link=off\n" });
    for rev in host_store_revs(&cwd) {
        conf.push_str(&rev);
    }
    let seed = match &host.cache_seed {
        Some(dir) => cache_seed_files(dir)?,
        None => Vec::new(),
    };
    let with_payload = build_paths.dst_unaligned_apk.with_extension("host.apk");
    add_host_payload(&build_paths.dst_unaligned_apk, &with_payload, &archive, &conf, &seed)?;
    zipalign_apk(sdk_dir, urls, &with_payload, &build_paths.dst_apk)?;
    sign_apk_debug(sdk_dir, urls, &build_paths.dst_apk)?;
    let apk_size = fs::metadata(&build_paths.dst_apk).map(|m| m.len()).unwrap_or(0);
    println!("Host APK built: {} ({:.1} MB)", build_paths.dst_apk.display(), apk_size as f64 / 1e6);
    println!("[cargo-makepad] built: {}", build_paths.dst_apk.display());
    Ok(BuildResult {
        dst_apk: build_paths.dst_apk,
        java_url: resolved.java_url,
    })
}

/// Builds the host APK, installs it and starts it (`android run-host`).
#[allow(clippy::too_many_arguments)]
pub fn run_host(
    sdk_dir: &Path,
    host_os: HostOs,
    package_name: Option<String>,
    app_label: Option<String>,
    version_code: Option<VersionCodeStrategy>,
    version_name: Option<String>,
    min_sdk_version: Option<usize>,
    host: &HostOpts,
    android_targets: &[AndroidTarget],
    variant: &AndroidVariant,
    urls: &AndroidSDKUrls,
    devices: Vec<String>,
) -> Result<(), String> {
    let result = build_host(sdk_dir, host_os, package_name, app_label, version_code, version_name, min_sdk_version, host, android_targets, variant, urls)?;
    let cwd = std::env::current_dir().unwrap();
    let adb = sdk_dir.join("platform-tools/adb");
    let adb = adb.to_str().unwrap();
    let serials: Vec<Option<String>> = if devices.is_empty() { vec![None] } else { devices.into_iter().map(Some).collect() };
    for serial in serials {
        let mut install = Vec::new();
        let mut start = Vec::new();
        if let Some(serial) = &serial {
            install.extend(["-s".to_string(), serial.clone()]);
            start.extend(["-s".to_string(), serial.clone()]);
        }
        install.extend(["install", "--no-incremental", "-r", result.dst_apk.to_str().unwrap()].map(String::from));
        start.extend(["shell", "am", "start", "-S", "-n", &format!("{0}/{0}.RunActivity", result.java_url)].map(String::from));
        println!("Installing {}", result.dst_apk.display());
        shell_env_cap(&[], &cwd, adb, &install.iter().map(String::as_str).collect::<Vec<_>>())?;
        println!("Starting {}", result.java_url);
        shell_env_cap(&[], &cwd, adb, &start.iter().map(String::as_str).collect::<Vec<_>>())?;
    }
    Ok(())
}

pub fn run(
    sdk_dir: &Path,
    host_os: HostOs,
    package_name: Option<String>,
    app_label: Option<String>,
    version_code: Option<VersionCodeStrategy>,
    version_name: Option<String>,
    min_sdk_version: Option<usize>,
    args: &[String],
    targets: &[AndroidTarget],
    android_variant: &AndroidVariant,
    config: &AndroidConfig,
    urls: &AndroidSDKUrls,
    devices: Vec<String>,
) -> Result<(), String> {
    let build_crate = get_build_crate_from_args(args)?;
    let result = build(
        sdk_dir,
        host_os,
        package_name,
        app_label,
        version_code,
        version_name,
        min_sdk_version,
        args,
        targets,
        android_variant,
        config,
        urls,
    )?;

    let cwd = std::env::current_dir().unwrap();
    // alright so how will we do multiple targets eh

    fn android_start_args(java_url: &str, build_crate: &str) -> Vec<String> {
        let mut args = vec![
            "shell".to_string(),
            "am".to_string(),
            "start".to_string(),
            "-S".to_string(),
            "-n".to_string(),
            format!("{0}/{0}.MakepadApp", java_url),
        ];
        if let Ok(studio_host) = std::env::var("STUDIO_HOST") {
            if !studio_host.trim().is_empty() {
                println!("Android launch intent makepad.STUDIO_HOST={}", studio_host);
                args.push("--es".to_string());
                args.push("makepad.STUDIO_HOST".to_string());
                args.push(studio_host);
                args.push("--es".to_string());
                args.push("makepad.STUDIO_CRATE".to_string());
                args.push(build_crate.to_string());
            }
        } else {
            println!("Android launch intent makepad.STUDIO_HOST is not set");
        }
        args
    }

    if devices.len() == 0 {
        println!("Uploading android application");
        shell_env_cap(
            &[],
            &cwd,
            sdk_dir.join("platform-tools/adb").to_str().unwrap(),
            &[
                "install",
                "--no-incremental",
                "-r",
                (result.dst_apk.to_str().unwrap()),
            ],
        )?;
        println!("Starting android application");
        let start_args = android_start_args(&result.java_url, build_crate);
        let start_args_refs = start_args
            .iter()
            .map(|arg| arg.as_str())
            .collect::<Vec<_>>();
        shell_env_cap(
            &[],
            &cwd,
            sdk_dir.join("platform-tools/adb").to_str().unwrap(),
            &start_args_refs,
        )?;
        #[allow(unused_assignments)]
        let mut pid = None;
        loop {
            if let Ok(thing) = shell_env_cap(
                &[],
                &cwd,
                sdk_dir.join("platform-tools/adb").to_str().unwrap(),
                &["shell", "pidof", &result.java_url],
            ) {
                pid = Some(thing.trim().to_string());
                break;
            }
        }
        shell_env(
            &[],
            &cwd,
            sdk_dir.join("platform-tools/adb").to_str().unwrap(),
            &["logcat", "--pid", &pid.unwrap(), "Makepad:D *:S"],
        )?;
    } else {
        let mut children = Vec::new();
        println!("Uploading android application");
        for device in &devices {
            children.push(shell_child_create(
                &[],
                &cwd,
                sdk_dir.join("platform-tools/adb").to_str().unwrap(),
                &[
                    "-s",
                    &device,
                    "install",
                    "--no-incremental",
                    "-r",
                    (result.dst_apk.to_str().unwrap()),
                ],
            )?);
        }
        for child in children {
            shell_child_wait(child)?;
        }
        let mut children = Vec::new();
        println!("Starting android application");
        for device in &devices {
            let start_args = android_start_args(&result.java_url, build_crate);
            let mut device_args = vec!["-s".to_string(), device.clone()];
            device_args.extend(start_args);
            let device_args_refs = device_args
                .iter()
                .map(|arg| arg.as_str())
                .collect::<Vec<_>>();
            children.push(shell_child_create(
                &[],
                &cwd,
                sdk_dir.join("platform-tools/adb").to_str().unwrap(),
                &device_args_refs,
            )?);
        }
        for child in children {
            shell_child_wait(child)?;
        }
    }
    Ok(())
}

pub fn adb(sdk_dir: &Path, _host_os: HostOs, args: &[String]) -> Result<(), String> {
    let mut args_out = Vec::new();
    for arg in args {
        args_out.push(arg.as_ref());
    }
    let cwd = std::env::current_dir().unwrap();
    shell_env(
        &[],
        &cwd,
        sdk_dir.join("platform-tools/adb").to_str().unwrap(),
        &args_out,
    )?;
    Ok(())
}

fn adb_path(sdk_dir: &Path) -> PathBuf {
    sdk_dir.join("platform-tools/adb")
}

fn push_serial_args<'a>(serial: Option<&'a str>, args: &[&'a str]) -> Vec<&'a str> {
    let mut out = Vec::with_capacity(args.len() + 2);
    if let Some(serial) = serial {
        out.push("-s");
        out.push(serial);
    }
    out.extend_from_slice(args);
    out
}

fn adb_cap(sdk_dir: &Path, serial: Option<&str>, args: &[&str]) -> Result<String, String> {
    let cwd = std::env::current_dir().unwrap();
    let args_out = push_serial_args(serial, args);
    shell_env_cap(&[], &cwd, adb_path(sdk_dir).to_str().unwrap(), &args_out)
}

fn adb_run(sdk_dir: &Path, serial: Option<&str>, args: &[&str]) -> Result<(), String> {
    let cwd = std::env::current_dir().unwrap();
    let args_out = push_serial_args(serial, args);
    shell_env(&[], &cwd, adb_path(sdk_dir).to_str().unwrap(), &args_out)
}

fn parse_adb_devices(output: &str) -> Vec<String> {
    let mut devices = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with("List of devices attached") {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(serial) = parts.next() else {
            continue;
        };
        let Some(state) = parts.next() else {
            continue;
        };
        if state == "device" {
            devices.push(serial.to_string());
        }
    }
    devices
}

pub fn list_connected_devices(sdk_dir: &Path) -> Result<Vec<String>, String> {
    let output = adb_cap(sdk_dir, None, &["devices"])?;
    Ok(parse_adb_devices(&output))
}

fn parse_ipv4_token(token: &str) -> Option<&str> {
    let candidate = token.trim_matches(|c: char| !c.is_ascii_digit() && c != '.');
    let mut parts = candidate.split('.');
    let mut count = 0usize;
    while let Some(part) = parts.next() {
        if part.is_empty() || part.len() > 3 {
            return None;
        }
        if part.parse::<u8>().is_err() {
            return None;
        }
        count += 1;
    }
    if count == 4 && candidate != "0.0.0.0" && candidate != "127.0.0.1" {
        Some(candidate)
    } else {
        None
    }
}

fn parse_ip_addr_show(output: &str) -> Option<String> {
    for line in output.lines() {
        let mut parts = line.split_whitespace();
        while let Some(part) = parts.next() {
            if part == "inet" {
                if let Some(addr) = parts.next() {
                    if let Some(ip) = parse_ipv4_token(addr.split('/').next().unwrap_or(addr)) {
                        return Some(ip.to_string());
                    }
                }
            }
        }
    }
    None
}

fn parse_ip_route(output: &str) -> Option<String> {
    for line in output.lines() {
        let mut parts = line.split_whitespace();
        while let Some(part) = parts.next() {
            if part == "src" {
                if let Some(ip) = parts.next().and_then(parse_ipv4_token) {
                    return Some(ip.to_string());
                }
            }
        }
    }
    None
}

fn detect_device_ip(sdk_dir: &Path, serial: Option<&str>) -> Result<String, String> {
    let addr_show = adb_cap(
        sdk_dir,
        serial,
        &[
            "shell", "ip", "-f", "inet", "addr", "show", "scope", "global",
        ],
    )?;
    if let Some(ip) = parse_ip_addr_show(&addr_show) {
        return Ok(ip);
    }

    let route = adb_cap(sdk_dir, serial, &["shell", "ip", "route"])?;
    if let Some(ip) = parse_ip_route(&route) {
        return Ok(ip);
    }

    Err(format!(
        "Could not determine device IP address over adb. `ip -f inet addr show scope global` output:\n{}\n`ip route` output:\n{}",
        addr_show.trim(),
        route.trim()
    ))
}

pub fn adb_tcp(
    sdk_dir: &Path,
    _host_os: HostOs,
    devices: &[String],
    args: &[String],
) -> Result<(), String> {
    let port = match args {
        [] => 5555u16,
        [port] => port
            .parse::<u16>()
            .map_err(|_| format!("Invalid adb-tcp port `{port}`"))?,
        _ => {
            return Err(
                "adb-tcp accepts at most one optional argument: the tcp port (default 5555)"
                    .to_string(),
            )
        }
    };
    let port_string = port.to_string();

    if devices.is_empty() {
        let ip = detect_device_ip(sdk_dir, None)?;
        println!("Detected device IP: {ip}");
        adb_run(sdk_dir, None, &["tcpip", &port_string])?;
        thread::sleep(Duration::from_secs(1));
        let output = adb_cap(sdk_dir, None, &["connect", &format!("{ip}:{port}")])?;
        print!("{output}");
        return Ok(());
    }

    for device in devices {
        let ip = detect_device_ip(sdk_dir, Some(device))?;
        println!("Detected device IP for {device}: {ip}");
        adb_run(sdk_dir, Some(device), &["tcpip", &port_string])?;
        thread::sleep(Duration::from_secs(1));
        let output = adb_cap(sdk_dir, None, &["connect", &format!("{ip}:{port}")])?;
        print!("{output}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        android_rustflags, compose_android_rustflags, host_key_statics_check, host_min_sdk,
        parse_adb_devices, parse_ip_addr_show, parse_ip_route, stage_makepad_assets_subdir,
        thread_local_owner, with_app_meta_data, AndroidTarget, MAKEPAD_JAVA_CLASSES,
    };
    use crate::font_assets::{FontAssetManifest, FontPackage};
    use std::{fs, sync::atomic::{AtomicU64, Ordering}};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    /// Every Java file of ours is compiled into the app: a new one has to be in the list.
    #[test]
    fn the_java_class_list_names_every_file() {
        let folder = concat!(env!("CARGO_MANIFEST_DIR"), "/src/android/java/dev/makepad/android");
        let mut files: Vec<String> = fs::read_dir(folder).unwrap()
            .filter_map(|entry| entry.unwrap().file_name().to_str()?.strip_suffix(".java").map(String::from))
            .collect();
        let mut listed = MAKEPAD_JAVA_CLASSES.to_vec();
        files.sort();
        listed.sort();
        assert_eq!(listed, files);
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let serial = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "cargo-makepad-android-fonts-{}-{name}-{serial}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn host_pack_command_preserves_app_flags_with_either_loader() {
        use crate::android::parse_host_args;
        use std::path::Path;

        let mut args = ["--app", "first-app", "--features", "one two", "--app=second-app", "--no-default-features"]
            .map(String::from).to_vec();
        let archive = Path::new("build output/relax-src.pack");
        let host = parse_host_args(&args).unwrap();
        assert!(host.devhub);
        assert!(host.loader.is_none());
        let cargo = super::host_pack_command(host.loader.as_deref(), archive, &host.apps);

        args.extend(["--devhub=off", "--loader=local tools/makepad"].map(String::from));
        let host = parse_host_args(&args).unwrap();
        assert!(!host.devhub);
        let direct = super::host_pack_command(host.loader.as_deref(), archive, &host.apps);
        assert_eq!(direct.get_program(), "local tools/makepad");
        let pack_args: Vec<_> = direct.get_args().collect();
        assert_eq!(pack_args, [
            "pack-src", "--target", "aarch64-linux-android", "build output/relax-src.pack",
            "first-app", "--features", "one two", "second-app", "--no-default-features",
        ]);
        assert_eq!(cargo.get_program(), "cargo");
        let mut cargo_args = cargo.get_args();
        assert_eq!(cargo_args.by_ref().take(8).collect::<Vec<_>>(),
            ["run", "--release", "--offline", "-p", "makepad-run", "--bin", "makepad", "--"]);
        assert!(cargo_args.eq(pack_args));
    }

    #[test]
    fn app_meta_data_goes_before_the_first_application_end() {
        let manifest = "<manifest><application><activity /></application></manifest>".to_string();
        assert_eq!(with_app_meta_data(manifest.clone(), None, None).unwrap(), manifest, "no key: unchanged");
        assert_eq!(with_app_meta_data(manifest.clone(), None, Some(true)).unwrap(), manifest, "snapshots kept: unchanged");
        let both = with_app_meta_data(manifest.clone(), Some("gl"), Some(false)).unwrap();
        let backend = both.find("android:name=\"dev.makepad.hal_backend\" android:value=\"gl\"").expect("hal_backend meta-data");
        let snapshots = both.find("android:name=\"dev.makepad.surface_snapshots\" android:value=\"false\"").expect("surface_snapshots meta-data");
        let end = both.find("</application>").unwrap();
        assert!(backend < end && snapshots < end, "meta-data inside <application>: {both}");
        assert_eq!(both.matches("</application>").count(), 1, "one insertion: {both}");
        let only = with_app_meta_data(manifest.clone(), None, Some(false)).unwrap();
        assert!(!only.contains("hal_backend") && only.contains("dev.makepad.surface_snapshots"), "only the key set: {only}");
        assert!(with_app_meta_data("<manifest />".into(), None, Some(false)).is_err(), "no </application> to put it in");
    }

    #[test]
    fn mobile_asset_staging_packages_only_manifest_fonts() {
        let manifest = FontAssetManifest::parse(
            b"format=makepad.font-assets.v1\nset=Latin\nasset=demo_app/resources/latin.ttf\n",
        )
        .unwrap();
        let root = temp_dir("allowlist");
        let source = root.join("source");
        let assets = root.join("assets");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("latin.ttf"), b"latin bytes").unwrap();
        fs::write(source.join("international.ttf"), b"international bytes").unwrap();
        fs::write(source.join("theme.ron"), b"theme").unwrap();

        let mut package = FontPackage::new(&manifest);
        stage_makepad_assets_subdir(
            &assets,
            "demo-app",
            &source,
            "resources",
            &mut package,
        )
        .unwrap();
        let inventory = package.finish().unwrap();

        let packaged = assets.join("makepad/demo_app/resources");
        assert!(packaged.join("latin.ttf").is_file());
        assert!(!packaged.join("international.ttf").exists());
        assert!(packaged.join("theme.ron").is_file());
        assert_eq!(inventory.fonts["demo_app/resources/latin.ttf"], 11);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn parse_adb_devices_filters_ready_targets() {
        let output = "\
List of devices attached\n\
emulator-5554          device product:sdk_gphone64 model:sdk_gphone64 device:emu64 transport_id:1\n\
quest-offline          offline transport_id:2\n\
quest-unauthorized     unauthorized usb:3\n\
192.0.2.74:5555        device product:eureka model:Quest_3 device:eureka transport_id:4\n\
\n";
        assert_eq!(
            parse_adb_devices(output),
            vec!["emulator-5554".to_string(), "192.0.2.74:5555".to_string()]
        );
    }

    #[test]
    fn parse_ip_addr_show_extracts_ipv4() {
        let output = "\
2: wlan0    inet 192.0.2.42/24 brd 192.0.2.255 scope global wlan0\n\
   valid_lft forever preferred_lft forever\n";
        assert_eq!(parse_ip_addr_show(output), Some("192.0.2.42".to_string()));
    }

    #[test]
    fn parse_ip_route_prefers_src_ipv4() {
        let output = "\
default via 192.0.2.1 dev wlan0 proto dhcp src 192.0.2.42 metric 303\n\
192.0.2.0/24 dev wlan0 proto kernel scope link src 192.0.2.42\n";
        assert_eq!(parse_ip_route(output), Some("192.0.2.42".to_string()));
    }

    #[test]
    fn host_min_sdk_is_29_unless_raised() {
        assert_eq!(host_min_sdk(None), Ok(29), "the host's default floor is API 29, not the general 26");
        assert_eq!(host_min_sdk(Some(33)), Ok(33), "an app may raise the host's floor");
        assert!(host_min_sdk(Some(26)).is_err(), "below API 29 TLS_SLOT_APP is bionic's errno slot");
    }

    const HOST_KEY_STATICS: [(&str, &str); 5] = [
        ("_RNvNCNvNtCslnxfYGHF6KE_14relax_compiler3jit11PLAIN_LOWER023___RUST_STD_INTERNAL_VAL", "relax_compiler"),
        ("_RNvNCNvNtNtCsbX3m80QBB6p_3std9panicking11panic_count17LOCAL_PANIC_COUNT023___RUST_STD_INTERNAL_VAL", "std"),
        ("_RNvNCNvNtNtCs6iax8pVGwaq_10relax_base5query9dep_graph7CONTEXT023___RUST_STD_INTERNAL_VAL", "relax_base"),
        ("_RNvNCNvNvMNtNtCsbX3m80QBB6p_3std4hash6randomNtB8_11RandomState3new4KEYS023___RUST_STD_INTERNAL_VAL", "std"),
        ("_RNvNCNvCs4dv5PRju9nM_15relax_api_phase5PHASE023___RUST_STD_INTERNAL_VAL", "relax_api_phase"),
    ];

    #[test]
    fn thread_local_owner_reads_v0_and_legacy() {
        for (symbol, owner) in HOST_KEY_STATICS {
            assert_eq!(thread_local_owner(symbol), Ok(owner), "{symbol}");
        }
        let legacy_suffix = "28_$u7b$$u7b$closure$u7d$$u7d$23__RUST_STD_INTERNAL_VAL17h0123456789abcdefE";
        for (path, owner) in [
            ("3std9panicking11panic_count17LOCAL_PANIC_COUNT", "std"),
            ("14relax_compiler3jit11PLAIN_LOWER", "relax_compiler"),
        ] {
            let symbol = format!("_ZN{path}{legacy_suffix}");
            assert_eq!(thread_local_owner(&symbol), Ok(owner), "{symbol}");
        }
        assert_eq!(thread_local_owner("_R0Xs7_NtC4__app3jitlC3std"), Ok("_app"));
        for symbol in [
            "_ZN$LT$...", "_ZN7$LT$foo", "_ZN10_$LT$foo$GT$4with", &HOST_KEY_STATICS[0].0[..20],
            "_RYlC3std", "_RIC3std", "_RB_", "foo",
        ] {
            assert!(thread_local_owner(symbol).is_err(), "{symbol}");
        }
    }

    fn key_statics_elf(names: &[&str]) -> Vec<u8> {
        let symbols_start = 64 + 3 * 64;
        let symbols_size = (names.len() + 1) * 24;
        let strings_start = symbols_start + symbols_size;
        let mut elf = vec![0; strings_start];
        elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        elf[0x10..0x12].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        elf[0x12..0x14].copy_from_slice(&183u16.to_le_bytes()); // AArch64
        elf[0x14..0x18].copy_from_slice(&1u32.to_le_bytes());
        elf[0x28..0x30].copy_from_slice(&64u64.to_le_bytes());
        elf[0x34..0x36].copy_from_slice(&64u16.to_le_bytes());
        elf[0x3a..0x3c].copy_from_slice(&64u16.to_le_bytes());
        elf[0x3c..0x3e].copy_from_slice(&3u16.to_le_bytes());

        let symtab = &mut elf[128..192];
        symtab[4..8].copy_from_slice(&2u32.to_le_bytes());
        symtab[0x18..0x20].copy_from_slice(&(symbols_start as u64).to_le_bytes());
        symtab[0x20..0x28].copy_from_slice(&(symbols_size as u64).to_le_bytes());
        symtab[0x28..0x2c].copy_from_slice(&2u32.to_le_bytes());
        symtab[0x2c..0x30].copy_from_slice(&(1 + names.len() as u32).to_le_bytes());
        symtab[0x30..0x38].copy_from_slice(&8u64.to_le_bytes());
        symtab[0x38..0x40].copy_from_slice(&24u64.to_le_bytes());

        elf.push(0); // the null symbol's empty string
        for (i, name) in names.iter().enumerate() {
            let offset = (elf.len() - strings_start) as u32;
            let entry = &mut elf[symbols_start + (i + 1) * 24..][..24];
            entry[..4].copy_from_slice(&offset.to_le_bytes());
            entry[4] = 1; // STB_LOCAL, STT_OBJECT
            entry[6..8].copy_from_slice(&0xfff1u16.to_le_bytes()); // SHN_ABS
            elf.extend_from_slice(name.as_bytes());
            elf.push(0);
        }
        let strings_size = elf.len() - strings_start;
        let strtab = &mut elf[192..256];
        strtab[4..8].copy_from_slice(&3u32.to_le_bytes());
        strtab[0x18..0x20].copy_from_slice(&(strings_start as u64).to_le_bytes());
        strtab[0x20..0x28].copy_from_slice(&(strings_size as u64).to_le_bytes());
        strtab[0x30..0x38].copy_from_slice(&1u64.to_le_bytes());
        elf
    }

    #[test]
    fn has_symbol_table_tells_a_stripped_library() {
        use super::has_symbol_table;

        let mut elf = key_statics_elf(&["symbol"]);
        assert!(has_symbol_table(&elf));
        elf[128 + 4..128 + 8].copy_from_slice(&11u32.to_le_bytes()); // only SHT_DYNSYM
        assert!(!has_symbol_table(&elf));

        // ELF32, as armeabi-v7a libraries are: a null section, then the symbol table
        let mut elf32 = vec![0; 52 + 2 * 40];
        elf32[..6].copy_from_slice(b"\x7fELF\x01\x01");
        elf32[0x20..0x24].copy_from_slice(&52u32.to_le_bytes());
        elf32[0x2e..0x30].copy_from_slice(&40u16.to_le_bytes());
        elf32[0x30..0x32].copy_from_slice(&2u16.to_le_bytes());
        assert!(!has_symbol_table(&elf32));
        elf32[52 + 40 + 4] = 2;
        assert!(has_symbol_table(&elf32));

        assert!(!has_symbol_table(&elf32[..60]), "section headers cut off");
        assert!(!has_symbol_table(b"no library"));
    }

    #[test]
    fn aab_config_stores_the_fonts_our_apks_store() {
        use makepad_micro_serde::{DeJson, JsonValue};

        let config = JsonValue::deserialize_json(&super::aab_bundle_config()).unwrap();
        let Some(JsonValue::Array(globs)) = config.key("compression").and_then(|c| c.key("uncompressedGlob")) else {
            panic!("no list of globs: {config:?}");
        };
        for extension in ["ttf", "otf", "ttc", "TTF"] {
            let glob = format!("assets/**.{extension}");
            assert!(globs.iter().any(|g| g.string() == Some(&glob)), "{glob} missing");
        }
    }

    #[test]
    fn host_key_statics_check_is_zero_or_fail() {
        let std_only = key_statics_elf(&[
            HOST_KEY_STATICS[1].0, HOST_KEY_STATICS[3].0, "ordinary_symbol",
            "_RNvC10proc_macro23___RUST_STD_INTERNAL_VAL", "_RNvC4test23___RUST_STD_INTERNAL_VAL",
        ]);
        assert_eq!(host_key_statics_check(&std_only), Ok(4));
        let mixed = key_statics_elf(&HOST_KEY_STATICS.map(|(symbol, _)| symbol));
        let err = host_key_statics_check(&mixed).unwrap_err();
        for (symbol, owner) in HOST_KEY_STATICS {
            if owner != "std" {
                assert!(err.contains(&format!("{owner}: {symbol}")), "{err}");
            }
        }

        let mut stripped = std_only.clone();
        stripped[128 + 4..128 + 8].copy_from_slice(&11u32.to_le_bytes()); // only SHT_DYNSYM
        assert!(host_key_statics_check(&stripped).unwrap_err().contains("stripped?"));
        let blind = key_statics_elf(&["ordinary_symbol"]);
        assert!(host_key_statics_check(&blind).unwrap_err().contains("std always links some"));
        let unknown = "unknown_RUST_STD_INTERNAL_VAL";
        let unattributable = key_statics_elf(&[HOST_KEY_STATICS[1].0, unknown]);
        assert!(host_key_statics_check(&unattributable).unwrap_err().contains(unknown));

        let mut bad_link = std_only.clone();
        bad_link[128 + 0x28..128 + 0x2c].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(host_key_statics_check(&bad_link).is_err(), "invalid string table index");
        assert!(host_key_statics_check(&std_only[..std_only.len() - 1]).is_err(), "truncated string table");
        let mut bad_offset = std_only;
        bad_offset[0x28..0x30].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(host_key_statics_check(&bad_offset).is_err(), "invalid section table offset");
    }

    #[test]
    fn compose_android_rustflags_adds_prefer_dynamic() {
        assert_eq!(
            compose_android_rustflags(None, "--cfg android_target=\"aarch64\"", true, true),
            "-C prefer-dynamic --cfg android_target=\"aarch64\" -Z allow-features="
        );
    }

    #[test]
    fn compose_android_rustflags_preserves_existing_flags() {
        assert_eq!(
            compose_android_rustflags(Some("-C debuginfo=1"), "--cfg android_target=\"aarch64\"", true, true),
            "-C debuginfo=1 -C prefer-dynamic --cfg android_target=\"aarch64\" -Z allow-features="
        );
    }

    #[test]
    fn compose_android_rustflags_does_not_duplicate_prefer_dynamic() {
        assert_eq!(
            compose_android_rustflags(
                Some("-C prefer-dynamic -C debuginfo=1"),
                "--cfg android_target=\"aarch64\"",
                true,
                true,
            ),
            "-C prefer-dynamic -C debuginfo=1 --cfg android_target=\"aarch64\" -Z allow-features="
        );
    }

    #[test]
    fn compose_android_rustflags_omits_prefer_dynamic_when_disabled() {
        assert_eq!(
            compose_android_rustflags(
                Some("-C debuginfo=1"),
                "--cfg android_target=\"aarch64\"",
                false,
                true,
            ),
            "-C debuginfo=1 --cfg android_target=\"aarch64\" -Z allow-features="
        );
    }

    #[test]
    fn android_rustflags_enable_neon_on_armv7_only_and_ahead_of_the_callers_flags() {
        let cfg = |arch: &str| format!("--cfg android_target=\"{arch}\" -Z allow-features=");
        const BUILD_ID: &str = "-C link-arg=-Wl,--build-id=sha1";
        // armv7: NEON first, so a caller's `-neon` later in the line wins
        assert_eq!(
            android_rustflags(None, &AndroidTarget::armv7, false, true),
            format!("{BUILD_ID} -C target-feature=+neon {}", cfg("armv7")),
            "armv7 without caller flags"
        );
        assert_eq!(
            android_rustflags(Some("  -C target-feature=-neon -C debuginfo=1 "), &AndroidTarget::armv7, true, true),
            format!("{BUILD_ID} -C target-feature=+neon -C target-feature=-neon -C debuginfo=1 -C prefer-dynamic {}", cfg("armv7")),
            "armv7 keeps the caller's flags after its own"
        );
        // the other targets add only the build ID, also ahead of the caller's flags
        for target in [AndroidTarget::aarch64, AndroidTarget::x86_64, AndroidTarget::i686] {
            let arch = target.to_str();
            let cfg_flag = format!("--cfg android_target=\"{arch}\"");
            for existing in [None, Some(""), Some("-C debuginfo=1")] {
                let with_build_id = format!("{BUILD_ID} {}", existing.unwrap_or_default());
                for prefer_dynamic in [false, true] {
                    for allow_features in [false, true] {
                        assert_eq!(
                            android_rustflags(existing, &target, prefer_dynamic, allow_features),
                            compose_android_rustflags(Some(&with_build_id), &cfg_flag, prefer_dynamic, allow_features),
                            "{arch} with {existing:?}, prefer_dynamic {prefer_dynamic}, allow_features {allow_features}"
                        );
                    }
                }
            }
            assert!(!android_rustflags(None, &target, false, true).contains("neon"), "{arch} gets no NEON flag");
        }
    }

    #[test]
    fn compose_android_rustflags_keeps_the_callers_allow_list() {
        assert_eq!(
            compose_android_rustflags(Some("-Z allow-features=test"), "--cfg android_target=\"aarch64\"", false, true),
            "-Z allow-features=test --cfg android_target=\"aarch64\""
        );
    }

    #[test]
    fn android_rustflags_pass_no_unstable_flag_without_the_bootstrap() {
        assert_eq!(
            compose_android_rustflags(Some("-C debuginfo=1"), "--cfg android_target=\"aarch64\"", true, false),
            "-C debuginfo=1 -C prefer-dynamic --cfg android_target=\"aarch64\""
        );
        assert_eq!(
            android_rustflags(None, &AndroidTarget::armv7, false, false),
            "-C link-arg=-Wl,--build-id=sha1 -C target-feature=+neon --cfg android_target=\"armv7\""
        );
        for target in [AndroidTarget::aarch64, AndroidTarget::x86_64, AndroidTarget::i686] {
            assert!(!android_rustflags(None, &target, false, false).contains("-Z"), "{} on stable", target.to_str());
        }
    }
}

pub fn java(sdk_dir: &Path, _host_os: HostOs, args: &[String]) -> Result<(), String> {
    let mut args_out = Vec::new();
    for arg in args {
        args_out.push(arg.as_ref());
    }
    let cwd = std::env::current_dir().unwrap();
    let java_home = sdk_dir.join("openjdk");
    shell_env(
        &[("JAVA_HOME", (java_home.to_str().unwrap()))],
        &cwd,
        java_home.join("bin/java").to_str().unwrap(),
        &args_out,
    )?;
    Ok(())
}

pub fn javac(sdk_dir: &Path, _host_os: HostOs, args: &[String]) -> Result<(), String> {
    let mut args_out = Vec::new();
    // Match the APK build path: do not rely on the host default charset (GBK on
    // Chinese Windows).
    if !args.iter().any(|a| a == "-encoding") {
        args_out.push("-encoding");
        args_out.push("UTF-8");
    }
    for arg in args {
        args_out.push(arg.as_ref());
    }
    let cwd = std::env::current_dir().unwrap();
    let java_home = sdk_dir.join("openjdk");
    shell_env(
        &[("JAVA_HOME", (java_home.to_str().unwrap()))],
        &cwd,
        java_home.join("bin/javac").to_str().unwrap(),
        &args_out,
    )?;
    Ok(())
}

pub fn to_snakecase(label: &str) -> String {
    let mut snakecase = String::new();
    let mut previous_was_underscore = false;

    for c in label.chars() {
        if c.is_whitespace() {
            previous_was_underscore = true;
        } else if c.is_uppercase() {
            if !previous_was_underscore && !snakecase.is_empty() {
                snakecase.push('_');
            }
            snakecase.extend(c.to_lowercase());
            previous_was_underscore = false;
        } else {
            snakecase.push(c);
            previous_was_underscore = false;
        }
    }
    snakecase
}
