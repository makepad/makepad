//! Read-only inspection of the Relax O4 cache and its O3 suggestions.
#![forbid(unsafe_code)]

use relax_compiler::superopt::{rules::{self, quote}, HardCache};
use relax_runner::HelpLine::{Blank, Text, Usage};

const USAGE: &str = "makepad superopt status|list|lessons|rules|graduate [--dir <path>] [--json]";

pub const COMMAND: relax_runner::HostCommand = relax_runner::HostCommand {
    name: "superopt",
    row: ("superopt <command>", "Inspect verified O4 kernels and O3 suggestions"),
    title: "inspect the Relax superoptimiser",
    page: &[
        Blank, Usage(USAGE), Blank,
        Text("status summarizes the cache. list shows kernels. lessons ranks recurring bottlenecks."),
        Text("rules shows verified rewrites. graduate prints Rust match arms for manual review."),
        Text("The default directory is RELAX_SUPEROPT_DIR or ~/.makepad/relax/superopt."),
        Text("O4 is opt-in: runs link its kernels only with RELAX_SUPEROPT=lookup (bg also searches)."),
    ],
    main,
};

fn main(args: &[String]) -> i32 {
    match render(args) {
        Ok(s) => { println!("{s}"); 0 }
        Err(e) => { eprintln!("{e}"); 2 }
    }
}

// Calendar date in UTC. Count March-based years in 400-year cycles.
fn date(seconds: u64) -> String {
    let days = seconds / 86400 + 719468;
    let d = days % 146097;
    let y = (d - d / 1460 + d / 36524 - d / 146096) / 365;
    let day = d - (365 * y + y / 4 - y / 100);
    let month = (5 * day + 2) / 153;
    let dd = day - (153 * month + 2) / 5 + 1;
    let mm = (month + 2) % 12 + 1;
    let yyyy = days / 146097 * 400 + y + u64::from(mm <= 2);
    format!("{yyyy:04}-{mm:02}-{dd:02}")
}

