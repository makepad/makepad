mod compile;
mod manifest_merge;
mod sdk;

#[derive(Clone, Copy, PartialEq)]
pub enum HostOs {
    WindowsX64,
    MacosX64,
    MacosAarch64,
    LinuxX64,
    Unsupported,
}

#[derive(Clone, Copy, PartialEq)]
pub enum AndroidVariant {
    Default,
    /// Meta Quest: the launcher activity is an immersive VR one (the OpenXR loader goes in
    /// the APK and the HAL draws through an OpenXR session)
    Quest,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AndroidConfig;

/// makepad draws everything itself, so it takes every config change in place instead of
/// letting Android recreate the activity. `grammaticalGender` would need compile SDK 34.
const ACTIVITY_CONFIG_CHANGES: &str = "orientation|screenSize|smallestScreenSize|screenLayout|density|keyboard|keyboardHidden|navigation|touchscreen|uiMode|colorMode|locale|layoutDirection|fontScale|fontWeightAdjustment|mcc|mnc";

/// All values needed to render an `AndroidManifest.xml`. Constructed by
/// `compile::resolve_manifest_args` from CLI flags + Cargo.toml metadata +
/// build-time decisions (e.g. `debuggable=false` for AAB builds).
#[derive(Clone, Debug)]
pub struct ManifestArgs<'a> {
    pub label: &'a str,
    pub class_name: &'a str,
    pub url: &'a str,
    /// `android:minSdkVersion` and the NDK clang triple suffix
    /// (`<arch>-linux-android<N>-clang`). Sets the lowest device API level the
    /// .so files will load on. Defaults to 26 (Android 8.0).
    pub sdk_version: usize,
    /// `android:targetSdkVersion` — runtime-behavior compatibility level.
    /// Required ≥34/35 by Play Store; orthogonal from `sdk_version`. Defaults
    /// to 35 (Android 15).
    pub target_sdk_version: usize,
    pub has_icon: bool,
    pub version_code: u32,
    pub version_name: &'a str,
    pub debuggable: bool,
    /// More `<activity>` elements, appended after the launcher activity (the host APK's
    /// MakepadApp behind its RunActivity; empty for an ordinary app).
    pub extra_activities: &'a str,
}

impl AndroidVariant {
    fn from_str(opt: &str) -> Result<Self, String> {
        for opt in opt.split(",") {
            match opt {
                "default" => return Ok(AndroidVariant::Default),
                "quest" => return Ok(AndroidVariant::Quest),
                _ => (),
            }
        }
        return Err(format!(
            "please provide a valid android variant: default, quest"
        ));
    }

