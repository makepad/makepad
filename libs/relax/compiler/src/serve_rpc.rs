//! JSON-lines transport: a Unix socket on Unix (peer user checked), loopback TCP on Windows; a
//! token on both. Only this thread owns compiler sessions; socket threads carry text, never
//! Program/Tcx pointers (the compiler also has process-global registries).
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(not(unix))]
use std::net::TcpListener;
use std::net::TcpStream;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, atomic::Ordering};
use std::time::{Duration, Instant};
use crate::json::Json;
use crate::serve::Session;
use crate::serve_os;

pub fn quote(s: &str) -> String { crate::diag::quote(s) }
pub fn encode(v: &Json) -> String {
    match v {
        Json::Null => "null".into(), Json::Bool(b) => b.to_string(), Json::Num(n) => n.to_string(), Json::Str(s) => quote(s),
        Json::Arr(v) => format!("[{}]", v.iter().map(encode).collect::<Vec<_>>().join(",")),
        Json::Obj(v) => format!("{{{}}}", v.iter().map(|(k,v)| format!("{}:{}", quote(k), encode(v))).collect::<Vec<_>>().join(",")),
    }
}
pub fn string<'a>(v: &'a Json, key: &str) -> Result<&'a str, String> {
    match v.get(key) { Some(Json::Str(s)) if !s.is_empty() => Ok(s), _ => Err(format!("missing string `{key}`")) }
}
pub fn workspace(dir: &Path) -> Result<PathBuf, String> {
    std::fs::canonicalize(crate::resolve::find_root(&dir.to_string_lossy())?).map_err(|e| e.to_string())
}

/// The build profile a served check has: `--serve` takes only the default check (no `--profile`).
const PROFILE: &str = "dev";

/// What one server serves: its workspace, target and profile (`key`).
fn target(sess: &std::sync::Arc<crate::Session>) -> &'static str {
    crate::cfg::CfgSet::machine(sess, &[]).triple()
}

/// The serve folder's name: the low 64 bits of Sip128 over the canonical workspace root, the
/// target triple and the profile, in lowercase hex. One server per (worktree, target, profile):
/// sibling worktrees never share one. The compiler's build is not in it: a rebuilt compiler finds
/// its predecessor's server here, sees another compiler in its `status` and replaces it (`connect`).
fn key(root: &Path, triple: &str, profile: &str) -> String {
    let mut h = crate::sip::Sip128::new();
    h.str("relax-serve-v1"); h.str(&root.to_string_lossy()); h.str(triple); h.str(profile);
    format!("{:016x}", h.finish128() as u64)
}

/// The served workspace's serve folder in its relax dir (dirs.rs), whatever the current folder.
pub fn directory(root: &Path, triple: &str, profile: &str) -> Result<PathBuf, String> {
    let cache = crate::dirs::override_dir().unwrap_or_else(|| crate::dirs::relax_dir_for(&root.to_string_lossy()));
    directory_in(&cache, root, triple, profile)
}
fn directory_in(cache: &Path, root: &Path, triple: &str, profile: &str) -> Result<PathBuf, String> {
    crate::pack::ensure_private_dir(cache)?;
    let serve = cache.join("serve"); crate::pack::ensure_private_dir(&serve)?;
    let dir = serve.join(key(root, triple, profile));
    crate::pack::ensure_private_dir(&dir)?; Ok(dir)
}

/// The server's lease of its folder: the file lock, and what it published (removed when it ends).
struct Lease { dir: PathBuf, socket: Option<PathBuf>, _lock: std::fs::File }
impl Drop for Lease {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.dir.join("endpoint"));
        if let Some(socket) = &self.socket { let _ = std::fs::remove_file(socket); }
        let _ = std::fs::remove_file(self.dir.join("lock"));
    }
}
fn lock(dir: &Path) -> Result<Option<Lease>, String> {
    let path = dir.join("lock");
    let f = match crate::os::proc::create_private(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            if std::fs::symlink_metadata(&path).map_err(|e|e.to_string())?.file_type().is_symlink() { return Err("lock is a symlink".into()); }
            std::fs::OpenOptions::new().write(true).open(&path).map_err(|e|e.to_string())?
        }
        Err(e) => return Err(e.to_string()),
    };
    match f.try_lock() {
        Ok(()) => {
            // An exiting server can unlink a lock opened just before its shutdown.
            #[cfg(unix)] {
                use std::os::unix::fs::MetadataExt;
                let a = f.metadata().map_err(|e|e.to_string())?;
                let b = std::fs::metadata(&path).map_err(|_|"server is shutting down; retry".to_string())?;
                if a.ino() != b.ino() || a.dev() != b.dev() { return Err("server is shutting down; retry".into()); }
            }
            Ok(Some(Lease { dir: dir.into(), socket: None, _lock: f }))
        }
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// Where a server listens: its Unix socket (Unix), or its loopback port (Windows, and a server of a
/// build before the Unix sockets, which an upgrade still stops).
#[derive(Clone, Debug, PartialEq)]
enum Address { Tcp(u16), Unix(PathBuf) }
#[derive(Clone, Debug)]
struct Endpoint { address: Address, token: String, pid: u32 }

/// The endpoint file's line: `unix <socket path> <token> <pid>` (the path may hold spaces: the
/// token and pid are the last two words), or the TCP `<port> <token> <pid>`.
fn announce(address: &Address, token: &str, pid: u32) -> String {
    match address {
        Address::Unix(path) => format!("unix {} {token} {pid}\n", path.display()),
        Address::Tcp(port) => format!("{port} {token} {pid}\n"),
    }
}
fn parse_endpoint(text: &str) -> Result<Endpoint, String> {
    let text = text.strip_suffix('\n').unwrap_or(text);
    let (address, token, pid) = if let Some(rest) = text.strip_prefix("unix ") {
        let mut words = rest.rsplitn(3, ' ');
        let (pid, token, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""), words.next().unwrap_or(""));
        if !path.starts_with('/') || path.contains('\n') { return Err("invalid endpoint socket".into()); }
        (Address::Unix(PathBuf::from(path)), token, pid)
    } else {
        let v: Vec<_> = text.split_whitespace().collect();
        if v.len() != 3 { return Err("invalid endpoint".into()); }
        (Address::Tcp(v[0].parse().map_err(|_|"invalid endpoint port")?), v[1], v[2])
    };
    if token.len() != 64 || !token.bytes().all(|b|b.is_ascii_hexdigit()) { return Err("invalid endpoint".into()); }
    Ok(Endpoint { address, token: token.into(), pid: pid.parse().map_err(|_|"invalid endpoint pid")? })
}
fn endpoint(dir: &Path) -> Result<Endpoint, String> {
    let path = dir.join("endpoint");
    let m = std::fs::symlink_metadata(&path).map_err(|e|e.to_string())?;
    if !m.is_file() || m.file_type().is_symlink() { return Err("invalid endpoint file".into()); }
    #[cfg(unix)] {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if m.uid() != serve_os::uid() || m.permissions().mode() & 0o077 != 0 { return Err("endpoint is not owner-only".into()); }
    }
    let e = parse_endpoint(&std::fs::read_to_string(path).map_err(|e|e.to_string())?)?;
    if !serve_os::alive(e.pid) { return Err("stale endpoint".into()); }
    Ok(e)
}

/// One connection, either transport.
enum Conn { Tcp(TcpStream), #[cfg(unix)] Unix(UnixStream) }
impl Conn {
    fn try_clone(&self) -> std::io::Result<Conn> {
        match self { Conn::Tcp(s) => s.try_clone().map(Conn::Tcp), #[cfg(unix)] Conn::Unix(s) => s.try_clone().map(Conn::Unix) }
    }
    fn shutdown(&self) {
        match self { Conn::Tcp(s) => { let _ = s.shutdown(std::net::Shutdown::Both); }, #[cfg(unix)] Conn::Unix(s) => { let _ = s.shutdown(std::net::Shutdown::Both); } }
    }
    fn set_timeouts(&self, read: Option<Duration>, write: Duration) -> std::io::Result<()> {
        match self {
            Conn::Tcp(s) => { s.set_read_timeout(read)?; s.set_write_timeout(Some(write)) }
            #[cfg(unix)] Conn::Unix(s) => { s.set_read_timeout(read)?; s.set_write_timeout(Some(write)) }
        }
    }
}
impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self { Conn::Tcp(s) => s.read(buf), #[cfg(unix)] Conn::Unix(s) => s.read(buf) }
    }
}
impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self { Conn::Tcp(s) => s.write(buf), #[cfg(unix)] Conn::Unix(s) => s.write(buf) }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self { Conn::Tcp(s) => s.flush(), #[cfg(unix)] Conn::Unix(s) => s.flush() }
    }
}
/// Connects to a server, within `wait` (the Unix socket answers at once or not at all). A Unix
/// server must run as this user.
fn open(address: &Address, wait: Duration) -> Result<Conn, String> {
    match address {
        Address::Tcp(port) => TcpStream::connect_timeout(&([127,0,0,1],*port).into(), wait).map(Conn::Tcp).map_err(|e|e.to_string()),
        #[cfg(unix)]
        Address::Unix(path) => {
            use std::os::unix::io::AsRawFd;
            let s = UnixStream::connect(path).map_err(|e|e.to_string())?;
            if !serve_os::own_user_peer(s.as_raw_fd()) { return Err("the check server's socket belongs to another user".into()); }
            Ok(Conn::Unix(s))
        }
        #[cfg(not(unix))]
        Address::Unix(_) => Err("Unix socket endpoints need a Unix host".into()),
    }
}

enum Listener { #[cfg(not(unix))] Tcp(TcpListener), #[cfg(unix)] Unix(UnixListener) }
/// The socket path for serve folder `dir`: `checkd.sock` in it, or, where that path would pass the
/// `sun_path` limit (104 bytes on macOS, with its NUL), one named by the folder's hash in the short
/// owner-only folder (serve_os::short_socket_dir).
#[cfg(unix)]
fn socket_path(dir: &Path) -> Result<PathBuf, String> {
    let near = dir.join("checkd.sock");
    let text = near.to_string_lossy();
    if text.len() <= 96 && !text.contains('\n') { return Ok(near); }
    let mut h = crate::sip::Sip128::new(); h.str("relax-serve-socket"); h.str(&dir.to_string_lossy());
    Ok(serve_os::short_socket_dir()?.join(format!("{:016x}.sock", h.finish128() as u64)))
}
/// Binds the server's listener (the lease holder only: a socket file left by a server that died is
/// replaced). The socket is 0600.
fn listen(dir: &Path) -> Result<(Listener, Address), String> {
    #[cfg(unix)] {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        let path = socket_path(dir)?;
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_socket() => std::fs::remove_file(&path).map_err(|e|format!("{}: {e}", path.display()))?,
            Ok(_) => return Err(format!("{} exists and is no socket", path.display())),
            Err(_) => {}
        }
        let l = UnixListener::bind(&path).map_err(|e|format!("{}: {e}", path.display()))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).map_err(|e|e.to_string())?;
        Ok((Listener::Unix(l), Address::Unix(path)))
    }
    #[cfg(not(unix))] {
        let _ = dir;
        let l = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).map_err(|e|e.to_string())?;
        let port = l.local_addr().map_err(|e|e.to_string())?.port();
        Ok((Listener::Tcp(l), Address::Tcp(port)))
    }
}
/// The next connection (blocking): this user's (Unix) or the loopback's (TCP); None for one refused.
fn accept(l: &Listener) -> std::io::Result<Option<Conn>> {
    match l {
        #[cfg(not(unix))]
        Listener::Tcp(l) => { let (s, peer) = l.accept()?; Ok(peer.ip().is_loopback().then_some(Conn::Tcp(s))) }
        #[cfg(unix)]
        Listener::Unix(l) => {
            use std::os::unix::io::AsRawFd;
            let (s, _) = l.accept()?;
            Ok(serve_os::own_user_peer(s.as_raw_fd()).then_some(Conn::Unix(s)))
        }
    }
}