fn render(args: &[String]) -> Result<String, &'static str> {
    let mut args = args.iter().map(String::as_str);
    let command = args.next().ok_or(USAGE)?;
    let mut dir = None;
    let mut json = false;
    while let Some(arg) = args.next() {
        match arg {
            "--dir" if dir.is_none() => dir = Some(args.next().filter(|s| !s.is_empty() && !s.starts_with("--")).ok_or(USAGE)?),
            "--json" => json = true,
            _ => return Err(USAGE),
        }
    }
    let cache = match dir {
        Some(dir) => HardCache::open(dir, None),
        None => HardCache::from_env().ok_or("makepad superopt needs --dir or a home directory")?,
    };
    let dir = cache.dir();
    let mut rows = Vec::new();
    match command {
        "status" | "list" => {
            let mut top = 0.0f64;
            let mut count = 0;
            for (key, _) in cache.list() {
                let Some(e) = cache.get(key) else { continue };
                let p = e.provenance;
                if !p.speedup_x.is_finite() { continue; }
                count += 1;
                top = top.max(p.speedup_x);
                if command == "list" {
                    let verified = date(p.created_unix_secs);
                    rows.push(if json {
                        format!(r#"{{"key":"{}","fn_name":{},"arch":{},"speedup_x":{},"model":{},"verified":"{verified}"}}"#,
                            key.hex(), quote(&e.fn_name), quote(&e.arch), p.speedup_x, quote(&p.model))
                    } else {
                        format!("{verified}  {}  {:.3}x  {}  {}", e.arch, p.speedup_x, e.fn_name, p.model)
                    });
                }
            }
            if command == "status" {
                let rules = rules::load_rules(dir).len();
                let lessons = rules::load_lessons(dir).len();
                let bytes: u64 = ["v1", "v1/link", "lessons", "rules/verified"].iter()
                    .flat_map(|d| std::fs::read_dir(dir.join(d)).into_iter().flatten().flatten())
                    .filter_map(|e| e.metadata().ok()).filter(|m| m.is_file()).map(|m| m.len()).sum();
                return Ok(if json {
                    format!(r#"{{"kernels":{count},"rules":{rules},"lessons":{lessons},"bytes":{bytes},"top_speedup_x":{top}}}"#)
                } else {
                    format!("{count} kernels, {rules} verified rules, {lessons} lessons, {bytes} local bytes, top speedup {top:.3}x")
                });
            }
        }
        "lessons" => for l in rules::load_lessons(dir) {
            rows.push(if json { l.json() } else {
                format!("{} ({})  impact {:.2}  {} occurrences, mean {:.3}x, peak {:.3}x{}\n{}  {}\n{}\n{}\n{}",
                    l.kind, l.arch, l.impact(), l.occurrences, l.verified_speedup_x, l.max_speedup_x,
                    if l.graduated { "  graduated" } else { "" }, l.fn_name, l.rir_signature, l.o3_bottleneck, l.transform, l.minimal_rust_repro)
            });
        },
        "rules" | "graduate" => for r in rules::load_rules(dir) {
            rows.push(match (command, json) {
                ("graduate", true) => format!(r#"{{"name":{},"rust":{}}}"#, quote(&r.name), quote(&r.emit_rust_match_arm())),
                ("graduate", false) => r.emit_rust_match_arm(),
                (_, true) => r.json(),
                (_, false) => format!("{} ({})  {:.3}x  {} -> {}  {}", r.name, r.arch, r.verified_speedup_x, r.pattern, r.replace, r.guards.join(", ")),
            });
        },
        _ => return Err(USAGE),
    }
    Ok(if json { format!("[{}]", rows.join(",")) } else { rows.join("\n") })
}

#[cfg(test)]
mod tests {
    use super::*;
    use relax_compiler::superopt::{compute_superopt_key, FloatPolicy, HardCacheEntry, SuperoptProvenance, VerifyLevel, hard_cache::ENTRY_VERSION};

    #[test]
    fn inspect_and_graduate_verified_entries() {
        let dir = std::env::temp_dir().join(format!("superopt-cmd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let show = |cmd: &str, json: bool| {
            let mut args = vec![cmd.to_owned(), "--dir".to_owned(), dir.to_string_lossy().to_string()];
            if json { args.push("--json".into()); }
            render(&args).unwrap()
        };
        assert_eq!(show("lessons", true), "[]");
        assert!(!dir.exists());
        let policy = FloatPolicy::ExactIeee;
        let entry = HardCacheEntry {
            version: ENTRY_VERSION, key: compute_superopt_key("sum", 1, 2, "aarch64", "", policy),
            fn_name: "sum".into(), orig_source_hash: 1, abi_sig_hash: 2, arch: "aarch64".into(), key_features: String::new(),
            required_features: vec![], asm_source: "ret\n".into(), allowed_syms: vec![],
            provenance: SuperoptProvenance {
                model: "test".into(), created_unix_secs: 1_700_000_000, baseline_ns: 10.0, opt_ns: 5.0,
                speedup_x: 2.0, verify_cases: 12, verify_seed: 1, pgo_calls: 5, float_policy: policy, verify_level: VerifyLevel::FuzzOnly,
            },
        };
        HardCache::open(&dir, None).put(&entry).unwrap();
        rules::record_verified(&dir, r#"```asm
ret
```
```json
{"rules":[{"kind":"rir_peephole","name":"zero_add","arch":"aarch64","match":"(add ?a (const 0))","replace":"?a","guards":[],"float_policy":"exact"}],
 "lessons":[{"kind":"unroll","arch":"aarch64","o3_bottleneck":"loop","transform":"unroll","rir_signature":"sum","minimal_rust_repro":"fn sum() {}"}]}
```"#, &entry);
        for (cmd, plain, field) in [
            ("status", "1 kernels, 1 verified rules, 1 lessons", "\"top_speedup_x\":2"),
            ("list", "2023-11-14  aarch64  2.000x  sum  test", "\"model\":\"test\""),
            ("rules", "zero_add", "\"match\""),
            ("lessons", "fn sum() {}", "\"occurrences\":1"),
            ("graduate", "Inst::IBin", "\"rust\""),
        ] {
            let output = show(cmd, false);
            assert!(output.contains(plain), "{cmd} {output}");
            let output = show(cmd, true);
            assert!(output.contains(field), "{cmd} {output}");
        }
        std::fs::remove_dir_all(dir).unwrap();
        assert!(render(&["status".into(), "--dir".into()]).is_err());
    }
}
