//! Standalone pure-Rust JS interpreter benchmark harness (`jsbench`).

pub mod cases;
mod code_cache;
mod parse;
mod three;

use crate::bytecode::JsBudget;
use crate::object::{JsObject, ObjectKind};
use crate::value::JsValue;
use crate::JsRuntime;
use std::collections::HashMap;
use std::time::Instant;

pub struct BenchCase {
    pub name: &'static str,
    pub category: &'static str,
    pub setup: &'static str,
    pub body: &'static str,
    pub ops_per_run: u64,
    pub expected_checksum: i64,
}

#[derive(Clone, Debug)]
pub struct BenchSample {
    pub name: &'static str,
    pub median_us: u64,
    pub min_us: u64,
    pub p95_us: u64,
    pub mops_per_sec: f64,
    pub heap_objects_delta: isize,
    pub gc_runs_delta: u64,
    pub gc_pause_us: Option<(u64, u64)>,
}

#[derive(Clone, Debug)]
struct SavedSample {
    name: String,
    median_us: u64,
    min_us: u64,
    p95_us: u64,
    mops_per_sec: f64,
    heap_objects_delta: isize,
    gc_runs_delta: u64,
}

pub fn bench_budget() -> JsBudget {
    JsBudget {
        ops_remaining: 500_000_000,
        max_run_time: None,
        max_call_depth: 4096,
        max_heap_bytes: 512 << 20,
        max_regex_steps: 50_000_000,
        enable_shared_array_buffer: true,
        ..JsBudget::default()
    }
}

fn value_to_i64(v: JsValue) -> Result<i64, String> {
    if let Some(i) = v.as_int() {
        return Ok(i as i64);
    }
    if let Some(n) = v.as_number() {
        if n.is_finite() {
            return Ok(n as i64);
        }
    }
    Err(format!("expected finite numeric checksum, got {v:?}"))
}

fn run_once_realm_boot(case: &BenchCase) -> Result<(i64, isize, u64), String> {
    let mut sum = 0i64;
    let mut last_objs = 0isize;
    let mut gc_runs = 0u64;
    for _ in 0..case.ops_per_run {
        let mut rt = JsRuntime::new();
        let val = rt.eval(case.body, case.name).map_err(|e| rt.describe_exception(&e))?;
        sum += value_to_i64(val)?;
        let st = rt.heap_stats();
        last_objs = st.objects as isize;
        gc_runs += st.gc_runs;
    }
    Ok((sum, last_objs, gc_runs))
}

fn run_body(rt: &mut JsRuntime, case: &BenchCase) -> Result<JsValue, crate::JsException> {
    if case.name == three::FRAMES {
        let frame = rt.get_global(case.body).as_obj().expect("frame function");
        let mut sum = 0.0;
        for f in 0..120 {
            let v = rt.call_function(frame, JsValue::UNDEFINED, &[JsValue::from_i32(f)], None)?;
            sum += v.as_number().unwrap_or(f64::NAN);
            rt.run_microtasks(None)?;
        }
        Ok(JsValue::number(sum))
    } else {
        rt.eval(case.body, case.name)
    }
}