    fn manifest_xml(&self, args: &ManifestArgs<'_>) -> String {
        let ManifestArgs {
            label,
            class_name,
            url,
            sdk_version,
            target_sdk_version,
            has_icon,
            version_code,
            version_name,
            debuggable,
            extra_activities,
        } = args;
        let icon_attr = if *has_icon {
            "\n                    android:icon=\"@mipmap/ic_launcher\""
        } else {
            ""
        };
        let debuggable_str = if *debuggable { "true" } else { "false" };
        // Quest: the launcher starts immersive (Horizon OS reads the VR category), the OpenXR
        // loader reaches the runtime broker, and the phone-only hardware is optional
        let quest = *self == Self::Quest;
        let vr_category = if quest { "\n                        <category android:name=\"com.oculus.intent.category.VR\" />" } else { "" };
        let vr_meta = if quest { r#"
                    <meta-data android:name="com.oculus.supportedDevices" android:value="quest3|quest3s|questpro|quest2" />
                    <meta-data android:name="com.oculus.handtracking.frequency" android:value="HIGH" />
                    <meta-data android:name="com.oculus.handtracking.version" android:value="V2.0" />"# } else { "" };
        let phone_required = if quest { "false" } else { "true" };
        let vr_features = if quest { r#"
                <uses-feature android:name="android.hardware.vr.headtracking" android:required="true" android:version="1" />
                <!-- hands are an input too: the app starts without controllers (no launch check dialog) -->
                <uses-feature android:name="oculus.software.handtracking" android:required="false" />
                <uses-permission android:name="com.oculus.permission.HAND_TRACKING" />
                <uses-feature android:name="com.oculus.feature.PASSTHROUGH" android:required="false" />
                <uses-feature android:name="com.oculus.feature.CONTEXTUAL_BOUNDARYLESS_APP" android:required="false" />
                <!-- the runtime offers environment depth and the spatial entity (anchor)
                     extensions only to apps that declare these (as the old Quest manifest did) -->
                <uses-permission android:name="com.oculus.permission.USE_SCENE" />
                <uses-permission android:name="horizonos.permission.USE_SCENE" />
                <!-- the passthrough cameras (asked at run time, only by an app that captures them) -->
                <uses-permission android:name="horizonos.permission.HEADSET_CAMERA" />
                <uses-permission android:name="com.oculus.permission.USE_ANCHOR_API" />
                <uses-permission android:name="horizonos.permission.USE_ANCHOR_API" />
                <uses-permission android:name="org.khronos.openxr.permission.OPENXR" />
                <uses-permission android:name="org.khronos.openxr.permission.OPENXR_SYSTEM" />"# } else { "" };
        let vr_queries = if quest { r#"
                <provider android:name="x" android:authorities="org.khronos.openxr.runtime_broker;org.khronos.openxr.system_runtime_broker" />
                <intent>
                <action android:name="org.khronos.openxr.OpenXRRuntimeService" />
                </intent>
                <intent>
                <action android:name="org.khronos.openxr.OpenXRApiLayerService" />
                </intent>"# } else { "" };

        match self {
            Self::Default | Self::Quest => format!(
                r#"<?xml version="1.0" encoding="utf-8"?>
                <manifest xmlns:android="http://schemas.android.com/apk/res/android"
                xmlns:tools="http://schemas.android.com/tools"
                package="{url}"
                android:versionCode="{version_code}"
                android:versionName="{version_name}">
                <!-- Native views need HWUI for draw-synchronized SurfaceControl transactions and outline clipping. -->
                <application
                    android:label="{label}"{icon_attr}
                    android:hardwareAccelerated="true"
                    android:theme="@style/MakepadAppTheme"
                    android:allowBackup="true"
                    android:supportsRtl="true"
                    android:debuggable="{debuggable_str}"
                    android:largeHeap="true"
                    android:enableOnBackInvokedCallback="true"
                    tools:targetApi="{target_sdk_version}">
                    <!-- Lets adb shell attach simpleperf to a release build (API 29+, ignored below). -->
                    <profileable android:shell="true" tools:targetApi="29" />
                    <!-- Without this the system caps the window at its default 1.86 aspect and letterboxes every taller phone (a black band under the app, where the gesture bar is). -->
                    <meta-data android:name="android.max_aspect" android:value="3.0" />{vr_meta}
                    <activity
                    android:name=".{class_name}"
                    android:configChanges="{ACTIVITY_CONFIG_CHANGES}"
                    android:exported="true"
                    android:launchMode="singleTask"
                    android:windowSoftInputMode="adjustNothing|stateUnchanged"
                    android:theme="@style/MakepadLaunchTheme">
                    <intent-filter>
                        <action android:name="android.intent.action.MAIN" />
                        <category android:name="android.intent.category.LAUNCHER" />{vr_category}
                    </intent-filter>
                    </activity>
                    {extra_activities}
                </application>
                <uses-sdk android:minSdkVersion="{sdk_version}" android:targetSdkVersion="{target_sdk_version}" />
                <uses-feature android:glEsVersion="0x00020000" android:required="true"/>
                <uses-feature android:name="android.hardware.bluetooth_le" android:required="{phone_required}"/>
                <uses-feature android:name="android.software.midi" android:required="{phone_required}"/>{vr_features}
                <uses-permission android:name="android.permission.READ_EXTERNAL_STORAGE" />
                <uses-permission android:name="android.permission.READ_MEDIA_VIDEO"  />
                <uses-permission android:name="android.permission.READ_MEDIA_IMAGES"  />
                <uses-permission android:name="android.permission.INTERNET" />
                <uses-permission android:name="android.permission.ACCESS_NETWORK_STATE" />
                <uses-permission android:name="android.permission.WAKE_LOCK" />
                <uses-permission android:name="android.permission.BLUETOOTH"/>
                <uses-permission android:name="android.permission.BLUETOOTH_CONNECT"/>
                <uses-permission android:name="android.permission.CAMERA"/>
                <uses-permission android:name="android.permission.RECORD_AUDIO"/>
                <uses-permission android:name="android.permission.MODIFY_AUDIO_SETTINGS"/>
                <uses-permission android:name="android.permission.ACCESS_COARSE_LOCATION"/>
                <uses-permission android:name="android.permission.ACCESS_FINE_LOCATION"/>
                <uses-permission android:name="android.permission.USE_BIOMETRIC" />
                <uses-permission android:name="android.permission.QUERY_ALL_PACKAGES" tools:ignore="QueryAllPackagesPermission" />

                <queries>{vr_queries}
                <intent>
                <action android:name="android.intent.action.MAIN" />
                </intent>
                <!-- Android 11+ package visibility: without this the app cannot
                bind the system speech recognizer service. -->
                <intent>
                <action android:name="android.speech.RecognitionService" />
                </intent>
                </queries>
                </manifest>
                "#
            ),
        }
    }
}


#[allow(non_camel_case_types)]
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum AndroidTarget {
    aarch64,
    x86_64,
    armv7,
    i686,
}

impl AndroidTarget {
    fn from_str(opt: &str) -> Result<Vec<Self>, String> {
        let mut out = Vec::new();
        for opt in opt.split(",") {
            match opt {
                "all" => {
                    return Ok(vec![
                        AndroidTarget::aarch64,
                        AndroidTarget::x86_64,
                        AndroidTarget::armv7,
                        AndroidTarget::i686,
                    ])
                }
                "aarch64" => out.push(AndroidTarget::aarch64),
                "x86_64" => out.push(AndroidTarget::x86_64),
                "armv7" => out.push(AndroidTarget::armv7),
                "i686" => out.push(AndroidTarget::i686),
                x => {
                    return Err(format!(
                        "{:?} please provide a valid ABI: aarch64, x86_64, armv7, i686",
                        x
                    ))
                }
            }
        }
        return Ok(out);
    }
    /// The triple the NDK sysroot uses for this ABI's library directory
    /// (`sysroot/usr/lib/<sys_dir>`). It differs from [`Self::clang`] on armv7,
    /// whose clang wrappers are `armv7a-linux-androideabi<api>-clang`.
    fn sys_dir(&self) -> &'static str {
        match self {
            Self::aarch64 => "aarch64-linux-android",
            Self::x86_64 => "x86_64-linux-android",
            Self::armv7 => "arm-linux-androideabi",
            Self::i686 => "i686-linux-android",
        }
    }
    fn _unwind_dir(&self) -> &'static str {
        match self {
            Self::aarch64 => "aarch64",
            Self::x86_64 => "x86_64",
            Self::armv7 => "arm",
            Self::i686 => "i386",
        }
    }

    fn clang(&self) -> &'static str {
        match self {
            Self::aarch64 => "aarch64-linux-android",
            Self::x86_64 => "x86_64-linux-android",
            Self::armv7 => "armv7a-linux-androideabi",
            Self::i686 => "i686-linux-android",
        }
    }
    fn toolchain(&self) -> &'static str {
        match self {
            Self::aarch64 => "aarch64-linux-android",
            Self::x86_64 => "x86_64-linux-android",
            Self::armv7 => "armv7-linux-androideabi",
            Self::i686 => "i686-linux-android",
        }
    }
    fn to_str(&self) -> &'static str {
        match self {
            Self::aarch64 => "aarch64",
            Self::x86_64 => "x86_64",
            Self::armv7 => "armv7",
            Self::i686 => "i686",
        }
    }
    fn abi_identifier(&self) -> &'static str {
        match self {
            Self::aarch64 => "arm64-v8a",
            Self::x86_64 => "x86_64",
            Self::armv7 => "armeabi-v7a",
            Self::i686 => "x86",
        }
    }
    fn linker_env_var(&self) -> &'static str {
        match self {
            Self::aarch64 => "CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER",
            Self::x86_64 => "CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER",
            Self::armv7 => "CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_LINKER",
            Self::i686 => "CARGO_TARGET_I686_LINUX_ANDROID_LINKER",
        }
    }
}

