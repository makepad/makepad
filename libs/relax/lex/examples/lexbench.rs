//! Throughput of the lexer and its byte scans over every `.rs` file below the given folders:
//! `lexbench [rounds] <dir>..`. A line per scan: the best and the median round, and a checksum
//! of its answers, which two builds must share.
use relax_lex::lexer::{lex, lex_skeleton_soa, lex_soa, line_starts, register_raw_body, skip_braced, validate_file_soa, LexToks, LineIndex, T};
use relax_lex::skip_body::simd_skip_body;

fn walk(d: &std::path::Path, out: &mut Vec<(std::path::PathBuf, Vec<u8>)>) {
    let Ok(rd) = std::fs::read_dir(d) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() { walk(&p, out); } else if p.extension().map_or(false, |x| x == "rs") {
            if let Ok(b) = std::fs::read(&p) { out.push((p, b)); }
        }
    }
}

fn bench(name: &str, rounds: usize, bytes: usize, mut f: impl FnMut() -> u64) {
    let mut times = Vec::new();
    let mut sum = 0;
    for _ in 0..rounds {
        let t = std::time::Instant::now();
        sum = f();
        times.push(t.elapsed().as_secs_f64());
    }
    times.sort_by(f64::total_cmp);
    let rate = |t: f64| bytes as f64 / t / 1e6;
    println!("{name:<12} best {:8.1} MB/s  median {:8.1} MB/s  bytes {bytes}  checksum {sum:016x}", rate(times[0]), rate(times[rounds / 2]));
}

fn mix(sum: u64, v: u64) -> u64 { sum.rotate_left(5).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ v }

fn main() {
    register_raw_body(&["script_mod"]);
    let mut args = std::env::args().skip(1).peekable();
    let rounds = args.peek().and_then(|a| a.parse().ok()).inspect(|_| { args.next(); }).unwrap_or(9usize).max(1);
    let mut files = Vec::new();
    for a in args { walk(std::path::Path::new(&a), &mut files); }
    files.sort();
    let mut files: Vec<(Vec<u8>, LexToks)> = files.into_iter().filter_map(|(_, src)| {
        let mut toks = LexToks::default();
        lex_soa(&src, 2021, &mut toks).ok()?;
        Some((src, toks))
    }).collect();
    files.shrink_to_fit();
    // each outermost braced group, and each `script_mod!` body
    let (mut groups, mut scripts) = (Vec::new(), Vec::new());
    for (f, (_, toks)) in files.iter().enumerate() {
        let (mut depth, mut open) = (0, 0);
        for i in 0..toks.len() {
            let lo = toks.span_at(i).lo as usize;
            match toks.kind_at(i) {
                T::OpenBrace => { if depth == 0 { open = lo; } depth += 1; }
                T::CloseBrace => { depth -= 1; if depth == 0 { groups.push((f, open, lo)); } }
                T::RawBody => scripts.push((f, lo - 1, toks.span_at(i).hi as usize)),
                _ => {}
            }
        }
    }
    let size = |g: &[(usize, usize, usize)]| g.iter().map(|&(_, lo, hi)| hi - lo).sum::<usize>();
    let bytes = files.iter().map(|f| f.0.len()).sum();
    println!("files {} bytes {bytes} groups {} script_mod bodies {}", files.len(), groups.len(), scripts.len());

    let mut out = Vec::new();
    bench("lex", rounds, bytes, || files.iter().fold(0, |sum, (src, _)| {
        out.clear();
        lex(src, 2021, &mut out).unwrap();
        out.last().map_or(sum, |t| mix(mix(sum, out.len() as u64), t.hi as u64))
    }));
    bench("skeleton", rounds, bytes, || files.iter().fold(0, |sum, (src, _)| {
        let t = lex_skeleton_soa(src, 2021).unwrap();
        mix(mix(sum, t.len() as u64), t.lazy_meta.len() as u64)
    }));
    bench("skip_body", rounds, size(&groups), || groups.iter().fold(0, |sum, &(f, lo, _)| {
        simd_skip_body(&files[f].0, lo, 2021).map_or(mix(sum, 1), |m| {
            [m.byte_lo as u64, m.byte_hi as u64, m.flags as u64, m.newlines as u64].into_iter().fold(sum, mix)
        })
    }));
    bench("skip_braced", rounds, size(&groups), || groups.iter().fold(0, |sum, &(f, lo, _)| mix(sum, skip_braced(&files[f].0, lo).unwrap_or(0) as u64)));
    if !scripts.is_empty() {
        bench("script_mod", rounds, size(&scripts), || scripts.iter().fold(0, |sum, &(f, lo, _)| mix(sum, skip_braced(&files[f].0, lo).unwrap_or(0) as u64)));
    }
    bench("LineIndex", rounds, bytes, || files.iter().fold(0, |sum, (src, _)| {
        let (line, col) = LineIndex::new(src).line_col(src.len() as u32);
        mix(sum, (line as u64) << 32 ^ col as u64)
    }));
    bench("line_starts", rounds, bytes, || files.iter().fold(0, |sum, (src, _)| line_starts(src).last().map_or(sum, |&l| mix(sum, l as u64))));
    bench("validate", rounds, bytes, || files.iter().fold(0, |sum, (src, toks)| mix(sum, validate_file_soa(src, toks, 2021).map_or(0, |v| v.len() as u64 + 1))));
    // every token and position, once, outside the timings
    let all = files.iter().fold(0, |sum, (src, toks)| {
        let sum = (0..toks.len()).fold(sum, |s, i| mix(mix(s, toks.kind_at(i) as u64), (toks.span_at(i).lo as u64) << 32 ^ toks.span_at(i).hi as u64));
        line_starts(src).iter().fold(sum, |s, &l| mix(s, l as u64))
    });
    println!("tokens {} checksum {all:016x}", files.iter().map(|f| f.1.len()).sum::<usize>());
}
