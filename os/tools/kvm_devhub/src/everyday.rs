// SPDX-License-Identifier: MIT OR Apache-2.0
//! The leases a worker takes all day: both halves of the pre-land check, a package's whole test
//! run, and many leases one after the other on the same warm node.
use super::{Guest, Lease, Result};
use makepad_strict_json::Value;

const LEASES: usize = 12;
/// The leases before this one still warm caches that stay.
const WARM: usize = 4;
/// One domain compile's own floor is a GiB: a node that keeps that much per eight leases runs dry.
const KEPT_GB: f64 = 0.5;

const LIB_GREEN: &str = "#[test] fn edited_lib() { println!(\"lib ran\"); }\n";
const LIB_BAD_TEST: &str = "pub fn fine() {}\n#[cfg(test)] mod t { #[test] fn wrong() { let _: u32 = \"text\"; } }\n";
const TEST_RED: &str = "#[test] fn edited_flat() { panic!(\"flat is red\"); }\n";

impl Guest {
    fn free_gb(&self) -> Result<f64> {
        match self.request("caps", "caps")?.get("ram_avail_gb") {
            Some(Value::F64(gb)) => Ok(*gb),
            Some(Value::Int(gb)) => Ok(*gb as f64),
            _ => Err("caps without free RAM".into()),
        }
    }

    fn command(&self, id: &str, run: u64, command: &[u8]) -> Result<(String, i64)> {
        self.launch(id, command, run, false)?;
        self.until(&format!("{id}: domain task exited "))?;
        let (text, exit) = self.log(id, run)?;
        Ok((text, exit.ok_or("the run ended without a status")?))
    }

    fn lease(&self, id: &str, rev: &str, edits: &[(&str, &str)], commands: &[&[u8]]) -> Result<Vec<(String, i64)>> {
        self.start(id, rev, None, Lease::Batch)?;
        self.ship_files(id, edits)?;
        let out = commands.iter().zip(1..).map(|(command, run)| self.command(id, run, command)).collect::<Result<Vec<_>>>()?;
        self.end(id)?;
        Ok(out)
    }

    pub(super) fn everyday(&self, rev: &str) -> Result<()> {
        const CHECK: &[u8] = b"makepad\0check\0-p\0sample";
        const CHECK_TESTS: &[u8] = b"makepad\0check\0-p\0sample\0--tests";
        const TEST: &[u8] = b"makepad\0test\0sample\0--profile\0release-checks\0--\0--nocapture";
        let clean = self.lease("check-clean", rev, &[], &[CHECK, CHECK_TESTS])?;
        assert!(clean.iter().all(|(_, exit)| *exit == 0), "{clean:?}");
        // an error only the test build has is the second half's to find
        let broken = self.lease("check-broken", rev, &[("lib.rs", LIB_BAD_TEST)], &[CHECK, CHECK_TESTS])?;
        assert_eq!(broken[0].1, 0, "{broken:?}");
        assert!(broken[1].1 != 0 && broken[1].0.contains("mismatched types"), "{broken:?}");
        println!("KVM_DEVHUB_CHECK_PASS");

        let whole = self.lease("whole", rev, &[], &[TEST])?;
        assert!(whole[0].1 == 0 && whole[0].0.contains("pinned_source") && whole[0].0.contains("pinned_flat"), "{whole:?}");
        let red = self.lease("whole-red", rev, &[("lib.rs", LIB_GREEN), ("flat.rs", TEST_RED)], &[TEST])?;
        assert!(red[0].1 != 0 && red[0].0.contains("lib ran") && red[0].0.contains("flat is red"), "{red:?}");
        println!("KVM_DEVHUB_WHOLE_TEST_PASS");

        let mut free = Vec::new();
        for n in 1..=LEASES {
            self.run(&format!("again-{n}"), rev, None, None)?;
            free.push(self.free_gb()?);
        }
        println!("free GB after each lease: {free:?}");
        assert!(free[WARM - 1] - free[LEASES - 1] <= KEPT_GB, "the leases keep RAM: {free:?}");
        println!("KVM_DEVHUB_REPEAT_PASS {LEASES} leases");
        Ok(())
    }
}