fn error(id: &str, code: i32, message: &str) -> String {
    format!("{{\"id\":{id},\"error\":{{\"code\":{code},\"message\":{}}}}}", quote(message))
}
/// Whether request `r` carries the server's token (compared in constant time).
fn authorized(r: &Json, token: &str) -> bool {
    let supplied = r.get("token").map_or("", Json::str);
    supplied.len() == token.len() && supplied.bytes().zip(token.bytes()).fold(0u8, |v,(a,b)|v | (a ^ b)) == 0
}
/// One request or reply line. A real workspace's `code.tree` reply passes 10 MiB, so a line this
/// long (`LARGE`) is only said; the limit keeps a broken peer from growing memory without end.
const LIMIT: usize = 64 * 1024 * 1024;
const LARGE: usize = 8 * 1024 * 1024;
fn line(r: &mut impl BufRead) -> std::io::Result<Option<String>> {
    let mut out = Vec::new();
    loop {
        let buf = r.fill_buf()?;
        if buf.is_empty() { return if out.is_empty() { Ok(None) } else { Err(std::io::Error::other("incomplete JSON line")) }; }
        let n = buf.iter().position(|b| *b == b'\n').map(|n|n+1).unwrap_or(buf.len());
        if out.len() + n > LIMIT { return Err(std::io::Error::other("JSON line over 64 MiB: narrow the query (a smaller scope, --depth or --budget)")); }
        let done = buf[n-1] == b'\n'; out.extend_from_slice(&buf[..n]); r.consume(n);
        if done {
            if out.len() > LARGE { eprintln!("relax serve: large JSON line ({} MiB)", out.len() >> 20); }
            return String::from_utf8(out).map(Some).map_err(std::io::Error::other);
        }
    }
}
enum Event { Accepted(Conn), Request(u64, String), Closed(u64) }
struct Client { out: mpsc::SyncSender<String>, socket: Conn, subscriptions: HashSet<String> }
fn send(c: &Client, text: String) -> bool {
    if c.out.try_send(text).is_ok() { true } else { c.socket.shutdown(); false }
}

type Stamp = Option<(std::time::SystemTime, u64)>;
/// The server's one file watch (reload_watch.rs: one per process), over every loaded package's
/// sources and the manifests that shape them. It says which tracked paths changed since the last
/// look: the paths its events name, re-stamped; after lost events (or a new path set) every path.
/// macOS and Windows deliver events after the write returns, so an explicit request stats every
/// path there too (a save just before `check` is never missed).
#[derive(Default)]
struct ServeWatch {
    watch: Option<crate::reload::watch_events::Watch>,
    paths: Vec<String>,
    stamps: HashMap<String, Stamp>,
    /// the path set grew since the watch was made
    stale: bool,
}
impl ServeWatch {
    fn track(&mut self, paths: impl IntoIterator<Item = String>) {
        for p in paths {
            if self.stamps.contains_key(&p) { continue; }
            self.stamps.insert(p.clone(), crate::reload::stamp(&p));
            self.paths.push(p);
            self.stale = true;
        }
    }
    fn poll(&mut self, explicit: bool) -> Vec<String> {
        let mut all = !cfg!(target_os = "linux") && explicit;
        let mut ids = Vec::new();
        if self.stale {
            // (a new watch: what happened between the two is in no event)
            self.watch = crate::reload::watch_events::Watch::new(self.paths.iter().map(String::as_str));
            self.stale = false;
            all = true;
        } else {
            match self.watch.as_mut().map(|w| w.changed()) {
                Some(Some(v)) => ids = v,
                Some(None) => { self.watch = crate::reload::watch_events::Watch::new(self.paths.iter().map(String::as_str)); all = true; }
                None => all = true,
            }
        }
        let candidates: Vec<&String> = if all { self.paths.iter().collect() } else {
            ids.sort_unstable(); ids.dedup();
            ids.into_iter().filter_map(|i| self.paths.get(i)).collect()
        };
        let now = stamps(&candidates);
        let changed: Vec<(String, Stamp)> = candidates.into_iter().zip(now).filter(|(p, stamp)| self.stamps.get(*p) != Some(stamp)).map(|(p, stamp)| (p.clone(), stamp)).collect();
        changed.into_iter().map(|(p, stamp)| { self.stamps.insert(p.clone(), stamp); p }).collect()
    }
}
/// The stamps of `paths`, on a few threads when there are many.
fn stamps(paths: &[&String]) -> Vec<Stamp> {
    if paths.len() < 512 { return paths.iter().map(|p| crate::reload::stamp(p)).collect(); }
    let chunk = paths.len().div_ceil(crate::cache::pass_threads(paths.len()));
    crate::pool::scope(|sc| {
        let parts: Vec<_> = paths.chunks(chunk).map(|part| sc.spawn(move || part.iter().map(|p| crate::reload::stamp(p)).collect::<Vec<_>>())).collect();
        parts.into_iter().flat_map(|h| h.join().unwrap()).collect()
    })
}
/// The files a package's resolution reads besides its sources: the workspace's manifest, lock file
/// and cargo config, and the manifest of each loaded crate of the workspace. An edit of one drops
/// the package, which loads again (resolution included) at its next use.
fn manifests(root: &Path, crate_roots: impl Iterator<Item = String>) -> HashSet<String> {
    // canonical/normalized so Windows \\?\ verbatim roots match canonical crate paths
    let rootn = canonical(&root.to_string_lossy());
    let root_path = Path::new(&rootn);
    let mut out: HashSet<String> = ["Cargo.toml", "Cargo.lock", ".cargo/config.toml", ".cargo/config"].iter()
        .map(|f| canonical(&root_path.join(f).to_string_lossy())).collect();
    for r in crate_roots {
        let r = canonical(&r);
        if crate::vfs::relative_path(&r, &rootn).is_none() { continue; }
        if let Some(dir) = Path::new(&r).ancestors().skip(1).take_while(|d| d.starts_with(root_path)).find(|d| d.join("Cargo.toml").is_file()) {
            out.insert(canonical(&dir.join("Cargo.toml").to_string_lossy()));
        }
    }
    out
}