pub fn run_case(
    case: &BenchCase,
    warmup: usize,
    iters: usize,
    check_checksum: bool,
) -> Result<(BenchSample, i64), String> {
    let mut times_us = Vec::with_capacity(iters);
    let mut last_checksum = 0i64;
    let mut obj_delta = 0isize;
    let mut gc_delta = 0u64;
    let mut gc_pause_us = None;

    if case.name == "realm_boot" {
        for _ in 0..warmup {
            let (chk, _, _) = run_once_realm_boot(case)?;
            if check_checksum && chk != case.expected_checksum {
                return Err(format!(
                    "{}: checksum mismatch: got {chk}, expected {}",
                    case.name, case.expected_checksum
                ));
            }
        }
        for _ in 0..iters {
            let t0 = Instant::now();
            let (chk, objs, gcs) = run_once_realm_boot(case)?;
            let us = t0.elapsed().as_micros().max(1) as u64;
            if check_checksum && chk != case.expected_checksum {
                return Err(format!(
                    "{}: checksum mismatch: got {chk}, expected {}",
                    case.name, case.expected_checksum
                ));
            }
            last_checksum = chk;
            obj_delta = objs;
            gc_delta = gcs;
            times_us.push(us);
        }
    } else {
        let mut rt = JsRuntime::with_budget(bench_budget());
        if !case.setup.is_empty() {
            rt.eval(case.setup, case.name).map_err(|e| format!("{}: setup failed: {}", case.name, rt.describe_exception(&e)))?;
        }
        for _ in 0..warmup {
            let val = run_body(&mut rt, case).map_err(|e| format!("{}: warmup failed: {}", case.name, rt.describe_exception(&e)))?;
            let chk = value_to_i64(val)?;
            if check_checksum && chk != case.expected_checksum {
                return Err(format!(
                    "{}: checksum mismatch: got {chk}, expected {}",
                    case.name, case.expected_checksum
                ));
            }
        }
        if case.name == three::FRAMES { rt.vm.gc_pauses = Some(Vec::new()); }
        for _ in 0..iters {
            let before = rt.heap_stats();
            let t0 = Instant::now();
            let val = run_body(&mut rt, case).map_err(|e| format!("{}: run failed: {}", case.name, rt.describe_exception(&e)))?;
            let us = t0.elapsed().as_micros().max(1) as u64;
            let after = rt.heap_stats();
            let chk = value_to_i64(val)?;
            if check_checksum && chk != case.expected_checksum {
                return Err(format!(
                    "{}: checksum mismatch: got {chk}, expected {}",
                    case.name, case.expected_checksum
                ));
            }
            last_checksum = chk;
            obj_delta = after.objects as isize - before.objects as isize;
            gc_delta = after.gc_runs.saturating_sub(before.gc_runs);
            times_us.push(us);
        }
        if let Some(mut pauses) = rt.vm.gc_pauses.take() {
            if pauses.is_empty() { return Err(format!("{}: no collections observed", case.name)); }
            pauses.sort_unstable();
            let p99 = (pauses.len() * 99).div_ceil(100) - 1;
            gc_pause_us = Some((pauses[p99].as_micros() as u64, pauses[pauses.len() - 1].as_micros() as u64));
        }
    }

    times_us.sort_unstable();
    let min_us = times_us[0];
    let median_us = times_us[times_us.len() / 2];
    let p95_idx = ((times_us.len() * 95).div_ceil(100)).saturating_sub(1).min(times_us.len() - 1);
    let p95_us = times_us[p95_idx];
    let mops_per_sec = case.ops_per_run as f64 / median_us as f64;
    Ok((
        BenchSample {
            name: case.name,
            median_us,
            min_us,
            p95_us,
            mops_per_sec,
            heap_objects_delta: obj_delta,
            gc_runs_delta: gc_delta,
            gc_pause_us,
        },
        last_checksum,
    ))
}

fn samples_to_json(samples: &[BenchSample]) -> String {
    let mut out = String::new();
    out.push_str("{\n");
    out.push_str(&format!("  \"size_of_js_object\": {},\n", std::mem::size_of::<JsObject>()));
    out.push_str(&format!("  \"size_of_option_js_object\": {},\n", std::mem::size_of::<Option<JsObject>>()));
    out.push_str(&format!("  \"size_of_object_kind\": {},\n", std::mem::size_of::<ObjectKind>()));
    out.push_str(&format!("  \"size_of_js_value\": {},\n", std::mem::size_of::<JsValue>()));
    out.push_str("  \"benchmarks\": [\n");
    for (i, s) in samples.iter().enumerate() {
        let pauses = s.gc_pause_us.map(|(p99, max)| format!(",\"gc_pause_p99_us\":{p99},\"gc_pause_max_us\":{max}")).unwrap_or_default();
        let comma = if i + 1 < samples.len() { "," } else { "" };
        out.push_str(&format!(
            "    {{\"name\":\"{}\",\"median_us\":{},\"min_us\":{},\"p95_us\":{},\"mops_per_sec\":{:.6},\"heap_objects_delta\":{},\"gc_runs_delta\":{}{pauses}}}{}\n",
            s.name, s.median_us, s.min_us, s.p95_us, s.mops_per_sec, s.heap_objects_delta, s.gc_runs_delta, comma
        ));
    }
    out.push_str("  ]\n}\n");
    out
}

