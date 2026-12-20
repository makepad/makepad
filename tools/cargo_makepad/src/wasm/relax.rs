//! Produce a linked module. Packaging and all size passes belong to compile.rs.
#![forbid(unsafe_code)]

mod trace;

use super::compile::WasmConfig;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Compiler {
    #[default]
    Rustc,
    Relax,
    Trace,
}

impl Compiler {
    pub fn parse(name: &str) -> Result<Self, String> {
        match name {
            "rustc" => Ok(Self::Rustc),
            "relax" => Ok(Self::Relax),
            "relax-trace" => Ok(Self::Trace),
            _ => Err(format!("unknown Wasm compiler {name:?}, expected rustc, relax or relax-trace")),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Rustc => "rustc",
            Self::Relax => "relax",
            Self::Trace => "relax-trace",
        }
    }
}

fn build_tool(workspace: &Path, package: &str) -> Result<PathBuf, String> {
    let status = Command::new("cargo").current_dir(workspace)
        .args(["build", "--release", "--offline", "-p", package])
        .status().map_err(|e| format!("building {package}: {e}"))?;
    if !status.success() { return Err(format!("building {package} failed ({status})")); }
    Ok(crate::utils::cargo_target_dir(workspace)?.join("release").join(package))
}

/// Both Relax entry points expect a single package before the Cargo flags.
/// The native host build and the target's size policy have their own profiles.
fn cargo_flags(args: &[String], package: &str) -> Vec<String> {
    let mut flags = Vec::new();
    let mut positional = !args.iter().any(|v| matches!(v.as_str(), "-p" | "--package") || v.starts_with("--package="));
    let mut words = args.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--profile" | "--package" | "-p" => { words.next(); }
            "--release" => {}
            w if w.starts_with("--profile=") || w.starts_with("--package=") => {}
            w if positional && w == package => positional = false,
            _ => flags.push(word.clone()),
        }
    }
    flags
}

pub(super) fn build_relax_wasm(
    config: WasmConfig, cwd: &Path, package: &str, args: &[String], cfgs: &[String],
    env: &[(String, String)], output: &Path,
) -> Result<(), String> {
    let root = cwd.ancestors().find(|p| p.join("tools/relax_wasm_aot/Cargo.toml").is_file())
        .or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).ancestors()
            .find(|p| p.join("tools/relax_wasm_aot/Cargo.toml").is_file()))
        .ok_or("Relax Wasm needs a Makepad checkout with tools/relax_wasm_aot")?;
    let flags = cargo_flags(args, package);
    let mut env = env.to_vec();
    if config.no_location_detail { env.push(("RELAX_WASM_NO_LOCATION_DETAIL".into(), "1".into())); }
    if config.compiler == Compiler::Trace {
        return trace::build(root, cwd, package, &flags, cfgs, &env, output);
    }
    let exe = match std::env::var_os("MAKEPAD_RELAX_WASM_AOT") {
        Some(path) => PathBuf::from(path),
        None => build_tool(root, "relax-wasm-aot")?,
    };
    let mut cmd = Command::new(&exe);
    cmd.current_dir(cwd).arg("compile").arg(output).arg(package).args(flags)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .env("RELAX_STD", root.join("libs/relax/compiler/std"))
        .env("RELAX_CACHE", "off")
        .env("RELAX_SPEC", "0")
        .env("RELAX_OFFLINE", "1")
        .env("CARGO_NET_OFFLINE", "true")
        .env("RELAX_WEB_THREADS", if config.threads { "1" } else { "0" });
    for cfg in cfgs { cmd.arg("--cfg").arg(cfg); }
    if config.pack.is_some() || config.size_report || config.compare_compilers || config.keep_names {
        cmd.env("RELAX_WASM_NAMES", "1");
    }
    let status = cmd.status().map_err(|e| format!("starting {}: {e}", exe.display()))?;
    if !status.success() { return Err(format!("Relax Wasm AOT failed for {package} ({status})")); }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_bin_features_and_feature_values_that_match_package() {
        let args = ["--bin", "app", "-p", "app", "--features", "app", "--no-default-features", "--release"].map(String::from);
        assert_eq!(cargo_flags(&args, &args[3]), ["--bin", "app", "--features", "app", "--no-default-features"]);
    }
}
