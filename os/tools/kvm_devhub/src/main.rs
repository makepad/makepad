// SPDX-License-Identifier: MIT OR Apache-2.0
//! Boot a private production Store in KVM. Its fleet has only the worker
//! and this controller. Exercise the normal TLS endpoint and Git source
//! protocol through a loopback forward, then run and edit native test domains.
#![forbid(unsafe_code)]

mod everyday;
mod inputs;
mod linux;
mod program;
mod panel;

use makepad_base64::base64_decode;
use makepad_devhub_client::{ask, fleet};
use makepad_git::{build_pack_and_index, oid::hash_object, ObjectKind, PackInputObject};
use makepad_network::{digest::base64_encode as b64, fleet::id, tls::to_hex};
use makepad_os_abi::{NET_GUEST_IP, NET_HOST_IP};
use makepad_remote::link::{Client, Target};
use makepad_strict_json::{parse, Value};
use std::fs;
use std::io::{BufRead, BufReader};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const BOOT_AND_TEST: Duration = Duration::from_secs(420);

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn accept(listener: TcpListener, deadline: Instant) -> Result<(TcpStream, std::net::SocketAddr)> {
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let addr = listener.local_addr()?;
    let (socket, peer) = std::thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        let tcp = &listener;
        scope.spawn(move || { let _ = tx.send(tcp.accept()); });
        rx.recv_timeout(remaining()).inspect_err(|_| {
            // Release the blocked accept before leaving this scope.
            let _ = TcpStream::connect(addr);
        })
    })??;
    drop(listener);
    Ok((socket, peer))
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_dir_all(&self.0) { eprintln!("{}: {e}", self.0.display()); }
    }
}

struct Image {
    scratch: Scratch,
    monitor: PathBuf,
    worker: id::Credential,
    proof: Proof,
}

enum Proof { Native(TcpListener), Panel(TcpListener), Linux }

enum Lease { Batch, Live, Vm }

fn provision(panel: bool, vm: Option<&Path>) -> Result<Image> {
    let root = id::Root::generate()?;
    let dir = std::env::temp_dir().join(format!("kvm-devhub-{}", to_hex(&root.point()[1..17])));
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
    }
    #[cfg(not(unix))]
    fs::create_dir(&dir)?;
    let scratch = Scratch(dir);
    let fleet = scratch.0.join("fleet");
    fs::create_dir(&fleet)?;
    let expires = id::now_secs() + 3600;
    let key = id::generate_key()?;
    let worker = root.issue("worker", id::Role::Node, expires, None, &id::point_of(&key))?;
    id::write_root_pub(&fleet, &root.point())?;
    id::write_key(&fleet.join(id::ID_KEY), &key)?;
    fs::write(fleet.join(id::ID_CRED), worker.text())?;
    let key = id::generate_key()?;
    let caller = root.issue("controller", id::Role::Device, expires, Some(NET_HOST_IP.into()), &id::point_of(&key))?;
    id::install_fleet(id::Fleet::new(root.point(), Default::default()));
    id::install_local(id::Me::new(key, caller)?);
    let conf = scratch.0.join("devhub.conf");
    let proof = if panel {
        let control = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = control.local_addr()?.port();
        fs::write(&conf, format!("enabled = off\nmaster = {}:{port}\n", Ipv4Addr::from(NET_HOST_IP)))?;
        Proof::Panel(control)
    } else {
        fs::write(&conf, format!("name = worker\nenabled = on\ndiscovery = off\nhost = {}\n", Ipv4Addr::from(NET_GUEST_IP)))?;
        if vm.is_some() { Proof::Linux } else { Proof::Native(TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?) }
    };
    let mut stage = Command::new("bash");
    stage.arg("os/tools/boot_node_makepados.sh");
    if let Some(dir) = vm { stage.arg("--vm-dir").arg(dir); }
    let stage = stage.args(["--dry-run", "--max-bundle-mb", "384", "--out-dir"]).arg(scratch.0.join("boot"))
        .arg("--devhub-conf").arg(conf).arg("--fleet-dir").arg(fleet)
        .env_remove("RUSTFLAGS").env("CARGO_NET_OFFLINE", "true").output()?;
    if !stage.status.success() {
        eprintln!("{}{}", String::from_utf8_lossy(&stage.stdout), String::from_utf8_lossy(&stage.stderr));
        return Err("could not stage the production image".into());
    }
    for line in String::from_utf8_lossy(&stage.stdout).lines() {
        if line.contains("git pack:") || line.starts_with("total_size:") { println!("{line}"); }
    }
    let output = String::from_utf8(stage.stdout)?;
    let monitor = output.lines().find_map(|s| s.strip_prefix("host_monitor=")).ok_or("missing KVM host tool")?;
    if vm.is_none() {
        let apps = scratch.0.join("autostart");
        fs::write(&apps, if panel { "devhub\n" } else { "msh\n" })?;
        let put = Command::new(monitor).args(["disk", "put"]).arg(scratch.0.join("boot/EFI/makepados/store.img"))
            .arg(Path::new("/home").join(".makepad/wm/autostart")).arg(apps).status()?;
        if !put.success() { return Err("could not stage the autostart list".into()); }
    }
    Ok(Image { scratch, monitor: PathBuf::from(monitor), worker, proof })
}

