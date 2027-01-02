//! `prof hot=1`: which functions, and which modules, a program's time goes to that no mark of the
//! source has the ahead-of-time build optimize in full. What was inlined counts for the function it
//! is in: that is what a `#[relax(hot)]` rebuilds.

use super::client::{ask, App};
use std::collections::BTreeMap;

/// Rows of each table.
const ROWS: usize = 20;
/// The least share of the samples worth a row.
const LEAST: f64 = 0.002;

#[derive(Default)]
struct Row {
    samples: u64,
    /// A mark covers it.
    marked: bool,
    /// It runs a build in full, which a live run's samples asked for.
    full: bool,
}

/// Samples per function.
#[derive(Default)]
pub struct Hot(BTreeMap<String, Row>);

impl Hot {
    /// Samples `app` as `options` (words of `prof`) say and adds what it saw. False: the answer
    /// was an error, printed here.
    pub fn sample(&mut self, app: &App, options: &[String]) -> std::io::Result<bool> {
        let mut words = vec!["prof".to_string(), "view=hot".to_string()];
        words.extend_from_slice(options);
        let failed = ask(app, &makepad_remote::app::typed_line(&words), &mut |l| {
            self.add(l);
            if l.starts_with("{\"err\":") { eprintln!("relax inspect: {l}"); }
            true
        })?;
        Ok(!failed)
    }

    fn add(&mut self, answer: &str) {
        let Ok(line) = makepad_strict_json::parse(answer.as_bytes()) else { return };
        if let (Some(name), Some(n)) = (line.get("hot").and_then(|v| v.as_str()), line.get("samples").and_then(|v| v.as_u64())) {
            let row = self.0.entry(name.to_string()).or_default();
            let says = |key| line.get(key).and_then(|v| v.as_bool()) == Some(true);
            row.samples += n;
            row.marked |= says("marked");
            row.full |= says("full");
        }
    }

    pub fn samples(&self) -> u64 {
        self.0.values().map(|r| r.samples).sum()
    }

    /// The unmarked functions and their modules, the hottest first.
    pub fn report(&self) -> String {
        let all = self.samples().max(1) as f64;
        let marked: u64 = self.0.values().filter(|r| r.marked).map(|r| r.samples).sum();
        let unmarked = || self.0.iter().filter(|(_, r)| !r.marked).map(|(name, r)| (name.as_str(), r.samples));
        let mut modules: BTreeMap<&str, u64> = BTreeMap::new();
        for (name, n) in unmarked() { *modules.entry(module(name)).or_default() += n; }
        let mut out = format!("{} samples, {:.1}% in functions marked #[relax(hot)]\n", self.samples(), marked as f64 * 100.0 / all);
        let promoted = |name: &str| self.0.get(name).is_some_and(|r| r.full);
        for (title, functions, mut rows) in [("functions", true, unmarked().collect::<Vec<_>>()), ("modules", false, modules.into_iter().collect())] {
            rows.retain(|r| r.1 as f64 >= all * LEAST);
            rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
            out += &format!("unmarked {title}:\n");
            for (name, n) in rows.into_iter().take(ROWS) {
                let full = if functions && promoted(name) { "  (promoted to a full build)" } else { "" };
                out += &format!("  {:5.1}%  {name}{full}\n", n as f64 * 100.0 / all);
            }
        }
        out
    }
}

/// The module of a function's name: what is before the fn and the types it is in.
fn module(name: &str) -> &str {
    let mut at = name.split("::{closure").next().unwrap_or(name).rsplit_once("::").map_or(name, |x| x.0);
    while let Some((outer, last)) = at.rsplit_once("::") {
        if !last.starts_with(|c: char| c.is_ascii_uppercase()) { break; }
        at = outer;
    }
    at
}

/// `inspect <app> prof hot=1 [s=] [hz=] [threads=] [ev=]`.
pub(crate) fn main(app: &App, options: &[String]) -> i32 {
    let mut hot = Hot::default();
    match hot.sample(app, options) {
        Ok(true) => {}
        Ok(false) => return 1,
        Err(e) => {
            eprintln!("relax inspect: {} (pid {}): {e}", app.app, app.pid);
            return 2;
        }
    }
    if hot.samples() == 0 {
        eprintln!("relax inspect: no sample was in the program's compiled code");
        return 1;
    }
    print!("{}", hot.report());
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_lists_the_unmarked_functions_and_their_modules() {
        let mut hot = Hot::default();
        for l in [r#"{"hot":"a::m::rare","samples":1}"#, r#"{"hot":"b::Hot::f","samples":300}"#, r#"{"partial":["x"]}"#,
            r#"{"hot":"a::m::Type::g::{closure}","samples":200}"#, r#"{"hot":"a::m::h","samples":200,"full":true}"#, r#"{"hot":"b::Hot::f","samples":50}"#,
            r#"{"hot":"c::fast","samples":249,"marked":true}"#] { hot.add(l); }
        assert_eq!(hot.samples(), 1000);
        assert_eq!(hot.report(), "1000 samples, 24.9% in functions marked #[relax(hot)]\n\
            unmarked functions:\n   35.0%  b::Hot::f\n   20.0%  a::m::Type::g::{closure}\n   20.0%  a::m::h  (promoted to a full build)\n\
            unmarked modules:\n   40.1%  a::m\n   35.0%  b\n");
        assert_eq!(module("main"), "main");
        // a function outside every module gives its name to the module row too
        let mut hot = Hot::default();
        hot.add(r#"{"hot":"main","samples":10,"full":true}"#);
        assert_eq!(hot.report(), "10 samples, 0.0% in functions marked #[relax(hot)]\n\
            unmarked functions:\n  100.0%  main  (promoted to a full build)\nunmarked modules:\n  100.0%  main\n");
    }
}