struct Package {
    session: Session,
    loaded_ms: f64,
    /// the last request that named it (`evict`)
    used: Instant,
    /// the session's `paths_gen` at the last refresh: a body edit leaves it, and the scan
    paths_gen: u64,
    /// every path spelling already looked at (each is canonicalized once)
    raw_paths: HashSet<String>,
    paths: HashSet<String>,
    manifests: HashSet<String>,
    dirty: HashSet<String>,
}
impl Package {
    /// The package's watched sources (not std's, cargo's or the toolchain's), with any it gained.
    fn refresh(&mut self, watch: &mut ServeWatch) {
        if self.paths_gen == self.session.paths_gen { return; }
        self.paths_gen = self.session.paths_gen;
        let std = crate::std_dir();
        let mut new = Vec::new();
        for raw in self.session.paths() {
            if !self.raw_paths.insert(raw.clone()) { continue; }
            if raw.contains("/.cargo/") || raw.contains("/rustlib/") || crate::vfs::relative_path(&raw, &std).is_some() { continue; }
            let p = canonical(&raw);
            if crate::vfs::relative_path(&p, &std).is_none() && !p.contains("/.cargo/") && !p.contains("/rustlib/") && self.paths.insert(p.clone()) { new.push(p); }
        }
        watch.track(new);
    }
    /// Applies the disk edits noted for it (an unsaved buffer wins over the disk until text:null).
    /// Whether its diagnostics may have changed.
    fn flush(&mut self, overlays: &BTreeMap<String, String>, watch: &mut ServeWatch) -> bool {
        let edited: Vec<_> = self.dirty.drain().filter(|p| !overlays.contains_key(p)).collect();
        if edited.is_empty() { return false; }
        self.session.apply(&edited); self.refresh(watch); true
    }
}
/// What changed on disk, noted on the packages that read it; a package whose manifest changed is
/// dropped (its names returned): it loads again at its next use.
fn sync(watch: &mut ServeWatch, packages: &mut BTreeMap<String, Package>, explicit: bool) -> Vec<String> {
    let dirty = watch.poll(explicit);
    if dirty.is_empty() { return Vec::new(); }
    let dropped: Vec<String> = packages.iter().filter(|(_, p)| dirty.iter().any(|d| p.manifests.contains(d))).map(|(n, _)| n.clone()).collect();
    for name in &dropped {
        packages.remove(name);
        eprintln!("relax serve: a manifest of {name} changed: it loads again at its next use");
    }
    for p in packages.values_mut() { p.dirty.extend(dirty.iter().filter(|d| p.paths.contains(*d)).cloned()); }
    dropped
}
/// The packages a server keeps loaded besides those a client subscribed to: a workspace's few
/// packages in use stay warm, and the server's memory stays that of a few sessions.
const RESIDENT: usize = 4;
/// Makes room for a package to load: the least recently used packages no client subscribed to go
/// while `RESIDENT` or more are loaded (subscribed ones stay: their subscribers follow them).
/// The evicted, by name.
fn evict(packages: &mut BTreeMap<String, Package>, subscribed: &HashSet<String>) -> Vec<String> {
    let mut gone = Vec::new();
    while packages.len() >= RESIDENT {
        let Some(name) = packages.iter().filter(|(n, _)| !subscribed.contains(*n)).min_by_key(|(_, p)| p.used).map(|(n, _)| n.clone()) else { break };
        packages.remove(&name);
        gone.push(name);
    }
    if !gone.is_empty() { crate::memstat::trim(); }
    gone
}
/// `measure`: its check says what it cost, if it loads now (serve.rs `Session::budget`).
fn package<'a>(sess: &std::sync::Arc<crate::Session>, root: &Path, packages: &'a mut BTreeMap<String, Package>, watch: &mut ServeWatch, pkg: &str, overlays: &BTreeMap<String, String>, subscribed: &HashSet<String>, measure: bool) -> Result<&'a mut Package, String> {
    if !packages.contains_key(pkg) {
        if pkg.starts_with('-') { return Err("invalid package name".into()); }
        for name in evict(packages, subscribed) { eprintln!("relax serve: {name} unloaded (the least recently used of {RESIDENT}): it loads again at its next use"); }
        let start = Instant::now();
        crate::diag::enable();
        let mut args = vec!["--json".into()];
        args.push(pkg.into());
        let mut session = Session::load(sess, &args)?;
        session.load_ms = start.elapsed().as_secs_f64()*1000.0;
        session.measure = measure;
        session.check();
        for (path, text) in overlays { if session.contains(path) { session.did_change(path.clone(), text.clone()); } }
        let manifests = manifests(root, session.unit.prog.crates.iter().map(|c| c.root_path().to_string()));
        watch.track(manifests.iter().cloned());
        let mut p = Package { session, loaded_ms: start.elapsed().as_secs_f64()*1000.0, used: Instant::now(), paths_gen: 0, raw_paths: HashSet::new(), paths: HashSet::new(), manifests, dirty: HashSet::new() };
        p.refresh(watch); packages.insert(pkg.into(), p);
    }
    let p = packages.get_mut(pkg).unwrap();
    p.used = Instant::now();
    Ok(p)
}
fn result(s: &Session, paths: Option<&Json>) -> String {
    let ds = s.diagnostics().into_iter().filter(|d| paths.map_or(true, |p|p.arr().iter().any(|p| canonical(p.str()) == canonical(&d.file)))).collect::<Vec<_>>();
    let errors = ds.iter().filter(|d|d.severity == crate::diag::Severity::Error).count();
    let warnings = ds.iter().filter(|d|d.severity == crate::diag::Severity::Warning).count();
    format!("{{\"diagnostics\":[{}],\"summary\":{{\"errors\":{errors},\"warnings\":{warnings},\"ms\":{:.3},\"rechecked\":{},\"rss_mb\":{:.3}}}}}",
        ds.iter().map(|d|d.to_json()).collect::<Vec<_>>().join(","), s.ms, s.rechecked, s.rss_mb)
}
fn owner_package(path: &str, root: &Path) -> Result<String, String> {
    let path = crate::vfs::normalize_path(path);
    let root = crate::vfs::normalize_path(&root.to_string_lossy());
    if crate::vfs::relative_path(&path, &root).is_none() { return Err("file outside this workspace needs an explicit pkg".into()); }
    let path = Path::new(&path);
    let root = Path::new(&root);
    for dir in path.ancestors().skip(1) {
        if let Ok(text) = crate::vfs::read_to_string(dir.join("Cargo.toml")) {
            let manifest = crate::toml::parse_toml(&text).map_err(|e|e.to_string())?;
            if let Some(name) = manifest.root.get("package").and_then(|p|p.as_table()).and_then(|p|p.get("name")).and_then(|n|n.as_str()) { return Ok(name.into()); }
        }
        if dir == root { break; }
    }
    Err("cannot identify the file's package; supply pkg".into())
}
use crate::vfs::canonical;