struct Guest {
    child: Child,
    serial: mpsc::Receiver<String>,
    reader: Option<std::thread::JoinHandle<()>>,
    deadline: Instant,
    client: Option<Client>,
}

impl Drop for Guest {
    fn drop(&mut self) {
        if let Some(client) = &self.client { client.close(); }
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() { let _ = reader.join(); }
    }
}

impl Guest {
    fn boot(image: &Image) -> Result<Self> {
        let bundle = image.scratch.0.join("boot/EFI/makepados");
        let mut monitor = Command::new(&image.monitor);
        if let Proof::Panel(listener) | Proof::Native(listener) = &image.proof {
            monitor.arg("--tcp-out").arg(listener.local_addr()?.port().to_string());
        }
        let client = if matches!(image.proof, Proof::Panel(_)) {
            None
        } else {
            let addr = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()?;
            monitor.arg("--tcp-fwd").arg(format!("{addr}:{}", makepad_devhub_conf::NODE_PORT));
            Some(Client::new(Target::Dialer(Arc::new(move || {
                fleet::dial(&addr.to_string(), fleet::Server::Hub, "controller")
            })), "controller"))
        };
        let memory = if matches!(image.proof, Proof::Linux) { "16384" } else { "8192" };
        let mut child = monitor.arg("--kernel").arg(bundle.join("makepados.elf"))
            .arg("--initrd").arg(bundle.join("makepad-jit"))
            .arg("--disk").arg(bundle.join("store.img"))
            .args(["--cpus", "4", "--mem-mb", memory, "--timeout"]).arg(BOOT_AND_TEST.as_secs().to_string())
            .stdout(Stdio::piped()).spawn()?;
        let console = child.stdout.take().unwrap();
        // Only startup and completion markers are queued. Always drain the
        // serial port, including while TLS owns the controller thread.
        let (tx, serial) = mpsc::channel();
        let started = if matches!(image.proof, Proof::Panel(_)) { "wm: devhub starts with the desktop" } else { "devhub: discovery off" };
        let shell = matches!(image.proof, Proof::Native(_));
        let mut guest = Guest { child, serial, client, reader: None, deadline: Instant::now() + BOOT_AND_TEST };
        guest.reader = Some(std::thread::Builder::new().name("serial".into()).spawn(move || {
            let (mut ready, mut window, mut announced) = (false, !shell, false);
            for bytes in BufReader::new(console).split(b'\n').map_while(std::result::Result::ok) {
                let line = String::from_utf8_lossy(&bytes);
                println!("{line}");
                ready |= line.contains(started);
                window |= line.contains("pending focus lands at its window");
                if ready && window && !announced {
                    announced = true;
                    if tx.send(started.to_string()).is_err() { break; }
                }
                if (line.contains("domain task exited ")
                    || line.contains("[devhub] VM ") || line.contains(": VM mounted")
                    || line.contains("[devhub] skipped:") || line.contains("[devhub] template unavailable"))
                    && tx.send(line.into_owned()).is_err() {
                    break;
                }
            }
        })?);
        guest.until(started)?;
        Ok(guest)
    }

    fn until(&self, marker: &str) -> Result<()> {
        while let Ok(line) = self.serial.recv_timeout(self.deadline.saturating_duration_since(Instant::now())) {
            if line.contains(marker) { return Ok(()); }
            if line.contains("[devhub] skipped:") || line.contains("VM skipped:") || line.contains("VM boot:") || line.contains("VM start failed")
                || line.contains("[devhub] template unavailable") || line.contains("VM boot deferred:") {
                return Err(line.into());
            }
        }
        Err(format!("missing serial marker {marker}").into())
    }