impl HostOs {
    fn from_str(opt: &str) -> Result<Self, String> {
        match opt {
            "windows-x64" => Ok(HostOs::WindowsX64),
            "macos-x64" => Ok(HostOs::MacosX64),
            "macos-aarch64" => Ok(HostOs::MacosAarch64),
            "linux-x64" => Ok(HostOs::LinuxX64),
            x => {
                Err(format!("{:?} please provide a valid host-os: windows-x64,macos-x64,macos-aarch64,linux-x64", x))
            }
        }
    }

    fn default_path(&self) -> &'static str {
        match self {
            Self::WindowsX64 => "android_33_windows_x64",
            Self::MacosX64 => "android_33_macos_x64",
            Self::MacosAarch64 => "android_33_macos_aarch64",
            Self::LinuxX64 => "android_33_linux_x64",
            Self::Unsupported => panic!(),
        }
    }
}

fn android_help() -> &'static str {
    "Android commands:\n\
  cargo makepad android [options] install-toolchain\n\
  cargo makepad android [options] toolchain-path\n\
  cargo makepad android [options] build <cargo args>\n\
  cargo makepad android [options] build-aab <cargo args>\n\
  cargo makepad android keystore-create <path> [keytool options]\n\
  cargo makepad android [options] run <cargo args>\n\
  cargo makepad android [options] build-host|run-host [--privileged] [--devhub=on|off] [--devhub-name=<name>] [--debuggable] [--desk-link=on|off] [--cache-seed=<dir>] [--loader=<path>] --app <package> [--font-set=Latin|International] [cargo flags]\n\
  cargo makepad android [options] adb <adb args>\n\
  cargo makepad android [options] adb-tcp [port]\n\
\n\
Common options:\n\
  --abi=aarch64|x86_64|armv7|i686|all   (default: aarch64)\n\
  --package-name=<id>                   default: [package.metadata.packager].identifier,\n\
                                                  else `dev.makepad.<crate>`\n\
  --app-label=<label>                   default: [package.metadata.packager].product_name\n\
  --version-code=<int|auto>             default: [package.metadata.makepad.android].version_code,\n\
                                                  else 1. `auto` -> YYYYMMDDHH UTC\n\
                                                  (e.g. 2026050416), monotonic per hour\n\
  --version-name=<str>                  default: [package.metadata.makepad.android].version_name,\n\
                                                  else [package].version, else \"1.0\"\n\
  --min-sdk-version=<int>               raise the NDK clang target and manifest\n\
                                          minSdkVersion above cargo-makepad's default.\n\
                                          Default: [package.metadata.makepad.android].min_sdk_version,\n\
                                                  else 26 (Android 8.0). Bump for apps that need\n\
                                                  guaranteed availability of API > 26 native APIs\n\
                                                  (e.g. AMidi -> 29, AFontMatcher -> 29).\n\
  --small-fonts                            deprecated no-op; app manifest selects fonts\n\
  --no-icon\n\
  --sdk-path=<path>\n\
  --host-os=linux-x64|windows-x64|macos-aarch64|macos-x64\n\
  --variant=default|quest                  quest: an immersive Meta Quest (OpenXR) APK\n\
  --quest                                  (build-host/run-host) same as --variant=quest\n\
  --devices=<serial1,serial2,...>|all    (for run and adb-tcp)\n\
  --keep-sdk-sources\n\
\n\
Custom AndroidManifest:\n\
  Drop a template at `<crate>/resources/android/AndroidManifest.xml.template` to\n\
  override the built-in manifest (lets you tailor permissions/features for the\n\
  Play Store). Tokens replaced: {package_id}, {label}, {class_name},\n\
  {min_sdk_version}, {target_sdk_version}, {version_code}, {version_name},\n\
  {debuggable}.\n\
\n\
Manifest entries from crates:\n\
  The app and any crate it links can declare what they need in their Cargo.toml,\n\
  and cargo-makepad adds what the manifest (built-in or custom) doesn't have yet:\n\
    [package.metadata.android-manifest]\n\
    uses-permissions = [\"android.permission.POST_NOTIFICATIONS\"]\n\
    toolkit-components = [\"exported-intent-receiver\", \"keep-alive-service\", \"bind-service\"]\n\
    exported-receiver-actions = [\"org.example.MESSAGE\"]\n\
    bind-service-actions = [\"org.example.BIND\"]\n\
    query-intent-actions = [\"org.example.REGISTER\"]\n\
    query-packages = [\"org.example.app\"]\n\
    deep-links = [\"myapp:\", \"https://example.org/share\"]\n\
    app-links = [\"https://example.org/app\"]\n\
\n\
  toolkit-components are makepad's own. They pass intents and jobs to the Rust\n\
  handlers registered in makepad-android-state:\n\
    intent-receiver           broadcasts from the app itself, like a notification's button\n\
    intent-activity           intents that must start an activity, like a notification's tap\n\
    job-service               the app's scheduled jobs\n\
    keep-alive-service        keeps the app running for the work a broadcast starts\n\
    exported-intent-receiver  the exported-receiver-actions, from any app\n\
    cloud-messaging-receiver  Firebase Cloud Messaging, only from Google Play services\n\
    bind-service              apps bind it with a bind-service-action to raise this app to\n\
                              their priority. No permission guards it, so any app can do\n\
                              that, or crash this one through startForegroundService().\n\
\n\
  query-intent-actions and query-packages make apps with those actions or names\n\
  visible to this one (<queries>).\n\
  deep-links open in the app's launcher activity, as Event::AppOpen. Each is a scheme,\n\
  or a scheme and host (`*.` for subdomains) with an optional path prefix. app-links\n\
  are the web ones that Android verifies with the host's assetlinks.json.\n\
\n\
build-aab signing options (defaults: bundled debug.keystore — Play Store will reject):\n\
  --keystore=<path>                       JKS/PKCS12 keystore file (alias auto-discovered\n\
                                          from a sibling `<keystore>.makepad`\n\
                                          metadata file if present)\n\
  --keystore-pass=<pass>                  password for the keystore (or set\n\
                                          MAKEPAD_KEYSTORE_PASS env var)\n\
  --keystore-key-alias=<alias>            override the sidecar alias\n\
  --keystore-key-pass=<pass>              key-entry password (defaults to keystore-pass)\n\
  --no-sign                               skip signing entirely (output is unsigned)\n\
\n\
Examples:\n\
  cargo makepad android --abi=aarch64 build -p my-app --release\n\
  cargo makepad android --abi=aarch64 run -p my-app --release\n\
  cargo makepad android --abi=aarch64 \\\n\
      --keystore=play.keystore --keystore-pass=hunter2 \\\n\
      --keystore-key-alias=upload --keystore-key-pass=hunter2 \\\n\
      build-aab -p my-app --release\n\
  cargo makepad android adb devices -l\n\
  cargo makepad android adb-tcp\n\
  cargo makepad android --devices=<serial> adb-tcp 5555"
}

