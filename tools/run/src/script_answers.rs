//! Makepad's answers to its build scripts (relax-front unitgraph.rs `ScriptAnswer`), registered by
//! the makepad host (lib.rs HOST): the bare `relax` runs these scripts as programs.
#[path = "../../../platform/build_gen.rs"]
#[allow(dead_code)]
mod platform_gen;

use relax_compiler::unitgraph::{ScriptAnswer, ScriptEnv};

/// For this checkout's makepad-platform: a package whose build.rs and build_gen.rs read as these (an
/// app on a registry release, another checkout's edit) runs its own script.
pub static PLATFORM: ScriptAnswer = ScriptAnswer {
    package: "makepad-platform",
    sources: &[("build.rs", include_str!("../../../platform/build.rs")), ("build_gen.rs", include_str!("../../../platform/build_gen.rs"))],
    answer: platform,
};

// Only answer the reviewed Relax paths. A change to a script must go
// through the script runner until its answer is reviewed with it.
pub static AI_CUDA: ScriptAnswer = ScriptAnswer {
    package: "makepad-ai-cuda",
    sources: &[("build.rs", "sha256:1ab15613c622f1eaec1b00cd76f7af950e4f293b9c8841d63c7d5af5ae6bb2ea")],
    answer: cuda,
};

pub static AI_METAL: ScriptAnswer = ScriptAnswer {
    package: "makepad-ai-metal",
    sources: &[("build.rs", "sha256:41f3433891ccaa47cdccf399b77fa6a8c335b4fb60d4ecb8ad289928ebcaecec")],
    answer: metal,
};

pub static AI_SPEECH: ScriptAnswer = ScriptAnswer {
    package: "makepad-ai-speech",
    sources: &[("build.rs", "sha256:baacaf62ef2b555f28c959d06c598ae894de76048b28c03d24b7717953b3e1c1")],
    answer: speech,
};

pub static AI_LLM: ScriptAnswer = ScriptAnswer {
    package: "makepad-ai-llm",
    sources: &[("build.rs", "sha256:a48303a6363bf2c24ce876440ec5b04c71b05a11ae3b62d85d6ff6466d6a550f")],
    answer: llm,
};

pub static AI_MODELS_COMMON: ScriptAnswer = ScriptAnswer {
    package: "makepad-ai-models-common",
    sources: &[("build.rs", "sha256:a62b4a726ad20b696cfe66c515349504befcc3e0fad83f9a1447549e22397e93")],
    answer: models_common,
};

pub static RUN_RUNNER: ScriptAnswer = ScriptAnswer {
    package: "relax-runner",
    sources: &[("build.rs", "sha256:c15bfe2598c57c1176e86a1b5d56feffae7c95e930054c49eaa9124128a13c60")],
    answer: run_runner,
};

pub static ALL: &[&ScriptAnswer] = &[
    &PLATFORM,
    &AI_CUDA,
    &AI_METAL,
    &AI_SPEECH,
    &AI_LLM,
    &AI_MODELS_COMMON,
    &RUN_RUNNER,
];

fn var<'a>(e: &ScriptEnv<'a>, name: &str) -> Option<&'a str> {
    e.env.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

const CUDA_CHECK: &str = "cargo:rustc-check-cfg=cfg(makepad_ai_cuda_kernels)";
const CUDA_CFG: &str = "cargo:rustc-cfg=makepad_ai_cuda_kernels";
const METAL_ENV: &str = "cargo:rerun-if-env-changed=MAKEPAD_GGML_METAL_PRECOMPILE";

/// Only the CUDA package decides whether kernels are built. Its immediate
/// dependents consume the resulting Cargo links metadata.
fn cuda(e: &ScriptEnv) -> Result<Vec<String>, String> {
    let mut lines = vec![CUDA_CHECK.into(), "cargo:rerun-if-changed=build.rs".into()];
    if var(e, "CARGO_FEATURE_CUDA").is_some() {
        lines.push("cargo:rerun-if-env-changed=MAKEPAD_GGML_NO_CUDA".into());
        let disabled = var(e, "MAKEPAD_GGML_NO_CUDA").is_some_and(|v|
            matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"));
        if matches!(var(e, "CARGO_CFG_TARGET_OS"), Some("linux" | "windows")) && !disabled {
            lines.push(CUDA_CFG.into());
            lines.push("cargo:kernels=1".into());
        }
    }
    Ok(lines)
}

fn cuda_dependency(e: &ScriptEnv, lines: &mut Vec<String>) {
    lines.push(CUDA_CHECK.into());
    if var(e, "DEP_MAKEPAD_AI_CUDA_KERNELS") == Some("1") { lines.push(CUDA_CFG.into()); }
}

/// Both scripts under Relax request runtime shader compilation by embedding
/// an empty library. Keep an existing empty file's stamp for warm launches.
fn runtime_metallib(e: &ScriptEnv, shaders: &str, lines: &mut Vec<String>) -> Result<String, String> {
    if var(e, "RELAX_BUILD_SCRIPT").is_none() { return Err("Metal answer requires a Relax build".into()); }
    for file in ["ggml-metal.metal", "ggml-common.h", "ggml-metal-impl.h"] {
        lines.push(format!("cargo:rerun-if-changed={shaders}/{file}"));
    }
    let path = e.out_dir.join("ggml-default.metallib");
    if !std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() == 0) {
        std::fs::write(&path, []).map_err(|err| format!("{}: {err}", path.display()))?;
    }
    Ok(path.display().to_string())
}

