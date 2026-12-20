//! Capture the app's web build on the trace host. Keep every browser callback
//! and the entire reachable function bodies, including paths the run missed.
#![forbid(unsafe_code)]

use makepad_micro_serde::{DeJson, DeJsonErr, DeJsonState};
use makepad_web_pack::js;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const HOST: &str = "makepad-web-trace";

fn host(root: &Path) -> Result<PathBuf, String> {
    if let Some(exe) = std::env::var_os("MAKEPAD_WEB_TRACE") {
        return Ok(exe.into());
    }
    let apps = root.join("apps/apps");
    if apps.join("tools/wasm-export/trace/Cargo.toml").is_file() {
        return super::build_tool(&apps, HOST);
    }
    let sibling = std::env::current_exe().map_err(|e| e.to_string())?.with_file_name(HOST);
    Ok(if sibling.is_file() { sibling } else { HOST.into() })
}

fn capture_command(
    exe: &Path, dir: &Path, package: &str, args: &[String], cfgs: &[String],
    env: &[(String, String)], glue: &str,
) -> Result<Command, String> {
    let roots: Vec<_> = js::export_references(glue)?.into_iter().filter(|n| n.starts_with("wasm_")).collect();
    let home = dir.join("relax-home");
    let record = dir.join("capture.json");
    let mut cmd = Command::new(exe);
    cmd.args(["trace", "--out"]).arg(&record);
    // The host reads its own flags before the package, Cargo flags after it.
    // The shader pack is already embedded by the link cfg and environment.
    for cfg in cfgs {
        cmd.arg("--cfg").arg(cfg);
    }
    cmd.arg(package).args(args).envs(env.iter().map(|(k, v)| (k, v)))
        .env("RUST_MIN_STACK", "16777216")
        .env("RELAX_HOME", &home)
        .env("RELAX_TARGET_DIR", home.join("target"))
        .env("RELAX_CACHE_DIR", home.join("cache"))
        .env("RELAX_FLIGHTREC", "0")
        .env("RELAX_SPEC", "0")
        .env("RELAX_ZONE_SWAP", "0")
        .env("RELAX_OFFLINE", "1")
        .env("CARGO_NET_OFFLINE", "true")
        .env("RELAX_WASM_EXPORT", dir.join("capture.wasm"))
        .env("RELAX_WASM_EXPORT_ROOTS", roots.join(","))
        .env("RELAX_WASM_EXPORT_BLOCKS", "0")
        .env("RELAX_WASM_EXPORT_INLINE", "1")
        .env("RELAX_WASM_EXPORT_STATS", "1")
        .env("RELAX_WASM_EXPORT_TOP", "10")
        .env("RELAX_WASM_OPT", "abort,st,fold,bybytes,hotcalls,locals,branches,switch,frames,offsets,merge,splash,names")
        // The coverage record is complete before the emitter's exit hook.
        .env("RELAX_WASM_EXPORT_SPLASH", record)
        .env_remove("RELAX_WASM_EXPORT_UNION")
        .env_remove("RELAX_WASM_EXPORT_VARIANTS");
    Ok(cmd)
}

#[derive(DeJson)]
struct Capture {
    format: String,
    package: String,
    target: String,
    runs: Vec<Run>,
    pack_misses: Vec<String>,
}

#[derive(DeJson)]
struct Run {
    errors: Vec<String>,
    panics: Vec<String>,
}

// Trace-host success covers the recording itself. The app can still have
// reported a panic, a Splash error or a missing precompiled shader.
fn check_record(text: &str, package: &str, precompiled_only: bool) -> Result<(), String> {
    let record = Capture::deserialize_json_lenient(text).map_err(|e| format!("invalid web trace: {e:?}"))?;
    if record.format != "relax-web-trace/1" || record.package != package || record.target != "wasm32-unknown-unknown" || record.runs.is_empty() {
        return Err(format!("expected a wasm32 web trace of {package}"));
    }
    let mut errors = Vec::new();
    for run in record.runs {
        errors.extend(run.panics);
        errors.extend(run.errors);
    }
    if precompiled_only {
        errors.extend(record.pack_misses.into_iter().map(|name| format!("shader missing from pack: {name}")));
    }
    if errors.is_empty() { Ok(()) } else { Err(format!("web trace of {package} failed:\n{}", errors.join("\n"))) }
}