/// Resolve AAB signing options from CLI flags + sidecar + env, defaulting to the
/// bundled `debug.keystore` (matching the APK build path) when nothing is passed.
///
/// Resolution priority for each field:
///   - Explicit flag (`--keystore-key-alias=`, `--keystore-pass=`, ...)
///   - Sidecar (`<keystore>.makepad`, written by `keystore-create`) for `alias` / `store_type`
///   - `MAKEPAD_KEYSTORE_PASS` env var for `keystore-pass`
///   - jarsigner convention: `keypass` defaults to `storepass`
fn resolve_aab_signing_opts(
    keystore: Option<String>,
    keystore_pass: Option<String>,
    key_alias: Option<String>,
    key_pass: Option<String>,
) -> Result<compile::AabSigningOpts, String> {
    let cargo_manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let any_keystore_opt =
        keystore.is_some() || keystore_pass.is_some() || key_alias.is_some() || key_pass.is_some();

    if !any_keystore_opt {
        return Ok(compile::AabSigningOpts {
            keystore: cargo_manifest_dir.join("debug.keystore"),
            storepass: "android".to_string(),
            key_alias: "androiddebugkey".to_string(),
            keypass: "android".to_string(),
        });
    }

    let keystore_path = std::path::PathBuf::from(keystore.ok_or_else(|| {
        "--keystore=<path> is required when any other keystore option is set".to_string()
    })?);

    // Sidecar provides the alias (and optionally the store-type) so the user
    // doesn't have to repeat them on every build.
    let sidecar = compile::read_keystore_sidecar(&keystore_path);

    let storepass = keystore_pass
        .or_else(|| std::env::var("MAKEPAD_KEYSTORE_PASS").ok())
        .ok_or_else(|| {
            "no keystore password provided. Pass --keystore-pass=<pw> or set MAKEPAD_KEYSTORE_PASS"
                .to_string()
        })?;

    let alias = key_alias
        .or_else(|| sidecar.as_ref().and_then(|s| s.alias.clone()))
        .ok_or_else(|| {
            format!(
                "no key alias found. Pass --keystore-key-alias=<alias>, or run `cargo makepad android keystore-create {}` to write a sidecar.",
                keystore_path.display()
            )
        })?;

    // jarsigner reuses storepass when keypass is not given.
    let keypass = key_pass.unwrap_or_else(|| storepass.clone());

    Ok(compile::AabSigningOpts {
        keystore: keystore_path,
        storepass,
        key_alias: alias,
        keypass,
    })
}

fn parse_keystore_create_args(args: &[String]) -> Result<compile::KeystoreCreateOpts, String> {
    let mut keystore_path: Option<String> = None;
    let mut alias: String = "upload".to_string();
    let mut validity_days: u32 = 10_000;
    let mut key_size: u32 = 2048;
    let mut key_alg: String = "RSA".to_string();
    let mut store_type: String = "PKCS12".to_string();
    let mut dname: Option<String> = None;

    for arg in args {
        if let Some(v) = arg.strip_prefix("--alias=") {
            alias = v.to_string();
        } else if let Some(v) = arg.strip_prefix("--validity=") {
            validity_days = v
                .parse::<u32>()
                .map_err(|_| format!("--validity must be a positive integer, got {v:?}"))?;
        } else if let Some(v) = arg.strip_prefix("--keysize=") {
            key_size = v
                .parse::<u32>()
                .map_err(|_| format!("--keysize must be a positive integer, got {v:?}"))?;
        } else if let Some(v) = arg.strip_prefix("--keyalg=") {
            key_alg = v.to_string();
        } else if let Some(v) = arg.strip_prefix("--storetype=") {
            store_type = v.to_string();
        } else if let Some(v) = arg.strip_prefix("--dname=") {
            dname = Some(v.to_string());
        } else if arg.starts_with("--") {
            return Err(format!(
                "unknown option {arg:?}\n\n{}",
                keystore_create_help()
            ));
        } else if keystore_path.is_none() {
            keystore_path = Some(arg.clone());
        } else {
            return Err(format!(
                "unexpected positional argument {arg:?}\n\n{}",
                keystore_create_help()
            ));
        }
    }

    let keystore_path = keystore_path.ok_or_else(|| {
        format!(
            "missing required <keystore-path> argument\n\n{}",
            keystore_create_help()
        )
    })?;

    Ok(compile::KeystoreCreateOpts {
        keystore_path: std::path::PathBuf::from(keystore_path),
        alias,
        validity_days,
        key_size,
        key_alg,
        store_type,
        dname,
    })
}

