#![allow(non_snake_case)]

use makepad_zip_file::*;
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, Write},
    path::Path,
};

use crate::{android::*, makepad_shell::*};

#[derive(Clone, Copy)]
pub struct AndroidSDKUrls {
    /// API level the NDK clang toolchain targets (`<arch>-linux-android<N>-clang`)
    /// and the value emitted as `android:minSdkVersion`. This is the floor for
    /// device compatibility — the lowest API level the resulting native binary
    /// will load on.
    ///
    /// Note: this is *not* the compile SDK. The Java side is compiled against
    /// `android.jar` from `platform` / `build_tools_version` (typically a higher
    /// API), which lets Java call API > sdk_version classes guarded by runtime
    /// `Build.VERSION.SDK_INT` checks.
    pub sdk_version: usize,
    /// API level declared as `android:targetSdkVersion` in the manifest. Independent
    /// from `sdk_version`: it sets runtime behavior compatibility, not what the binary
    /// links against. The Play Store raises the level it requires every year,
    /// while `sdk_version` can stay lower for broader device coverage.
    pub target_sdk_version: usize,
    pub sdk_extension: &'static str,
    pub platform: &'static str,
    pub build_tools_version: &'static str,

    pub platform_dl: &'static str,
    pub build_tools_macos: &'static str,
    pub build_tools_linux: &'static str,
    pub build_tools_windows: &'static str,
    pub platform_tools_macos: &'static str,
    pub platform_tools_linux: &'static str,
    pub platform_tools_windows: &'static str,
    pub ndk_macos: &'static str,
    pub ndk_linux: &'static str,
    pub ndk_windows: &'static str,
    pub ndk_version_full: &'static str,
}

pub const BUILD_TOOLS_DIR: &str = "build-tools";
pub const PLATFORMS_DIR: &str = "platforms";

pub const ANDROID_SDK_URLS_33: AndroidSDKUrls = AndroidSDKUrls {
    // NDK clang triple targets API 26 (Android 8.0 Oreo). The compiled .so will
    // load on API 26+ devices, ~96-97% of the active Android population. The
    // NDK r28 toolchain still supports compiling for API 21+ on arm64; we pick
    // 26 because that's the lowest API where every NDK Camera2/AAudio/etc.
    // entry point Makepad uses is stably available without weak-linkage hacks.
    //
    // Java code is gated with `if (Build.VERSION.SDK_INT >= N)` everywhere it
    // calls API > 26 methods. Native code that touches API 29+ entry points
    // (Choreographer postFrameCallback64 / postVsyncCallback) is dispatched via
    // dlsym + version-checked function pointers in `android_jni.rs`.
    sdk_version: 26,
    // Manifest declares `targetSdkVersion=36` (Android 16). Independent of
    // `sdk_version`: target controls runtime-behavior compat, not what the
    // binary links against. From 36 on, Android 16 ignores an app's
    // orientation, aspect ratio and resizability limits on large screens.
    target_sdk_version: 36,
    // Build-tools and platform stay at API 33 — that's our *compile* SDK, used
    // for `android.jar` (Java compile classpath) and aapt2. Java code can call
    // API 33 classes at compile time; runtime version checks keep older devices
    // from actually executing those paths.
    build_tools_version: "33.0.1",
    sdk_extension: "ext4",
    platform: "android-33-ext4",
    ndk_version_full: "28.2.13676358",

    platform_dl: "https://dl.google.com/android/repository/platform-33-ext4_r01.zip",
    build_tools_macos: "https://dl.google.com/android/repository/build-tools_r33.0.1-macosx.zip",
    build_tools_linux: "https://dl.google.com/android/repository/build-tools_r33.0.1-linux.zip",
    build_tools_windows: "https://dl.google.com/android/repository/build-tools_r33.0.1-windows.zip",
    platform_tools_macos:
        "https://dl.google.com/android/repository/platform-tools_r33.0.3-darwin.zip",
    platform_tools_linux:
        "https://dl.google.com/android/repository/platform-tools_r33.0.3-linux.zip",
    platform_tools_windows:
        "https://dl.google.com/android/repository/platform-tools_r33.0.3-windows.zip",
    ndk_macos: "https://dl.google.com/android/repository/android-ndk-r28b-darwin.dmg",
    ndk_linux: "https://dl.google.com/android/repository/android-ndk-r28b-linux.zip",
    ndk_windows: "https://dl.google.com/android/repository/android-ndk-r28b-windows.zip",
};

const URL_OPENJDK_17_0_2_WINDOWS_X64: &str = "https://download.java.net/java/GA/jdk17.0.2/dfd4a8d0985749f896bed50d7138ee7f/8/GPL/openjdk-17.0.2_windows-x64_bin.zip";
const URL_OPENJDK_17_0_2_MACOS_AARCH64: &str = "https://download.java.net/java/GA/jdk17.0.2/dfd4a8d0985749f896bed50d7138ee7f/8/GPL/openjdk-17.0.2_macos-aarch64_bin.tar.gz";
const URL_OPENJDK_17_0_2_MACOS_X64: &str = "https://download.java.net/java/GA/jdk17.0.2/dfd4a8d0985749f896bed50d7138ee7f/8/GPL/openjdk-17.0.2_macos-x64_bin.tar.gz";
const URL_OPENJDK_17_0_2_LINUX_X64: &str = "https://download.java.net/java/GA/jdk17.0.2/dfd4a8d0985749f896bed50d7138ee7f/8/GPL/openjdk-17.0.2_linux-x64_bin.tar.gz";

/// Bundletool is needed to package a base module zip into an AAB. Single jar.
pub const URL_BUNDLETOOL: &str =
    "https://github.com/google/bundletool/releases/download/1.18.1/bundletool-all-1.18.1.jar";