    fn request(&self, service: &str, body: &str) -> Result<Value> {
        let lines = ask::ask_cancel(self.client.as_ref().ok_or("no worker")?, None, service, body, &|| Instant::now() >= self.deadline)
            .map_err(|e| format!("{service}: {e}"))?;
        let [line] = lines.as_slice() else { return Err(format!("{service}: unexpected reply {lines:?}").into()) };
        let v = parse(line.as_bytes())?;
        if v.get("err").is_some() { return Err(format!("{service}: {line}").into()); }
        Ok(v)
    }

    fn start(&self, id: &str, rev: &str, pack: Option<&[u8]>, mode: Lease) -> Result<()> {
        let live = matches!(mode, Lease::Live);
        let lane = if matches!(mode, Lease::Vm) { "vm" } else { "domain" };
        let grant = self.request("lease-start", &format!(
            r#"{{"id":"{id}","lane":"sample","kind":"test","src":"overlay","live":{live},"needs":{{"lane":"{lane}","git-pin":"work@{rev}"}}}}"#))?;
        assert_eq!(grant.get("ok").and_then(Value::as_u64), Some(1));
        let have = self.request("git-have", &format!("{id} makepad {rev}"))?;
        let missing = have.get("missing").and_then(Value::as_arr).ok_or("no Git response")?;
        if let Some(pack) = pack {
            assert_eq!(missing.len(), 1);
            assert_eq!(missing[0].as_str(), Some(rev));
            self.request("git-pack-put", &format!("{id} makepad 0 {} {}", pack.len(), b64(pack)))?;
        } else {
            assert!(missing.is_empty(), "{id} lost its cached tree");
        }
        Ok(())
    }

    fn ship(&self, id: &str, edit: Option<&str>) -> Result<String> {
        self.ship_file(id, "lib.rs", edit)
    }

    fn ship_file(&self, id: &str, path: &str, edit: Option<&str>) -> Result<String> {
        self.ship_files(id, edit.map(|text| (path, text)).as_slice())
    }

    /// `edits` are the lease's whole overlay on its pin.
    fn ship_files(&self, id: &str, edits: &[(&str, &str)]) -> Result<String> {
        for (path, text) in edits {
            self.request("ship-put", &format!("{id} 0 {} 1 0 {} {}", text.len(), b64(path.as_bytes()), b64(text.as_bytes())))?;
        }
        let paths = edits.iter().map(|(path, _)| format!(r#""{path}""#)).collect::<Vec<_>>().join(",");
        let overlay = format!(r#"{{"shipped":[{paths}],"deleted":[]}}"#);
        let done = self.request("ship-done", &format!("{id} {}", b64(overlay.as_bytes())))?;
        Ok(done.get("source_id").and_then(Value::as_str).ok_or("missing source ID")?.into())
    }

    fn launch(&self, id: &str, command: &[u8], run: u64, offline: bool) -> Result<u64> {
        self.launch_from(id, ".", command, run, offline)
    }

    fn launch_from(&self, id: &str, cwd: &str, command: &[u8], run: u64, offline: bool) -> Result<u64> {
        let ran = self.request("lease-run", &format!(r#"{id} {cwd} {} {{"offline":{offline},"request_id":"{id}-{run}"}}"#, b64(command)))?;
        assert_eq!(ran.get("n").and_then(Value::as_u64), Some(run), "{ran:?}");
        ran.get("run").and_then(Value::as_u64).ok_or_else(|| "missing run ID".into())
    }

    fn log(&self, id: &str, run: u64) -> Result<(String, Option<i64>)> {
        let mut bytes = Vec::new();
        loop {
            let at = bytes.len() as u64;
            let log = self.request("lease-log", &format!("{id} {run} {at}"))?;
            let data = log.get("data").and_then(Value::as_str).ok_or("missing lease output")?;
            bytes.extend(base64_decode(data.as_bytes()).map_err(|_| "invalid lease output")?);
            assert_eq!(log.get("off").and_then(Value::as_u64), Some(bytes.len() as u64));
            let exit = log.get("exit").and_then(Value::as_i64);
            if exit.is_some() || data.is_empty() {
                let text = String::from_utf8(bytes)?;
                println!("{id} log\n{text}");
                return Ok((text, exit));
            }
        }
    }

    fn end(&self, id: &str) -> Result<()> {
        let end = self.request("lease-end", &format!("{id} released"))?;
        assert_eq!(end.get("ended").and_then(Value::as_str), Some(id));
        Ok(())
    }

    fn run(&self, id: &str, rev: &str, pack: Option<&[u8]>, edit: Option<&str>) -> Result<String> {
        self.start(id, rev, pack, Lease::Batch)?;
        let source = self.ship(id, edit)?;
        println!("{id} source={source}");
        self.launch(id, b"makepad\0test\0sample\0--lib\0--\0--nocapture", 1, false)?;
        self.until(&format!("{id}: domain task exited "))?;
        let (text, exit) = self.log(id, 1)?;
        assert_eq!(exit, Some(0), "{text}");
        assert!(text.contains(&format!("view={source}")), "{text}");
        assert!(text.contains(if edit.is_some() { "edited_source" } else { "pinned_source" }), "{text}");
        self.end(id)?;
        Ok(source)
    }

    fn commands(&self, pid: impl std::fmt::Display, command: &str) -> Result<Vec<String>> {
        let channel = self.client.as_ref().ok_or("no worker")?.open("fwd", &format!("{pid} cmd")).map_err(|e| e.to_string())?;
        let mut replies = Vec::new();
        if makepad_remote::hub::Asking::on(channel).ask(command, &mut |line| replies.push(line.to_string()))? {
            return Err(format!("{command}: {replies:?}").into());
        }
        Ok(replies)
    }

    fn inspect(&self, pid: u64, command: &str) -> Result<Vec<Value>> {
        self.commands(pid, command)?.iter().map(|line| Ok(parse(line.as_bytes())?)).collect()
    }

    fn watch(&self, pid: u64, events: &str, since: u64) -> Result<Value> {
        loop {
            let remaining = self.deadline.saturating_duration_since(Instant::now()).as_secs();
            if remaining == 0 { return Err(format!("domain {pid}: no {events} after {since}").into()); }
            let watch = format!("watch on={events} since={since} timeout_s={remaining}");
            let event = self.inspect(pid, &watch)?.into_iter().find(|r| r.get("event").is_some()).ok_or("no watch response")?;
            // Another domain can wake a watch without advancing this cursor.
            if event.get("event").and_then(Value::as_str) != Some("none") { return Ok(event); }
        }
    }

    fn verdict(&self, pid: u64, since: u64, group: u64, failure: Option<&str>) -> Result<u64> {
        let event = self.watch(pid, "testverdict,patchrefused,jiterror", since)?;
        println!("live {event:?}");
        assert_eq!(event.get("event").and_then(Value::as_str), Some("testverdict"));
        assert_eq!(event.get("domain").and_then(Value::as_u64), Some(pid));
        assert_eq!(event.get("group").and_then(Value::as_u64), Some(group));
        assert_eq!(event.get("restarted").and_then(Value::as_bool), Some(group != 0));
        assert_eq!(event.get("passed").and_then(Value::as_u64), Some(u64::from(failure.is_none())));
        assert_eq!(event.get("failed").and_then(Value::as_u64), Some(u64::from(failure.is_some())));
        if let Some(reason) = failure {
            let failures = event.get("failures").and_then(Value::as_arr).ok_or("missing failures")?;
            assert_eq!(failures.len(), 1);
            assert!(failures[0].as_str().is_some_and(|s| s.contains(reason)), "{failures:?}");
        }
        let seq = event.get("seq").and_then(Value::as_u64).ok_or("missing event sequence")?;
        assert!(seq > since);
        Ok(seq)
    }

    fn live(&self, rev: &str, original: &str, edit: &str, edited: &str) -> Result<()> {
        let id = "live";
        self.start(id, rev, None, Lease::Live)?;
        assert_eq!(self.ship(id, None)?, original);
        let pid = self.launch(id, b"makepad\0test\0--live\0sample\0--lib\0--profile\0release-checks\0--\0--nocapture", 1, false)?;
        let ping = self.inspect(pid, "ping")?;
        assert_eq!(ping[0].get("pid").and_then(Value::as_u64), Some(pid));
        let seq = self.verdict(pid, 0, 0, None)?;
        assert_eq!(self.ship(id, Some(edit))?, edited);
        let seq = self.verdict(pid, seq, 1, None)?;
        let state = self.inspect(pid, "live")?;
        assert_eq!(state[0].get("patches").and_then(Value::as_u64), Some(1));
        let (text, exit) = self.log(id, 1)?;
        assert!(exit.is_none() && text.contains("pinned_source") && text.contains("edited_source"), "{text}");
        let (_, after) = text.split_once(&format!("view={original}")).ok_or("missing initial source")?;
        assert!(after.contains(&format!("view={edited}")), "{text}");
        let broken = "#[test] fn unfinished() { std::process::exit(0); }\n";
        assert_ne!(self.ship(id, Some(broken))?, edited);
        let seq = self.verdict(pid, seq, 2, Some("status 0 before reporting results"))?;
        assert_eq!(self.ship(id, Some(edit))?, edited);
        self.verdict(pid, seq, 3, None)?;
        let state = self.inspect(pid, "live")?;
        assert_eq!(state[0].get("patches").and_then(Value::as_u64), Some(3));
        println!("KVM_DEVHUB_RECOVERY_PASS");
        self.end(id)?;
        self.until("live: domain task exited ")?;
        println!("KVM_DEVHUB_LIVE_PASS");
        Ok(())
    }
}

/// A complete workspace, a library and one integration test, without host paths or registry dependencies.
fn fixture() -> (String, Vec<u8>) {
    workspace(&[
        ("Cargo.toml", "[package]\nname=\"sample\"\nversion=\"0.1.0\"\nedition=\"2021\"\n[lib]\npath=\"lib.rs\"\n[[test]]\nname=\"flat\"\npath=\"flat.rs\"\n[workspace]\n[profile.release-checks]\ninherits=\"release\"\ndebug-assertions=true\noverflow-checks=true\n"),
        ("lib.rs", "#[test] fn pinned_source() { assert_eq!(8 * 8, 64); println!(\"view={}\", std::env::var(\"DEVHUB_SOURCE_ID\").unwrap()); }\n"),
        ("flat.rs", "#[test] fn pinned_flat() { assert_eq!(8 * 8, 64); }\n"),
    ])
}

fn workspace(files: &[(&str, &str)]) -> (String, Vec<u8>) {
    use ObjectKind::{Blob, Commit, Tree};
    let mut objects = Vec::new();
    let mut add = |kind: ObjectKind, data: Vec<u8>| {
        let id = hash_object(kind.as_str(), &data);
        objects.push(PackInputObject { kind, data, path_hint: None });
        id
    };
    let mut files = files.to_vec();
    files.sort_unstable_by_key(|(name, _)| *name);
    let mut entries = Vec::new();
    for (name, data) in files {
        let oid = add(Blob, data.as_bytes().to_vec());
        entries.extend_from_slice(format!("100644 {name}\0").as_bytes());
        entries.extend_from_slice(oid.as_bytes());
    }
    let tree = add(Tree, entries);
    let who = "Test <test@example.com> 0 +0000";
    let rev = add(Commit, format!("tree {tree}\nauthor {who}\ncommitter {who}\n\nsample\n").into_bytes());
    (rev.to_hex(), build_pack_and_index(&objects, Default::default()).unwrap().pack)
}

fn main() -> Result<()> {
    let (panel, vm) = match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => (false, None),
        [arg] if arg == "--panel" => (true, None),
        [arg, dir] if arg == "--vm-dir" => (false, Some(Path::new(dir).canonicalize()?)),
        _ => return Err("usage: makepad-os-kvm-devhub [--panel | --vm-dir DIR]".into()),
    };
    std::env::set_current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.."))?;
    std::env::remove_var("DEVHUB_AGENT");
    let image = provision(panel, vm.as_deref())?;
    let guest = Guest::boot(&image)?;
    let listener = match image.proof {
        Proof::Panel(listener) => return panel::prove(listener, &image.worker, guest.deadline),
        Proof::Linux => return guest.linux(),
        Proof::Native(listener) => listener,
    };
    // An actual shell window exercises the separately mounted apps checkout.
    let lines = guest.commands("makepad-app-msh", "status")?;
    let [line] = lines.as_slice() else { return Err(format!("shell status: {lines:?}").into()) };
    let shell = parse(line.as_bytes())?;
    assert_eq!(shell.get("app").and_then(Value::as_str), Some("makepad-app-msh"), "{line}");
    assert!(shell.get("windows").and_then(Value::as_arr).is_some_and(|w| !w.is_empty()), "{line}");
    println!("KVM_DEVHUB_SHELL_PASS {line}");
    let (rev, pack) = fixture();
    let edit = "#[test] fn edited_source() { assert_eq!(8 * 9, 72); println!(\"view={}\", std::env::var(\"DEVHUB_SOURCE_ID\").unwrap()); }\n";
    let original = guest.run("first", &rev, Some(&pack), None)?;
    let edited = guest.run("second", &rev, None, Some(edit))?;
    assert_ne!(original, edited);
    println!("KVM_DEVHUB_DOMAIN_PASS");
    guest.everyday(&rev)?;
    guest.live(&rev, &original, edit, &edited)?;
    guest.program(listener)
}