fn metal(e: &ScriptEnv) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    let os = var(e, "CARGO_CFG_TARGET_OS").unwrap_or_default();
    if matches!(os, "macos" | "ios") { lines.push("cargo:rustc-link-lib=framework=Accelerate".into()); }
    lines.push(METAL_ENV.into());
    cuda_dependency(e, &mut lines);
    let manifest = var(e, "CARGO_MANIFEST_DIR").ok_or("missing Metal manifest directory")?;
    let shaders = format!("{manifest}/shaders/ggml");
    let library = if os == "macos" {
        let library = runtime_metallib(e, &shaders, &mut lines)?;
        lines.push(format!("cargo:shader_dir={shaders}"));
        library
    } else { "/dev/null".into() };
    lines.push(format!("cargo:rustc-env=MAKEPAD_METAL_SHADER_DIR={shaders}"));
    lines.push(format!("cargo:rustc-env=MAKEPAD_GGML_METAL_SHADER_DIR={shaders}"));
    lines.push(format!("cargo:rustc-env=MAKEPAD_METALLIB={library}"));
    lines.push(format!("cargo:rustc-env=MAKEPAD_GGML_METALLIB={library}"));
    if os == "macos" { lines.push(format!("cargo:metallib={library}")); }
    Ok(lines)
}

fn speech(e: &ScriptEnv) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    cuda_dependency(e, &mut lines);
    if var(e, "CARGO_CFG_TARGET_OS") == Some("macos") {
        lines.push(METAL_ENV.into());
        let manifest = var(e, "CARGO_MANIFEST_DIR").ok_or("missing speech manifest directory")?;
        let shaders = format!("{manifest}/src/whisper/metal/ggml");
        let library = runtime_metallib(e, &shaders, &mut lines)?;
        lines.push(format!("cargo:rustc-env=MAKEPAD_VOICE_GGML_METALLIB={library}"));
    }
    Ok(lines)
}

fn llm(e: &ScriptEnv) -> Result<Vec<String>, String> {
    let mut lines = vec!["cargo:rustc-check-cfg=cfg(makepad_llama_cuda_kernels)".into()];
    if matches!(var(e, "CARGO_CFG_TARGET_OS"), Some("linux" | "windows"))
        && var(e, "DEP_MAKEPAD_AI_CUDA_KERNELS") == Some("1")
    {
        lines.push("cargo:rustc-cfg=makepad_llama_cuda_kernels".into());
    }
    Ok(lines)
}

fn models_common(e: &ScriptEnv) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    cuda_dependency(e, &mut lines);
    Ok(lines)
}

fn run_runner(e: &ScriptEnv) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    let os = var(e, "CARGO_CFG_TARGET_OS").unwrap_or_default();
    if os == "windows" {
        if var(e, "CARGO_CFG_TARGET_ENV") == Some("msvc") {
            lines.push("cargo:rustc-link-arg-bins=/STACK:8388608".into());
        } else {
            lines.push("cargo:rustc-link-arg-bins=-Wl,--stack,8388608".into());
        }
    }
    if os == "linux" || os == "android" {
        lines.push("cargo:rustc-link-arg-bins=-Wl,--build-id=sha1".into());
    }
    lines.push("cargo:rerun-if-changed=build.rs".into());
    Ok(lines)
}