/// `serve [--workspace DIR] [--idle-min N]`, or `serve stop [--workspace DIR]`.
pub fn cmd_serve(sess: &std::sync::Arc<crate::Session>, args: &[String]) -> i32 {
    let r = if args.first().is_some_and(|a| a == "stop") { stop(sess, &args[1..]) } else { run(sess, args) };
    match r { Ok(()) => 0, Err(e) => { eprintln!("relax serve: {e}"); 2 } }
}
fn workspace_arg(args: &[String], i: &mut usize, cwd: &mut PathBuf) -> Result<bool, String> {
    if args[*i] != "--workspace" { return Ok(false); }
    *i += 1; *cwd = PathBuf::from(args.get(*i).ok_or("--workspace needs a directory")?); Ok(true)
}
/// `serve stop`: the workspace's check server is asked to stop (then SIGTERM, then SIGKILL).
fn stop(sess: &std::sync::Arc<crate::Session>, args: &[String]) -> Result<(), String> {
    let mut cwd = std::env::current_dir().map_err(|e|e.to_string())?;
    let mut i = 0;
    while i < args.len() {
        if !workspace_arg(args, &mut i, &mut cwd)? { return Err(format!("unknown serve stop argument {}", args[i])); }
        i += 1;
    }
    let dir = directory(&workspace(&cwd)?, target(sess), PROFILE)?;
    let Ok(ep) = endpoint(&dir) else { eprintln!("relax: no check server runs for this workspace"); return Ok(()); };
    if !stop_server(&ep, true) { return Err(format!("the check server (pid {}) did not stop", ep.pid)); }
    eprintln!("relax: stopped the check server (pid {})", ep.pid);
    Ok(())
}
/// The minutes a server waits with no client before it exits: `--idle-min`, else
/// RELAX_SERVE_IDLE_MIN, else 10 (an idle worktree's server gives its memory back soon).
fn idle_minutes(arg: Option<&str>, env: Option<String>) -> Result<Duration, String> {
    let idle = match arg.map(str::to_string).or(env) {
        Some(v) => v.trim().parse::<f64>().map_err(|_|"invalid idle minutes")?,
        None => 10.0,
    };
    if !idle.is_finite() || idle <= 0.0 || idle > 525600.0 { return Err("idle minutes must be positive and at most one year".into()); }
    Ok(Duration::from_secs_f64(idle * 60.0))
}
fn run(sess: &std::sync::Arc<crate::Session>, args: &[String]) -> Result<(), String> {
    let mut cwd = std::env::current_dir().map_err(|e|e.to_string())?;
    let mut idle = None;
    let mut i = 0;
    while i < args.len() {
        if workspace_arg(args, &mut i, &mut cwd)? { i += 1; continue; }
        match args[i].as_str() {
            "--idle-min" => { i += 1; idle = Some(args.get(i).ok_or("--idle-min needs minutes")?.clone()); }
            _ => return Err(format!("unknown serve argument {}", args[i])),
        }
        i += 1;
    }
    let idle = idle_minutes(idle.as_deref(), std::env::var("RELAX_SERVE_IDLE_MIN").ok())?;
    let root = workspace(&cwd)?;
    let dir = directory(&root, target(sess), PROFILE)?;
    // (one started beside the server that took the lease says that one's endpoint)
    let Some(claim) = claim(&dir)? else {
        print!("{}", published(&dir, Duration::from_secs(30))?);
        return Ok(());
    };
    std::env::set_current_dir(&root).map_err(|e|e.to_string())?;
    serve_os::signals();
    crate::diag::enable();
    print!("{}", claim.announcement); let _ = std::io::stdout().flush();
    // what a client compares (`serves`): the environment this server checks under
    let env_key = format!("{:032x}", crate::check_reuse::session_env_key(sess));
    serve_until_idle(sess, &root, claim, idle, &env_key)
}
/// A server's claim of its serve folder: the folder's lease, its listener and the endpoint it
/// published (`announcement`: the endpoint file's line).
struct Claim { lease: Lease, listener: Listener, address: Address, token: String, announcement: String }
/// Takes the folder's lease, listens and publishes the owner-only endpoint; None: another server
/// holds the lease. Of servers started together, exactly one claims the folder (`lock`).
fn claim(dir: &Path) -> Result<Option<Claim>, String> {
    let Some(mut lease) = lock(dir)? else { return Ok(None) };
    let (listener, address) = listen(dir)?;
    if let Address::Unix(path) = &address { lease.socket = Some(path.clone()); }
    let token = serve_os::token().map_err(|e|e.to_string())?;
    let announcement = announce(&address, &token, std::process::id());
    let ep = dir.join("endpoint");
    match std::fs::remove_file(&ep) { Ok(()) => {}, Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}, Err(e) => return Err(e.to_string()) }
    let mut f = crate::os::proc::create_private(&ep).map_err(|e|e.to_string())?;
    f.write_all(announcement.as_bytes()).map_err(|e|e.to_string())?; f.sync_all().map_err(|e|e.to_string())?;
    Ok(Some(Claim { lease, listener, address, token, announcement }))
}
/// The endpoint line of the server that holds `dir`'s lease, once published within `wait`.
fn published(dir: &Path, wait: Duration) -> Result<String, String> {
    let start = Instant::now();
    loop {
        if endpoint(dir).is_ok() { return std::fs::read_to_string(dir.join("endpoint")).map_err(|e|e.to_string()); }
        if start.elapsed() > wait { return Err("existing server did not publish an endpoint".into()); }
        std::thread::sleep(Duration::from_millis(20));
    }
}
/// Serves the claimed folder's clients until none came for `idle`, a stop signal or `shutdown`.
/// The lease's end removes the endpoint, the socket and the lock.
fn serve_until_idle(sess: &std::sync::Arc<crate::Session>, root: &Path, claim: Claim, idle: Duration, env_key: &str) -> Result<(), String> {
    let Claim { lease, listener, address, token, .. } = claim;
    let start = Instant::now(); let mut empty_since = Instant::now();
    let (tx, context) = mpsc::sync_channel(128);
    // connections arrive as events: the loop below sleeps until something happens, never polls
    // the listener (the process ends with the loop; this thread with it)
    {
        let tx = tx.clone();
        std::thread::Builder::new().name("serve-accept".into()).spawn(move || loop {
            match accept(&listener) {
                Ok(Some(c)) => if tx.send(Event::Accepted(c)).is_err() { return; },
                Ok(None) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }).map_err(|e|e.to_string())?;
    }
    let mut clients = BTreeMap::<u64, Client>::new(); let mut next = 0; let mut writers = Vec::new();
    let mut packages = BTreeMap::<String, Package>::new(); let mut overlays = BTreeMap::<String, String>::new();
    let mut watch = ServeWatch::default();
    let mut pending = Vec::<(String, String)>::new();
    while !serve_os::STOP.load(Ordering::Relaxed) {
        if clients.is_empty() && empty_since.elapsed() >= idle { break; }
        if !clients.is_empty() { empty_since = Instant::now(); }
        let subscribed = clients.values().any(|c| !c.subscriptions.is_empty());
        // A subscriber hears of edits within 25 ms; otherwise the loop wakes for requests (and every
        // 250 ms for a stop signal, or at the idle limit).
        let wait = if subscribed { Duration::from_millis(25) } else if clients.is_empty() {
            idle.saturating_sub(empty_since.elapsed()).clamp(Duration::from_millis(1), Duration::from_millis(250))
        } else { Duration::from_millis(250) };
        match context.recv_timeout(wait) {
            Ok(Event::Accepted(socket)) => {
                if clients.len() >= 128 { socket.shutdown(); continue; }
                if socket.set_timeouts(None, Duration::from_secs(5)).is_err() { continue; }
                let Ok(reader) = socket.try_clone() else { continue };
                let Ok(mut writer) = socket.try_clone() else { continue };
                let (out, output) = mpsc::sync_channel::<String>(32);
                next += 1; let id = next; let input = tx.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(reader);
                    while let Ok(Some(line)) = line(&mut reader) { if input.send(Event::Request(id, line)).is_err() { return; } }
                    let _ = input.send(Event::Closed(id));
                });
                writers.push(std::thread::spawn(move || {
                    while let Ok(text) = output.recv() { if writeln!(writer, "{text}").is_err() { break; } }
                    writer.shutdown();
                }));
                clients.insert(id, Client { out, socket, subscriptions: HashSet::new() });
                empty_since = Instant::now();
            }
            Ok(Event::Closed(c)) => { clients.remove(&c); }
            Ok(Event::Request(c, text)) => {
                // (the packages a client follows: never unloaded to make room, `evict`)
                let held: HashSet<String> = clients.values().flat_map(|k| k.subscriptions.iter().cloned()).collect();
                let Some(client) = clients.get_mut(&c) else { continue; };
                let r = match crate::json::parse(text.as_bytes()) {
                    Ok(r) => r, Err(e) => { send(client, error("null", -32700, &e)); clients.remove(&c); continue; }
                };
                let id = match r.get("id") { Some(Json::Num(n)) if n.fract() == 0.0 && n.abs() <= 9007199254740991.0 => n.to_string(), _ => "null".into() };
                if !authorized(&r, &token) { send(client, error(&id, -32001, "invalid token")); clients.remove(&c); continue; }
                if id == "null" { send(client, error(&id, -32600, "integer id required")); continue; }
                let params = r.get("params").unwrap_or(&Json::Null);
                let method = r.get("method").map_or("", Json::str);
                // an explicit request sees every edit saved before it
                if matches!(method, "check" | "subscribe" | "schema" | "hover" | "definition") {
                    sync(&mut watch, &mut packages, true);
                }
                let answer = (|| -> Result<String, String> {
                    match method {
                        "status" => Ok(format!("{{\"workspace\":{},\"compiler\":{},\"env_key\":{},\"packages\":[{}],\"uptime_s\":{:.3}}}", quote(&root.to_string_lossy()), quote(crate::jit::PROVENANCE), quote(env_key), packages.iter().map(|(name,p)|format!("{{\"pkg\":{},\"loaded_ms\":{:.3},\"last_check_ms\":{:.3},\"items\":{},\"rss_mb\":{:.3}}}",quote(name),p.loaded_ms,p.session.ms,p.session.item_count(),p.session.rss_mb)).collect::<Vec<_>>().join(","),start.elapsed().as_secs_f64())),
                        "shutdown" => { serve_os::STOP.store(true, Ordering::Relaxed); Ok("null".into()) }
                        "check" | "subscribe" | "schema" => {
                            let pkg = string(params,"pkg")?;
                            let top = match params.get("remarks") {
                                Some(Json::Num(n)) if method == "check" && n.is_finite() && n.fract() == 0.0 && *n >= 1.0 && *n <= 9007199254740991.0 => Some(*n as usize),
                                None => None,
                                _ => return Err("remarks must be a positive number, of a check".into()),
                            };
                            let p = package(sess, root, &mut packages, &mut watch, pkg, &overlays, &held, top.is_some())?;
                            p.session.measure = top.is_some();
                            let flushed = p.flush(&overlays, &mut watch);
                            p.session.measure = false;
                            if flushed { pending.push((pkg.into(), result(&p.session,None))); }
                            if method == "subscribe" { client.subscriptions.insert(pkg.into()); return Ok("null".into()); }
                            if method == "schema" {
                                let result = crate::serve_query::schema(&mut p.session, string(params,"path")?);
                                p.refresh(&mut watch);
                                return result;
                            }
                            if let Some(paths) = params.get("paths") {
                                if !matches!(paths, Json::Arr(v) if v.iter().all(|p|matches!(p, Json::Str(_)))) { return Err("paths must be an array of strings".into()); }
                            }
                            let answer = result(&p.session, params.get("paths"));
                            Ok(match top {
                                Some(top) => format!("{},\"remarks\":{}}}", &answer[..answer.len() - 1], p.session.budget(top)),
                                None => answer,
                            })
                        }
                        "didChange" => {
                            let path = canonical(string(params,"path")?);
                            match params.get("text") {
                                Some(Json::Str(text)) => { overlays.insert(path.clone(),text.clone()); }
                                Some(Json::Null) => { overlays.remove(&path); }
                                _ => return Err("text must be a string or null".into()),
                            }
                            for p in packages.values_mut().filter(|p|p.session.contains(&path)) {
                                p.dirty.remove(&path);
                                if let Some(text) = overlays.get(&path) { p.session.did_change(path.clone(), text.clone()); }
                                else { p.session.apply(&[path.clone()]); }
                                p.refresh(&mut watch);
                            }
                            Ok("null".into())
                        }
                        "hover" | "definition" => {
                            let path = canonical(string(params,"path")?);
                            if let Some(Json::Str(pkg)) = params.get("pkg") { package(sess, root, &mut packages, &mut watch, pkg, &overlays, &held, false)?; }
                            if !packages.values().any(|p|p.session.contains(&path)) {
                                let pkg = owner_package(&path,root)?; package(sess, root, &mut packages, &mut watch, &pkg, &overlays, &held, false)?;
                            }
                            let (pkg,p) = packages.iter_mut().find(|(_,p)|p.session.contains(&path)).ok_or("file has no loaded package; supply pkg or check it first")?;
                            p.used = Instant::now();
                            if p.flush(&overlays, &mut watch) { pending.push((pkg.clone(), result(&p.session,None))); }
                            crate::serve_query::position(&mut p.session, &path, params, method == "definition")
                        }
                        _ => Err("unknown method".into()),
                    }
                })();
                send(client, match answer { Ok(v) => format!("{{\"id\":{id},\"result\":{v}}}"), Err(e) => error(&id, if method.is_empty() || e == "unknown method" { -32601 } else { -32602 }, &e) });
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}, Err(_) => break,
        }
        // the subscribed packages follow the disk as it changes (a dropped one loads again)
        if clients.values().any(|c| !c.subscriptions.is_empty()) {
            let dropped = sync(&mut watch, &mut packages, false);
            let held: HashSet<String> = clients.values().flat_map(|c| c.subscriptions.iter().cloned()).collect();
            for pkg in &held {
                if dropped.contains(pkg) {
                    match package(sess, root, &mut packages, &mut watch, pkg, &overlays, &held, false) {
                        Ok(p) => pending.push((pkg.clone(), result(&p.session, None))),
                        Err(e) => eprintln!("relax serve: {pkg} did not load again: {e}"),
                    }
                } else if let Some(p) = packages.get_mut(pkg) {
                    if p.flush(&overlays, &mut watch) { pending.push((pkg.clone(), result(&p.session, None))); }
                }
            }
        }
        for (pkg,r) in pending.drain(..) {
            let event = format!("{{\"event\":\"diagnostics\",\"pkg\":{},{}", quote(&pkg), &r[1..]);
            for c in clients.values().filter(|c|c.subscriptions.contains(&pkg)) { send(c,event.clone()); }
        }
        let mut i = 0;
        while i < writers.len() {
            if writers[i].is_finished() { let _ = writers.swap_remove(i).join(); } else { i += 1; }
        }
    }
    // Dropping senders lets writers drain the shutdown response before closing sockets.
    drop(clients);
    for writer in writers { let _ = writer.join(); }
    // the accept thread takes one more connection, finds no loop to hand it to and ends
    drop(context);
    let _ = open(&address, Duration::from_millis(200));
    drop(lease);
    Ok(())
}