fn keystore_create_help() -> &'static str {
    "Usage:\n\
  cargo makepad android keystore-create <keystore-path> [options]\n\
\n\
Generates a Play Store upload keystore via the bundled keytool, and writes a\n\
small metadata file next to it (`<keystore-path>.makepad`) so `build-aab` can\n\
auto-discover the alias on each build. The metadata file contains no passwords.\n\
\n\
Naming: pick a path/name related to your app, e.g. `my-app.keystore`. Whether\n\
you create one keystore per app (recommended) or one shared across all apps\n\
under your Play Console developer account is your call — both are allowed.\n\
\n\
Options:\n\
  --alias=<alias>       key alias inside the keystore (default: upload)\n\
  --validity=<days>     certificate validity in days (default: 10000, ~27 yr)\n\
  --keyalg=<alg>        signing algorithm (default: RSA)\n\
  --keysize=<bits>      key size in bits (default: 2048)\n\
  --storetype=<type>    keystore type (default: PKCS12)\n\
  --dname=<dn>          non-interactive cert subject, e.g.\n\
                        \"CN=My App, O=Acme, L=City, C=US\"\n\
\n\
Examples:\n\
  cargo makepad android keystore-create my-app.keystore\n\
  cargo makepad android keystore-create keys/robrix.keystore --alias=upload"
}

fn resolve_devices_arg(
    sdk_dir: &std::path::Path,
    devices: &[String],
) -> Result<Vec<String>, String> {
    if !devices.iter().any(|device| device == "all") {
        return Ok(devices.to_vec());
    }
    if devices.len() != 1 {
        return Err("`--devices=all` cannot be combined with explicit device serials".to_string());
    }
    let devices = compile::list_connected_devices(sdk_dir)?;
    if devices.is_empty() {
        return Err("`--devices=all` found no connected adb devices".to_string());
    }
    Ok(devices)
}

fn parse_on_off(option: &str, value: &str) -> Result<bool, String> {
    match value {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err(format!("{option}=on|off, got {value:?}")),
    }
}

/// Each `--app` starts a package. Arguments other than host options go to that package.
fn parse_host_args(args: &[String]) -> Result<compile::HostOpts, String> {
    let mut apps: Vec<compile::HostApp> = Vec::new();
    let mut font_set = "Latin".to_string();
    let mut env = Vec::new();
    let mut privileged = false;
    let mut font_assets = Vec::new();
    let mut devhub = true;
    let mut devhub_name = None;
    let mut debuggable = false;
    let mut desk_link = None;
    let mut cache_seed = None;
    let mut loader = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--app" {
            i += 1;
            apps.push(compile::HostApp { package: args.get(i).ok_or("--app wants a cargo package")?.clone(), cargo_flags: Vec::new() });
        } else if let Some(p) = a.strip_prefix("--app=") {
            apps.push(compile::HostApp { package: p.to_string(), cargo_flags: Vec::new() });
        } else if let Some(e) = a.strip_prefix("--env=") {
            env.push(e.to_string());
        } else if let Some(f) = a.strip_prefix("--font-asset=") {
            font_assets.push(f.to_string());
        } else if a == "--privileged" {
            privileged = true;
        } else if a == "--debuggable" {
            debuggable = true;
        } else if let Some(v) = a.strip_prefix("--desk-link=") {
            desk_link = Some(parse_on_off("--desk-link", v)?);
        } else if let Some(v) = a.strip_prefix("--devhub=") {
            devhub = parse_on_off("--devhub", v)?;
        } else if let Some(n) = a.strip_prefix("--devhub-name=") {
            devhub_name = Some(n.to_string());
        } else if let Some(d) = a.strip_prefix("--cache-seed=") {
            cache_seed = Some(std::path::PathBuf::from(d));
        } else if let Some(path) = a.strip_prefix("--loader=") {
            if path.is_empty() {
                return Err("--loader needs a path".to_string());
            }
            loader = Some(std::path::PathBuf::from(path));
        } else if let Some(f) = a.strip_prefix("--font-set=") {
            font_set = f.to_string();
        } else if let Some(app) = apps.last_mut() {
            // cargo flags follow the app they belong to
            app.cargo_flags.push(a.to_string());
        } else {
            return Err(format!("run-host: {a}: flags follow an --app <package>"));
        }
        i += 1;
    }
    if apps.is_empty() {
        return Err("run-host needs --app <package> (repeat it for more apps)".to_string());
    }
    // the Desk Link endpoint is on in a debuggable APK unless asked otherwise
    let desk_link = desk_link.unwrap_or(debuggable);
    Ok(compile::HostOpts {
        apps, env, font_set, privileged, font_assets, devhub, devhub_name, debuggable, desk_link,
        cache_seed, loader,
    })
}

fn presence(found: bool) -> &'static str {
    if found { "present" } else { "missing" }
}

