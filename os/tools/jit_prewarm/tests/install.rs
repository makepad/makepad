#![forbid(unsafe_code)]
use std::fs;
use std::process::Command;

/// The installer carries only the code pool and CodeDB: the retired baseline seed modes are
/// refused before anything is resolved or written.
#[test]
fn retired_seed_modes_write_nothing() {
    let dir = std::env::temp_dir().join(format!("jit-prewarm-test-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let base = ["--target", "aarch64-linux-llsc", "--app", "wm", "--git-pack", "git.pack"];
    let retired: [&[&str]; 3] = [
        &["--out", "jit-cache.pack", "--", "--manifest-path", "Cargo.toml", "--lib"],
        &["--out-seed", "wm.seed", "--lz4", "--", "makepad-app-wm"],
        &["--reachable", "--out", "jit-cache.pack", "--", "makepad-app-wm"],
    ];
    let mut outputs = Vec::new();
    for args in retired {
        let result = Command::new(env!("CARGO_BIN_EXE_jit-prewarm")).current_dir(&dir).env_remove("RELAX_LOADER")
            .args(base).args(args).output().unwrap();
        outputs.push((result.status.success(), String::from_utf8_lossy(&result.stderr).into_owned()));
    }
    let written: Vec<_> = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
    fs::remove_dir_all(&dir).unwrap();
    for (ok, stderr) in outputs {
        assert!(!ok && stderr.contains("--jit-elf FILE"), "{stderr}");
    }
    assert!(written.is_empty(), "{written:?}");
}