fn parse_saved_json(text: &str) -> Result<(Option<usize>, HashMap<String, SavedSample>), String> {
    let mut base_obj_size = None;
    let mut map = HashMap::new();
    for line in text.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("\"size_of_js_object\":") {
            let num = rest.trim().trim_end_matches(',');
            base_obj_size = num.parse::<usize>().ok();
            continue;
        }
        if !t.starts_with("{\"name\":") {
            continue;
        }
        let inner = t.trim_start_matches('{').trim_end_matches([',', '}']);
        let mut name = String::new();
        let mut median_us = 0u64;
        let mut min_us = 0u64;
        let mut p95_us = 0u64;
        let mut mops_per_sec = 0.0f64;
        let mut heap_objects_delta = 0isize;
        let mut gc_runs_delta = 0u64;
        for part in inner.split(',') {
            let Some((k, v)) = part.split_once(':') else { continue };
            let k = k.trim().trim_matches('"');
            let v = v.trim().trim_matches('"');
            match k {
                "name" => name = v.to_string(),
                "median_us" => median_us = v.parse().unwrap_or(0),
                "min_us" => min_us = v.parse().unwrap_or(0),
                "p95_us" => p95_us = v.parse().unwrap_or(0),
                "mops_per_sec" => mops_per_sec = v.parse().unwrap_or(0.0),
                "heap_objects_delta" => heap_objects_delta = v.parse().unwrap_or(0),
                "gc_runs_delta" => gc_runs_delta = v.parse().unwrap_or(0),
                _ => {}
            }
        }
        if !name.is_empty() {
            map.insert(
                name.clone(),
                SavedSample { name, median_us, min_us, p95_us, mops_per_sec, heap_objects_delta, gc_runs_delta },
            );
        }
    }
    if map.is_empty() {
        return Err("no benchmark samples parsed from baseline JSON".into());
    }
    Ok((base_obj_size, map))
}

const USAGE: &str = "usage: jsbench [--filter <substr>] [--iters <n>] [--warmup <n>]
               [--save <file.json>] [--compare <baseline.json>]
               [--json] [--print-checksums] [--help]
       jsbench --parse   generated 1/2/4/8 MB startup measurements (JSON lines)
       jsbench --code-cache   cold compile against code-cache hits, 1/4/8 MB bundles (JSON lines)";

