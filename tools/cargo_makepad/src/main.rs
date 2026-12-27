#[cfg(target_arch = "wasm32")]
fn main() {}

#[cfg(not(target_arch = "wasm32"))]
mod android;
#[cfg(not(target_arch = "wasm32"))]
mod apple;
#[cfg(not(target_arch = "wasm32"))]
mod check;
#[cfg(not(target_arch = "wasm32"))]
mod desktop;
#[cfg(not(target_arch = "wasm32"))]
mod desktop_bundle;
#[cfg(not(target_arch = "wasm32"))]
mod font_assets;
#[cfg(not(target_arch = "wasm32"))]
mod server_manager;
#[cfg(not(target_arch = "wasm32"))]
mod tunnel;
#[cfg(not(target_arch = "wasm32"))]
mod utils;
#[cfg(not(target_arch = "wasm32"))]
mod wasm;

#[cfg(not(target_arch = "wasm32"))]
use std::borrow::Cow;

#[cfg(not(target_arch = "wasm32"))]
use android::*;
#[cfg(not(target_arch = "wasm32"))]
use apple::*;
#[cfg(not(target_arch = "wasm32"))]
use check::*;
#[cfg(not(target_arch = "wasm32"))]
use desktop::*;
#[cfg(not(target_arch = "wasm32"))]
pub use makepad_network;
#[cfg(not(target_arch = "wasm32"))]
pub use makepad_shell;
#[cfg(not(target_arch = "wasm32"))]
pub use makepad_wasm_strip;
#[cfg(not(target_arch = "wasm32"))]
use tunnel::*;
#[cfg(not(target_arch = "wasm32"))]
use wasm::*;

