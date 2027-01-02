//! Makepad's answers to its build scripts (relax-front unitgraph.rs `ScriptAnswer`), registered by
//! the makepad host (lib.rs HOST): the bare `relax` runs these scripts as programs.
#[path = "../../../platform/build_gen.rs"]
#[allow(dead_code)]
mod platform_gen;

use relax_compiler::unitgraph::{self_stamp, write_answer_file, ScriptAnswer, ScriptEnv};
use std::path::Path;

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
    package: "makepad-ai-common",
    sources: &[("build.rs", "sha256:a62b4a726ad20b696cfe66c515349504befcc3e0fad83f9a1447549e22397e93")],
    answer: models_common,
};

pub static RUN_RUNNER: ScriptAnswer = ScriptAnswer {
    package: "relax-runner",
    sources: &[("build.rs", "sha256:c15bfe2598c57c1176e86a1b5d56feffae7c95e930054c49eaa9124128a13c60")],
    answer: run_runner,
};

/// The native macro sets' scripts: the linked set gives the rows and the generator, so both the
/// script and the generator's sources must read as the ones it was built with. self_stamp.rs writes
/// the stamp these answers make themselves.
pub static NATIVE_MACROS: ScriptAnswer = ScriptAnswer {
    package: "relax-native-macros",
    sources: &[
        ("build.rs", include_str!("../../../libs/relax/native_macros/build.rs")),
        ("gen.rs", include_str!("../../../libs/relax/native_macros/gen.rs")),
        ("src/native_cfg.rs", include_str!("../../../libs/relax/native_macros/src/native_cfg.rs")),
        ("../build_sources.rs", include_str!("../../../libs/relax/build_sources.rs")),
        ("../base/src/toml/parser.rs", include_str!("../../../libs/relax/base/src/toml/parser.rs")),
        ("../self_stamp.rs", SELF_STAMP),
    ],
    answer: |e| native_macros(e, "relax-native-macros", &relax_native_macros::BASE),
};

pub static RUN_NATIVE_MACROS: ScriptAnswer = ScriptAnswer {
    package: "makepad-run-native-macros",
    sources: &[
        ("build.rs", include_str!("../native_macros/build.rs")),
        ("../../../libs/relax/native_macros/gen.rs", include_str!("../../../libs/relax/native_macros/gen.rs")),
        ("../../../libs/relax/native_macros/src/native_cfg.rs", include_str!("../../../libs/relax/native_macros/src/native_cfg.rs")),
        ("../../../libs/relax/build_sources.rs", include_str!("../../../libs/relax/build_sources.rs")),
        ("../../../libs/relax/base/src/toml/parser.rs", include_str!("../../../libs/relax/base/src/toml/parser.rs")),
        ("../../../libs/relax/self_stamp.rs", SELF_STAMP),
    ],
    answer: |e| native_macros(e, "makepad-run-native-macros", &makepad_run_native_macros::SET),
};

const SELF_STAMP: &str = "sha256:2abdccf7bef2ad9cf1eec48ad9909110ea60a9cb2692444e8449220f01e57016";

