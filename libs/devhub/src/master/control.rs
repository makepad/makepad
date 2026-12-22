// SPDX-License-Identifier: MIT OR Apache-2.0
//! Optional access to the master's existing control socket over FleetTrust.
//! Granting a node this role is equivalent to granting local CLI access.
#![forbid(unsafe_code)]

use crate::trust::{PeerRole, Pick, Trust};
use makepad_network::fleet::{id, lan};
use makepad_remote::Endpoint;
use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;

const LISTEN: &str = "MAKEPAD_DEVHUB_CONTROL_LISTEN";
const CONTROLLERS: &str = "MAKEPAD_DEVHUB_CONTROL_NODES";

pub(super) struct Listener {
    bind: SocketAddr,
    nodes: HashSet<String>,
}

impl Listener {
    pub(super) fn configured() -> Result<Option<Self>, String> {
        let Some(bind) = std::env::var_os(LISTEN) else { return Ok(None) };
        let bind = bind.to_str().ok_or_else(|| format!("{LISTEN} is not valid text"))?.trim();
        if bind.is_empty() || bind == "off" { return Ok(None); }
        let nodes = std::env::var_os(CONTROLLERS).unwrap_or_default();
        let nodes = nodes.to_str().ok_or_else(|| format!("{CONTROLLERS} is not valid text"))?;
        let me = id::me().ok_or_else(id::why_no_identity)?;
        Self::parse(bind, nodes, &me.cred).map(Some)
    }

    fn parse(bind: &str, nodes: &str, own: &id::Credential) -> Result<Self, String> {
        let bind = bind.parse::<SocketAddr>().map_err(|_| format!("{LISTEN} needs an IP address and port"))?;
        lan::check_lan_bind("devhub control", bind)?;
        if bind.port() == 0 || own.role != id::Role::Device || own.from != Some(id::normalize(bind.ip())) {
            return Err(format!("{LISTEN} needs the administrator's bound address and a nonzero port"));
        }
        let mut allowed = HashSet::new();
        if !nodes.trim().is_empty() {
            for name in nodes.split(',').map(str::trim) {
                if !id::valid_name(name) { return Err(format!("invalid credential name in {CONTROLLERS}")); }
                allowed.insert(name.to_string());
            }
        }
        Ok(Self { bind, nodes: allowed })
    }

    fn pick(nodes: HashSet<String>, control: &Endpoint) -> Pick {
        let ep = control.clone();
        Arc::new(move |peer| {
            // A hub's HELLO name is supplied by the caller. Only the name
            // from the verified credential may confer control privileges.
            if peer.role == PeerRole::Master
                || peer.role == PeerRole::Node && peer.id == peer.name && nodes.contains(&peer.id) {
                Ok(ep.clone())
            } else {
                Err("fleet identity has no DevHub control grant".into())
            }
        })
    }