#[cfg(not(target_arch = "wasm32"))]
fn show_help() {
    println!("Makepad's cargo extension");
    println!(
        "    This tool is used to configure and build makepad applications for more complex platforms"
    );
    println!();
    println!("Usage cargo makepad [commands]");
    println!();
    println!("Wasm Commands:");
    println!();
    println!(
        "    wasm install-toolchain                       Install the toolchain needed for wasm32 with rustup"
    );
    println!("    wasm build <cargo args>                      Build a wasm project");
    println!(
        "    wasm [options] run <cargo args>              Build and run a wasm project, starts a webserver at port 8010"
    );
    println!();
    println!("    [options] with its default value:");
    println!();
    println!("       --port=8010                               The port to run the wasm webserver");
    println!("       --lan                                     Bind the webserver to your lan ip");
    println!(
        "       --production                              Release profile, strip, Brotli, optional Binaryen -Oz"
    );
    println!(
        "       --lto                                     With --production, opt into the small profile (fat LTO)"
    );
    println!(
        "       --strip                                   Shipping-size wasm optimization pass (implies custom-section stripping)"
    );
    println!(
        "       --strip-custom-sections                   Legacy mode: only strip custom wasm sections"
    );
    println!(
        "       --wasm-opt                                Run Binaryen wasm-opt -Oz when a compatible version is on PATH"
    );
    println!(
        "       --no-location-detail                      Omit panic file/line/column detail (an unstable rustc flag; a production diagnostic tradeoff)"
    );
    println!(
        "       --size-report                             Print exact wasm section and split-artifact sizes"
    );
    println!(
        "       --keep-names                              Keep <app>.names.wasm beside the packaged wasm"
    );
    println!(
        "       --split[=200]                             Split wasm payloads; bare --split uses a cold-first automatic split policy"
    );
    println!(
        "       --brotli                                  Use brotli to compress the wasm file"
    );
    println!("       --bindgen                                 Enable wasm-bindgen compatibility");
    println!(
        "       --no-threads                              Build single-threaded wasm (no COOP/COEP needed)"
    );
    println!(
        "       --pack=<film|app|full>                    Collect the app's needs natively (collect-web run), then pack: shader pack, cut fonts, stripped JS"
    );
    println!(
        "       --strict                                  With --pack: only what the run collected (no shader compiler, cut fonts)"
    );
    println!(
        "       --link-table                              Export a growable function table (runtime-linked wasm modules)"
    );
    println!(
        "       --opt-speed=<crate,..>                    Build these crates at opt-level 3 (the rest for size)"
    );
    println!(
        "       MAKEPAD_WEB_BACKEND=<auto|webgpu|webgl2>  The GPU API the page asks for (auto: WebGPU, else WebGL2; ?backend= wins)"
    );
    println!();
    println!("Apple iOS/TVOs Commands:");
    println!();
    println!(
        "    apple <ios|tvos> install-toolchain           Install the toolchain needed with rustup"
    );
    println!(
        "    apple list                                   Lists all certificates/profiles/devices"
    );
    println!(
        "    apple <ios|tvos> [options] build <cargo args>        Builds the project for the simulator"
    );
    println!(
        "    apple <ios|tvos> [options] run-sim <cargo args>      Builds and runs on the aarch64 simulator"
    );
    println!(
        "    apple <ios|tvos> [options] run-device <cargo args>   Builds and runs on a real device"
    );
    println!(
        "    apple ios [options] build-host[-sim] <package> [cargo args]   The makepad run host app: the package's source,\n\
         compiled on the device and run in the interpreter (no-codegen mode)"
    );
    println!(
        "    apple ios [options] run-host-sim <package> [--env=K=V] [cargo args]  Builds the host app, runs it on the booted simulator"
    );
    println!(
        " * Note: in order for Makepad to be able to install an ios application on a real device, a provisioning"
    );
    println!(
        "   profile is needed. To create one, make an empty application in xcode and give it an organisation"
    );
    println!(
        "   name and a product name. Then, copy those exactly (without spaces/odd characters) into the below '--org' and '--app' options"
    );
    println!(" * Also, you must run it on the device it at least once, so the profile is created");
    println!(
        " * If you have multiple signing identities or devices or provision profiles you might have to set it explicitly"
    );
    println!();
    println!("    [options]:");
    println!();
    println!(
        "       --stable                                  Use the stable compiler (not nightly)"
    );
    println!(
        "       --org=<ORGANISATION_NAME>                 The organisation name to use for signing/provisioning"
    );
    println!(
        "       --app=<PRODUCT_NAME>                      The product name to use for signing/provisioning"
    );
    println!(
        "       --profile=<PROFILE_NAME>                  The profile name to use for signing/provisioning"
    );
    println!(
        "       --cert=<CERT_NAME>                        The certificate name to use for signing/provisioning"
    );
    println!(
        "       --device=<DEVICE_NAME>                    The device name to use for signing/provisioning"
    );
    println!(
        "                                                 (for run-sim: the simulator, by default the booted one)"
    );
    println!(
        "       --extension-profile=<SUFFIX>:<PROFILE>    The profile to use for the app extension with this bundle_id_suffix"
    );
    println!(
        "                                                 (by default the best installed one)"
    );
    println!();
    println!("    [package.metadata.makepad.ios] (or .tvos) in Cargo.toml:");
    println!("       info_plist = \"packaging/ios/Info.plist\"");
    println!("       Optional XML/binary plist dictionary, relative to the package directory.");
    println!("       Its top-level keys replace generated defaults before icons and signing.");
    println!("       CFBundleIdentifier and CFBundleExecutable must match the generated values.");
    println!("       entitlements = \"packaging/ios/App.entitlements\"");
    println!("       Optional XML/binary plist dictionary of what else to sign the app with. The profile");
    println!("       has to grant all of it, and its aps-environment replaces the one in the file.");
    println!();
    println!("    [[package.metadata.makepad.ios.extensions]] for each app extension:");
    println!("       bin = \"my_extension\"                      A [[bin]] of the package, after the app's own");
    println!("       name = \"MyExtension\"                      Bundled as PlugIns/<name>.appex");
    println!("       bundle_id_suffix = \"extension\"            Added to the app's bundle ID after a dot");
    println!("       extension_point = \"com.apple.usernotifications.service\"");
    println!("       principal_class = \"MyExtension\"           The Objective-C class that iOS creates");
    println!("       Its info_plist and entitlements are optional, and work like the app's, but the keys");
    println!("       of an NSExtension dictionary in the info_plist are added to the generated ones.");
    println!();
    println!("Android commands:");
    println!();
    println!(
        "    android [options] install-toolchain          Download the Android SDK and add selected Rust targets"
    );
    println!(
        "    android [options] run <cargo args>           Run an android project on a connected android device via adb"
    );
    println!("    android [options] build <cargo args>         Build an android project");
    println!(
        "    android [options] adb-tcp [port]             Switch the connected adb device to tcp mode and connect to its Wi-Fi IP"
    );
    println!();
    println!("    [options] with its default value:");
    println!();
    println!(
        "       --abi=all,x86_64,aarch64,armv7,i686       Select the target ABIs (default is aarch64). On an intel chip simulator use x86_64"
    );
    println!(
        "                                                 Be sure to add this also to install-toolchain"
    );
    println!("       --package-name='PACKAGE_NAME'             The package name");
    println!("       --app-label='APP_LABEL'                   The app name/label");
    println!(
        "       --sdk-path=./android_33_sdk               The path to read/write the android SDK"
    );
    println!(
        "                                                 (defaults to ~/.makepad/android_33_<host-os>)"
    );
    println!(
        "       --full-ndk                                Install the full NDK prebuilts for the selected Host OS (default is a minimal subset)."
    );
    println!(
        "                                                 This is required for building apps that compile native code as part of the Rust build process."
    );
    println!(
        "       --keep-sdk-sources                        Keep downloaded SDK source files (default is to remove them)."
    );
    println!("       --host-os=<linux-x64|windows-x64|macos-aarch64|macos-x64>");
    println!(
        "                                                 Host OS is autodetected but can be overridden here"
    );
    println!("    [Android install-toolchain separated steps]");
    println!("    android [options] rustup-install-toolchain   Add selected Android Rust targets with rustup");
    println!("    android [options] download-sdk");
    println!("    android [options] expand-sdk");
    println!("    android [options] remove-sdk-sources");
    println!();
    println!("Desktop commands:");
    println!();
    println!(
        "    desktop build [sign opts] <cargo args>       Run cargo build with Makepad icon env autodetection"
    );
    println!(
        "    desktop run <cargo args>                     Run cargo run with Makepad icon env autodetection"
    );
    println!(
        "    desktop check <cargo args>                   Run cargo check with Makepad icon env autodetection"
    );
    println!(
        "    desktop sign [sign opts] <cargo args>        Sign a built macOS desktop artifact"
    );
    println!(
        "    desktop bundle [bundle opts] -p <crate>      Build a self-contained desktop app (.app on macOS; folder on Linux/Windows)"
    );
    println!("    [bundle opts]:");
    println!("       --name='<DISPLAY NAME>'                    Override the bundle/folder name and launcher display name");
    println!("       --identifier='<ID>'                        Override the bundle identifier");
    println!("       --icon='<PNG PATH>'                        Override the manifest icon (relative to the working directory)");
    println!(
        "       --install[=DIR]                            Also install it into DIR (default ~/.makepad/apps), outside target/"
    );
    println!(
        "       --cert='<IDENTITY>' | --adhoc                Signing identity; defaults to the Apple Development identity (or MAKEPAD_CODESIGN_IDENTITY)"
    );
    println!("    [sign opts]:");
    println!(
        "       --sign                                     Enable post-build signing for `desktop build`"
    );
    println!(
        "       --cert='<IDENTITY>'                        codesign identity; defaults to a single Apple Development identity if unambiguous"
    );
    println!(
        "       --entitlements='<PATH>'                    Use an explicit entitlements plist"
    );
    println!(
        "       --debugger                                 Generate com.apple.security.cs.debugger entitlement"
    );
    println!(
        "       --get-task-allow                           Generate com.apple.security.get-task-allow entitlement"
    );
    println!(
        "       --runtime                                  Sign with hardened runtime (--options runtime)"
    );
    println!();
    println!("Linux commands:");
    println!();
    println!(
        "    linux apt-get-install-makepad-deps           Call apt-get install with all dependencies needed for makepad."
    );
    println!();
    println!("Tunnel commands:");
    println!();
    println!("    (the server is `makepad-remote --server`; keys and pins: libs/remote/TUNNEL.md)");
    println!(
        "    tunnel <ip:port> cargo <args...>             Sync changed files and run cargo through tunnel"
    );
    println!(
        "    tunnel <ip:port> shell <command...>          Run remote shell command (requires --all on server)"
    );
    println!();

}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> Result<(), Cow<'static, str>> {
    let args: Vec<String> = std::env::args().collect();

    // Skip the first argument if it's the binary path or 'cargo'
    let args = if args.len() > 1
        && (args[0].ends_with("cargo-makepad")
            || args[0] == "cargo"
            || args[0].ends_with("cargo-makepad.exe"))
    {
        // If it's 'cargo makepad', then skip the second argument as well
        if args.len() > 2 && args[1] == "makepad" {
            args[2..].to_vec()
        } else {
            args[1..].to_vec()
        }
    } else {
        args
    };

    if args.is_empty() {
        show_help();
        return Err("not enough arguments; expected at least one command.".into());
    }
    // The workspace's release profile is incremental for fast agent
    // rebuilds; packaged builds are shipped, so they are built whole
    // (every cargo this process spawns inherits the override). An explicit
    // CARGO_PROFILE_RELEASE_INCREMENTAL in the environment still wins.
    let packaging = matches!(args[0].as_str(), "android" | "apple" | "wasm")
        || (args[0] == "desktop" && args.get(1).map(String::as_str) == Some("build"));
    if packaging && std::env::var_os("CARGO_PROFILE_RELEASE_INCREMENTAL").is_none() {
        std::env::set_var("CARGO_PROFILE_RELEASE_INCREMENTAL", "false");
    }

    let result = match args[0].as_ref() {
        "android" => handle_android(&args[1..]),
        "desktop" => handle_desktop(&args[1..]),
        "wasm" => handle_wasm(&args[1..]),
        "apple" => handle_apple(&args[1..]),
        "check" => handle_check(&args[1..]),
        "tunnel" => handle_tunnel(&args[1..]),
        unsupported => {
            show_help();
            Err(format!("unsupported command: '{unsupported}'").into())
        }
    };
    if let Err(error) = result {
        // Not returned, since that would print it with its line breaks escaped.
        eprintln!("Error: {error}");
        std::process::exit(1);
    }
    Ok(())
}