pub fn request(dir: &Path, method: &str, params: &str) -> Result<Json, String> {
    request_to(&endpoint(dir)?, method, params, Duration::from_secs(1800))
}
/// One request to the server at `ep`, waiting at most `answer` for its answer.
fn request_to(ep: &Endpoint, method: &str, params: &str, answer: Duration) -> Result<Json, String> {
    let mut socket = open(&ep.address, Duration::from_secs(2))?;
    socket.set_timeouts(Some(answer), Duration::from_secs(5)).map_err(|e|e.to_string())?;
    writeln!(socket,"{{\"id\":1,\"token\":{},\"method\":{},\"params\":{params}}}", quote(&ep.token),quote(method)).map_err(|e|e.to_string())?;
    let text = line(&mut BufReader::new(socket)).map_err(|e|e.to_string())?.ok_or("server closed connection")?;
    let response = crate::json::parse(text.as_bytes())?;
    if let Some(e) = response.get("error") { return Err(e.get("message").map_or("server error",Json::str).into()); }
    match response { Json::Obj(v) => v.into_iter().find(|(k,_)|k=="result").map(|(_,v)|v).ok_or("missing result".into()), _ => Err("invalid response".into()) }
}
/// Stops the check server at `ep` within seconds, each step said in one line when `loud`: asked
/// (`shutdown`), then SIGTERM, then SIGKILL. A busy server takes neither the ask nor SIGTERM before
/// its current request ends, which can be minutes. It is gone once its pid is or its endpoint no
/// longer takes connections: a server whose parent is still running stays a zombie, alive by its
/// pid. Whether it is gone.
fn stop_server(ep: &Endpoint, loud: bool) -> bool {
    let pid = ep.pid;
    let gone = |within: Duration| {
        let since = Instant::now();
        loop {
            if !serve_os::alive(pid) || open(&ep.address, Duration::from_millis(200)).is_err() { return true; }
            if since.elapsed() >= within { return false; }
            std::thread::sleep(Duration::from_millis(25));
        }
    };
    let answered = request_to(ep, "shutdown", "{}", Duration::from_secs(1)).is_ok();
    if gone(Duration::from_secs(2)) { return true; }
    if loud { eprintln!("relax: the check server (pid {pid}) still runs 2 s after it was asked to stop{}: sending SIGTERM", if answered { "" } else { " (no answer)" }); }
    serve_os::stop(pid);
    if gone(Duration::from_secs(3)) { return true; }
    if loud { eprintln!("relax: the check server (pid {pid}) still runs 3 s after SIGTERM: sending SIGKILL"); }
    serve_os::stop_now(pid);
    if gone(Duration::from_secs(2)) { return true; }
    if loud { eprintln!("relax: the check server (pid {pid}) still runs 2 s after SIGKILL: going on without it"); }
    false
}
/// How a command reaches the workspace's check server.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Reach {
    /// one that runs and serves this client, else none (`schema`, `hover`, `definition`)
    Running,
    /// a plain check (`auto_serve`): one that runs, else one started; quiet, and the one-shot
    /// check when none answers within 10 s
    Auto,
    /// `--serve`: one that runs, else one started (one of another compiler, workspace or
    /// environment replaced); each step said, 30 s to answer
    Explicit,
}
/// Why a running server does not serve a client (`serves`).
#[derive(Debug, PartialEq)]
enum Mismatch {
    /// another compiler's (named): its verdicts are stale after the upgrade
    Compiler(String),
    /// another workspace's or environment's (which)
    Setting(&'static str),
}
/// Whether the server whose `status` this is serves a client of this compiler in workspace `root`
/// whose environment is `env_key` (check_reuse.rs `session_env_key`: the options and the variables
/// a check rests on).
fn serves(status: &Json, root: &Path, env_key: &str) -> Result<(), Mismatch> {
    let theirs = status.get("compiler").map_or("", Json::str);
    if theirs != crate::jit::PROVENANCE { return Err(Mismatch::Compiler(if theirs.is_empty() { "unnamed".into() } else { theirs.into() })); }
    let root = root.to_string_lossy();
    if status.get("workspace").map_or("", Json::str) != &*root { return Err(Mismatch::Setting("workspace")); }
    if status.get("env_key").map_or("", Json::str) != env_key { return Err(Mismatch::Setting("environment")); }
    Ok(())
}
fn connect(sess: &std::sync::Arc<crate::Session>, reach: Reach) -> Result<PathBuf, String> {
    let root = workspace(&std::env::current_dir().map_err(|e|e.to_string())?)?;
    let dir = directory(&root, target(sess), PROFILE)?;
    let loud = reach == Reach::Explicit || sess.options.verbose;
    // (a busy server answers after its current request)
    let wait = Duration::from_secs(if reach == Reach::Explicit { 30 } else { 10 });
    let env_key = format!("{:032x}", crate::check_reuse::session_env_key(sess));
    if let Ok(ep) = endpoint(&dir) {
        let pid = ep.pid;
        match request_to(&ep, "status", "{}", wait).map(|status| serves(&status, &root, &env_key)) {
            Ok(Ok(())) => return Ok(dir),
            // A server built from another compiler answers with that compiler's verdicts, stale after
            // any upgrade: it is stopped by the pid it recorded.
            Ok(Err(Mismatch::Compiler(name))) => {
                if loud { eprintln!("relax: the check server (pid {pid}) runs another compiler ({name}): asking it to stop"); }
                if !stop_server(&ep, loud) { return Err(format!("the check server (pid {pid}) of another compiler did not stop")); }
                if loud { eprintln!("relax: the check server (pid {pid}) runs another compiler ({name}): stopped it{}", if reach == Reach::Running { "; checking in-process" } else { "" }); }
                if reach == Reach::Running { return Err("the check server ran another compiler".into()); }
            }
            // One of another environment can be another terminal's: only `--serve` replaces it.
            Ok(Err(Mismatch::Setting(what))) if reach == Reach::Explicit => {
                eprintln!("relax: the check server (pid {pid}) was started in another {what}: asking it to stop");
                if !stop_server(&ep, true) { return Err(format!("the check server (pid {pid}) of another {what} did not stop")); }
            }
            Ok(Err(Mismatch::Setting(what))) => return Err(format!("the check server (pid {pid}) was started in another {what}")),
            // (one that runs but did not answer is busy: a second would only wait on its lease)
            Err(e) if reach != Reach::Explicit => return Err(format!("the check server (pid {pid}) did not answer: {e}")),
            Err(_) => {}
        }
    }
    if reach == Reach::Running { return Err("no check server".into()); }
    if loud { eprintln!("relax: starting the check server..."); }
    let log_path = dir.join("serve.log");
    let log = if log_path.exists() { std::fs::OpenOptions::new().append(true).open(&log_path) } else { crate::os::proc::create_private(&log_path) }.map_err(|e|e.to_string())?;
    let mut cmd = std::process::Command::new(crate::dirs::loader_exe().map_err(|e|e.to_string())?);
    cmd.arg("serve").arg("--workspace").arg(&root).stdin(std::process::Stdio::null()).stdout(log.try_clone().map_err(|e|e.to_string())?).stderr(log);
    serve_os::detach(&mut cmd);
    // the check server outlives what started it: not one of its starter's processes, its claims
    // name no owner, and it holds no grant (options.rs GRANTS: bare `relax` reads their names)
    cmd.env_remove("RELAX_RUN_OWNER");
    for (_, name) in crate::options::GRANTS { cmd.env_remove(name); }
    for k in crate::progenv::host_env().detached_remove { cmd.env_remove(k); }
    // (servers started together: one takes the lease, the others print its endpoint and end)
    let mut child = cmd.spawn().map_err(|e|e.to_string())?; let started = Instant::now();
    loop {
        if let Ok(ep) = endpoint(&dir) {
            let left = wait.saturating_sub(started.elapsed()).max(Duration::from_secs(1));
            if let Ok(status) = request_to(&ep, "status", "{}", left) {
                return match serves(&status, &root, &env_key) {
                    Ok(()) => Ok(dir),
                    Err(Mismatch::Compiler(name)) => Err(format!("the started check server runs another compiler ({name})")),
                    Err(Mismatch::Setting(what)) => Err(format!("the started check server sees another {what}")),
                };
            }
        }
        if let Some(status) = child.try_wait().map_err(|e|e.to_string())? { if !status.success() { return Err(format!("check server exited {status}; see {}",log_path.display())); } }
        if started.elapsed() > wait { return Err(format!("the check server did not answer within {} s; see {}", wait.as_secs(), log_path.display())); }
        std::thread::sleep(Duration::from_millis(25));
    }
}
/// Whether a check without `--serve` goes to the workspace's check server, starting one when none
/// runs: a plain `[--json] <package>` check (`rest`: its arguments but `--json`) of this machine's
/// target without grants, in no CI, devhub job or lease, nor a `check -p` child (an idle server
/// would outlive them on a shared box), and with no variable that changes what is compiled or how
/// the store is used, nor one a server cannot carry (`detached`: progenv detached_remove; a grant's).
/// `--no-serve`, RELAX_AUTO_SERVE=0 or RELAX_NO_SERVE=1 always check in-process.
fn auto_serve(rest: &[&String], no_serve: bool, cross: bool, grants: bool, detached: &[&str], env: impl Fn(&str) -> Option<String>) -> bool {
    let set = |k: &str| env(k).is_some();
    let filled = |k: &str| env(k).is_some_and(|v| !v.is_empty());
    rest.len() == 1 && !rest[0].starts_with('-') && !no_serve && !cross && !grants
        && env("RELAX_AUTO_SERVE").as_deref() != Some("0") && env("RELAX_NO_SERVE").as_deref() != Some("1")
        && env("CI").is_none_or(|v| v.is_empty() || v == "0")
        && !set("DEVHUB_JOB") && !set("MAKEPAD_DEVHUB_WORKER") && !set("RELAX_CHECK_GROUP")
        && !filled("RUSTFLAGS") && !filled("CARGO_ENCODED_RUSTFLAGS")
        && !matches!(env("RELAX_CACHE").as_deref(), Some("off" | "0" | "readonly" | "verify"))
        && !set("RELAX_OPT") && !set("RELAX_AOT_CLASS") && !set("RELAX_REMARKS")
        && !detached.iter().chain(crate::options::GRANTS.iter().map(|(_, name)| name)).any(|k| set(*k))
}
/// What `check --remarks` asks for: what the check cost and what an edit costs (serve.rs
/// `Session::budget`), or with a fn filter those fns' O3 remarks (check.rs `remarks`).
/// `--remarks[=<N> | =<fn filter>]`, `--remarks-top <N>` (rows a list, `REMARKS_TOP` without),
/// `--remarks-json` (or `--json` beside `--remarks`); RELAX_CHECK_REMARKS=1 is `--remarks`.
#[derive(Debug, PartialEq)]
pub(crate) struct Remarks { pub(crate) filter: Option<String>, pub(crate) top: usize, pub(crate) json: bool }
const REMARKS_TOP: usize = 15;
impl Remarks {
    /// The request in `args`, if any, and the arguments that are not its own.
    fn parse(args: &[String], env: Option<&str>) -> Result<(Option<Remarks>, Vec<String>), String> {
        let mut ask = Remarks { filter: None, top: REMARKS_TOP, json: args.iter().any(|a| a == "--json") };
        let mut on = env.is_some_and(|v| !v.is_empty() && v != "0");
        let mut rest = Vec::new();
        let rows = |v: &str| v.parse::<usize>().ok().filter(|n| *n > 0).ok_or_else(|| format!("--remarks-top wants a positive number, not `{v}`"));
        let mut words = args.iter();
        while let Some(a) = words.next() {
            let (name, value) = a.split_once('=').map_or((a.as_str(), None), |(n, v)| (n, Some(v)));
            match (name, value) {
                ("--remarks", None) => {}
                ("--remarks", Some("")) => return Err("--remarks=<N> is the rows of each list, --remarks=<fn filter> the fns built at O3 for their remarks".into()),
                ("--remarks", Some(v)) if v.bytes().all(|b| b.is_ascii_digit()) => ask.top = rows(v)?,
                ("--remarks", Some(v)) => ask.filter = Some(v.into()),
                ("--remarks-top", v) => ask.top = rows(v.or_else(|| words.next().map(String::as_str)).unwrap_or(""))?,
                ("--remarks-json", None) => ask.json = true,
                _ => { rest.push(a.clone()); continue; }
            }
            on = true;
        }
        Ok((on.then_some(ask), rest))
    }
}

/// serve.rs `Session::budget`'s object in words.
pub(crate) fn budget_text(json: &str) -> String {
    use std::fmt::Write;
    let v = match crate::json::parse(json.as_bytes()) { Ok(v) => v, Err(e) => return format!("remarks: {e}\n") };
    fn num(v: &Json, k: &str) -> f64 { v.get(k).map_or(0.0, Json::num) }
    fn text<'a>(v: &'a Json, k: &str) -> &'a str { v.get(k).map_or("", Json::str) }
    fn rows<'a>(v: &'a Json, k: &str) -> &'a [Json] { v.get(k).map_or(&[], Json::arr) }
    let place = |v: &Json| format!("{}  {}:{}", text(v, "path"), text(v, "file"), num(v, "line"));
    let mut o = String::new();
    let (rechecked, total) = (num(&v, "rechecked"), num(&v, "bodies_total"));
    if let Some(e @ Json::Obj(_)) = v.get("edit") {
        let _ = writeln!(o, "remarks: the last edit: {}: {rechecked} of {total} bodies checked, {} pruned, {:.0} ms", text(e, "mode"), (total - rechecked).max(0.0), num(&v, "check_ms"));
        for f in rows(e, "files") { let _ = writeln!(o, "  edited {}", f.str()); }
        if let Some(w @ Json::Obj(_)) = e.get("why") {
            let (item, file, line) = (text(w, "item"), text(w, "file"), num(w, "line"));
            let _ = write!(o, "  why not only what its names reach: {} [{}]", text(w, "text"), text(w, "cause"));
            if !item.is_empty() { let _ = write!(o, ": {item}"); }
            if !file.is_empty() { let _ = write!(o, "  {file}"); if line > 0.0 { let _ = write!(o, ":{line}"); } }
            o.push('\n');
        }
        let coarse = rows(e, "coarse_crates");
        if !coarse.is_empty() { let _ = writeln!(o, "  every body checked in {}: what they see of the edit has no name", coarse.iter().map(Json::str).collect::<Vec<_>>().join(", ")); }
    }
    if matches!(v.get("measured"), Some(Json::Bool(true))) {
        // (an edit loads nothing, and is taken in before the check's phases)
        let edited = matches!(v.get("edit"), Some(Json::Obj(_)));
        let load = if edited { String::new() } else { format!("load {:.0} ms, ", num(&v, "load_ms")) };
        let _ = writeln!(o, "remarks: {load}check {:.0} ms wall; {rechecked} of {total} bodies checked, {:.0} ms CPU", num(&v, "check_ms"), num(&v, "bodies_cpu_ms"));
        let phases: f64 = rows(&v, "phases").iter().map(|p| num(p, "ms")).sum();
        if edited { let _ = writeln!(o, "  {:>9.1} ms  before the check: the edit parsed, its crates collected again", (num(&v, "check_ms") - phases).max(0.0)); }
        for p in rows(&v, "phases") { let _ = writeln!(o, "  {:>9.1} ms  {}", num(p, "ms"), text(p, "name")); }
        let crates = rows(&v, "crates");
        if !crates.is_empty() { let _ = writeln!(o, "remarks: body checks by crate (CPU)"); }
        for c in crates { let _ = writeln!(o, "  {:>9.1} ms  {:>6} bodies  {}", num(c, "cpu_ms"), num(c, "bodies"), text(c, "name")); }
        let bodies = rows(&v, "bodies");
        if !bodies.is_empty() { let _ = writeln!(o, "remarks: slowest bodies (CPU ms: all, typeck, borrowck, evaluation)"); }
        for b in bodies { let _ = writeln!(o, "  {:>9.1} {:>8.1} {:>8.1} {:>8.1}  {}", num(b, "cpu_ms"), num(b, "typeck_ms"), num(b, "borrowck_ms"), num(b, "eval_ms"), place(b)); }
    } else {
        let _ = writeln!(o, "remarks: no check ran for this request (nothing changed); `makepad check --remarks <package>` measures every body");
    }
    if let Some(w) = v.get("widest") {
        let why = text(w, "unknown");
        if !why.is_empty() { let _ = writeln!(o, "remarks: what an edit reaches is not known: {why}"); return o; }
        let _ = writeln!(o, "remarks: widest items: of {} bodies, those checked again after an edit of the item's interface, and those that name it", num(w, "bodies"));
        let _ = writeln!(o, "  ({} of them after any such edit a name in their crate's text shows. A served edit of a trait, trait impl, constant, alias, macro or `use` checks every body above it)", num(w, "always"));
        for r in rows(w, "items") {
            let same = num(r, "same_name") - 1.0;
            let _ = writeln!(o, "  {:>7} {:>7}  {}{}", num(r, "rechecked"), num(r, "dependents"), place(r), if same > 0.0 { format!("  (and {same} more of its name)") } else { String::new() });
        }
    }
    o
}

