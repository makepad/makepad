use crate::apple::AppleTarget;
use crate::makepad_shell::*;

pub fn rustup_toolchain_install(
    apple_targets: &[AppleTarget],
    prefer_stable: bool,
) -> Result<(), String> {
    println!("[Begin] Installing Rust toolchains for Apple devices");
    let cwd = std::env::current_dir().unwrap();

    for target in apple_targets {
        // Each target picks its own channel: iOS -> stable (unless --nightly),
        // tvOS -> always nightly (needs `-Z build-std`). Only install the
        // channel if it's genuinely missing — never force-update it.
        let channel = target.rust_channel(prefer_stable);
        crate::utils::ensure_rust_toolchain_installed(channel)?;

        if target.needs_build_std() {
            // tier-3 target (tvOS): no prebuilt std. `-Z build-std` compiles
            // std from source at build time, which needs the `rust-src`
            // component rather than a `rustup target add`.
            shell_env(
                &[],
                &cwd,
                "rustup",
                &["component", "add", "rust-src", "--toolchain", channel],
            )?;
        } else {
            // tier-2 target (iOS): prebuilt std fetched via `rustup target add`.
            shell_env(
                &[],
                &cwd,
                "rustup",
                &["target", "add", target.toolchain(), "--toolchain", channel],
            )?;
        }
    }
    /*
    let cwd = std::env::current_dir().unwrap();
    let ios_deploy_dir = cwd.join(format!("{}/ios-deploy", env!("CARGO_MANIFEST_DIR")));

    shell_env_cap(&[],&ios_deploy_dir, "xcodebuild", &[
        "-quiet",
        "-target",
        "ios-deploy",
    ]) ?;
    */
    println!("[Finished] Apple Rust toolchains installed");
    Ok(())
}

/// The Info.plist keys for the platform that `target` is for, and for the SDK and Xcode that
/// build it. App Store Connect checks them.
pub fn get_build_tools_keys(target: AppleTarget) -> Result<String, String> {
    let (platform, sdk) = match target {
        AppleTarget::aarch64_ios => ("iPhoneOS", "iphoneos"),
        AppleTarget::aarch64_ios_sim | AppleTarget::x86_64_ios_sim => ("iPhoneSimulator", "iphonesimulator"),
        AppleTarget::aarch64_tvos => ("AppleTVOS", "appletvos"),
        AppleTarget::aarch64_tvos_sim | AppleTarget::x86_64_tvos_sim => ("AppleTVSimulator", "appletvsimulator"),
    };
    let cwd = std::env::current_dir().unwrap();
    // The rest of the first line that starts with `label` in what `tool` prints.
    let ask = |tool: &str, args: &[&str], label: &str| {
        let answer = shell_env_cap(&[], &cwd, tool, args)?;
        let value = answer.lines().find_map(|line| line.strip_prefix(label));
        value.map(str::to_string).ok_or_else(|| format!("Unexpected answer from {tool}: {answer}"))
    };
    let sdk_version = ask("xcrun", &["--sdk", sdk, "--show-sdk-version"], "")?;
    let sdk_build = ask("xcrun", &["--sdk", sdk, "--show-sdk-build-version"], "")?;
    let xcode_build = ask("xcodebuild", &["-version"], "Build version ")?;
    // Xcode 26.6 is 2660, and Xcode 26.4.1 is 2641.
    let xcode = format!("{:0<4}", ask("xcodebuild", &["-version"], "Xcode ")?.replace('.', ""));
    Ok(format!(
        r#"<key>CFBundleSupportedPlatforms</key>
                <array>
                    <string>{platform}</string>
                </array>
                <key>DTCompiler</key>
                <string>com.apple.compilers.llvm.clang.1_0</string>
                <key>DTPlatformBuild</key>
                <string>{sdk_build}</string>
                <key>DTPlatformName</key>
                <string>{sdk}</string>
                <key>DTPlatformVersion</key>
                <string>{sdk_version}</string>
                <key>DTSDKBuild</key>
                <string>{sdk_build}</string>
                <key>DTSDKName</key>
                <string>{sdk}{sdk_version}</string>
                <key>DTXcode</key>
                <string>{xcode}</string>
                <key>DTXcodeBuild</key>
                <string>{xcode_build}</string>"#
    ))
}
