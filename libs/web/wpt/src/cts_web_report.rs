#![forbid(unsafe_code)]

//! The `cts-web` report: totals, the per-directory table, failure clusters, JSON and the text
//! summary, with the GPU backend and HTTP transport the run used.

use crate::cts_web_core::{CtsCaseResult, CtsOutcome};
use std::collections::HashMap;

pub(crate) fn first_line(s: &str, max: usize) -> String {
    let line = s.lines().next().unwrap_or("");
    match line.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line.to_owned(),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CtsDirSummary {
    pub dir: String,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub timeout: usize,
    pub errors: usize,
}

impl CtsDirSummary {
    pub fn total(&self) -> usize {
        self.passed + self.failed + self.skipped + self.timeout + self.errors
    }
}

/// Results that failed the same way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CtsCluster {
    /// The outcome and the detail with its numbers and quoted values blanked.
    pub key: String,
    pub count: usize,
    /// A few of the ids, in run order.
    pub examples: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct CtsReport {
    pub suite: String,
    /// The GPU backend the pages ran on (`metal`, `hal-headless`, `off`, ...).
    pub backend: String,
    /// How the pages reached the server: `tcp`, or `in-process` where loopback sockets are denied.
    pub transport: String,
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub timeout: usize,
    pub errors: usize,
    pub elapsed_ms: u64,
    /// Sorted by directory.
    pub dirs: Vec<CtsDirSummary>,
    pub results: Vec<CtsCaseResult>,
}

fn pct(n: usize, d: usize) -> f64 {
    if d == 0 { 0.0 } else { n as f64 * 100.0 / d as f64 }
}

/// A failure detail with what varies between instances of one bug blanked: digit runs, quoted
/// values and the test's own name.
fn cluster_key(outcome: CtsOutcome, detail: &str) -> String {
    let line = detail.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    let mut key = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '0'..='9' => {
                while chars.peek().is_some_and(|c| c.is_ascii_digit() || *c == '.') {
                    chars.next();
                }
                key.push('N');
            }
            '"' | '\'' | '`' => {
                for d in chars.by_ref() {
                    if d == c {
                        break;
                    }
                }
                key.push_str("<v>");
            }
            c => key.push(c),
        }
    }
    format!("{}: {}", outcome.name(), first_line(&key, 140))
}

impl CtsReport {
    pub fn from_results(suite: &str, results: Vec<CtsCaseResult>, elapsed_ms: u64) -> Self {
        let mut dirs: HashMap<&str, CtsDirSummary> = HashMap::new();
        let mut r = Self { suite: suite.to_owned(), elapsed_ms, ..Self::default() };
        for c in &results {
            let d = dirs.entry(&c.dir).or_insert_with(|| CtsDirSummary { dir: c.dir.clone(), ..Default::default() });
            let (total, dir) = match c.outcome {
                CtsOutcome::Pass => (&mut r.passed, &mut d.passed),
                CtsOutcome::Fail => (&mut r.failed, &mut d.failed),
                CtsOutcome::Skip => (&mut r.skipped, &mut d.skipped),
                CtsOutcome::Timeout => (&mut r.timeout, &mut d.timeout),
                CtsOutcome::Error => (&mut r.errors, &mut d.errors),
            };
            *total += 1;
            *dir += 1;
        }
        r.dirs = dirs.into_values().collect();
        r.dirs.sort_by(|a, b| a.dir.cmp(&b.dir));
        r.total = results.len();
        r.results = results;
        r
    }

    /// Passed over the cases that ran (skips left out).
    pub fn pass_rate_pct(&self) -> f64 {
        pct(self.passed, self.total - self.skipped)
    }

    /// The `top` largest groups of failing, timed-out and erroring cases.
    pub fn clusters(&self, top: usize) -> Vec<CtsCluster> {
        let mut by_key: HashMap<String, CtsCluster> = HashMap::new();
        let mut order = Vec::new();
        for c in self.results.iter().filter(|c| !matches!(c.outcome, CtsOutcome::Pass | CtsOutcome::Skip)) {
            let key = cluster_key(c.outcome, &c.detail);
            let entry = by_key.entry(key.clone()).or_insert_with(|| {
                order.push(key.clone());
                CtsCluster { key, count: 0, examples: Vec::new() }
            });
            entry.count += 1;
            if entry.examples.len() < 3 {
                entry.examples.push(c.id.clone());
            }
        }
        let mut out: Vec<CtsCluster> = order.into_iter().filter_map(|k| by_key.remove(&k)).collect();
        out.sort_by(|a, b| b.count.cmp(&a.count));
        out.truncate(top);
        out
    }