fn sdk_part_lines(sdk_dir: &std::path::Path, urls: &sdk::AndroidSDKUrls, host_os: HostOs) -> Vec<String> {
    let (adb, java) = if host_os == HostOs::WindowsX64 {
        ("adb.exe", "java.exe")
    } else {
        ("adb", "java")
    };
    let parts = [
        ("ndk", sdk_dir.join("ndk").join(urls.ndk_version_full).is_dir()),
        ("build-tools", sdk_dir.join(sdk::BUILD_TOOLS_DIR).join(urls.build_tools_version).is_dir()),
        ("platform", sdk_dir.join(sdk::PLATFORMS_DIR).join(urls.platform).is_dir()),
        ("platform-tools", sdk_dir.join("platform-tools").join(adb).is_file()),
        ("openjdk", sdk_dir.join("openjdk/bin").join(java).is_file()),
    ];
    let mut lines = vec![format!("path={}", sdk_dir.display())];
    for (part, found) in parts {
        lines.push(format!("{part}={}", presence(found)));
    }
    lines
}

fn android_rust_std_present() -> bool {
    use std::process::Command;

    let mut command = Command::new("rustup");
    command.args(["run", "stable", "rustc", "--print", "sysroot"]);
    let output = match command.env("RUSTUP_AUTO_INSTALL", "0").output() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Command::new("rustc")
            .args(["--print", "sysroot"])
            .env("RUSTUP_AUTO_INSTALL", "0")
            .output(),
        other => other,
    };
    let Ok(output) = output else { return false };
    let Ok(sysroot) = std::str::from_utf8(&output.stdout) else { return false };
    let sysroot = sysroot.trim_end();
    output.status.success() && !sysroot.is_empty()
        && std::path::Path::new(sysroot).join("lib/rustlib/aarch64-linux-android/lib").is_dir()
}

