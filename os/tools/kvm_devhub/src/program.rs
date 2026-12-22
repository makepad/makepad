// SPDX-License-Identifier: MIT OR Apache-2.0
//! Exercise the domain router while the guest program waits for the next byte.
#![forbid(unsafe_code)]

use super::{accept, workspace, Guest, Lease, Result, Value, NET_HOST_IP};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::time::Instant;

impl Guest {
    pub(super) fn program(&self, listener: TcpListener) -> Result<()> {
        const MAIN: &str = include_str!("../guest/program.rs");
        const MANIFEST: &str = "[package]\nname=\"sample\"\nversion=\"0.1.0\"\nedition=\"2021\"\n[[bin]]\nname=\"sample\"\npath=\"main.rs\"\n[workspace]\n";
        let (rev, pack) = workspace(&[("Cargo.toml", MANIFEST), ("main.rs", MAIN)]);
        let id = "app";
        self.start(id, &rev, Some(&pack), Lease::Live)?;
        let original = self.ship(id, None)?;
        let port = listener.local_addr()?.port();
        let env = self.inputs(id, true)?;
        let command = format!("{env}makepad\0run\0sample\0--\0{}:{port}", Ipv4Addr::from(NET_HOST_IP));
        let pid = self.launch(id, command.as_bytes(), 1, false)?;
        let (mut control, _) = accept(listener, self.deadline).inspect_err(|_| { let _ = self.log(id, 1); })?;
        control.set_read_timeout(Some(self.deadline.saturating_duration_since(Instant::now())))?;
        let mut reply = [0];
        control.read_exact(&mut reply)?;
        assert_eq!(reply, [41]);
        println!("KVM_DEVHUB_HOME_PASS");
        let inputs = self.inspect(pid, "inputs of=main.rs")?;
        assert_eq!(inputs[0].get("path").and_then(Value::as_str), Some("main.rs"));
        let threads = self.inspect(pid, "why-hung")?;
        let domain = threads[0].get("domain").ok_or("missing domain")?;
        assert_eq!(domain.get("id").and_then(Value::as_u64), Some(pid));
        let tids = domain.get("thread_tids").and_then(Value::as_arr).ok_or("missing threads")?;
        let stacks = self.inspect(pid, "stacks depth=6")?;
        let mut resolved = 0;
        for row in &stacks {
            let Some(tid) = row.get("tid").and_then(Value::as_u64) else { continue };
            assert!(tids.iter().any(|t| t.as_u64() == Some(tid)));
            if row.get("frames").and_then(Value::as_arr).is_some_and(|v| !v.is_empty()) { resolved += 1; }
        }
        assert!(resolved > 0, "{stacks:?}");
        let code = self.commands(pid, "code")?;
        assert!(code.iter().any(|s| s.contains(" B in this lease, ")), "{code:?}");
        let values = self.inspect(pid, "eval in=sample 6*7")?;
        assert!(values.iter().any(|r| r.get("domain").and_then(Value::as_u64) == Some(pid)
            && r.get("value").and_then(Value::as_str) == Some("42")), "{values:?}");
        println!("KVM_DEVHUB_INSPECT_PASS");

        let edited = MAIN.replace("fn answer() -> u8 { 41 }", "fn answer() -> u8 { 42 }");
        assert_ne!(self.ship_file(id, "main.rs", Some(&edited))?, original);
        let done = self.watch(pid, "patchverified,patchrefused,jiterror", 0)?;
        assert_eq!(done.get("event").and_then(Value::as_str), Some("patchverified"), "{done:?}");
        assert_eq!(done.get("group").and_then(Value::as_u64), Some(1));
        control.write_all(&[1])?;
        control.read_exact(&mut reply)?;
        assert_eq!(reply, [42]);
        println!("KVM_DEVHUB_PATCH_PASS");

        let added = self.inspect(pid, "probe add answer fn probe() {}")?;
        let installed = added.iter().find(|r| r.get("probe").is_some()).ok_or("missing probe")?;
        let name = installed.get("probe").and_then(Value::as_str).ok_or("missing probe ID")?;
        assert_eq!(installed.get("hooked").and_then(Value::as_u64), Some(1));
        control.write_all(&[1])?;
        control.read_exact(&mut reply)?;
        assert_eq!(reply, [42]);
        let probes = self.inspect(pid, "probe list")?;
        assert!(probes.iter().any(|r| r.get("probe").and_then(Value::as_str) == Some(name)
            && r.get("hits").and_then(Value::as_u64) == Some(1)), "{probes:?}");
        let removed = self.inspect(pid, &format!("probe rm {name}"))?;
        assert!(removed.iter().any(|r| r.get("removed").and_then(Value::as_u64) == Some(1)));
        control.write_all(&[0])?;
        self.until("app: domain task exited ")?;
        let (text, exit) = self.log(id, 1)?;
        assert_eq!(exit, Some(0), "{text}");
        self.end(id)?;
        println!("KVM_DEVHUB_PROBE_PASS");
        Ok(())
    }
}