    pub fn to_json(&self) -> String {
        use crate::json_str as js;
        let mut s = format!(
            "{{\"suite\":{},\"backend\":{},\"transport\":{},\"total\":{},\"passed\":{},\"failed\":{},\"skipped\":{},\"timeout\":{},\"errors\":{},\"elapsed_ms\":{},\"pass_rate_pct\":{:.2},\"dirs\":[",
            js(&self.suite), js(&self.backend), js(&self.transport), self.total, self.passed, self.failed, self.skipped, self.timeout, self.errors, self.elapsed_ms, self.pass_rate_pct()
        );
        let dirs: Vec<String> = self.dirs.iter().map(|d| format!(
            "{{\"dir\":{},\"passed\":{},\"failed\":{},\"skipped\":{},\"timeout\":{},\"errors\":{},\"total\":{}}}",
            js(&d.dir), d.passed, d.failed, d.skipped, d.timeout, d.errors, d.total()
        )).collect();
        s.push_str(&dirs.join(","));
        s.push_str("],\"clusters\":[");
        let clusters: Vec<String> = self.clusters(25).iter().map(|c| format!(
            "{{\"key\":{},\"count\":{},\"examples\":[{}]}}",
            js(&c.key), c.count, c.examples.iter().map(|e| js(e)).collect::<Vec<_>>().join(",")
        )).collect();
        s.push_str(&clusters.join(","));
        s.push_str("],\"results\":[");
        for (i, c) in self.results.iter().enumerate() {
            let subtests: Vec<String> = c.subtests.iter().map(|t| format!(
                "{{\"name\":{},\"status\":{},\"message\":{}}}",
                js(&t.name), js(&t.status), t.message.as_deref().map_or_else(|| "null".into(), js)
            )).collect();
            s.push_str(&format!(
                "{}{{\"id\":{},\"dir\":{},\"outcome\":\"{}\",\"elapsed_us\":{},\"detail\":{},\"subtests\":[{}]}}",
                if i > 0 { "," } else { "" }, js(&c.id), js(&c.dir), c.outcome.name(), c.elapsed_us, js(&c.detail), subtests.join(",")
            ));
        }
        s.push_str("]}");
        s
    }

    /// The totals, the per-directory table and the `top_clusters` largest failure clusters.
    pub fn summary_text(&self, top_clusters: usize) -> String {
        let mut s = format!(
            "{}: {}/{} passed ({:.1}% of run), {} failed, {} skipped, {} timeout, {} errors in {} ms\ngpu backend: {}; http: {}\n\n",
            self.suite, self.passed, self.total, self.pass_rate_pct(), self.failed, self.skipped, self.timeout, self.errors, self.elapsed_ms,
            self.backend, self.transport
        );
        let width = self.dirs.iter().map(|d| d.dir.chars().count()).max().unwrap_or(9).max(9);
        s.push_str(&format!("{:<width$}  {:>6} {:>6} {:>6} {:>7} {:>6} {:>6}\n", "directory", "pass", "fail", "skip", "timeout", "error", "total"));
        for d in &self.dirs {
            s.push_str(&format!("{:<width$}  {:>6} {:>6} {:>6} {:>7} {:>6} {:>6}\n", d.dir, d.passed, d.failed, d.skipped, d.timeout, d.errors, d.total()));
        }
        let clusters = self.clusters(top_clusters);
        if !clusters.is_empty() {
            s.push_str(&format!("\nTop {} failure clusters:\n", clusters.len()));
            for (i, c) in clusters.iter().enumerate() {
                s.push_str(&format!("{:>2}. [{}] {}\n      e.g. {}\n", i + 1, c.count, c.key, c.examples.join(", ")));
            }
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cts_web_core::{dir_of, CtsCase, CtsOptions};

    fn result(id: &str, dir: &str, outcome: CtsOutcome, detail: &str) -> CtsCaseResult {
        CtsCaseResult { id: id.into(), dir: dir.into(), outcome, elapsed_us: 5, detail: detail.into(), subtests: Vec::new() }
    }

    #[test]
    fn report_scores_dirs_clusters_and_json() {
        let r = CtsReport::from_results("webgl1", vec![
            result("a/x.html", "a", CtsOutcome::Pass, ""),
            result("a/y.html", "a", CtsOutcome::Fail, "3 failed; getError was 1282, expected \"NO_ERROR\""),
            result("b/z.html", "b", CtsOutcome::Fail, "7 failed; getError was 1280, expected \"INVALID_ENUM\""),
            result("b/w.html", "b", CtsOutcome::Timeout, "no notifyFinished"),
            result("b/v.html", "b", CtsOutcome::Skip, "extension missing"),
        ], 10);
        let r = CtsReport { backend: "metal".into(), transport: "tcp".into(), ..r };
        assert_eq!((r.total, r.passed, r.failed, r.skipped, r.timeout, r.errors), (5, 1, 2, 1, 1, 0));
        assert!((r.pass_rate_pct() - 25.0).abs() < 1e-9, "skips are left out of the rate");
        assert_eq!(r.dirs.iter().map(|d| (d.dir.as_str(), d.total())).collect::<Vec<_>>(), [("a", 2), ("b", 3)]);
        let clusters = r.clusters(10);
        assert_eq!(clusters[0].count, 2, "numbers and quoted values do not split a cluster: {clusters:?}");
        assert_eq!(clusters[0].key, "FAIL: N failed; getError was N, expected <v>");
        assert_eq!(clusters[0].examples, ["a/y.html", "b/z.html"]);
        let json = r.to_json();
        let parsed = crate::runner::parse_json(&json).expect("the report is valid JSON");
        assert_eq!(parsed.get("results").and_then(|v| v.as_arr()).map(Vec::len), Some(5));
        assert_eq!(parsed.get("backend").and_then(|v| v.as_str()), Some("metal"), "the report names its GPU backend");
        assert_eq!(parsed.get("transport").and_then(|v| v.as_str()), Some("tcp"));
        let summary = r.summary_text(10);
        assert!(summary.contains("Top 2 failure clusters") && summary.contains("gpu backend: metal; http: tcp"), "{summary}");
        assert_eq!(dir_of("conformance/attribs/x.html?webglVersion=2"), "conformance/attribs");
        let opts = CtsOptions { query: Some("/a/".into()), filter: Some("y".into()), ..Default::default() };
        let cases = vec![CtsCase { id: "a/y.html".into(), dir: "a".into(), url_path: "a/y.html".into(), skip: None },
            CtsCase { id: "b/y.html".into(), dir: "b".into(), url_path: "b/y.html".into(), skip: None }];
        assert_eq!(opts.select(cases).len(), 1, "query prefix and filter both apply");
    }
}