pub fn handle_android(mut args: &[String]) -> Result<(), String> {
    #[allow(unused)]
    let mut host_os = HostOs::Unsupported;
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    let mut host_os = HostOs::WindowsX64;
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    let mut host_os = HostOs::MacosX64;
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let mut host_os = HostOs::MacosAarch64;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    let mut host_os = HostOs::LinuxX64;
    let mut sdk_path = None;
    let mut package_name = None;
    let mut app_label = None;
    let mut devices = Vec::new();
    let mut variant = AndroidVariant::Default;
    let mut targets = vec![AndroidTarget::aarch64];
    let mut keep_sdk_sources = false;
    let mut no_icon = false;
    let config = AndroidConfig::default();
    let mut keystore: Option<String> = None;
    let mut keystore_pass: Option<String> = None;
    let mut keystore_key_alias: Option<String> = None;
    let mut keystore_key_pass: Option<String> = None;
    let mut no_sign = false;
    let mut version_code: Option<crate::utils::VersionCodeStrategy> = None;
    let mut version_name: Option<String> = None;
    let mut min_sdk_version: Option<usize> = None;

    let urls = sdk::ANDROID_SDK_URLS_33;

    // pull out options
    for i in 0..args.len() {
        let v = &args[i];
        if let Some(opt) = v.strip_prefix("--host-os=") {
            host_os = HostOs::from_str(opt)?;
        } else if let Some(opt) = v.strip_prefix("--sdk-path=") {
            sdk_path = Some(opt.to_string());
        } else if let Some(opt) = v.strip_prefix("--package-name=") {
            package_name = Some(opt.to_string());
        } else if let Some(opt) = v.strip_prefix("--app-label=") {
            app_label = Some(opt.to_string());
        } else if let Some(opt) = v.strip_prefix("--abi=") {
            targets = AndroidTarget::from_str(opt)?;
        } else if let Some(d) = v.strip_prefix("--devices=") {
            devices = d.split(",").map(|v| v.to_string()).collect()
        } else if let Some(opt) = v.strip_prefix("--variant=") {
            variant = AndroidVariant::from_str(opt)?;
        } else if v.trim() == "--small-fonts" {
            eprintln!(
                "warning: --small-fonts is ignored; the application's makepad.font-assets.v1 manifest selects fonts"
            );
        } else if v.trim() == "--no-icon" {
            no_icon = true;
        } else if v.trim() == "--keep-sdk-sources" {
            keep_sdk_sources = true;
        } else if let Some(opt) = v.strip_prefix("--keystore=") {
            keystore = Some(opt.to_string());
        } else if let Some(opt) = v.strip_prefix("--keystore-pass=") {
            keystore_pass = Some(opt.to_string());
        } else if let Some(opt) = v.strip_prefix("--keystore-key-alias=") {
            keystore_key_alias = Some(opt.to_string());
        } else if let Some(opt) = v.strip_prefix("--keystore-key-pass=") {
            keystore_key_pass = Some(opt.to_string());
        } else if v.trim() == "--no-sign" {
            no_sign = true;
        } else if let Some(opt) = v.strip_prefix("--version-code=") {
            version_code = Some(crate::utils::parse_version_code_flag(opt)?);
        } else if let Some(opt) = v.strip_prefix("--version-name=") {
            version_name = Some(opt.to_string());
        } else if let Some(opt) = v.strip_prefix("--min-sdk-version=") {
            min_sdk_version = Some(opt.parse::<usize>().map_err(|_| {
                format!("--min-sdk-version must be a positive integer (API level), got {opt:?}")
            })?);
        } else {
            args = &args[i..];
            break;
        }
    }

    if args.is_empty() {
        return Err(format!(
            "missing android subcommand. use one of: install-toolchain, build, run, adb, adb-tcp\n\n{}",
            android_help()
        ));
    }

    if args[0] == "--help" || args[0] == "-h" || args[0] == "help" {
        println!("{}", android_help());
        return Ok(());
    }

    let cwd = std::env::current_dir().unwrap();
    let sdk_dir = if let Some(sdk_path) = sdk_path {
        cwd.join(sdk_path)
    } else {
        let dir_name = host_os.default_path();
        let legacy_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(dir_name);
        // Anchor the SDK outside the cargo-makepad source tree so every copy of the binary sees
        // one NDK path; a compiler path that moves makes cmake wipe its cache and lose settings.
        let stable_dir = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .filter(|home| !home.is_empty())
            .map(|home| std::path::PathBuf::from(home).join(".makepad").join(dir_name));
        match stable_dir {
            Some(stable_dir) if stable_dir.exists() || !legacy_dir.exists() => stable_dir,
            // A query reports the existing SDK in place. Only other commands migrate it.
            Some(_) if args[0] == "toolchain-path" => legacy_dir,
            Some(stable_dir) => {
                if let Some(parent) = stable_dir.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                match std::fs::rename(&legacy_dir, &stable_dir) {
                    Ok(()) => {
                        println!("Moved the android SDK to {}", stable_dir.display());
                        println!(
                            "Its toolchain path changed, so run `cargo clean` if a cmake-based dependency now fails to configure"
                        );
                        stable_dir
                    }
                    Err(e) => {
                        println!(
                            "Couldn't move the android SDK to {} ({e}), using {} in place",
                            stable_dir.display(),
                            legacy_dir.display()
                        );
                        legacy_dir
                    }
                }
            }
            None => legacy_dir,
        }
    };
    crate::utils::set_no_icon_requested(no_icon);

    match args[0].as_ref() {
        "toolchain-path" => {
            for line in sdk_part_lines(&sdk_dir, &urls, host_os) {
                println!("{line}");
            }
            println!("rust-std={}", presence(android_rust_std_present()));
            Ok(())
        }
        "adb" => compile::adb(&sdk_dir, host_os, &args[1..]),
        "adb-tcp" => {
            let devices = resolve_devices_arg(&sdk_dir, &devices)?;
            compile::adb_tcp(&sdk_dir, host_os, &devices, &args[1..])
        }
        "java" => compile::java(&sdk_dir, host_os, &args[1..]),
        "javac" => compile::javac(&sdk_dir, host_os, &args[1..]),
        "rustup-toolchain-install" | "rustup-install-toolchain" => {
            sdk::rustup_toolchain_install(&targets)
        }
        "download-sdk" => sdk::download_sdk(&sdk_dir, host_os, &args[1..], &urls),
        "expand-sdk" => sdk::expand_sdk(&sdk_dir, host_os, &args[1..], &targets, &urls),
        "remove-sdk-sources" => sdk::remove_sdk_sources(&sdk_dir, host_os, &args[1..]),
        "toolchain-install" | "install-toolchain" => {
            println!("Installing Android toolchain\n");
            sdk::rustup_toolchain_install(&targets)?;
            sdk::download_sdk(&sdk_dir, host_os, &args[1..], &urls)?;
            sdk::expand_sdk(&sdk_dir, host_os, &args[1..], &targets, &urls)?;
            if !keep_sdk_sources {
                sdk::remove_sdk_sources(&sdk_dir, host_os, &args[1..])?;
            }
            println!("\nAndroid toolchain has been installed\n");
            Ok(())
        }
        /*"base-apk"=>{
            compile::base_apk(&sdk_dir, host_os, &args[1..])
        }*/
        "build" => {
            compile::build(
                &sdk_dir,
                host_os,
                package_name,
                app_label,
                version_code,
                version_name,
                min_sdk_version,
                &args[1..],
                &targets,
                &variant,
                &config,
                &urls,
            )?;
            Ok(())
        }
        "keystore-create" => {
            let sub = &args[1..];
            if sub
                .iter()
                .any(|a| a == "--help" || a == "-h" || a == "help")
            {
                println!("{}", keystore_create_help());
                return Ok(());
            }
            let opts = parse_keystore_create_args(sub)?;
            compile::keystore_create(&sdk_dir, &opts)?;
            Ok(())
        }
        "build-aab" => {
            let signing = if no_sign {
                None
            } else {
                Some(resolve_aab_signing_opts(
                    keystore,
                    keystore_pass,
                    keystore_key_alias,
                    keystore_key_pass,
                )?)
            };
            compile::build_aab(
                &sdk_dir,
                host_os,
                package_name,
                app_label,
                version_code,
                version_name,
                min_sdk_version,
                &args[1..],
                &targets,
                &variant,
                &config,
                &urls,
                signing,
            )?;
            Ok(())
        }
        "run" => {
            let devices = resolve_devices_arg(&sdk_dir, &devices)?;
            compile::run(
                &sdk_dir,
                host_os,
                package_name,
                app_label,
                version_code,
                version_name,
                min_sdk_version,
                &args[1..],
                &targets,
                &variant,
                &config,
                &urls,
                devices,
            )
        }
        "build-host" | "run-host" => {
            let variant = if args[1..].iter().any(|a| a == "--quest") { AndroidVariant::Quest } else { variant };
            let host_args: Vec<String> = args[1..].iter().filter(|a| *a != "--quest").cloned().collect();
            let host = parse_host_args(&host_args)?;
            if args[0] == "build-host" {
                compile::build_host(
                    &sdk_dir,
                    host_os,
                    package_name,
                    app_label,
                    version_code,
                    version_name,
                    min_sdk_version,
                    &host,
                    &targets,
                    &variant,
                    &urls,
                )
                .map(|built| println!("{}", built.apk().display()))
            } else {
                let devices = resolve_devices_arg(&sdk_dir, &devices)?;
                compile::run_host(
                    &sdk_dir,
                    host_os,
                    package_name,
                    app_label,
                    version_code,
                    version_name,
                    min_sdk_version,
                    &host,
                    &targets,
                    &variant,
                    &urls,
                    devices,
                )
            }
        }
        _ => Err(format!(
            "{} is not a valid android subcommand\n\n{}",
            args[0],
            android_help()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{AndroidTarget, AndroidVariant, ManifestArgs};

    fn test_args<'a>(label: &'a str, url: &'a str) -> ManifestArgs<'a> {
        ManifestArgs {
            label,
            class_name: "MakepadApp",
            url,
            sdk_version: 33,
            target_sdk_version: 35,
            has_icon: true,
            version_code: 1,
            version_name: "1.0",
            debuggable: true,
            extra_activities: "",
        }
    }

    #[test]
    fn toolchain_path_reports_installed_versions_and_host_executables() {
        use super::{sdk::ANDROID_SDK_URLS_33, sdk_part_lines, HostOs};
        use std::fs;

        let sdk = std::env::temp_dir().join(format!("cargo-makepad-toolchain-path-{}", std::process::id()));
        fs::create_dir(&sdk).unwrap();
        let urls = ANDROID_SDK_URLS_33;
        fs::create_dir_all(sdk.join("ndk").join(urls.ndk_version_full)).unwrap();
        fs::create_dir_all(sdk.join("build-tools/other-version")).unwrap();
        fs::create_dir_all(sdk.join("platforms").join(urls.platform)).unwrap();
        fs::create_dir(sdk.join("platform-tools")).unwrap();
        fs::write(sdk.join("platform-tools/adb"), b"").unwrap();
        fs::create_dir_all(sdk.join("openjdk/bin")).unwrap();
        fs::write(sdk.join("openjdk/bin/java.exe"), b"").unwrap();

        let unix = sdk_part_lines(&sdk, &urls, HostOs::LinuxX64);
        let windows = sdk_part_lines(&sdk, &urls, HostOs::WindowsX64);
        fs::remove_dir_all(&sdk).unwrap();

        let path = format!("path={}", sdk.display());
        assert_eq!(unix, [
            path.as_str(), "ndk=present", "build-tools=missing", "platform=present",
            "platform-tools=present", "openjdk=missing",
        ]);
        assert_eq!(windows, [
            path.as_str(), "ndk=present", "build-tools=missing", "platform=present",
            "platform-tools=missing", "openjdk=present",
        ]);
    }

    #[test]
    fn default_manifest_uses_splash_and_app_themes() {
        let xml = AndroidVariant::Default.manifest_xml(&test_args("App", "dev.makepad.app"));
        assert!(xml.contains("android:theme=\"@style/MakepadAppTheme\""));
        assert!(xml.contains("android:theme=\"@style/MakepadLaunchTheme\""));
        assert!(xml.contains("android:launchMode=\"singleTask\""));
    }

    #[test]
    fn activities_take_fold_and_split_screen_changes_in_place() {
        for variant in [AndroidVariant::Default, AndroidVariant::Quest] {
            let xml = variant.manifest_xml(&test_args("App", "dev.makepad.app"));
            let declarations: Vec<&str> = xml
                .split("android:configChanges=\"")
                .skip(1)
                .map(|rest| rest.split('"').next().unwrap())
                .collect();
            assert!(!declarations.is_empty(), "no configChanges in: {xml}");
            for declared in declarations {
                let declared: Vec<&str> = declared.split('|').collect();
                for change in ["orientation", "screenSize", "smallestScreenSize", "screenLayout", "density"] {
                    assert!(declared.contains(&change), "{change} missing from {declared:?}");
                }
            }
        }
    }

    #[test]
    fn default_manifest_lifts_the_default_aspect_cap() {
        // The system's default 1.86 cap letterboxes taller phones: a black
        // band under the app where the gesture bar is.
        let xml = AndroidVariant::Default.manifest_xml(&test_args("App", "dev.makepad.app"));
        assert!(xml.contains("android:name=\"android.max_aspect\" android:value=\"3.0\""));
    }

    #[test]
    fn quest_manifest_launches_immersive() {
        let xml = AndroidVariant::Quest.manifest_xml(&test_args("App", "dev.makepad.app"));
        assert!(xml.contains("com.oculus.intent.category.VR"));
        assert!(xml.contains("android.hardware.vr.headtracking"));
        assert!(xml.contains("org.khronos.openxr.runtime_broker"));
        assert!(!AndroidVariant::Default.manifest_xml(&test_args("App", "dev.makepad.app")).contains("com.oculus"));
    }

    #[test]
    fn manifest_propagates_version_and_debuggable() {
        let mut args = test_args("App", "dev.makepad.app");
        args.version_code = 42;
        args.version_name = "2.7.3";
        args.debuggable = false;
        let xml = AndroidVariant::Default.manifest_xml(&args);
        assert!(xml.contains("android:versionCode=\"42\""));
        assert!(xml.contains("android:versionName=\"2.7.3\""));
        assert!(xml.contains("android:debuggable=\"false\""));
    }

    #[test]
    fn manifest_declares_min_and_target_sdk_separately() {
        let mut args = test_args("App", "dev.makepad.app");
        args.sdk_version = 33;
        args.target_sdk_version = 35;
        let xml = AndroidVariant::Default.manifest_xml(&args);
        assert!(
            xml.contains("android:minSdkVersion=\"33\""),
            "missing minSdkVersion=33: {xml}"
        );
        assert!(
            xml.contains("android:targetSdkVersion=\"35\""),
            "missing targetSdkVersion=35: {xml}"
        );
        // tools:targetApi should follow target, not min.
        assert!(
            xml.contains("tools:targetApi=\"35\""),
            "tools:targetApi should match targetSdkVersion: {xml}"
        );
    }

    #[test]
    fn armv7_ndk_sysroot_dir_is_not_the_clang_prefix() {
        assert_eq!(AndroidTarget::armv7.clang(), "armv7a-linux-androideabi");
        assert_eq!(AndroidTarget::armv7.sys_dir(), "arm-linux-androideabi");
        for target in [AndroidTarget::aarch64, AndroidTarget::x86_64, AndroidTarget::i686] {
            assert_eq!(target.sys_dir(), target.clang());
        }
    }

    #[test]
    fn manifests_opt_into_predictive_back() {
        for variant in [AndroidVariant::Default, AndroidVariant::Quest] {
            let xml = variant.manifest_xml(&test_args("App", "dev.makepad.app"));
            assert!(xml.contains("android:enableOnBackInvokedCallback=\"true\""));
        }
    }
}