pub(super) fn build(
    root: &Path, cwd: &Path, package: &str, args: &[String], cfgs: &[String],
    env: &[(String, String)], output: &Path,
) -> Result<(), String> {
    let dir = output.with_extension("trace");
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let record = dir.join("capture.json");
    let module = dir.join("capture.wasm");
    for old in [&module, &record, &record.with_extension("frames.jsonl")] {
        if let Err(e) = fs::remove_file(old) {
            if e.kind() != std::io::ErrorKind::NotFound { return Err(format!("{}: {e}", old.display())); }
        }
    }
    let glue = js::one_wasm_js(root, &[], package)?;
    let exe = host(root)?;
    let mut cmd = capture_command(&exe, &dir, package, args, cfgs, env, &glue)?;
    let status = cmd.current_dir(cwd).env("RELAX_STD", root.join("libs/relax/compiler/std")).status()
        .map_err(|e| format!("starting {}: {e}. Set MAKEPAD_WEB_TRACE to the {HOST} executable or build from a checkout containing apps/apps/tools/wasm-export/trace", exe.display()))?;
    if !status.success() {
        return Err(format!("{HOST} failed for {package} ({status})"));
    }
    let precompiled_only = cfgs.iter().any(|c| c == "makepad_precompiled_shaders");
    check_record(&fs::read_to_string(&record).map_err(|e| format!("{}: {e}", record.display()))?, package, precompiled_only)?;
    let bytes = fs::read(&module).map_err(|e| format!("{HOST} output {}: {e}", module.display()))?;
    js::check_exports(&glue, &bytes)?;
    fs::rename(&module, output).map_err(|e| format!("writing {}: {e}", output.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_keeps_glue_callbacks_and_whole_functions_with_the_app_pack() {
        let cmd = capture_command(
            Path::new(HOST), Path::new("target"), "app", &["--no-default-features".into()],
            &["makepad_shader_pack".into(), "makepad_precompiled_shaders".into()],
            &[("MAKEPAD_SHADER_PACK".into(), "path with spaces/shaders.pack".into())],
            "wasm.exports.memory; wasm.exports.wasm_create_app(); this.exports.wasm_check_signal();",
        ).unwrap();
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args[2], Path::new("target").join("capture.json").as_os_str());
        assert_eq!(&args[3..], ["--cfg", "makepad_shader_pack", "--cfg", "makepad_precompiled_shaders", "app", "--no-default-features"]);
        let env: std::collections::BTreeMap<_, _> = cmd.get_envs()
            .map(|(k, v)| (k.to_str().unwrap(), v.and_then(|s| s.to_str()))).collect();
        assert_eq!(env["MAKEPAD_SHADER_PACK"], Some("path with spaces/shaders.pack"));
        assert_eq!(env["RELAX_WASM_EXPORT_ROOTS"], Some("wasm_check_signal,wasm_create_app"));
        assert_eq!(env["RELAX_WASM_EXPORT_BLOCKS"], Some("0"));
        assert_eq!(env["RELAX_WASM_EXPORT_SPLASH"], args[2].to_str());
        assert_eq!(env["RELAX_WASM_EXPORT_VARIANTS"], None);
        assert_eq!(env["RELAX_WASM_EXPORT_UNION"], None);
        assert!(env["RELAX_WASM_OPT"].unwrap().contains("merge,splash"));
    }

    #[test]
    fn a_successful_host_must_have_captured_the_right_app_without_errors() {
        let good = r#"{"format":"relax-web-trace/1","package":"app","target":"wasm32-unknown-unknown",
            "runs":[{"panics":[],"errors":[],"frames":3}],"functions":[{"hit":[[1,2]]}],"pack_misses":[]}"#;
        check_record(good, "app", true).unwrap();
        assert!(check_record(good, "another", false).is_err());
        for field in ["panics", "errors", "pack_misses"] {
            let bad = good.replace(&format!(r#""{field}":[]"#), &format!(r#""{field}":["failed here"]"#));
            assert!(check_record(&bad, "app", true).unwrap_err().contains("failed here"));
            assert_eq!(check_record(&bad, "app", false).is_ok(), field == "pack_misses");
        }
    }
}
