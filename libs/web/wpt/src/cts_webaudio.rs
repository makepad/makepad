#![forbid(unsafe_code)]

//! `cts-web --suite webaudio`: the WPT `webaudio/` directory, run by [`crate::cts_wpt`].

use crate::cts_web_core::{CtsOptions, CtsReport, CtsRunConfig};

/// `--suite webaudio --root <wpt checkout>`.
pub fn run(opts: &CtsOptions, config: &CtsRunConfig) -> Result<CtsReport, String> {
    crate::cts_wpt::run_subdir("webaudio", opts, config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cts_web_core::CtsOutcome;
    use crate::cts_wpt::tests::TempTree;
    use std::time::Duration;

    #[test]
    fn webaudio_suite_runs_its_directory_https_included() {
        let test = "test(() => assert_true(window.isSecureContext), 'secure');";
        let tree = TempTree::new("webaudio", &[
            ("webaudio/a.https.window.js", test),
            // Not `.https.`: served as upstream serves it, so not a secure context.
            ("webaudio/b.any.js", "test(() => assert_false(window.isSecureContext), 'not secure');"),
            ("dom/other.window.js", test),
        ]);
        let config = CtsRunConfig { threads: 1, timeout: Duration::from_secs(15), idle_grace: Duration::from_millis(200), ..Default::default() };
        let report = run(&tree.options(), &config).unwrap();
        assert_eq!(report.suite, "webaudio");
        let got: Vec<(&str, CtsOutcome)> = report.results.iter().map(|r| (r.id.as_str(), r.outcome)).collect();
        assert_eq!(got, [("webaudio/a.https.window.html", CtsOutcome::Pass), ("webaudio/b.any.html", CtsOutcome::Pass)], "{report:#?}");
    }
}