/// What makepad-platform's build.rs (platform/build.rs) gives the build, from the code build.rs
/// includes (platform/build_gen.rs), without running the script: its cfgs (`apple_sim` from the
/// target, the `lines` / `apple_bundle` words of the MAKEPAD_BUILD variable) and its two OUT_DIR
/// files, app_meta_gen.rs (the default bundle name and identifier, from the folder that holds the
/// target folder) and app_icon_gen.rs (the icons in that folder's resources/). Its link lines are
/// the host binary's: in this mode nothing is linked at run time. Its side effects (writing
/// makepad-platform.path, removing the target-folder Info.plist older builds wrote) are for cargo
/// runs only.
fn platform(e: &ScriptEnv) -> Result<Vec<String>, String> {
    let mut lines: Vec<_> = platform_gen::cfgs(var(e, "MAKEPAD_BUILD"), var(e, "CARGO_CFG_TARGET_OS").unwrap_or(""), e.target).into_iter().map(|c| format!("cargo:rustc-cfg={}", c)).collect();
    let icons = platform_gen::app_icon_gen(e.out_dir);
    if let Some(root) = e.out_dir.ancestors().nth(5) {
        lines.push(format!("cargo:rerun-if-changed={}", root.join("resources").display()));
    }
    for path in icons.files { lines.push(format!("cargo:rerun-if-changed={}", path.display())); }
    for (f, text) in [("app_meta_gen.rs", platform_gen::app_meta_gen(e.out_dir)), ("app_icon_gen.rs", icons.source)] {
        let path = e.out_dir.join(f);
        // unchanged files stay as they are (their stamps decide what is reparsed)
        if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
            std::fs::write(&path, text).map_err(|err| format!("{}: {}", path.display(), err))?;
        }
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::process::Command;

    #[test]
    fn ai_script_cuda_metadata_is_the_only_consumer_gate() {
        let run = |a: &ScriptAnswer, os: &str, extra: &[(&str, &str)]| {
            let mut env = vec![("CARGO_CFG_TARGET_OS".into(), os.to_string()), ("CARGO_MANIFEST_DIR".into(), "package".into())];
            env.extend(extra.iter().map(|&(k, v)| (k.into(), v.into())));
            (a.answer)(&ScriptEnv { env: &env, target: "", out_dir: Path::new(".") }).unwrap()
        };
        let feature = ("CARGO_FEATURE_CUDA", "1");
        let disabled = ("MAKEPAD_GGML_NO_CUDA", " Yes ");
        for (os, vars, enabled) in [("linux", vec![], false), ("linux", vec![feature], true),
            ("linux", vec![feature, disabled], false), ("windows", vec![feature], true), ("macos", vec![feature], false)] {
            let lines = run(&AI_CUDA, os, &vars);
            assert_eq!(lines.iter().any(|l| l == "cargo:rerun-if-env-changed=MAKEPAD_GGML_NO_CUDA"), vars.contains(&feature));
            assert_eq!(lines.iter().any(|l| l == CUDA_CFG), enabled);
            assert_eq!(lines.iter().any(|l| l == "cargo:kernels=1"), enabled);
        }
        for answer in [&AI_SPEECH, &AI_METAL, &AI_MODELS_COMMON] {
            let off = run(answer, "linux", &[feature]);
            assert!(!off.iter().any(|l| l == CUDA_CFG));
            let on = run(answer, "linux", &[("DEP_MAKEPAD_AI_CUDA_KERNELS", "1"), disabled]);
            assert!(on.iter().any(|l| l == CUDA_CFG));
        }
        assert!(run(&AI_LLM, "linux", &[("DEP_MAKEPAD_AI_CUDA_KERNELS", "1")]).iter().any(|l| l == "cargo:rustc-cfg=makepad_llama_cuda_kernels"));
        assert!(!run(&AI_LLM, "macos", &[("DEP_MAKEPAD_AI_CUDA_KERNELS", "1")]).iter().any(|l| l == "cargo:rustc-cfg=makepad_llama_cuda_kernels"));
        assert!(run(&RUN_RUNNER, "linux", &[]).iter().any(|l| l == "cargo:rustc-link-arg-bins=-Wl,--build-id=sha1"));
        assert!(run(&RUN_RUNNER, "windows", &[("CARGO_CFG_TARGET_ENV", "msvc")]).iter().any(|l| l == "cargo:rustc-link-arg-bins=/STACK:8388608"));
        assert!(run(&RUN_RUNNER, "windows", &[("CARGO_CFG_TARGET_ENV", "gnu")]).iter().any(|l| l == "cargo:rustc-link-arg-bins=-Wl,--stack,8388608"));
        assert!(!run(&RUN_RUNNER, "macos", &[]).iter().any(|l| l.starts_with("cargo:rustc-link-arg-bins=")));
    }

    #[test]
    fn ai_script_metal_tracks_shaders_and_embeds_runtime_libraries() {
        let root = std::env::temp_dir().join(format!("makepad-metal-answer-{}", std::process::id()));
        for (answer, subdir) in [(&AI_METAL, "shaders/ggml"), (&AI_SPEECH, "src/whisper/metal/ggml")] {
            let out = root.join(answer.package);
            std::fs::create_dir_all(&out).unwrap();
            let library = out.join("ggml-default.metallib");
            std::fs::write(&library, "old precompiled library").unwrap();
            let env = [("CARGO_CFG_TARGET_OS", "macos"), ("CARGO_MANIFEST_DIR", "package"),
                ("CARGO_FEATURE_METAL_PRECOMPILE", "1"), ("MAKEPAD_GGML_METAL_PRECOMPILE", "yes"),
                ("RELAX_BUILD_SCRIPT", "1")].map(|(k, v)| (k.to_string(), v.to_string()));
            let e = ScriptEnv { env: &env, target: "aarch64-apple-darwin", out_dir: &out };
            let lines = (answer.answer)(&e).unwrap();
            assert!(std::fs::read(&library).unwrap().is_empty());
            let stamp = std::fs::metadata(&library).unwrap().modified().unwrap();
            assert_eq!((answer.answer)(&e).unwrap(), lines);
            assert_eq!(std::fs::metadata(&library).unwrap().modified().unwrap(), stamp);
            assert!(lines.iter().any(|l| l == METAL_ENV));
            for f in ["ggml-metal.metal", "ggml-common.h", "ggml-metal-impl.h"] {
                assert!(lines.contains(&format!("cargo:rerun-if-changed=package/{subdir}/{f}")));
            }
            if answer.package == AI_METAL.package {
                assert!(lines.iter().any(|l| l == "cargo:rustc-link-lib=framework=Accelerate"));
                assert!(lines.contains(&format!("cargo:shader_dir=package/{subdir}")));
                assert!(lines.contains(&format!("cargo:metallib={}", library.display())));
                for prefix in ["MAKEPAD", "MAKEPAD_GGML"] {
                    assert!(lines.contains(&format!("cargo:rustc-env={prefix}_METAL_SHADER_DIR=package/{subdir}")));
                    assert!(lines.contains(&format!("cargo:rustc-env={prefix}_METALLIB={}", library.display())));
                }
            } else {
                assert!(lines.contains(&format!("cargo:rustc-env=MAKEPAD_VOICE_GGML_METALLIB={}", library.display())));
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    /// platform/build.rs, compiled and run for real, writes the bytes the makepad host answers with
    /// natively (`PLATFORM`; both call platform/build_gen.rs): app_meta_gen.rs, app_icon_gen.rs and
    /// the cfg lines.
    /// The script is this crate's build input, not a file read beside its sources: under the JIT
    /// those are a virtual tree, and rustc, another process, reads only files on disk.
    #[test]
    fn native_answer_is_byte_identical_to_the_build_script() {
        let tmp = std::env::temp_dir().join(format!("relax-platform-script-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let platform = tmp.join("platform");
        std::fs::create_dir_all(&platform).unwrap();
        std::fs::write(platform.join("build.rs"), include_str!("../../../platform/build.rs")).unwrap();
        std::fs::write(platform.join("build_gen.rs"), include_str!("../../../platform/build_gen.rs")).unwrap();
        let root = tmp.join("some app");
        std::fs::create_dir_all(root.join("resources")).unwrap();
        std::fs::write(root.join("resources/icon_64.png"), b"png").unwrap();
        std::fs::write(root.join("resources/icon.ico"), b"ico").unwrap();
        let out = root.join("target/release/build/makepad-platform-0123456789abcdef/out");
        std::fs::create_dir_all(&out).unwrap();
        let exe = tmp.join("build-script");
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
        let built = Command::new(rustc).args(["--edition", "2021", "-o"]).arg(&exe).arg(platform.join("build.rs")).output().expect("rustc");
        assert!(built.status.success(), "{}", String::from_utf8_lossy(&built.stderr));
        for (os, target, makepad_build) in [("linux", "x86_64-unknown-linux-gnu", None), ("ios", "aarch64-apple-ios-sim", Some("lines+apple_bundle,other"))] {
            let mut cmd = Command::new(&exe);
            cmd.current_dir(&platform).env_clear().env("OUT_DIR", &out).env("CARGO_CFG_TARGET_OS", os).env("TARGET", target);
            if let Some(b) = makepad_build { cmd.env("MAKEPAD_BUILD", b); }
            let ran = cmd.output().expect("build script");
            assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
            let said: Vec<String> = String::from_utf8_lossy(&ran.stdout).lines().filter_map(|l| l.strip_prefix("cargo:rustc-cfg=")).map(str::to_string).collect();
            let native: Vec<String> = platform_gen::cfgs(makepad_build, os, target).into_iter().map(str::to_string).collect();
            assert_eq!(said, native, "{os}");
            assert_eq!(std::fs::read_to_string(out.join("app_meta_gen.rs")).unwrap(), platform_gen::app_meta_gen(&out));
            assert_eq!(std::fs::read_to_string(out.join("app_icon_gen.rs")).unwrap(), platform_gen::app_icon_gen(&out).source);
        }
        assert!(platform_gen::app_meta_gen(&out).contains("\"Some app\""));
        assert!(platform_gen::app_icon_gen(&out).source.contains("icon_64.png"));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