/// Local relative path under the SDK root where bundletool.jar is installed.
pub const BUNDLETOOL_JAR_REL: &str = "bundletool/bundletool.jar";

fn url_file_name(url: &str) -> &str {
    url.rsplit_once('/').unwrap().1
}

pub fn rustup_toolchain_install(targets: &[AndroidTarget]) -> Result<(), String> {
    println!("Installing Rust toolchains for android");
    // Android targets are all tier-2 (prebuilt std, no `-Z build-std`), so they
    // build on stable. Only install stable if it's missing — don't force-update.
    crate::utils::ensure_rust_toolchain_installed("stable")?;
    for target in targets {
        let toolchain = target.toolchain();
        println!("Adding rust stable target {}", toolchain);
        // `rustup target add` is idempotent and only fetches the target's std
        // component; it does not update the compiler, so it's safe to run every
        // time without the missing-only check.
        shell_env(
            &[],
            &std::env::current_dir().unwrap(),
            "rustup",
            &["target", "add", toolchain, "--toolchain", "stable"],
        )?;
    }
    Ok(())
}

pub fn download_sdk(
    sdk_dir: &Path,
    host_os: HostOs,
    _args: &[String],
    urls: &AndroidSDKUrls,
) -> Result<(), String> {
    // get current working directory
    let src_dir = &sdk_dir.join("sources");
    mkdir(src_dir)?;

    fn curl(step: usize, total: usize, src_dir: &Path, url: &str) -> Result<(), String> {
        //let https = HttpsConnection::connect("https://makepad.dev","https");
        println!("{step}/{total}: Downloading: {}", url);
        // -L follows redirects (bundletool's GitHub release URL 302s to a CDN).
        shell(
            src_dir,
            "curl",
            &[
                url,
                "-#",
                "-L",
                "--output",
                src_dir.join(url_file_name(url)).to_str().unwrap(),
            ],
        )?;
        Ok(())
    }
    let total = 6;
    curl(1, total, src_dir, urls.platform_dl)?;
    match host_os {
        HostOs::WindowsX64 => {
            curl(2, total, src_dir, urls.build_tools_windows)?;
            curl(3, total, src_dir, urls.platform_tools_windows)?;
            curl(4, total, src_dir, urls.ndk_windows)?;
            curl(5, total, src_dir, URL_OPENJDK_17_0_2_WINDOWS_X64)?;
        }
        HostOs::MacosX64 | HostOs::MacosAarch64 => {
            curl(2, total, src_dir, urls.build_tools_macos)?;
            curl(3, total, src_dir, urls.platform_tools_macos)?;
            curl(4, total, src_dir, urls.ndk_macos)?;
            if host_os == HostOs::MacosX64 {
                curl(5, total, src_dir, URL_OPENJDK_17_0_2_MACOS_X64)?;
            } else {
                curl(5, total, src_dir, URL_OPENJDK_17_0_2_MACOS_AARCH64)?;
            }
        }
        HostOs::LinuxX64 => {
            curl(2, total, src_dir, urls.build_tools_linux)?;
            curl(3, total, src_dir, urls.platform_tools_linux)?;
            curl(4, total, src_dir, urls.ndk_linux)?;
            curl(5, total, src_dir, URL_OPENJDK_17_0_2_LINUX_X64)?;
        }
        HostOs::Unsupported => panic!(),
    }
    curl(6, total, src_dir, URL_BUNDLETOOL)?;
    Ok(())
}

/// Copy the downloaded bundletool jar into the SDK directory at a stable path.
fn install_bundletool(sdk_dir: &Path) -> Result<(), String> {
    let src = sdk_dir.join("sources").join(url_file_name(URL_BUNDLETOOL));
    let dst = sdk_dir.join(BUNDLETOOL_JAR_REL);
    cp(&src, &dst, false)
}

pub fn remove_sdk_sources(
    sdk_dir: &Path,
    _host_os: HostOs,
    _args: &[String],
) -> Result<(), String> {
    let src_dir = &sdk_dir.join("sources");
    rmdir(src_dir)
}

