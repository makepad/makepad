// SPDX-License-Identifier: MIT OR Apache-2.0
//! Two concurrent Linux clones alongside a held native Relax domain.
#![forbid(unsafe_code)]

use super::{base64_decode, fixture, Guest, Lease, Result, Value};

impl Guest {
    fn receipt(&self, id: &str, path: &str, expected: &[u8]) -> Result<()> {
        let reply = self.request("get-read", &format!("sample {id} 0 {path}"))?;
        let data = reply.get("data").and_then(Value::as_str).ok_or("missing receipt")?;
        assert_eq!(reply.get("eof").and_then(Value::as_bool), Some(true));
        assert_eq!(reply.get("off").and_then(Value::as_u64), Some(expected.len() as u64));
        assert_eq!(base64_decode(data.as_bytes()).map_err(|_| "invalid receipt")?, expected);
        Ok(())
    }

    pub(super) fn linux(&self) -> Result<()> {
        self.until("[devhub] VM ready:")?;
        let (rev, pack) = fixture();
        self.start("native", &rev, Some(&pack), Lease::Live)?;
        let pinned = self.ship("native", None)?;
        let domain = self.launch("native", b"makepad\0test\0--live\0sample\0--lib", 1, false)?;
        let seq = self.verdict(domain, 0, 0, None)?;
        self.request("lease-beat", "native")?;
        // A held native domain moves the VM pool to its smaller budget.
        // Querying capacity gives the idle pool a chance to replace the
        // old template. Wait for the worker to publish its replacement.
        let mut caps = self.request("caps", "caps")?;
        if caps.get("vm_pool").and_then(|p| p.get("cpu_ready")).and_then(Value::as_bool) != Some(true) {
            self.until("[devhub] VM pool replenished")?;
            caps = self.request("caps", "caps")?;
        }
        let pool = caps.get("vm_pool").ok_or("no VM pool")?;
        let cores = caps.get("vm_cores").and_then(Value::as_u64).ok_or("missing vCPU count")?;
        println!("cores={cores} pool={pool:?}");
        assert!(cores > 1);
        assert!(pool.get("slots").and_then(Value::as_u64).is_some_and(|n| n >= 2));
        assert_eq!(pool.get("cpu_ready").and_then(Value::as_bool), Some(true));
        let mut leases = Vec::new();
        for id in ["alpha", "beta"] {
            self.start(id, &rev, None, Lease::Vm)?;
            let source = self.ship(id, None)?;
            assert_eq!(source, pinned);
            self.request("lease-beat", if id == "alpha" { "native alpha" } else { "native alpha beta" })?;
            self.until(&format!("{id}: VM mounted"))?;
            // Exercise the real control channel with a live process, then
            // read the two records from the next command in the same VM.
            let pid = self.launch(id, b"/bin/probe\0hold", 1, true)?;
            self.request("lease-tell", &format!("{id} work {id}"))?;
            self.request("lease-yield", &format!("{id} stop {id}"))?;
            let killed = self.request("lease-kill", &format!("{id} {pid}"))?;
            assert_eq!(killed.get("killed").and_then(Value::as_u64), Some(pid));
            self.until(&format!("VM stream {pid} exited "))?;
            let (text, exit) = self.log(id, 1)?;
            assert_eq!(exit, Some(137), "{text}");
            let inputs = self.inputs(id, false)?;
            let pid = self.launch(id, format!("{inputs}/bin/probe\0{id}\0{source}").as_bytes(), 2, true)?;
            self.until(&format!("VM stream {pid} exited "))?;
            let (text, exit) = self.log(id, 2)?;
            assert_eq!(exit, Some(0), "{text}");
            assert!(text.contains("GUEST_OFFLINE_PASS"), "{text}");
            assert!(text.contains("GUEST_SCRATCH_PASS"), "{text}");
            assert!(text.contains(&format!("GUEST_BUILD_PASS id={id} source={source} cpus={cores}")), "{text}");
            let check = format!("{inputs}/bin/probe\0check\0{id}");
            let pid = self.launch_from(id, "./created/by-first/", check.as_bytes(), 3, true)?;
            self.until(&format!("VM stream {pid} exited "))?;
            let (text, exit) = self.log(id, 3)?;
            assert_eq!(exit, Some(0), "{text}");
            assert!(text.contains("GUEST_INPUTS_AND_CWD_PASS"), "{text}");
            leases.push((id, source));
        }
        // Keep both leases alive across the writes. The second clone's
        // overlay, target and /lease must not leak into the first.
        let edit = "#[test] fn during_builds() { assert_eq!(3 * 5, 15); }\n";
        assert_ne!(self.ship("native", Some(edit))?, pinned);
        self.verdict(domain, seq, 1, None)?;
        println!("KVM_DEVHUB_OVERLAP_PASS");
        for (id, source) in leases {
            let receipt = format!("{id} {source}\n");
            for path in ["tmp/keep/receipt", "tmp/tmp/receipt", &format!("target/makepad_test/{id}/receipt")] {
                self.receipt(id, path, receipt.as_bytes())?;
            }
            self.end(id)?;
        }
        self.end("native")?;
        self.until("native: domain task exited ")?;
        println!("KVM_DEVHUB_LINUX_PASS");
        Ok(())
    }
}