    pub(super) fn start(self, trust: &dyn Trust, control: &Endpoint) -> Result<(), String> {
        let accepted: crate::trust::Accepted = Arc::new(|peer, _| {
            eprintln!("devhub control: authenticated {}", peer.id);
        });
        let addr = trust.listen(self.bind, Self::pick(self.nodes, control), Some(accepted),
            Arc::new(|line| eprintln!("{line}"))).map_err(|e| format!("DevHub control listener: {e}"))?;
        eprintln!("devhub control: fleet listener on {addr}");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trust::{self, Peer, PeerRole};
    use makepad_devhub_client::{ask, fleet};
    use makepad_network::{SocketStream, tls::TlsServer};
    use makepad_remote::{carrier::Carrier, link::{Client, Target, TcpCredentials}};
    use std::{io, net::{IpAddr, TcpListener}};

    #[test]
    fn only_the_proven_controller_can_open_the_master_endpoint() {
        let control = Endpoint::new("control");
        let pick = Listener::pick(HashSet::from(["owner".to_string()]), &control);
        let mut peer = Peer { id: "worker".into(), name: "owner".into(), role: PeerRole::Node,
            addr: "127.0.0.1:1234".parse().unwrap() };
        assert!(pick(&peer).is_err());
        peer.id = "owner".into();
        assert_eq!(pick(&peer).unwrap().app(), "control");
        peer.role = PeerRole::Other;
        assert!(pick(&peer).is_err());
        let none = Listener::pick(Default::default(), &control);
        peer.role = PeerRole::Node;
        assert!(none(&peer).is_err());
        peer.role = PeerRole::Master;
        assert!(none(&peer).is_ok());
    }

    fn issue(root: &id::Root, name: &str, role: id::Role, from: Option<IpAddr>) -> id::Me {
        let key = id::generate_key().unwrap();
        let credential = root.issue(name, role, id::now_secs() + 3600, from, &id::point_of(&key)).unwrap();
        id::Me::new(key, credential).unwrap()
    }

    // Test identities never enter the process-wide fleet used by other clients.
    struct Member {
        me: id::Me,
        fleet: id::Fleet,
    }

    impl TcpCredentials for Member {
        fn dial(&self, addr: &str) -> io::Result<Carrier> {
            let addr: SocketAddr = addr.parse().unwrap();
            let (socket, der) = SocketStream::connect_capture(&addr.ip().to_string(), &addr.port().to_string())?;
            let peer = self.fleet.check_server(&der, addr.ip(), id::now_secs()).map_err(|e| fleet::denied(e.to_string()))?;
            let auth = self.me.authorization(&makepad_network::tls::fingerprint(&der));
            fleet::authenticate((socket, peer, auth), fleet::Server::Master, &self.me.cred.name)
        }
    }

    fn pair(bound: IpAddr, authorized: bool) -> (Client, std::thread::JoinHandle<Result<(), (String, bool)>>) {
        let root = id::Root::generate().unwrap();
        let fleet = id::Fleet::new(root.point(), Default::default());
        let owner = issue(&root, "owner", id::Role::Device, Some(bound));
        let member = Member { me: issue(&root, "console", id::Role::Node, None), fleet: fleet.clone() };
        let identity = owner.tls_identity("control").unwrap();
        let verifier = id::Verifier::new(fleet, identity.fingerprint, &owner.cred);
        let tls = TlsServer::new(identity).unwrap();
        let ep = Endpoint::new("control");
        ep.register("nodes", 1, makepad_remote::lines::service("nodes", Arc::new(|line, out| {
            assert_eq!(line, "nodes");
            out.push(r#"{"ok":1}"#.into());
        })));
        let allowed = if authorized { HashSet::from(["console".into()]) } else { HashSet::new() };
        let pick = Listener::pick(allowed, &ep);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = Client::new(Target::Tcp(listener.local_addr().unwrap().to_string(), Arc::new(member)), "shell");
        let server = std::thread::spawn(move || {
            let (tcp, peer) = listener.accept().unwrap();
            trust::accept_one(&tls, &verifier, &pick, None, tcp, peer)
        });
        (client, server)
    }

    #[test]
    fn fleet_control_round_trip_uses_the_same_hello_and_lines_services() {
        let (client, server) = pair([127, 0, 0, 1].into(), true);
        client.conn().unwrap();
        assert!(ask::has(&client, "nodes"));
        assert_eq!(ask::ask(&client, None, "nodes", "nodes").unwrap(), [r#"{"ok":1}"#]);
        client.close();
        server.join().unwrap().unwrap();
    }

    #[test]
    fn control_refuses_unlisted_workers_and_wrong_master_binding() {
        for (addr, why) in [([127, 0, 0, 1], "control grant"), ([192, 0, 2, 1], "bound address")] {
            let (client, server) = pair(addr.into(), false);
            let error = client.conn().err().unwrap().to_string();
            assert!(error.contains(why), "{error}");
            assert!(server.join().unwrap().is_err());
        }
    }
}