pub fn expand_sdk(
    sdk_dir: &Path,
    host_os: HostOs,
    args: &[String],
    _targets: &[AndroidTarget],
    urls: &AndroidSDKUrls,
) -> Result<(), String> {
    let full_ndk = args.contains(&String::from("--full-ndk"));
    let src_dir = &sdk_dir.join("sources");

    fn unzip(
        step: usize,
        src_dir: &Path,
        sdk_dir: &Path,
        url: &str,
        files: &[(&str, bool)],
    ) -> Result<(), String> {
        let url_file_name = url_file_name(url);
        println!("{step}/5: Unzipping: {}", url_file_name);
        let mut zip_file = File::open(src_dir.join(url_file_name))
            .map_err(|_| format!("Cant open file {url_file_name}"))?;

        // Hahahah i parsed my own zipfile. That was easier than using someones bad abstraction.
        let directory = zip_read_central_directory(&mut zip_file)
            .map_err(|e| format!("Can't read zipfile {url_file_name} {:?}", e))?;
        //for file in &directory.file_headers{
        //    println!("{}", file.file_name);
        //}
        #[allow(unused)]
        fn extract_file(
            directory: &ZipCentralDirectory,
            zip_file: &mut File,
            file_name: &str,
            output_file: &Path,
            exec: bool,
        ) -> Result<(), String> {
            if let Some(file_header) = directory
                .file_headers
                .iter()
                .find(|v| v.file_name == file_name)
            {
                let is_symlink =
                    (file_header.external_file_attributes >> 16) & 0o120000 == 0o120000;

                let data = file_header
                    .extract(zip_file)
                    .map_err(|e| format!("Can't extract file from {file_name} {:?}", e))?;

                mkdir(output_file.parent().unwrap())?;

                if is_symlink {
                    let link_to = std::str::from_utf8(&data).unwrap().to_string();
                    #[cfg(any(target_os = "macos", target_os = "linux"))]
                    use std::os::unix::fs::symlink;
                    #[cfg(any(target_os = "macos", target_os = "linux"))]
                    symlink(link_to, output_file);
                } else {
                    let mut output = File::create(output_file)
                        .map_err(|_| format!("Cant open output file {:?}", output_file))?;

                    output
                        .write(&data)
                        .map_err(|_| format!("Cant write output file {:?}", output_file))?;

                    #[cfg(any(target_os = "macos", target_os = "linux"))]
                    if exec {
                        use std::os::unix::fs::PermissionsExt;
                        std::fs::set_permissions(output_file, PermissionsExt::from_mode(0o744))
                            .map_err(|_| format!("Cant set exec permissions {:?}", output_file))?;
                    }
                }

                Ok(())
            } else {
                Err(format!("File not found in zip {}", file_name))
            }
        }
        // ok so
        for (file_path, exec) in files {
            let (source_path, dest_path) = if let Some((a, b)) = file_path.split_once('|') {
                (a, b)
            } else {
                (*file_path, *file_path)
            };
            extract_file(
                &directory,
                &mut zip_file,
                source_path,
                &sdk_dir.join(dest_path),
                *exec,
            )?;
        }
        Ok(())
    }

    fn untar(
        step: usize,
        src_dir: &Path,
        sdk_dir: &Path,
        url: &str,
        files: &[(&str, bool)],
    ) -> Result<(), String> {
        let url_file_name = url_file_name(url);
        println!("{step}/5: Untarring: {}", url_file_name);
        shell(
            src_dir,
            "tar",
            &["-xf", src_dir.join(url_file_name).to_str().unwrap()],
        )?;

        for (file_path, exec) in files {
            let (source_path, dest_path) = if let Some((a, b)) = file_path.split_once('|') {
                (a, b)
            } else {
                (*file_path, *file_path)
            };
            cp(&src_dir.join(source_path), &sdk_dir.join(dest_path), *exec)?;
        }
        Ok(())
    }

    fn dmg_extract(
        step: usize,
        src_dir: &Path,
        sdk_dir: &Path,
        url: &str,
        files: &[(&str, bool)],
        full_ndk: bool,
    ) -> Result<(), String> {
        let url_file_name = url_file_name(url);
        println!(
            "{step}/5: Mounting and extracting {} dmg: {}",
            if full_ndk { "full" } else { "partial" },
            url_file_name
        );

        let mount_point = &src_dir.join(&format!("mount_{url_file_name}"));
        mkdir(mount_point)?;
        // Recover from interrupted previous runs that left the DMG mounted.
        let _ = shell(sdk_dir, "umount", &[mount_point.to_str().unwrap()]);

        shell(
            src_dir,
            "hdiutil",
            &[
                "attach",
                "-quiet",
                "-mountpoint",
                mount_point.to_str().unwrap(),
                src_dir.join(url_file_name).to_str().unwrap(),
            ],
        )?;

        fn find_ndk_bundle_path(mount_point: &Path) -> Result<Option<std::path::PathBuf>, String> {
            fn is_ndk_app(path: &Path) -> bool {
                path.is_dir()
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| {
                            name.starts_with("AndroidNDK") && name.ends_with(".app")
                        })
            }

            let mut found = Vec::new();
            for entry in std::fs::read_dir(mount_point)
                .map_err(|e| format!("failed to scan DMG mount {mount_point:?}: {e}"))?
            {
                let entry = entry.map_err(|e| {
                    format!("failed to read DMG mount entry in {mount_point:?}: {e}")
                })?;
                let path = entry.path();
                if is_ndk_app(&path) {
                    found.push(path);
                    continue;
                }
                if path.is_dir() {
                    for nested in std::fs::read_dir(&path)
                        .map_err(|e| format!("failed to scan nested DMG dir {path:?}: {e}"))?
                    {
                        let nested = nested.map_err(|e| {
                            format!("failed to read nested DMG entry in {path:?}: {e}")
                        })?;
                        let nested_path = nested.path();
                        if is_ndk_app(&nested_path) {
                            found.push(nested_path);
                        }
                    }
                }
            }

            if found.len() > 1 {
                return Err(format!(
                    "multiple AndroidNDK*.app bundles found in {mount_point:?}: {found:?}"
                ));
            }
            Ok(found.pop())
        }

        let ndk_bundle = find_ndk_bundle_path(mount_point)?;

        for (file_path, exec) in files {
            let (source_path, dest_path) = if let Some((a, b)) = file_path.split_once('|') {
                (a, b)
            } else {
                (*file_path, *file_path)
            };
            let mut source = mount_point.join(source_path);
            if !source.exists() {
                // NDK DMG bundle names vary across releases; rewrite the
                // hardcoded `AndroidNDK*.app/...` prefix to the mounted bundle.
                if let Some((first, rest)) = source_path.split_once('/') {
                    if first.starts_with("AndroidNDK") && first.ends_with(".app") {
                        if let Some(bundle) = &ndk_bundle {
                            source = bundle.join(rest);
                        }
                    }
                }
            }
            if !source.exists() && source_path.contains("/toolchains/llvm/prebuilt/darwin-aarch64/")
            {
                // Some NDK DMGs only ship `darwin-x86_64` prebuilts.
                let fallback_source_path = source_path.replace(
                    "/toolchains/llvm/prebuilt/darwin-aarch64/",
                    "/toolchains/llvm/prebuilt/darwin-x86_64/",
                );
                let mut fallback = mount_point.join(&fallback_source_path);
                if let Some((first, rest)) = fallback_source_path.split_once('/') {
                    if first.starts_with("AndroidNDK") && first.ends_with(".app") {
                        if let Some(bundle) = &ndk_bundle {
                            fallback = bundle.join(rest);
                        }
                    }
                }
                if fallback.exists() {
                    source = fallback;
                }
            }
            if source.is_dir() {
                shell::cp_all(&source, &sdk_dir.join(dest_path), *exec)?;
            } else if full_ndk {
                shell::cp_all(&source, &sdk_dir.join(dest_path), *exec)?;
            } else {
                shell::cp(&source, &sdk_dir.join(dest_path), *exec)?;
            }
        }
        shell(sdk_dir, "umount", &[mount_point.to_str().unwrap()])?;
        Ok(())
    }

    fn copy_map(base_in: &str, base_out: &str, file: &str) -> String {
        // allow an empty path to be properly passed in for either base.
        fn separator(base: &str) -> &str {
            if base.is_empty() {
                ""
            } else {
                "/"
            }
        }

        let sep_in = separator(base_in);
        let sep_out = separator(base_out);
        format!("{base_in}{sep_in}{file}|{base_out}{sep_out}{file}")
    }

    let ANDROID_PLATFORM = urls.platform;
    let ANDROID_BUILD_TOOLS_VERSION = urls.build_tools_version;
    let NDK_VERSION_FULL = urls.ndk_version_full;

    match host_os {
        HostOs::WindowsX64 => {
            unzip(
                1,
                src_dir,
                sdk_dir,
                urls.platform_dl,
                &[(
                    &copy_map(
                        "",
                        PLATFORMS_DIR,
                        &format!("{ANDROID_PLATFORM}/android.jar"),
                    ),
                    false,
                )],
            )?;
            unzip(
                2,
                src_dir,
                sdk_dir,
                urls.build_tools_windows,
                &[
                    (
                        &copy_map(
                            "android-13",
                            &format!("{BUILD_TOOLS_DIR}/{ANDROID_BUILD_TOOLS_VERSION}"),
                            "aapt.exe",
                        ),
                        false,
                    ),
                    (
                        &copy_map(
                            "android-13",
                            &format!("{BUILD_TOOLS_DIR}/{ANDROID_BUILD_TOOLS_VERSION}"),
                            "aapt2.exe",
                        ),
                        false,
                    ),
                    (
                        &copy_map(
                            "android-13",
                            &format!("{BUILD_TOOLS_DIR}/{ANDROID_BUILD_TOOLS_VERSION}"),
                            "zipalign.exe",
                        ),
                        false,
                    ),
                    (
                        &copy_map(
                            "android-13",
                            &format!("{BUILD_TOOLS_DIR}/{ANDROID_BUILD_TOOLS_VERSION}"),
                            "lib/apksigner.jar",
                        ),
                        false,
                    ),
                    (
                        &copy_map(
                            "android-13",
                            &format!("{BUILD_TOOLS_DIR}/{ANDROID_BUILD_TOOLS_VERSION}"),
                            "lib/d8.jar",
                        ),
                        false,
                    ),
                ],
            )?;
            unzip(
                3,
                src_dir,
                sdk_dir,
                urls.platform_tools_windows,
                &[
                    ("platform-tools/adb.exe", false),
                    ("platform-tools/AdbWinApi.dll", false),
                    ("platform-tools/AdbWinUsbApi.dll", false),
                ],
            )?;
            const NDK_ZIP_ROOT: &str = "android-ndk-r28b";
            let NDK_OUT_BASE = format!("ndk/{NDK_VERSION_FULL}");

            let cwd = std::env::current_dir().unwrap();
            let url_file_name = url_file_name(urls.ndk_windows);
            println!(
                "4/5: Unzipping: {} ({})",
                url_file_name,
                if full_ndk { "full NDK" } else { "stripped NDK" }
            );

            if full_ndk {
                // Extract the entire NDK zip into src_dir, then move it.
                let ndk_out = sdk_dir.join(&NDK_OUT_BASE);
                mkdir(&ndk_out)?;

                let unzip_result = shell(
                    &cwd,
                    "unzip",
                    &[
                        "-q",
                        "-o",
                        src_dir.join(url_file_name).to_str().unwrap(),
                        "-d",
                        src_dir.to_str().unwrap(),
                    ],
                );
                if unzip_result.is_ok() {
                    shell(
                        &cwd,
                        "cp",
                        &[
                            "--force",
                            "--recursive",
                            "--preserve",
                            src_dir.join(NDK_ZIP_ROOT).to_str().unwrap(),
                            ndk_out.parent().unwrap().to_str().unwrap(),
                        ],
                    )
                    .unwrap();
                    // Rename extracted dir to versioned name.
                    let extracted = sdk_dir.join("ndk").join(NDK_ZIP_ROOT);
                    if extracted.exists() && extracted != ndk_out {
                        // Remove the destination first (it may exist from a
                        // previous install or from mkdir above).
                        if ndk_out.exists() {
                            std::fs::remove_dir_all(&ndk_out)
                                .map_err(|e| format!("Failed to remove {ndk_out:?}: {e}"))?;
                        }
                        std::fs::rename(&extracted, &ndk_out).map_err(|e| {
                            format!("Failed to rename {extracted:?} to {ndk_out:?}: {e}")
                        })?;
                    }
                } else {
                    // Windows native shell: use tar.
                    let num_path_components = Path::new(NDK_ZIP_ROOT).iter().count();
                    shell(
                        &cwd,
                        "tar",
                        &[
                            "-x",
                            "-z",
                            "-f",
                            src_dir.join(url_file_name).to_str().unwrap(),
                            "--strip-components",
                            &num_path_components.to_string(),
                            "-C",
                            ndk_out.to_str().unwrap(),
                            NDK_ZIP_ROOT,
                        ],
                    )
                    .unwrap();
                }
            } else {
                // Stripped: only extract toolchains/llvm/prebuilt/<host>.
                let NDK_IN = format!("{NDK_ZIP_ROOT}/toolchains/llvm/prebuilt/windows-x86_64");
                let NDK_OUT = format!("{NDK_OUT_BASE}/toolchains/llvm/prebuilt/windows-x86_64");
                let ndk_out_path = sdk_dir.join(&NDK_OUT);
                mkdir(&ndk_out_path)?;

                let unzip_result = shell(
                    &cwd,
                    "unzip",
                    &[
                        "-q",
                        "-o",
                        src_dir.join(url_file_name).to_str().unwrap(),
                        &format!("{NDK_IN}/**/*"),
                        "-d",
                        src_dir.to_str().unwrap(),
                    ],
                );
                if unzip_result.is_ok() {
                    shell(
                        &cwd,
                        "cp",
                        &[
                            "--force",
                            "--recursive",
                            "--preserve",
                            src_dir.join(&NDK_IN).to_str().unwrap(),
                            ndk_out_path.parent().unwrap().to_str().unwrap(),
                        ],
                    )
                    .unwrap();
                } else {
                    let num_path_components = Path::new(&NDK_IN).iter().count();
                    shell(
                        &cwd,
                        "tar",
                        &[
                            "-x",
                            "-z",
                            "-f",
                            src_dir.join(url_file_name).to_str().unwrap(),
                            "--strip-components",
                            &num_path_components.to_string(),
                            "-C",
                            ndk_out_path.to_str().unwrap(),
                            &NDK_IN,
                        ],
                    )
                    .unwrap();
                }
            }
            /*
            else {
                let mut ndk_extract = Vec::new();
                for target in targets{
                    let sys_dir = target.sys_dir();
                    let clang = target.clang();
                    let unwind_dir = target.unwind_dir();
                    let SYS_IN = &format!("android-ndk-r25c/toolchains/llvm/prebuilt/windows-x86_64/sysroot/usr/lib/{sys_dir}/33");
                    let SYS_OUT = &format!("ndk/{NDK_VERSION_FULL}/toolchains/llvm/prebuilt/windows-x86_64/sysroot/usr/lib/{sys_dir}/33");
                    let UNWIND_IN = &format!("android-ndk-r25c/toolchains/llvm/prebuilt/windows-x86_64/lib64/clang/14.0.7/lib/linux/{unwind_dir}");

                    ndk_extract.extend_from_slice(&[
                        (copy_map(NDK_IN, NDK_OUT, &format!("bin/{clang}33-clang")), false),
                        (copy_map(NDK_IN, NDK_OUT, &format!("bin/{clang}33-clang.cmd")), false),
                        (copy_map(NDK_IN, NDK_OUT, "bin/libwinpthread-1.dll"), false),
                        (copy_map(NDK_IN, NDK_OUT, "bin/libxml2.dll"), false),
                        (copy_map(NDK_IN, NDK_OUT, "bin/clang.exe"), false),
                        (copy_map(NDK_IN, NDK_OUT, "bin/ld.exe"), false),
                        (copy_map(SYS_IN, SYS_OUT, "crtbegin_so.o"), false),
                        (copy_map(SYS_IN, SYS_OUT, "crtend_so.o"), false),
                        (copy_map(SYS_IN, SYS_OUT, "libc.so"), false),
                        (copy_map(SYS_IN, SYS_OUT, "libGLESv2.so"), false),
                        (copy_map(SYS_IN, SYS_OUT, "libm.so"), false),
                        (copy_map(SYS_IN, SYS_OUT, "liblog.so"), false),
                        (copy_map(SYS_IN, SYS_OUT, "libEGL.so"), false),
                        (copy_map(SYS_IN, SYS_OUT, "libdl.so"), false),
                        (copy_map(SYS_IN, SYS_OUT, "libaaudio.so"), false),
                        (copy_map(SYS_IN, SYS_OUT, "libandroid.so"), false),
                        (copy_map(SYS_IN, SYS_OUT, "libamidi.so"), false),
                        (copy_map(SYS_IN, SYS_OUT, "libcamera2ndk.so"), false),
                        (copy_map(SYS_IN, SYS_OUT, "libnativewindow.so"), false),
                        (copy_map(SYS_IN, SYS_OUT, "libmediandk.so"), false),
                        (format!("{SYS_IN}/libc.so|{SYS_OUT}/libgcc.so"), false),
                        (format!("{UNWIND_IN}/libunwind.a|{SYS_OUT}/libunwind.a"), false),
                    ]);
                }
                let ndk_extract: Vec<(&str,bool)> = ndk_extract.iter().map(|s| (s.0.as_str(),s.1)).collect();
                unzip(4, src_dir, sdk_dir, URL_NDK_33_WINDOWS, &ndk_extract) ?;
            }*/

            // patch the .cmd file to stop complaining
            {
                let cmd_file_path = sdk_dir.join(format!("ndk/{NDK_VERSION_FULL}/toolchains/llvm/prebuilt/windows-x86_64/bin/aarch64-linux-android33-clang.cmd"));

                // Open the file for reading
                let mut ndk_cmd = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&cmd_file_path)
                    .map_err(|_| format!("Can't open file {:?}", cmd_file_path))?;

                // Read the file into a String
                let mut ndk_cmd_data = String::new();
                ndk_cmd
                    .read_to_string(&mut ndk_cmd_data)
                    .map_err(|_| format!("Can't read file {:?}", cmd_file_path))?;

                // Replace occurrences of `"%1"` with `%1`
                let ndk_cmd_data_modified = ndk_cmd_data.replace("\"%1\"", "%1");

                // Write the modified String back to the file
                ndk_cmd.set_len(0).map_err(|_| "failed to truncate")?; // Truncate the file
                ndk_cmd
                    .seek(std::io::SeekFrom::Start(0))
                    .map_err(|_| "failed to seek")?; // Reset the cursor position
                ndk_cmd
                    .write_all(ndk_cmd_data_modified.as_bytes())
                    .map_err(|_| format!("Can't write to file {:?}", cmd_file_path))?;
            }

            const JDK_IN: &str = "jdk-17.0.2";
            const JDK_OUT: &str = "openjdk";
            unzip(
                5,
                src_dir,
                sdk_dir,
                URL_OPENJDK_17_0_2_WINDOWS_X64,
                &[
                    (&copy_map(JDK_IN, JDK_OUT, "bin/java.exe"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "bin/jar.exe"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "bin/javac.exe"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "bin/jarsigner.exe"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "bin/keytool.exe"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/jvm.cfg"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "bin/jli.dll"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "bin/java.dll"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "bin/jimage.dll"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "bin/zip.dll"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "bin/net.dll"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "bin/nio.dll"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "bin/verify.dll"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "bin/server/jvm.dll"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/modules"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/tzmappings"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/tzdb.dat"), false),
                    (
                        &copy_map(JDK_IN, JDK_OUT, "conf/security/java.policy"),
                        false,
                    ),
                    (
                        &copy_map(JDK_IN, JDK_OUT, "conf/security/java.security"),
                        false,
                    ),
                    (
                        &copy_map(
                            JDK_IN,
                            JDK_OUT,
                            "conf/security/policy/unlimited/default_local.policy",
                        ),
                        false,
                    ),
                    (
                        &copy_map(
                            JDK_IN,
                            JDK_OUT,
                            "conf/security/policy/unlimited/default_US_export.policy",
                        ),
                        false,
                    ),
                    (
                        &copy_map(
                            JDK_IN,
                            JDK_OUT,
                            "conf/security/policy/limited/default_local.policy",
                        ),
                        false,
                    ),
                    (
                        &copy_map(
                            JDK_IN,
                            JDK_OUT,
                            "conf/security/policy/limited/default_US_export.policy",
                        ),
                        false,
                    ),
                    (
                        &copy_map(
                            JDK_IN,
                            JDK_OUT,
                            "conf/security/policy/limited/exempt_local.policy",
                        ),
                        false,
                    ),
                ],
            )?;
        }
        HostOs::MacosX64 | HostOs::MacosAarch64 => {
            unzip(
                1,
                src_dir,
                sdk_dir,
                urls.platform_dl,
                &[(
                    &copy_map(
                        "",
                        PLATFORMS_DIR,
                        &format!("{ANDROID_PLATFORM}/android.jar"),
                    ),
                    false,
                )],
            )?;
            unzip(
                2,
                src_dir,
                sdk_dir,
                urls.build_tools_macos,
                &[
                    (
                        &copy_map(
                            "android-13",
                            &format!("{BUILD_TOOLS_DIR}/{ANDROID_BUILD_TOOLS_VERSION}"),
                            "aapt",
                        ),
                        true,
                    ),
                    (
                        &copy_map(
                            "android-13",
                            &format!("{BUILD_TOOLS_DIR}/{ANDROID_BUILD_TOOLS_VERSION}"),
                            "aapt2",
                        ),
                        true,
                    ),
                    (
                        &copy_map(
                            "android-13",
                            &format!("{BUILD_TOOLS_DIR}/{ANDROID_BUILD_TOOLS_VERSION}"),
                            "zipalign",
                        ),
                        true,
                    ),
                    (
                        &copy_map(
                            "android-13",
                            &format!("{BUILD_TOOLS_DIR}/{ANDROID_BUILD_TOOLS_VERSION}"),
                            "lib/apksigner.jar",
                        ),
                        false,
                    ),
                    (
                        &copy_map(
                            "android-13",
                            &format!("{BUILD_TOOLS_DIR}/{ANDROID_BUILD_TOOLS_VERSION}"),
                            "lib/d8.jar",
                        ),
                        false,
                    ),
                ],
            )?;
            unzip(
                3,
                src_dir,
                sdk_dir,
                urls.platform_tools_macos,
                &[("platform-tools/adb", true)],
            )?;
            let NDK_BASE_IN = "AndroidNDK13676358.app/Contents/NDK";
            let NDK_BASE_OUT = &format!("ndk/{NDK_VERSION_FULL}");

            if full_ndk {
                // Extract the entire NDK, which includes cmake toolchain files,
                // source.properties, and everything else needed by crates that
                // use cmake for cross-compilation (e.g., aws-lc-sys).
                let ndk_all = copy_map(NDK_BASE_IN, NDK_BASE_OUT, "");
                let files = [(ndk_all.as_str(), false)];
                dmg_extract(4, src_dir, sdk_dir, urls.ndk_macos, &files, full_ndk)?;
            } else {
                // Stripped NDK: only extract the toolchain binaries.
                let NDK_IN = &format!("{NDK_BASE_IN}/toolchains/llvm/prebuilt");
                let NDK_OUT = &format!("{NDK_BASE_OUT}/toolchains/llvm/prebuilt");
                let toolchain_dir = copy_map(NDK_IN, NDK_OUT, "");
                let files = [(toolchain_dir.as_str(), false)];
                dmg_extract(4, src_dir, sdk_dir, urls.ndk_macos, &files, full_ndk)?;
            }
            // We copied over the entire contents of `toolchains/llvm/prebuilt/*`,
            // but we still need to make each host prebuilt's `bin/*` executable.
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            {
                use std::os::unix::fs::PermissionsExt;
                let prebuilt_root =
                    sdk_dir.join(format!("{NDK_BASE_OUT}/toolchains/llvm/prebuilt"));
                std::fs::read_dir(&prebuilt_root)
                    .expect("failed to read NDK `prebuilt/` dir: {prebuilt_root:?}")
                    .filter_map(|r| {
                        r.ok().and_then(|entry| {
                            let path = entry.path();
                            path.is_dir().then_some(path)
                        })
                    })
                    .for_each(|prebuilt_dir| {
                        let bin_dir = prebuilt_dir.join("bin");
                        if let Ok(entries) = std::fs::read_dir(&bin_dir) {
                            entries
                                .filter_map(|r| {
                                    r.ok().and_then(|entry| {
                                        let path = entry.path();
                                        path.is_file().then_some(path)
                                    })
                                })
                                .for_each(|bin_file| {
                                    std::fs::set_permissions(
                                        &bin_file,
                                        PermissionsExt::from_mode(0o744),
                                    )
                                    .expect("failed to set exec permissions on {bin_file:?}")
                                });
                        }
                    });
            }

            const JDK_IN: &str = "jdk-17.0.2.jdk/Contents/Home";
            const JDK_OUT: &str = "openjdk";
            untar(
                5,
                src_dir,
                sdk_dir,
                if host_os == HostOs::MacosX64 {
                    URL_OPENJDK_17_0_2_MACOS_X64
                } else {
                    URL_OPENJDK_17_0_2_MACOS_AARCH64
                },
                &[
                    (&copy_map(JDK_IN, JDK_OUT, "bin/java"), true),
                    (&copy_map(JDK_IN, JDK_OUT, "bin/jar"), true),
                    (&copy_map(JDK_IN, JDK_OUT, "bin/javac"), true),
                    (&copy_map(JDK_IN, JDK_OUT, "bin/jarsigner"), true),
                    (&copy_map(JDK_IN, JDK_OUT, "bin/keytool"), true),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/libjli.dylib"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/jvm.cfg"), false),
                    (
                        &copy_map(JDK_IN, JDK_OUT, "lib/server/libjsig.dylib"),
                        false,
                    ),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/server/libjvm.dylib"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/modules"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/tzdb.dat"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/libjava.dylib"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/libjimage.dylib"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/libnet.dylib"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/libnio.dylib"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/libverify.dylib"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/libzip.dylib"), false),
                    (
                        &copy_map(JDK_IN, JDK_OUT, "conf/security/java.policy"),
                        false,
                    ),
                    (
                        &copy_map(JDK_IN, JDK_OUT, "conf/security/java.security"),
                        false,
                    ),
                    (
                        &copy_map(
                            JDK_IN,
                            JDK_OUT,
                            "conf/security/policy/unlimited/default_local.policy",
                        ),
                        false,
                    ),
                    (
                        &copy_map(
                            JDK_IN,
                            JDK_OUT,
                            "conf/security/policy/unlimited/default_US_export.policy",
                        ),
                        false,
                    ),
                    (
                        &copy_map(
                            JDK_IN,
                            JDK_OUT,
                            "conf/security/policy/limited/default_local.policy",
                        ),
                        false,
                    ),
                    (
                        &copy_map(
                            JDK_IN,
                            JDK_OUT,
                            "conf/security/policy/limited/default_US_export.policy",
                        ),
                        false,
                    ),
                    (
                        &copy_map(
                            JDK_IN,
                            JDK_OUT,
                            "conf/security/policy/limited/exempt_local.policy",
                        ),
                        false,
                    ),
                ],
            )?;
        }
        HostOs::LinuxX64 => {
            unzip(
                1,
                src_dir,
                sdk_dir,
                urls.platform_dl,
                &[(
                    &copy_map(
                        "",
                        PLATFORMS_DIR,
                        &format!("{ANDROID_PLATFORM}/android.jar"),
                    ),
                    false,
                )],
            )?;
            unzip(
                2,
                src_dir,
                sdk_dir,
                urls.build_tools_linux,
                &[
                    (
                        &copy_map(
                            "android-13",
                            &format!("{BUILD_TOOLS_DIR}/{ANDROID_BUILD_TOOLS_VERSION}"),
                            "aapt",
                        ),
                        true,
                    ),
                    (
                        &copy_map(
                            "android-13",
                            &format!("{BUILD_TOOLS_DIR}/{ANDROID_BUILD_TOOLS_VERSION}"),
                            "aapt2",
                        ),
                        true,
                    ),
                    (
                        &copy_map(
                            "android-13",
                            &format!("{BUILD_TOOLS_DIR}/{ANDROID_BUILD_TOOLS_VERSION}"),
                            "lib64/libc++.so",
                        ),
                        true,
                    ),
                    (
                        &copy_map(
                            "android-13",
                            &format!("{BUILD_TOOLS_DIR}/{ANDROID_BUILD_TOOLS_VERSION}"),
                            "zipalign",
                        ),
                        true,
                    ),
                    (
                        &copy_map(
                            "android-13",
                            &format!("{BUILD_TOOLS_DIR}/{ANDROID_BUILD_TOOLS_VERSION}"),
                            "lib/apksigner.jar",
                        ),
                        false,
                    ),
                    (
                        &copy_map(
                            "android-13",
                            &format!("{BUILD_TOOLS_DIR}/{ANDROID_BUILD_TOOLS_VERSION}"),
                            "lib/d8.jar",
                        ),
                        false,
                    ),
                ],
            )?;
            unzip(
                3,
                src_dir,
                sdk_dir,
                urls.platform_tools_linux,
                &[("platform-tools/adb", true)],
            )?;
            const NDK_ZIP_ROOT: &str = "android-ndk-r28b";
            let NDK_OUT_BASE = format!("ndk/{NDK_VERSION_FULL}");

            // Extract the entire NDK zip, then copy the needed subtree(s).
            let cwd = std::env::current_dir().unwrap();
            let url_file_name = url_file_name(urls.ndk_linux);
            println!(
                "4/5: Unzipping: {} ({})",
                url_file_name,
                if full_ndk { "full NDK" } else { "stripped NDK" }
            );
            shell(
                &cwd,
                "unzip",
                &[
                    "-q", // quiet
                    "-o", // overwrite existing files
                    src_dir.join(url_file_name).to_str().unwrap(),
                    "-d",
                    src_dir.to_str().unwrap(),
                ],
            )?;

            if full_ndk {
                // Copy the entire NDK directory tree.
                let ndk_out = sdk_dir.join(&NDK_OUT_BASE);
                mkdir(&ndk_out)?;
                shell(
                    &cwd,
                    "cp",
                    &[
                        "--force",
                        "--recursive",
                        "--preserve",
                        src_dir.join(NDK_ZIP_ROOT).to_str().unwrap(),
                        ndk_out.parent().unwrap().to_str().unwrap(),
                    ],
                )?;
                // Rename the extracted directory to the versioned name.
                let extracted = sdk_dir.join("ndk").join(NDK_ZIP_ROOT);
                if extracted.exists() && extracted != ndk_out {
                    if ndk_out.exists() {
                        std::fs::remove_dir_all(&ndk_out)
                            .map_err(|e| format!("Failed to remove {ndk_out:?}: {e}"))?;
                    }
                    std::fs::rename(&extracted, &ndk_out).map_err(|e| {
                        format!("Failed to rename {extracted:?} to {ndk_out:?}: {e}")
                    })?;
                }
            } else {
                // Stripped: only copy toolchains/llvm/prebuilt/<host>.
                let NDK_IN = format!("{NDK_ZIP_ROOT}/toolchains/llvm/prebuilt/linux-x86_64");
                let NDK_OUT = format!("{NDK_OUT_BASE}/toolchains/llvm/prebuilt/linux-x86_64");
                let ndk_out_path = sdk_dir.join(&NDK_OUT);
                mkdir(&ndk_out_path)?;
                shell(
                    &cwd,
                    "cp",
                    &[
                        "--force",
                        "--recursive",
                        "--preserve",
                        src_dir.join(&NDK_IN).to_str().unwrap(),
                        ndk_out_path.parent().unwrap().to_str().unwrap(),
                    ],
                )?;
            }

            const JDK_IN: &str = "jdk-17.0.2";
            const JDK_OUT: &str = "openjdk";
            untar(
                5,
                src_dir,
                sdk_dir,
                URL_OPENJDK_17_0_2_LINUX_X64,
                &[
                    (&copy_map(JDK_IN, JDK_OUT, "bin/java"), true),
                    (&copy_map(JDK_IN, JDK_OUT, "bin/jar"), true),
                    (&copy_map(JDK_IN, JDK_OUT, "bin/javac"), true),
                    (&copy_map(JDK_IN, JDK_OUT, "bin/jarsigner"), true),
                    (&copy_map(JDK_IN, JDK_OUT, "bin/keytool"), true),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/libjli.so"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/jvm.cfg"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/server/libjsig.so"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/server/libjvm.so"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/modules"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/tzdb.dat"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/libjava.so"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/libjimage.so"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/libnet.so"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/libnio.so"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/libverify.so"), false),
                    (&copy_map(JDK_IN, JDK_OUT, "lib/libzip.so"), false),
                    (
                        &copy_map(JDK_IN, JDK_OUT, "conf/security/java.policy"),
                        false,
                    ),
                    (
                        &copy_map(JDK_IN, JDK_OUT, "conf/security/java.security"),
                        false,
                    ),
                    (
                        &copy_map(
                            JDK_IN,
                            JDK_OUT,
                            "conf/security/policy/unlimited/default_local.policy",
                        ),
                        false,
                    ),
                    (
                        &copy_map(
                            JDK_IN,
                            JDK_OUT,
                            "conf/security/policy/unlimited/default_US_export.policy",
                        ),
                        false,
                    ),
                    (
                        &copy_map(
                            JDK_IN,
                            JDK_OUT,
                            "conf/security/policy/limited/default_local.policy",
                        ),
                        false,
                    ),
                    (
                        &copy_map(
                            JDK_IN,
                            JDK_OUT,
                            "conf/security/policy/limited/default_US_export.policy",
                        ),
                        false,
                    ),
                    (
                        &copy_map(
                            JDK_IN,
                            JDK_OUT,
                            "conf/security/policy/limited/exempt_local.policy",
                        ),
                        false,
                    ),
                ],
            )?;
        }
        HostOs::Unsupported => panic!(),
    }

    // Install bundletool at <sdk>/bundletool/bundletool.jar so the AAB build
    // pipeline can find it. Tolerate a missing source jar so users with older
    // `download-sdk` runs can re-run `download-sdk` without re-running the
    // whole `expand-sdk` step.
    if sdk_dir
        .join("sources")
        .join(url_file_name(URL_BUNDLETOOL))
        .is_file()
    {
        install_bundletool(sdk_dir)?;
    } else {
        eprintln!(
            "warning: bundletool jar not found in sources; re-run `cargo makepad android download-sdk` to enable AAB builds"
        );
    }
    Ok(())
}