/// A plain `check [--json] <package>` goes to the workspace's check server (`auto_serve`), started
/// when none runs, and falls back quietly to the one-shot check when none answers. Flags changing
/// compilation retain their one-shot meaning. `--serve` insists (an explicit --serve with such
/// flags is rejected, never ignored); `--no-serve` always checks in-process.
pub fn check(sess: &std::sync::Arc<crate::Session>, args: &[String]) -> i32 {
    let grants = crate::options::grant_words(&sess.options, &sess.runtime);
    let args = match crate::check_packages::check_packages(args, &grants) {
        Ok(a) => a,
        Err(code) => return code,
    };
    let (remarks, args) = match Remarks::parse(&args, std::env::var("RELAX_CHECK_REMARKS").ok().as_deref()) {
        Ok(r) => r,
        Err(e) => { eprintln!("relax: {e}"); return 2; }
    };
    let args = &args[..];
    let start = args.iter().any(|a|a=="--serve");
    if let Some(ask) = &remarks {
        if start && ask.filter.is_some() { eprintln!("relax: --remarks=<fn filter> builds in-process; drop --serve"); return 2; }
        if !start {
            let rest: Vec<String> = args.iter().filter(|a| *a != "--no-serve").cloned().collect();
            return crate::check::remarks(sess, &rest, ask);
        }
    }
    let never = args.iter().any(|a|a=="--no-serve");
    let json = args.iter().any(|a|a=="--json");
    let rest: Vec<_> = args.iter().filter(|a| !matches!(a.as_str(),"--serve"|"--no-serve"|"--json")).collect();
    if start && never { eprintln!("relax: --serve and --no-serve conflict"); return 2; }
    // the check server reads the program for the target it was started with: a check for
    // another one (RELAX_CHECK_TARGET) runs here
    let cross = sess.options.check_target != crate::options::CheckTarget::Host;
    if start && cross { eprintln!("relax: --serve checks this machine's target; a RELAX_CHECK_TARGET check runs in-process (--no-serve)"); return 2; }
    // nor does it hold a grant (it is started with none, whoever starts it): a check with one
    // runs here, as one without never takes a server's
    if start && !grants.is_empty() { eprintln!("relax: --serve checks without grants; a check with {} runs in-process (--no-serve)", grants.join(" ")); return 2; }
    if start && (rest.len() != 1 || rest[0].starts_with('-')) { eprintln!("relax: --serve supports check [--json] <package>; use --no-serve for other check options"); return 2; }
    let auto = !start && auto_serve(&rest, never, cross, !grants.is_empty(), crate::progenv::host_env().detached_remove,
        |k| std::env::var_os(k).map(|v| v.to_string_lossy().into_owned()));
    if start || auto {
        let reach = if start { Reach::Explicit } else { Reach::Auto };
        let response = connect(sess, reach).and_then(|dir|request(&dir,"check",&match &remarks {
            Some(ask) => format!("{{\"pkg\":{},\"remarks\":{}}}",quote(rest[0]),ask.top),
            None => format!("{{\"pkg\":{}}}",quote(rest[0])),
        }));
        match response {
            Ok(v) => {
                for d in v.get("diagnostics").map_or(&[][..],Json::arr) {
                    if json { println!("{}",encode(d)); }
                    else { eprintln!("{}:{}:{}: {}",d.get("file").map_or("",Json::str),d.get("line").map_or(0.0,Json::num) as u32,d.get("col").map_or(0.0,Json::num) as u32,d.get("message").map_or("",Json::str)); }
                }
                let summary = v.get("summary").unwrap_or(&Json::Null);
                let errors = summary.get("errors").map_or(0.0,Json::num) as usize;
                let warnings = summary.get("warnings").map_or(0.0,Json::num) as usize;
                let ms = summary.get("ms").map_or(0.0,Json::num) as u64;
                if json { println!("{{\"type\":\"summary\",\"errors\":{errors},\"warnings\":{warnings},\"ms\":{ms}}}"); }
                else { eprintln!("relax check: {errors} errors, {ms} ms"); }
                if let (Some(ask), Some(budget)) = (&remarks, v.get("remarks")) {
                    let budget = encode(budget);
                    if ask.json { println!("{{\"type\":\"remarks\",\"schema\":1,\"check\":{budget}}}"); } else { print!("{}", budget_text(&budget)); }
                }
                return if errors == 0 { 0 } else { 1 };
            }
            Err(e) if start => { eprintln!("relax: {e}"); return 2; }
            Err(e) => if sess.options.verbose { eprintln!("relax: the check server is not available ({e}): checking in-process"); },
        }
    }
    let mut a = vec!["--check".into()]; a.extend(args.iter().filter(|a| !matches!(a.as_str(),"--serve"|"--no-serve")).cloned());
    crate::run::cmd_run(sess, &a)
}
pub fn query(sess: &std::sync::Arc<crate::Session>, method: &str, args: &[String]) -> i32 {
    let values: Vec<_> = args.iter().filter(|a|a.as_str()!="--serve" && a.as_str()!="--json").collect();
    let params = match (method, values.as_slice()) {
        ("schema", [pkg,path]) => format!("{{\"pkg\":{},\"path\":{}}}",quote(pkg),quote(path)),
        ("hover"|"definition", [pkg,path,line,col]) if line.parse::<u32>().is_ok() && col.parse::<u32>().is_ok() => format!("{{\"pkg\":{},\"path\":{},\"line\":{},\"col\":{}}}",quote(pkg),quote(&canonical(path)),line,col),
        _ => { eprintln!("usage: {tool} schema [--serve] <pkg> <item> | {tool} hover|definition [--serve] <pkg> <file> <line> <col>", tool = crate::tool_name()); return 2; }
    };
    let start = args.iter().any(|a|a=="--serve");
    let response = match connect(sess, if start { Reach::Explicit } else { Reach::Running }) {
        Ok(dir) => request(&dir,method,&params).map(|v|encode(&v)),
        Err(_) if !start => (|| -> Result<String,String> {
            crate::diag::enable();
            let mut session = Session::load(sess, &["--json".into(),values[0].to_string()])?;
            session.check();
            if method == "schema" { crate::serve_query::schema(&mut session,values[1]) }
            else { crate::serve_query::position(&mut session,&canonical(values[1]),&crate::json::parse(params.as_bytes())?,method=="definition") }
        })(),
        Err(e) => Err(e),
    };
    match response {
        Ok(v) => { println!("{v}"); 0 }, Err(e) => { eprintln!("relax: {e}"); 2 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh folder under the temp dir (removed when dropped).
    struct Scratch(PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!("relax-serve-{tag}-{}-{}", std::process::id(), crate::clock::wall_ns()));
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(std::fs::canonicalize(&dir).unwrap())
        }
    }
    impl Drop for Scratch { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

    #[test]
    fn serve_directory_key_isolates_workspaces_and_targets_without_provenance() {
        let (a, b) = (Path::new("/work/lane-a"), Path::new("/work/lane-b"));
        let k = key(a, "aarch64-apple-darwin", "dev");
        assert!(k.len() == 16 && k.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')), "16 lowercase hex digits: {k}");
        assert_eq!(k, key(a, "aarch64-apple-darwin", "dev"), "the same workspace, target and profile (any compiler build) meet in one folder");
        assert_ne!(k, key(b, "aarch64-apple-darwin", "dev"), "sibling worktrees never share a server");
        assert_ne!(k, key(a, "x86_64-unknown-linux-gnu", "dev"), "another target has its own server");
        assert_ne!(k, key(a, "aarch64-apple-darwin", "release"), "another profile has its own server");
        let cache = Scratch::new("key");
        let dir = directory_in(&cache.0, a, "aarch64-apple-darwin", "dev").unwrap();
        assert_eq!(dir, cache.0.join("serve").join(&k), "the folder is <relax dir>/serve/<key>");
        #[cfg(unix)] {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700, "the serve folder is owner-only");
        }
    }

    #[test]
    fn serve_unix_transport_peercred_short_path_and_legacy_endpoint_compat() {
        let cache = Scratch::new("transport");
        // a relax dir deep enough that `checkd.sock` beside the endpoint would pass sun_path
        let deep = cache.0.join("d".repeat(60)).join("e".repeat(40));
        let dir = directory_in(&deep, Path::new("/work/lane"), "aarch64-apple-darwin", "dev").unwrap();
        let mut lease = lock(&dir).unwrap().expect("the first server takes the lease");
        assert!(lock(&dir).unwrap().is_none(), "a second server finds the lease taken");
        let (listener, address) = listen(&dir).unwrap();
        #[cfg(unix)] {
            let Address::Unix(path) = &address else { panic!("a Unix host serves on a Unix socket: {address:?}") };
            assert!(path.to_string_lossy().len() <= 96 && path.starts_with(format!("/tmp/makepad-serve-{}", serve_os::uid())), "a long folder's socket goes to the short owner-only folder: {}", path.display());
            lease.socket = Some(path.clone());
        }
        let token = serve_os::token().unwrap();
        let mut f = crate::os::proc::create_private(&dir.join("endpoint")).unwrap();
        f.write_all(announce(&address, &token, std::process::id()).as_bytes()).unwrap();
        drop(f);
        let ep = endpoint(&dir).unwrap();
        assert_eq!((&ep.address, ep.token.as_str(), ep.pid), (&address, token.as_str(), std::process::id()), "the endpoint file reads back");
        // a connection of this user's is accepted, and its request authenticated by the token alone
        let server = std::thread::spawn(move || accept(&listener).unwrap());
        let mut client = open(&ep.address, Duration::from_secs(2)).unwrap();
        let conn = server.join().unwrap().expect("this user's connection is accepted");
        writeln!(client, "{{\"id\":1,\"token\":{},\"method\":\"status\",\"params\":{{}}}}", quote(&token)).unwrap();
        writeln!(client, "{{\"id\":2,\"token\":{},\"method\":\"status\",\"params\":{{}}}}", quote(&"0".repeat(64))).unwrap();
        let mut reader = BufReader::new(conn);
        let good = crate::json::parse(line(&mut reader).unwrap().unwrap().as_bytes()).unwrap();
        let bad = crate::json::parse(line(&mut reader).unwrap().unwrap().as_bytes()).unwrap();
        assert!(authorized(&good, &token) && !authorized(&bad, &token), "only the endpoint's token is authorized");
        assert!(error("2", -32001, "invalid token").contains("\"code\":-32001"), "a wrong token is answered -32001");
        // the endpoint of a server from before the Unix sockets (TCP), which an upgrade stops
        let legacy = parse_endpoint(&format!("41234 {} 77\n", "a".repeat(64))).unwrap();
        assert_eq!((legacy.address, legacy.pid), (Address::Tcp(41234), 77), "a legacy TCP endpoint parses");
        let spaced = parse_endpoint(&format!("unix /tmp/a b/c.sock {} 78\n", "b".repeat(64))).unwrap();
        assert_eq!(spaced.address, Address::Unix(PathBuf::from("/tmp/a b/c.sock")), "a socket path with spaces parses");
        assert!(parse_endpoint("unix relative.sock 00 1\n").is_err() && parse_endpoint("1 2\n").is_err(), "malformed endpoints are refused");
        // the lease's end removes what it published
        let socket = lease.socket.clone();
        drop(lease);
        assert!(!dir.join("endpoint").exists() && !dir.join("lock").exists(), "endpoint and lock are removed");
        assert!(socket.is_none_or(|s| !s.exists()), "the socket is removed");
    }

    /// A `code.tree` reply of a large workspace crate is over 8 MiB.
    #[test]
    fn serve_line_takes_large_replies_and_names_the_limit() {
        let mut wire = format!("{{\"id\":1,\"result\":{}}}\n", quote(&"x".repeat(11 << 20))).into_bytes();
        let got = line(&mut BufReader::new(&wire[..])).unwrap().unwrap();
        assert_eq!(got.len(), wire.len());
        assert_eq!(crate::json::parse(got.as_bytes()).unwrap().get("result").unwrap().str().len(), 11 << 20);
        wire.clear();
        wire.resize(LIMIT + 1, b'x');
        let error = line(&mut BufReader::new(&wire[..])).unwrap_err().to_string();
        assert!(error.contains("narrow the query"), "{error}");
    }

    #[test]
    fn serve_watch_tracks_source_and_manifest_edits_via_reload_watch() {
        let ws = Scratch::new("watch");
        std::fs::create_dir_all(ws.0.join("other")).unwrap();
        let write = |name: &str, text: &str| { let p = ws.0.join(name); std::fs::write(&p, text).unwrap(); canonical(&p.to_string_lossy()) };
        let manifest = write("Cargo.toml", "[workspace]\nmembers = [\"other\"]\n");
        let member = write("other/Cargo.toml", "[package]\nname = \"other\"\n");
        let lib = write("other/lib.rs", "pub fn f() {}\n");
        let idle = write("other/idle.rs", "pub fn g() {}\n");
        let found = manifests(&ws.0, [lib.clone()].into_iter());
        assert!(found.contains(&manifest) && found.contains(&member), "the workspace's and the crate's manifests are watched: {found:?}");
        assert!(found.contains(&canonical(&ws.0.join("Cargo.lock").to_string_lossy())), "the lock file is watched before it exists");
        let mut watch = ServeWatch::default();
        watch.track([lib.clone(), idle.clone()].into_iter().chain(found.iter().cloned()));
        assert!(watch.poll(true).is_empty(), "nothing changed since the paths were tracked");
        std::fs::write(&lib, "pub fn f() { let _x = 1; }\n").unwrap();
        assert_eq!(watch.poll(true), vec![lib.clone()], "a saved source is seen by the next request");
        assert!(watch.poll(true).is_empty(), "an edit is reported once");
        std::fs::write(&member, "[package]\nname = \"other\"\nversion = \"0.1.0\"\n").unwrap();
        let dirty = watch.poll(true);
        assert!(dirty == vec![member.clone()] && found.contains(&dirty[0]), "a manifest edit is seen and is a manifest: {dirty:?}");
    }

    #[test]
    fn load_check_session_keeps_code_cache_uninstalled_and_sets_eager() {
        isolated_test!(load_check_session_keeps_code_cache_uninstalled_and_sets_eager);
        let ws = Scratch::new("session");
        std::fs::write(ws.0.join("Cargo.toml"), "[package]\nname = \"serve_boot\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n[workspace]\n").unwrap();
        std::fs::write(ws.0.join("lib.rs"), "pub fn used() -> u32 { 1 }\nfn unused_fn() -> Missing { 0 }\n").unwrap();
        std::env::set_current_dir(&ws.0).unwrap();
        // the cache stays on (a warm session restores from it); nothing like RELAX_CACHE=off is set
        std::env::remove_var("RELAX_CACHE");
        std::env::set_var("RELAX_CACHE_DIR", ws.0.join("cache"));
        if std::env::var_os("RELAX_STD").is_none() { std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std")); }
        let sess = crate::session_from_env(&[]).unwrap();
        crate::diag::enable();
        let mut session = crate::run::load_check_session(&sess, &["--json".into(), "serve_boot".into()]).unwrap();
        assert!(std::env::var_os("RELAX_CACHE").is_none(), "loading a session leaves the cache setting alone");
        assert!(session.unit.cache.is_none(), "a check session installs no cached code");
        assert!(session.unit.prog.session.options.source_eager, "a check session loads eagerly, as one-shot check does");
        session.check();
        assert!(session.diagnostics().iter().any(|d| d.message.contains("Missing")), "the session reports the own crate's errors: {:?}", session.diagnostics());
        std::mem::forget(session);
    }

    /// `auto_serve` with `rest` and only the variables `vars` set (no process variable is read).
    fn auto(rest: &[&String], vars: &[(&str, &str)]) -> bool {
        auto_serve(rest, false, false, false, &["MAKEPAD_DEVHUB_LEASE"], |k| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string()))
    }

    #[test]
    fn serve_auto_spawn_is_default_and_opts_out_for_ci_env_flags_and_args() {
        let (pkg, other, flag) = ("app".to_string(), "lib".to_string(), "--tests".to_string());
        // (`--json` is no part of `rest`: `check --json app` is as plain as `check app`)
        assert!(auto(&[&pkg], &[]), "a plain check in a clean environment goes to the check server");
        for keep in [("CI", "0"), ("CI", ""), ("RUSTFLAGS", ""), ("RELAX_CACHE", "on"), ("RELAX_AUTO_SERVE", "1"), ("RELAX_NO_SERVE", "0")] {
            assert!(auto(&[&pkg], &[keep]), "{keep:?} keeps the default");
        }
        for off in [("CI", "1"), ("CI", "true"), ("RELAX_AUTO_SERVE", "0"), ("RELAX_NO_SERVE", "1"), ("DEVHUB_JOB", "J7"), ("MAKEPAD_DEVHUB_WORKER", "1"),
            ("MAKEPAD_DEVHUB_LEASE", "lease"), ("RELAX_CHECK_GROUP", "41"), ("RUSTFLAGS", "-D warnings"), ("CARGO_ENCODED_RUSTFLAGS", "-Dwarnings"),
            ("RELAX_CACHE", "verify"), ("RELAX_CACHE", "off"), ("RELAX_CACHE", "0"), ("RELAX_CACHE", "readonly"), ("RELAX_OPT", "-o3skipcold"), ("RELAX_AOT_CLASS", "full"),
            ("RELAX_REMARKS", "1"), ("RELAX_ALLOW_C", "1")] {
            assert!(!auto(&[&pkg], &[off]), "{off:?} checks in-process");
        }
        assert!(!auto(&[], &[]) && !auto(&[&pkg, &other], &[]) && !auto(&[&flag, &pkg], &[]) && !auto(&[&flag], &[]), "anything but one package checks in-process");
        let clean = |_: &str| None;
        assert!(!auto_serve(&[&pkg], true, false, false, &[], clean), "--no-serve checks in-process");
        assert!(!auto_serve(&[&pkg], false, true, false, &[], clean), "another target checks in-process");
        assert!(!auto_serve(&[&pkg], false, false, true, &[], clean), "a check with a grant checks in-process");
    }

    #[test]
    fn serve_status_names_compiler_workspace_and_environment_a_client_checks_against() {
        let root = Path::new("/work/lane");
        let key = format!("{:032x}", 7u128);
        let status = |compiler: &str, workspace: &str, env: &str| crate::json::parse(format!("{{\"workspace\":{},\"compiler\":{},\"env_key\":{},\"packages\":[],\"uptime_s\":1.0}}",
            quote(workspace), quote(compiler), quote(env)).as_bytes()).unwrap();
        let mine = crate::jit::PROVENANCE;
        assert_eq!(serves(&status(mine, "/work/lane", &key), root, &key), Ok(()), "this compiler's server of this workspace and environment serves");
        assert_eq!(serves(&status(mine, "/work/lane-b", &key), root, &key), Err(Mismatch::Setting("workspace")));
        assert_eq!(serves(&status(mine, "/work/lane", &format!("{:032x}", 8u128)), root, &key), Err(Mismatch::Setting("environment")));
        assert_eq!(serves(&status("another build", "/work/lane", &key), root, &key), Err(Mismatch::Compiler("another build".into())));
        let unnamed = crate::json::parse(b"{\"workspace\":\"/work/lane\"}").unwrap();
        assert_eq!(serves(&unnamed, root, &key), Err(Mismatch::Compiler("unnamed".into())), "a server that names no compiler is another's");
    }

    #[test]
    fn serve_idle_defaults_to_ten_minutes_then_env_then_flag() {
        assert_eq!(idle_minutes(None, None), Ok(Duration::from_secs(600)), "an idle server exits after 10 minutes");
        assert_eq!(idle_minutes(None, Some("2".into())), Ok(Duration::from_secs(120)), "RELAX_SERVE_IDLE_MIN sets it");
        assert_eq!(idle_minutes(Some("1"), Some("2".into())), Ok(Duration::from_secs(60)), "--idle-min wins over the variable");
        assert!(idle_minutes(None, Some("soon".into())).is_err() && idle_minutes(Some("0"), None).is_err(), "no idle time but a positive number of minutes");
    }

    /// Servers started together: exactly one claims the folder and the others read its endpoint;
    /// the one that claimed it exits once idle and leaves no endpoint, socket or lock behind.
    #[test]
    fn serve_concurrent_start_elects_one_server_and_idle_exit_cleans_up() {
        let cache = Scratch::new("elect");
        let root = Path::new("/work/elect");
        let dir = directory_in(&cache.0, root, "aarch64-apple-darwin", "dev").unwrap();
        let barrier = std::sync::Barrier::new(2);
        let race = || { barrier.wait(); claim(&dir).unwrap() };
        let claims: Vec<Claim> = std::thread::scope(|s| {
            let (a, b) = (s.spawn(race), s.spawn(race));
            [a.join().unwrap(), b.join().unwrap()].into_iter().flatten().collect()
        });
        assert_eq!(claims.len(), 1, "exactly one of two servers started together claims the folder");
        let won = claims.into_iter().next().unwrap();
        assert_eq!(published(&dir, Duration::from_secs(2)).unwrap(), won.announcement, "the other reads the endpoint of the one that claimed");
        assert!(lock(&dir).unwrap().is_none(), "a third finds the lease taken");
        let socket = won.lease.socket.clone();
        let started = Instant::now();
        serve_until_idle(&std::sync::Arc::new(crate::Session::default()), root, won, Duration::from_millis(30), &format!("{:032x}", 1u128)).unwrap();
        assert!(started.elapsed() < Duration::from_secs(1), "an idle server exits at its idle limit: {:?}", started.elapsed());
        assert!(!dir.join("endpoint").exists() && !dir.join("lock").exists(), "the idle exit removes the endpoint and the lock");
        assert!(socket.is_none_or(|s| !s.exists()), "the idle exit removes the socket");
        assert!(lock(&dir).unwrap().is_some(), "the next server claims the folder");
    }

    #[test]
    fn remarks_words_are_parsed_and_kept_from_the_check() {
        let of = |s: &str, env: Option<&str>| Remarks::parse(&s.split_whitespace().map(str::to_string).collect::<Vec<_>>(), env).map(|(r, rest)| (r, rest.join(" ")));
        let ask = |top, json| Some(Remarks { filter: None, top, json });
        assert_eq!(of("--serve app", None), Ok((None, "--serve app".into())), "not asked for");
        assert_eq!(of("app", Some("0")), Ok((None, "app".into())));
        assert_eq!(of("app", Some("1")), Ok((ask(REMARKS_TOP, false), "app".into())), "RELAX_CHECK_REMARKS=1");
        assert_eq!(of("--serve --remarks app", None), Ok((ask(15, false), "--serve app".into())));
        assert_eq!(of("--remarks=7 app", None), Ok((ask(7, false), "app".into())));
        for words in ["--remarks --remarks-top 3 app", "--remarks-top=3 app"] { assert_eq!(of(words, None), Ok((ask(3, false), "app".into())), "{words}"); }
        assert_eq!(of("app --remarks-json", None), Ok((ask(15, true), "app".into())));
        assert_eq!(of("--json --remarks app", None), Ok((ask(15, true), "--json app".into())));
        assert_eq!(of("--remarks=view::draw app", None), Ok((Some(Remarks { filter: Some("view::draw".into()), top: 15, json: false }), "app".into())), "O3 remarks of a fn");
        for bad in ["--remarks= app", "--remarks=0 app", "--remarks-top app", "app --remarks-top", "--remarks-top=0 app"] { assert!(of(bad, None).is_err(), "{bad}"); }
    }
}