pub static ALL: &[&ScriptAnswer] = &[
    &PLATFORM,
    &AI_CUDA,
    &AI_METAL,
    &AI_SPEECH,
    &AI_LLM,
    &AI_MODELS_COMMON,
    &RUN_RUNNER,
    &NATIVE_MACROS,
    &RUN_NATIVE_MACROS,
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

/// The script's files, from the set's own generator. The stamp alone differs from the script's: it
/// holds the macro sources and the generator, as the codegen identity needs, and no compiler,
/// flags or paths, so a device and a host that build one tree agree on it.
fn native_macros(e: &ScriptEnv, package: &str, set: &relax_native_macros::Set) -> Result<Vec<String>, String> {
    let manifest = var(e, "CARGO_MANIFEST_DIR").ok_or("missing native macros manifest directory")?;
    let relax_native_macros::Generated { files, stamped, mut lines } = set.generate(Path::new(manifest))?;
    let features = e.env.iter().filter(|(k, _)| k.starts_with("CARGO_FEATURE_")).map(|(k, _)| k.clone()).collect();
    let stamp = self_stamp(package, features, &stamped);
    let out = (e.source_out_dir)(stamp as u64);
    for (name, text) in &files { write_answer_file(&out.join(name), text)?; }
    write_answer_file(&out.join("src_stamp.rs"), &format!("/// This crate's source stamp (libs/relax/self_stamp.rs).\npub const SRC_STAMP: u128 = 0x{stamp:032x};\n"))?;
    lines.push(format!("cargo:rustc-env=RELAX_SRC_STAMP={stamp:032x}"));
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
    use relax_compiler::unitgraph::{self, GraphUnit, Units};
    use std::process::Command;

    #[test]
    fn ai_script_cuda_metadata_is_the_only_consumer_gate() {
        let run = |a: &ScriptAnswer, os: &str, extra: &[(&str, &str)]| {
            let mut env = vec![("CARGO_CFG_TARGET_OS".into(), os.to_string()), ("CARGO_MANIFEST_DIR".into(), "package".into())];
            env.extend(extra.iter().map(|&(k, v)| (k.into(), v.into())));
            (a.answer)(&ScriptEnv { env: &env, target: "", out_dir: Path::new("."), source_out_dir: &|_| ".".into() }).unwrap()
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
            let e = ScriptEnv { env: &env, target: "aarch64-apple-darwin", out_dir: &out, source_out_dir: &|_| out.clone() };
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

    /// Both sets' build scripts, compiled and run for real in a copy of the tree, write the files
    /// their answers write and watch the same packages. The stamps differ in value alone, and the
    /// answer's follows the macro sources. A changed script or generator is not answered.
    #[test]
    fn native_macro_answers_are_byte_identical_to_the_build_scripts() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap();
        let tmp = std::env::temp_dir().join(format!("relax-native-macro-scripts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let tmp = tmp.canonicalize().unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }
        let _cleanup = Cleanup(tmp.clone());
        let copy = |rel: &Path| {
            let to = tmp.join(rel);
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::write(&to, std::fs::read(root.join(rel)).unwrap_or_else(|e| panic!("{}: {e}", rel.display()))).unwrap();
        };
        let sets = [(&NATIVE_MACROS, "libs/relax/native_macros", &relax_native_macros::BASE), (&RUN_NATIVE_MACROS, "tools/run/native_macros", &makepad_run_native_macros::SET)];
        for (answer, dir, set) in sets {
            for file in answer.sources.iter().map(|(f, _)| *f).chain(["Cargo.toml", "src/lib.rs"]) { copy(&Path::new(dir).join(file)); }
            for (package, file) in set.packages.iter().flat_map(|p| p.files.iter().map(move |(f, _)| (p, f))) { copy(&Path::new(dir).join(package.dir).join(file)); }
        }
        for file in ["libs/relax/base/src/sha256.rs", "libs/relax/base/src/srchash.rs", "libs/relax/print_direct.rs"] { copy(Path::new(file)); }
        for entry in std::fs::read_dir(root.join("libs/relax/lex/src")).unwrap() { copy(&Path::new("libs/relax/lex/src").join(entry.unwrap().file_name())); }

        let rustc = |args: &[&str], source: &str| {
            let built = Command::new(std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into())).current_dir(&tmp).env("RELAX_SRC_STAMP", "0".repeat(32))
                .args(["--edition", "2021", "--cap-lints", "allow", "-C", "debuginfo=0", "-L", "."]).args(args).arg(source).output().expect("rustc");
            assert!(built.status.success(), "{source}: {}", String::from_utf8_lossy(&built.stderr));
        };
        rustc(&["--crate-type", "rlib", "--crate-name", "makepad_thread_local"], "libs/thread_local/src/lib.rs");
        rustc(&["--crate-type", "rlib", "--crate-name", "relax_lex", "--extern", "makepad_thread_local"], "libs/relax/lex/src/lib.rs");
        for (answer, dir, _) in sets {
            let manifest = tmp.join(dir);
            let [script_out, answer_out] = ["script", "answer"].map(|n| tmp.join(n).join(answer.package));
            std::fs::create_dir_all(&script_out).unwrap();
            let exe = tmp.join(format!("run-{}", answer.package));
            rustc(&["--crate-name", "build_script_build", "--extern", "relax_lex", "-o", exe.to_str().unwrap()], manifest.join("build.rs").to_str().unwrap());
            let ran = Command::new(&exe).current_dir(&manifest).env("OUT_DIR", &script_out).env("CARGO_MANIFEST_DIR", &manifest).env("CARGO_PKG_NAME", answer.package).output().expect("build script");
            assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
            let env = [("CARGO_MANIFEST_DIR".to_string(), manifest.display().to_string())];
            let run = || (answer.answer)(&ScriptEnv { env: &env, target: "", out_dir: Path::new("unused"), source_out_dir: &|_| answer_out.clone() }).unwrap();
            let mut lines = run();
            for file in ["sources.rs", "bindings.rs"] {
                assert!(std::fs::read(script_out.join(file)).unwrap() == std::fs::read(answer_out.join(file)).unwrap(), "{}: {file} differs", answer.package);
            }
            let stamp = |out: &Path| {
                let text = std::fs::read_to_string(out.join("src_stamp.rs")).unwrap();
                let (head, value) = text.split_once("0x").unwrap();
                let (value, tail) = value.split_at(32);
                assert!(value.bytes().all(|b| b.is_ascii_hexdigit()), "{text}");
                (format!("{head}{tail}"), value.to_string())
            };
            let (shape, value) = stamp(&answer_out);
            assert_eq!(shape, stamp(&script_out).0);
            assert_eq!(lines.pop().unwrap(), format!("cargo:rustc-env=RELAX_SRC_STAMP={value}"));
            let said = String::from_utf8(ran.stdout).unwrap();
            assert!(!lines.is_empty() && said.ends_with(&format!("{}\n", lines.join("\n"))), "{said}");
            let written = std::fs::metadata(answer_out.join("sources.rs")).unwrap().modified().unwrap();
            run();
            assert_eq!(stamp(&answer_out).1, value, "one tree, one stamp");
            assert_eq!(std::fs::metadata(answer_out.join("sources.rs")).unwrap().modified().unwrap(), written);
        }

        // a tree on no disk, as MakepadOS's /src: its own paths, the same files and stamp
        let mount = "/relax-native-macro-scripts";
        relax_compiler::vfs::mount_folder(mount, &tmp);
        for (_, dir, set) in sets {
            let (disk, mounted) = (set.generate(&tmp.join(dir)).unwrap(), set.generate(&Path::new(mount).join(dir)).unwrap());
            assert!(disk.stamped == mounted.stamped);
            if cfg!(unix) {
                let at_mount = |text: &str| text.replace(tmp.to_str().unwrap(), mount);
                assert_eq!(disk.files.map(|(name, text)| (name, at_mount(&text))), mounted.files);
                assert_eq!(disk.lines.iter().map(|l| at_mount(l)).collect::<Vec<_>>(), mounted.lines);
            }
        }

        // both scripts are answered in a graph, each until it or its generator changes
        let units = sets.iter().enumerate().flat_map(|(i, (answer, dir, _))| {
            let dir = relax_compiler::vfs::normalize_path(&tmp.join(dir).to_string_lossy());
            let unit = |kind: &str, mode: &str, file: &str, deps: Vec<usize>| GraphUnit {
                pkg_id: format!("path+file://{dir}#{}@0.1.0", answer.package), src_path: format!("{dir}/{file}"), name: answer.package.replace('-', "_"),
                kind: vec![kind.into()], mode: mode.into(), edition: "2021".into(), deps: deps.into_iter().map(|d| (d, String::new())).collect(), ..Default::default() };
            [unit("lib", "build", "src/lib.rs", vec![3 * i + 1]), unit("custom-build", "run-custom-build", "build.rs", vec![3 * i + 2]), unit("custom-build", "build", "build.rs", vec![])]
        }).collect();
        unitgraph::register_script_answer(&NATIVE_MACROS);
        unitgraph::register_script_answer(&RUN_NATIVE_MACROS);
        let g = unitgraph::load(&Units { units, roots: vec![0, 3], ..Default::default() }, true, false).unwrap();
        let answered = || g.build_scripts.iter().map(|bs| (g.pkg[bs.krate].1.as_str(), g.answered(bs))).collect::<Vec<_>>();
        let (base, run) = (NATIVE_MACROS.package, RUN_NATIVE_MACROS.package);
        assert_eq!(answered(), [(base, true), (run, true)]);
        let edited = |file: &str, expected: [bool; 2]| {
            let (path, text) = (tmp.join(file), std::fs::read_to_string(tmp.join(file)).unwrap());
            std::fs::write(&path, format!("{text}\n// edited")).unwrap();
            assert_eq!(answered(), [(base, expected[0]), (run, expected[1])], "{file}");
            std::fs::write(&path, text).unwrap();
        };
        edited("libs/relax/native_macros/build.rs", [false, true]);
        edited("tools/run/native_macros/build.rs", [true, false]);
        for shared in ["libs/relax/native_macros/gen.rs", "libs/relax/self_stamp.rs"] { edited(shared, [false, false]); }

        // the codegen identity holds Makepad's stamp: an edited derive gives another
        let derive = tmp.join("platform/script/derive_impl/src/lib.rs");
        let generated = |set: &relax_native_macros::Set, dir: &str| self_stamp("p", vec![], &set.generate(&tmp.join(dir)).unwrap().stamped);
        let before = sets.map(|(_, dir, set)| generated(set, dir));
        std::fs::write(&derive, format!("{}\n// edited", std::fs::read_to_string(&derive).unwrap())).unwrap();
        let after = sets.map(|(_, dir, set)| generated(set, dir));
        assert!(after[0] == before[0] && after[1] != before[1]);
    }

    #[test]
    fn every_script_answer_matches_its_workspace_package_and_sources() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap();
        let dirs = [
            ("makepad-platform", "platform"),
            ("makepad-ai-cuda", "libs/ai/cuda"),
            ("makepad-ai-metal", "libs/ai/metal"),
            ("makepad-ai-speech", "libs/ai/models/speech"),
            ("makepad-ai-llm", "libs/ai/llm"),
            ("makepad-ai-common", "libs/ai/models/common"),
            ("relax-runner", "tools/run/runner"),
            ("relax-native-macros", "libs/relax/native_macros"),
            ("makepad-run-native-macros", "tools/run/native_macros"),
        ];
        assert_eq!(ALL.len(), dirs.len());
        for (answer, (expected_pkg, rel)) in ALL.iter().zip(dirs) {
            assert_eq!(answer.package, expected_pkg);
            let dir = root.join(rel);
            let manifest = std::fs::read_to_string(dir.join("Cargo.toml")).unwrap();
            let declared = format!("name = \"{expected_pkg}\"");
            let in_package = manifest.lines().map(str::trim).skip_while(|&l| l != "[package]").skip(1)
                .take_while(|l| !l.starts_with('[')).any(|l| l == declared);
            assert!(in_package, "{rel}/Cargo.toml [package] missing {declared}");
            for (file, expected) in answer.sources {
                let bytes = std::fs::read(dir.join(file)).unwrap();
                if let Some(digest) = expected.strip_prefix("sha256:") {
                    assert_eq!(relax_compiler::sha256::sha256_hex(&bytes), digest, "{rel}/{file}");
                } else {
                    assert_eq!(bytes, expected.as_bytes(), "{rel}/{file}");
                }
            }
        }
    }
}