pub fn run_bench_cli(args: &[String]) -> i32 {
    if matches!(args, [flag] if flag == "--parse") {
        return match parse::run() {
            Ok(()) => 0,
            Err(e) => { eprintln!("jsbench: {e}"); 1 }
        };
    }
    if matches!(args, [flag] if flag == "--code-cache") {
        return match code_cache::run() {
            Ok(()) => 0,
            Err(e) => { eprintln!("jsbench: {e}"); 1 }
        };
    }
    let mut filter: Option<String> = None;
    let mut iters: usize = 5;
    let mut warmup: usize = 1;
    let mut save: Option<String> = None;
    let mut compare: Option<String> = None;
    let mut json_out = false;
    let mut print_checksums = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = |flag: &str| it.next().cloned().ok_or_else(|| format!("{flag} needs a value"));
        let res: Result<(), String> = (|| {
            match a.as_str() {
                "--help" | "-h" => {
                    println!("{USAGE}");
                    std::process::exit(0);
                }
                "--filter" => filter = Some(val(a)?),
                "--iters" => iters = val(a)?.parse::<usize>().map_err(|_| "bad --iters")?.max(1),
                "--warmup" => warmup = val(a)?.parse::<usize>().map_err(|_| "bad --warmup")?,
                "--save" => save = Some(val(a)?),
                "--compare" => compare = Some(val(a)?),
                "--json" => json_out = true,
                "--print-checksums" => print_checksums = true,
                other => return Err(format!("unknown argument {other}")),
            }
            Ok(())
        })();
        if let Err(e) = res {
            eprintln!("jsbench: {e}");
            return 2;
        }
    }

    let baseline = match compare.as_deref() {
        Some(path) => match std::fs::read_to_string(path).map_err(|e| e.to_string()).and_then(|t| parse_saved_json(&t)) {
            Ok(b) => Some(b),
            Err(e) => {
                eprintln!("jsbench: failed to read baseline {path}: {e}");
                return 2;
            }
        },
        None => None,
    };

    let selected: Vec<&BenchCase> = cases::BENCH_CASES
        .iter().chain(three::CASES)
        .filter(|c| filter.as_deref().is_none_or(|f| c.name.contains(f) || c.category.contains(f)))
        .collect();
    if selected.is_empty() {
        eprintln!("jsbench: no benchmarks matched filter");
        return 2;
    }

    let mut samples = Vec::with_capacity(selected.len());
    for case in selected {
        match run_case(case, warmup, iters, !print_checksums) {
            Ok((sample, chk)) => {
                if print_checksums {
                    println!("checksum {}: {}", case.name, chk);
                }
                samples.push(sample);
            }
            Err(e) => {
                eprintln!("jsbench: {e}");
                return 1;
            }
        }
    }

    if let Some(path) = save.as_deref() {
        if let Err(e) = std::fs::write(path, samples_to_json(&samples)) {
            eprintln!("jsbench: cannot write {path}: {e}");
            return 2;
        }
    }

    if json_out {
        print!("{}", samples_to_json(&samples));
        return 0;
    }

    println!(
        "jsbench: size_of::<JsObject>()={}B, size_of::<Option<JsObject>>()={}B, size_of::<ObjectKind>()={}B, size_of::<JsValue>()={}B (warmup={}, iters={})",
        std::mem::size_of::<JsObject>(),
        std::mem::size_of::<Option<JsObject>>(),
        std::mem::size_of::<ObjectKind>(),
        std::mem::size_of::<JsValue>(),
        warmup,
        iters,
    );
    if let Some((base_obj_size, ref base_map)) = baseline {
        if let Some(old_sz) = base_obj_size {
            println!("size_of::<JsObject>(): {}B -> {}B", old_sz, std::mem::size_of::<JsObject>());
        }
        println!("| Benchmark | Base med (us) | Cur med (us) | Speedup | Cur Mops/s | Obj delta | GC delta |");
        println!("|---|---:|---:|---:|---:|---:|---:|");
        let mut log_sum = 0.0f64;
        let mut matched = 0usize;
        for s in &samples {
            if let Some(b) = base_map.get(s.name) {
                let speedup = b.median_us as f64 / s.median_us.max(1) as f64;
                let _ = (b.min_us, b.p95_us, b.mops_per_sec, b.heap_objects_delta, b.gc_runs_delta, &b.name);
                log_sum += speedup.ln();
                matched += 1;
                println!(
                    "| {} | {} | {} | {:.2}x | {:.3} | {:+} | {} |",
                    s.name, b.median_us, s.median_us, speedup, s.mops_per_sec, s.heap_objects_delta, s.gc_runs_delta
                );
            } else {
                println!(
                    "| {} | - | {} | - | {:.3} | {:+} | {} |",
                    s.name, s.median_us, s.mops_per_sec, s.heap_objects_delta, s.gc_runs_delta
                );
            }
        }
        if matched > 0 {
            let geomean = (log_sum / matched as f64).exp();
            println!("\nGeomean speedup ({matched} benchmarks): {:.2}x", geomean);
        }
    } else {
        println!("| Benchmark | Median (us) | Min (us) | p95 (us) | Mops/s | Obj delta | GC delta |");
        println!("|---|---:|---:|---:|---:|---:|---:|");
        for s in &samples {
            println!(
                "| {} | {} | {} | {} | {:.3} | {:+} | {} |",
                s.name, s.median_us, s.min_us, s.p95_us, s.mops_per_sec, s.heap_objects_delta, s.gc_runs_delta
            );
        }
    }
    for s in &samples {
        if let Some((p99, max)) = s.gc_pause_us {
            println!("{} GC pause over timed iterations: p99 {p99} us, max {max} us", s.name);
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsbench_all_14_checksums_match() {
        assert_eq!(cases::BENCH_CASES.len(), 14);
        for case in cases::BENCH_CASES {
            if case.name == "realm_boot" {
                let mut rt = JsRuntime::new();
                let v = rt.eval(case.body, case.name).expect("realm_boot eval");
                assert_eq!(value_to_i64(v).unwrap() * case.ops_per_run as i64, case.expected_checksum);
            } else {
                let (_, chk) = run_case(case, 0, 1, true).unwrap_or_else(|e| panic!("{e}"));
                assert_eq!(chk, case.expected_checksum, "checksum for {}", case.name);
            }
        }
    }
}
