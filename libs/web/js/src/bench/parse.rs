//! Generated bundles for native startup measurements. The same source and
//! first calls run in a fresh realm for every sample.
use super::{bench_budget, value_to_i64};
use crate::{JsRuntime, ParseStats};
use std::fmt::Write;
use std::time::Instant;

#[derive(Clone, Copy)]
pub(super) enum Shape {
    Wrapper,
    Factory,
    Flat,
}

impl Shape {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Wrapper => "wrapper",
            Self::Factory => "factory",
            Self::Flat => "flat",
        }
    }

    pub(super) fn source(self, bytes: usize) -> (String, i64) {
        let mut src = String::with_capacity(bytes);
        src.push_str("var sum=0,helper={x:Math.ceil};");
        let (first, end) = match self {
            Self::Wrapper => {
                src.push_str("(function(_){var window=this;");
                ("v00000", "})(helper);sum")
            }
            Self::Factory => {
                src.push_str("var _=helper,window=this,factories=[];");
                ("factories[0]", "sum")
            }
            Self::Flat => {
                src.push_str("var _=helper,window=this;");
                ("v00000", "sum")
            }
        };
        let mut expected = 0;
        for i in 0.. {
            let mark = src.len();
            match self {
                Self::Wrapper => write!(src, "var v{i:05}=function").unwrap(),
                Self::Factory => src.push_str("factories.push(function"),
                Self::Flat => write!(src, "function v{i:05}").unwrap(),
            }
            // Reference the first bindings in the wrapper and globals in
            // every child, with several member calls per function.
            src.push_str("(a){var b=_.x(a),c=window.Math.abs(a),d=Math.max(b,c),e=Math.min(b,c);if(typeof ");
            src.push_str(first);
            src.push_str("!=='function')return -1;return Math.floor((d+e)*0.5)+Math.round(Math.sqrt(c))}");
            src.push_str(if matches!(self, Self::Factory) { ");" } else { ";" });
            if i % 64 == 0 {
                match self {
                    Self::Factory => write!(src, "sum+=factories[{i}](4);").unwrap(),
                    _ => write!(src, "sum+=v{i:05}(4);").unwrap(),
                }
            }
            if src.len() + end.len() > bytes {
                src.truncate(mark);
                break;
            }
            if i % 64 == 0 { expected += 6; }
        }
        src.push_str(end);
        src.extend(std::iter::repeat_n(' ', bytes - src.len()));
        (src, expected)
    }
}

fn sample(source: &str, expected: i64) -> Result<(ParseStats, u64), String> {
    let mut rt = JsRuntime::with_budget(bench_budget());
    // Every sample parses and compiles: none is served by an earlier one.
    rt.set_code_cache(crate::CodeCacheChoice::Off);
    let before = rt.parse_stats();
    let start = Instant::now();
    let value = rt.eval(source, "bundle.js").map_err(|e| rt.describe_exception(&e))?;
    let total = start.elapsed().as_nanos() as u64;
    let stats = rt.parse_stats().since(before);
    let result = value_to_i64(value)?;
    if result != expected {
        return Err(format!("expected {expected}, got {result}, {stats:?}"));
    }
    Ok((stats, total))
}

pub(super) fn run() -> Result<(), String> {
    // Decimal MB/s. Report all phases from the same median parse+compile
    // sample. Run time includes script entry and excludes lazy work and GC.
    let rate = |bytes: u64, ns: u64| bytes as f64 * 1000.0 / ns.max(1) as f64;
    for shape in [Shape::Wrapper, Shape::Factory, Shape::Flat] {
        let (warm, expected) = shape.source(100_000);
        sample(&warm, expected)?;
        for mb in [1, 2, 4, 8] {
            let (src, expected) = shape.source(mb * 1_000_000);
            let bytes = src.len() as u64;
            let mut samples = [sample(&src, expected)?, sample(&src, expected)?, sample(&src, expected)?];
            samples.sort_by_key(|(s, _)| s.parse_ns + s.compile_ns);
            let (s, total) = samples[1];
            let run = total.saturating_sub(s.parse_ns + s.compile_ns + s.lazy_compile_ns + s.gc_ns);
            println!(
                concat!(
                    "{{\"shape\":\"{}\",\"bytes\":{},\"parse_ns\":{},\"compile_ns\":{},\"run_ns\":{},",
                    "\"lazy_compile_ns\":{},\"lazy_compiles\":{},\"lazy_reparsed_bytes\":{},",
                    "\"stubs_made\":{},\"peak_ast_nodes\":{},\"funcs_compiled\":{},\"gc_ns\":{},\"total_ns\":{},",
                    "\"parse_MBps\":{:.3},\"compile_MBps\":{:.3},\"run_MBps\":{:.3},\"first_call_MBps\":{:.3}}}"
                ),
                shape.name(), bytes, s.parse_ns, s.compile_ns, run, s.lazy_compile_ns, s.lazy_compiles,
                s.lazy_reparsed_bytes, s.stubs_made, s.peak_ast_nodes, s.funcs_compiled, s.gc_ns, total,
                rate(bytes, s.parse_ns), rate(bytes, s.compile_ns), rate(bytes, run),
                rate(s.lazy_reparsed_bytes, s.lazy_compile_ns),
            );
        }
    }
    Ok(())
}

#[test]
fn bundle_shapes_execute_and_recompile_only_the_first_calls() {
    for shape in [Shape::Wrapper, Shape::Factory, Shape::Flat] {
        let (src, expected) = shape.source(32_000);
        assert_eq!(src.len(), 32_000);
        assert_eq!(expected, 18);
        let (stats, _) = sample(&src, expected).unwrap();
        if matches!(shape, Shape::Factory) {
            // Every function follows the opening paren of `push(`.
            assert_eq!((stats.stubs_made, stats.lazy_compiles, stats.lazy_reparsed_bytes), (0, 0, 0));
            assert!(stats.funcs_compiled > 128);
            continue;
        }
        assert_eq!(stats.lazy_compiles, 3);
        assert!(stats.stubs_made > 128);
        assert!(stats.lazy_reparsed_bytes > 0 && stats.lazy_reparsed_bytes < 600);
    }
}
