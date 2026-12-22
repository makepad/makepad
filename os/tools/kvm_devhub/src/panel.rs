// SPDX-License-Identifier: MIT OR Apache-2.0
//! A private control endpoint for the production WM's DevHub client.
//! The simulator forwards the guest gateway to a host loopback listener.
//! Production listeners still require their credential's actual LAN bind.
#![forbid(unsafe_code)]

use super::Result;
use makepad_devhub_client::fleet;
use makepad_network::{fleet::id, tls::{TlsServer, TlsStream}};
use makepad_remote::{carrier::tcp::carrier, lines, Endpoint};
use std::io::Write;
use std::net::TcpListener;
use std::sync::{mpsc, Arc};
use std::time::Instant;

pub fn prove(listener: TcpListener, worker: &id::Credential, deadline: Instant) -> Result<()> {
    let me = id::me().ok_or("missing controller")?;
    let identity = me.tls_identity("control")?;
    let verifier = id::Verifier::new(id::fleet().ok_or("missing fleet")?.clone(), identity.fingerprint, &me.cred);
    let tls = TlsServer::new(identity)?;
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let (socket, peer) = super::accept(listener, deadline)?;
    socket.set_read_timeout(Some(fleet::HANDSHAKE))?;
    socket.set_write_timeout(Some(fleet::HANDSHAKE))?;
    let mut stream = tls.accept(socket)?;
    let hello = fleet::read_line(&mut stream)?;
    let proof = hello.strip_prefix(&format!("{} {} ", fleet::PROTOCOL, worker.name)).ok_or("unexpected control identity")?;
    let peer = verifier.check(proof, peer.ip(), id::now_secs()).map_err(|e| e.to_string())?;
    id::require(&peer, id::Need::Node)?;
    if peer.name != worker.name || peer.point != worker.point { return Err("unprovisioned caller".into()); }
    stream.write_all(b"ok\n")?;
    stream.flush()?;
    stream.set_read_timeout(Some(fleet::POLL))?;
    stream.set_write_timeout(Some(fleet::POLL))?;
    println!("panel authenticated the provisioned node");
    let ep = Endpoint::new("control");
    let (tx, rx) = mpsc::channel();
    for name in ["panel", "land", "inbox"] {
        let tx = tx.clone();
        ep.register(name, 1, lines::service(name, Arc::new(move |line, out| {
            let query = match (name, line) {
                ("panel", s) if s.starts_with("history ") => {
                    let from: u64 = s.split_whitespace().nth(1).and_then(|v| v.parse().ok()).unwrap_or_default();
                    out.push(format!(r#"{{"t":"hist","from_ms":{from},"per_ms":60000,"n":0,"level":0,"first_ms":null}}"#));
                    "history"
                }
                ("panel", s) if s.parse::<u64>().is_ok() => {
                    let now = makepad_remote::now_ms();
                    out.push(format!(r#"{{"t":"head","now_ms":{now},"since_ms":{s}}}"#));
                    "snapshot"
                }
                ("land", "status all") => "land status",
                ("inbox", "counts") => "counts",
                ("inbox", "list") => "list",
                _ => "unexpected",
            };
            let _ = tx.send(query);
        })));
    }
    drop(tx);
    let c = carrier(stream, ep.hooks(), |s: &mut TlsStream| s.shutdown());
    let conn = ep.serve(c.reader, c.writer, c.shutdown).map_err(|e| e.to_string())?;
    // A second snapshot requires the panel to have parsed the first and
    // completed the other queries over the very same connection.
    for expected in ["history", "snapshot", "land status", "counts", "list", "snapshot"] {
        let query = rx.recv_timeout(remaining()).map_err(|e| format!("waiting for {expected}: {e}"))?;
        println!("panel requested {query}");
        if query != expected { return Err(format!("expected {expected}, got {query}").into()); }
    }
    conn.close("probe complete");
    conn.wait_closed();
    println!("KVM_DEVHUB_PANEL_PASS");
    Ok(())
}
