//! A private front reads one immutable PoolV2 generation. The launch owns
//! the source, environments, ledger verdicts and attached Store pages.

use super::pool_live::{LedgerCheck, LedgerRules, PoolGenerationLease, Stores, store_env};
use super::pool_publish::PoolPublisher;
use super::pool_runtime::{LiveBackend, embedded_key, host_abi_flags};
use super::{Cache, Mode, OpenFrom, PendingRecord, decode_ledger, ledger_include_sites};
use crate::crates::{CrateEnv, LeaseInputs};
use crate::jit::Unit;
use crate::sip::{LATE_CONFIG_ENV, LATE_ENV, LATE_FILE, late_base, late_hash};
use crate::vfs::{ScopedVfs, is_under_normalized, normalize_path, relative_path};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

pub(super) enum Lease {
    Reader,
    Edited,
    Producer(Arc<LeaseInputs>),
}

impl PendingRecord {
    /// Validate the complete set of bodies that supplied an O3 build,
    /// including the indirect inputs retained by its certificate.
    pub(crate) fn lease_inputs_verified(&self, check: impl FnMut(u32) -> bool) -> bool {
        self.o3.is_some() && self.digest.is_some() && !self.unverified && self.pending.is_empty()
            && self.deps.iter().chain(&self.inlined).chain(&self.nocapture).copied()
                .chain(self.nounwind.iter().filter(|x| x.1).map(|x| x.0)).all(check)
    }
}

type Envs = HashMap<String, Option<Arc<CrateEnv>>>;

/// Cargo can give a library and its binary the same name. Code keys use
/// node identities, but a late-input ledger names only the crate.
pub(super) fn named_crates(names: &[String]) -> HashMap<&str, Option<u32>> {
    let mut nodes = HashMap::new();
    for (i, name) in names.iter().enumerate() {
        nodes.entry(name.as_str()).and_modify(|id| *id = None).or_insert(Some(i as u32));
    }
    nodes
}

/// A missing entry rejects every ledger that reads that name, even for
/// file and config reads which don't need a CrateEnv.
fn ledger_envs(names: &[String], env: impl Fn(u32) -> Option<Arc<CrateEnv>>) -> Envs {
    named_crates(names).into_iter().filter_map(|(name, id)| Some((name.to_owned(), env(id?)))).collect()
}

/// Generated includes outside the source tree have no LeaseVfs path.
/// Freeze only reads already observed by this front. A build directory
/// can be reused by the next compilation, so never reopen those files.
fn generated_files(envs: &Envs) -> HashMap<(String, u8, String), u128> {
    let mut inputs = envs.values().flatten().filter_map(|env| env.lease_inputs());
    let Some(graph) = inputs.next() else { return HashMap::new() };
    if !inputs.all(|other| Arc::ptr_eq(graph, other)) { return HashMap::new(); }
    let absent = late_hash(None);
    graph.snapshot().unwrap_or_default().into_iter().filter_map(|(krate, kind, path, hash)| {
        if late_base(kind) != LATE_FILE || hash == absent { return None; }
        let env = envs.get(&krate)?.as_ref()?;
        env.lease_inputs()?;
        // Only a graph binding counts, never OUT_DIR from the launch environment.
        let (_, out) = env.vars().find(|&(key, _)| key == "OUT_DIR")?;
        if !out.starts_with('/') || out.starts_with("//") || out == "/" || out != normalize_path(out)
            || path == out || path != normalize_path(&path) || !is_under_normalized(&path, out) { return None; }
        Some(((krate, kind, path), hash))
    }).collect()
}

/// Owner jobs need not inherit the source TLS that parsed this front.
/// A lookup here never falls through to process files or variables.
fn lease_ledger(source: Arc<dyn ScopedVfs>, envs: Envs, config: &[(String, String)]) -> LedgerCheck {
    let generated = generated_files(&envs);
    // As in config_env_value, the first definition wins.
    let config: HashMap<_, _> = config.iter().rev().cloned().collect();
    Arc::new(move |ledger| {
        let rows = decode_ledger(ledger)?;
        ledger_include_sites(ledger)?;
        for (krate, kind, name, recorded) in rows {
            let Some(env) = envs.get(&krate) else { return Some(false) };
            if name.contains('\0') { return Some(false); }
            let current = match late_base(kind) {
                LATE_ENV => late_hash(env.as_ref()?.get(&name).map(str::as_bytes)),
                LATE_CONFIG_ENV => late_hash(config.get(&name).map(String::as_bytes)),
                LATE_FILE => {
                    let path = Path::new(source.cwd()).join(&name);
                    if let Some(rel) = relative_path(path.to_str()?, source.root()) {
                        match source.read(&rel) {
                            Ok(bytes) => late_hash(Some(&bytes)),
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => late_hash(None),
                            Err(_) => return Some(false),
                        }
                    } else {
                        let Some(&hash) = generated.get(&(krate, kind, name)) else { return Some(false) };
                        hash
                    }
                }
                _ => return Some(false),
            };
            if current != recorded { return Some(false); }
        }
        Some(true)
    })
}

impl Cache {
    /// Open against the pinned source used to construct `u`. No compatible
    /// Store is a cold start, including when a pool contains only images.
    pub fn open_lease<B: LiveBackend>(u: &Unit, publisher: Arc<PoolPublisher<B>>, app: &str,
        source: Arc<dyn ScopedVfs>, config: &[(String, String)]) -> Result<Option<Self>, String>
    where B::Lease: Sync {
        let Some(pin) = PoolGenerationLease::pin(publisher).map_err(|e| e.to_string())? else { return Ok(None) };
        let mut cache = Self::open_pool_from(OpenFrom::with(u, &u.prog, &u.tcx), Mode::ReadOnly, None)?;
        if cache.crate_by_ident.len() != cache.crate_ident.len() { return Ok(None); }
        let envs = ledger_envs(&cache.crate_names, |id| u.prog.crates[id as usize].env().cloned());
        let key = embedded_key(app, &u.session.options);
        let env = store_env(cache.pool_view(), host_abi_flags(&u.session.options));
        let rules = LedgerRules { check: lease_ledger(source, envs, config), required: true };
        let stores = Stores::open_with(Arc::new(pin), key, env, rules, |_, pin, files| {
            let (publisher, lease) = pin.backend();
            publisher.detach(lease, files)
        }).map_err(|e| e.to_string())?;
        let Some(stores) = stores else { return Ok(None) };
        cache.live.lease = Some(Lease::Reader);
        cache.attach_stores(Some(stores));
        Ok(Some(cache))
    }

    /// On the owner, before the first live edit. Existing links still
    /// need their original Store records for reload dependency checks.
    pub fn invalidate_lease(&mut self) {
        if matches!(self.live.lease, Some(Lease::Reader)) { self.live.lease = Some(Lease::Edited); }
    }

    /// Select the trusted prewarm graph before recording any slot keys.
    pub fn set_lease_inputs(&mut self, inputs: Arc<LeaseInputs>) {
        assert!(self.pool_only() && self.mode == Mode::On && self.slot_keys.is_empty() && self.live.stores.is_none());
        self.live.lease = Some(Lease::Producer(inputs));
    }

    pub(crate) fn is_lease_producer(&self) -> bool {
        matches!(self.live.lease, Some(Lease::Producer(_))) && self.pool_only() && self.mode == Mode::On
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::encode_ledger_sites;
    use crate::sip::{LATE_HOLE, LATE_ITEMS};
    use std::io;

    struct View(&'static str);

    impl ScopedVfs for View {
        fn root(&self) -> &str { "/fixture" }
        fn cwd(&self) -> &str { "/fixture/src" }
        fn identity(&self) -> String { self.0.into() }
        fn read(&self, rel: &str) -> io::Result<Arc<[u8]>> {
            match rel {
                "src/note" => Ok(self.0.as_bytes().into()),
                "empty" => Ok(Arc::from(&b""[..])),
                "denied" => Err(io::ErrorKind::PermissionDenied.into()),
                _ => Err(io::ErrorKind::NotFound.into()),
            }
        }
        fn metadata(&self, _: &str) -> io::Result<crate::vfs::Metadata> { Err(io::ErrorKind::NotFound.into()) }
        fn list(&self, _: &str) -> io::Result<Vec<(String, bool)>> { Err(io::ErrorKind::NotFound.into()) }
    }

    #[test]
    fn lease_ledger_reads_only_the_pinned_graph() {
        let _foreign = crate::vfs::bind_source(Arc::new(View("foreign")));
        let mut env = CrateEnv::from_recorded("app", 1, 2, &[("MODE".into(), "build".into())]);
        let inputs = Arc::new(LeaseInputs::new(vec![("MODE".into(), "fallback".into()), ("LEASE".into(), "run".into())]));
        env.bind_lease(inputs.clone());
        let vars = [("MODE".into(), "config".into()), ("MODE".into(), "later".into())];
        let env = Arc::new(env);
        let envs = ledger_envs(&["app".into(), "shell".into(), "shell".into()], |_| Some(env.clone()));
        let check = lease_ledger(Arc::new(View("local")), envs, &vars);
        let holds = |krate: &str, kind, name: &str, bytes: Option<&[u8]>| {
            let rows = [(krate.to_string(), kind, name.to_string(), late_hash(bytes))];
            check(&encode_ledger_sites(rows.iter(), Vec::new())) == Some(true)
        };
        assert!(holds("app", LATE_FILE | LATE_HOLE, "note", Some(b"local")));
        assert!(!holds("app", LATE_FILE, "/fixture/src/note", Some(b"foreign")));
        assert!(holds("app", LATE_FILE | LATE_ITEMS, "../empty", Some(b"")));
        assert!(!holds("app", LATE_FILE, "../empty", None));
        assert!(holds("app", LATE_FILE, "missing", None));
        assert!(!holds("app", LATE_FILE, "../denied", None));
        assert!(!holds("app", LATE_FILE, "../../outside", None));
        assert!(holds("app", LATE_ENV, "MODE", Some(b"build")));
        assert!(holds("app", LATE_CONFIG_ENV, "MODE", Some(b"config")));
        assert!(!holds("app", LATE_ENV, "MODE", Some(b"config")));
        assert!(holds("app", LATE_ENV, "LEASE", Some(b"run")));
        assert!(!holds("app", LATE_ENV, "LEASE", Some(b"other")));
        assert!(!holds("absent", LATE_ENV, "MODE", Some(b"build")));
        assert!(!holds("shell", LATE_ENV, "MODE", Some(b"build")));
        assert!(!holds("shell", LATE_CONFIG_ENV, "MODE", Some(b"config")));
        assert!(!holds("shell", LATE_FILE, "note", Some(b"local")));
        assert!(!holds("app", 0, crate::pmhost::UNTRACKED_CALL, None));
        assert_ne!(check(&0u32.to_le_bytes()), Some(true), "truncated ledger");
        assert!(inputs.snapshot().unwrap().is_empty());
    }

    #[test]
    fn lease_ledger_requires_observed_generated_inputs_in_their_own_output_directory() {
        let inputs = Arc::new(LeaseInputs::new(vec![("OUT_DIR".into(), "/build/unbound".into())]));
        let mut env = CrateEnv::from_recorded("lib", 1, 2, &[("OUT_DIR".into(), "/build/out".into())]);
        let mut other = CrateEnv::from_recorded("other", 3, 4, &[]);
        env.bind_lease(inputs.clone());
        other.bind_lease(inputs.clone());
        let kind = LATE_FILE | LATE_ITEMS;
        let file = "/build/out/meta.rs";
        let record = |env: &CrateEnv, path, data| crate::crates::note_late_input_in(Some(env), env.name(), kind, path, data);
        for path in [file, "/build/out/../out/meta.rs", "/build/outside/meta.rs", "/build/other/meta.rs"] {
            record(&env, path, Some(b"current"));
        }
        record(&env, "/build/out/missing.rs", None);
        record(&other, "/build/unbound/meta.rs", Some(b"current"));
        let envs = HashMap::from([("lib".into(), Some(Arc::new(env))), ("other".into(), Some(Arc::new(other)))]);
        let check = lease_ledger(Arc::new(View("local")), envs, &[]);
        let holds = |krate: &str, kind, path: &str, bytes: Option<&[u8]>| {
            let rows = [(krate.to_owned(), kind, path.to_owned(), late_hash(bytes))];
            check(&encode_ledger_sites(rows.iter(), Vec::new())) == Some(true)
        };
        assert!(holds("lib", kind, file, Some(b"current")));
        assert!(!holds("lib", kind, file, Some(b"stale")));
        assert!(!holds("lib", LATE_FILE, file, Some(b"current")));
        assert!(!holds("other", kind, file, Some(b"current")));
        assert!(!holds("other", kind, "/build/unbound/meta.rs", Some(b"current")));
        assert!(!holds("lib", kind, "/build/out/missing.rs", None));
        for path in ["/build/out/../out/meta.rs", "/build/outside/meta.rs", "/build/other/meta.rs", "/build/out/unseen.rs"] {
            assert!(!holds("lib", kind, path, Some(b"current")), "{path}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn lease_store_reader_keeps_the_installed_proof_through_an_edit() {
        isolated_test!(lease_store_reader_keeps_the_installed_proof_through_an_edit);
        use crate::cache::pool_desktop::DesktopPool;
        use crate::cache::pool_runtime::LivePoolSession;
        use crate::cache::tests::{slot, snapshot_dir, unit_over};
        use relax_pool_wire::{Digest32, PoolLease, SourceFence};

        let dir = snapshot_dir("lease-reader", "#![no_std]\npub fn leaf() -> u64 { 7 }\npub fn other() -> u64 { 1 }");
        let pool = Arc::new(PoolPublisher::new(DesktopPool::open(&dir.join("pool"), Mode::On).unwrap()));
        let readonly = Arc::new(PoolPublisher::new(DesktopPool::open(&dir.join("pool"), Mode::ReadOnly).unwrap()));
        let (mut u, crates) = unit_over(&dir, &[("app", &[])]);
        let id = slot(&u, crates["app"], "leaf");
        let open = |u: &Unit, view| Cache::open_lease(u, readonly.clone(), "app", view, &[]).unwrap();
        assert!(open(&u, Arc::new(View("first"))).is_none());
        let mut writer = Cache::open_pool_for_unit(&u).unwrap();
        let inputs = Arc::new(LeaseInputs::new(Vec::new()));
        let mut env = CrateEnv::from_recorded("app", 1, 2, &[]);
        env.bind_lease(inputs.clone());
        crate::crates::note_late_input_in(Some(&env), "app", LATE_FILE, "note", Some(b"second"));
        crate::sip::note_late_input("app", LATE_FILE, "note", Some(b"resident"));
        let ambient = crate::sip::late_inputs();
        writer.set_lease_inputs(inputs);
        let options = &u.session.options;
        let source = SourceFence { sequence: pool.source_sequence(), seal: Digest32([7; 32]) };
        let session = LivePoolSession::for_lease_prewarm(&mut writer, pool.clone(), embedded_key("app", options),
            host_abi_flags(options), Arc::new(move || (source.sequence, 0)), source, 0);
        // A relocation-free record exercises the linker without executing test bytes.
        writer.record(&u, id, &[0; 4], &[], &[], 1);
        let body = writer.slot_key(&u, id).unwrap();
        let mut write = session.snapshot(&mut writer).unwrap();
        assert_eq!(write.o3_functions(), 0);
        assert!(write.store_until(&std::sync::atomic::AtomicBool::new(true)).is_err());
        assert!(open(&u, Arc::new(View("cancelled"))).is_none());
        assert_eq!(write.store().unwrap(), 1);
        drop(write);
        // A sibling's first miss opens its other pages lazily. It must
        // still read the generation pinned before the second publication.
        let mut sibling = Cache::open_lease(&u, readonly.clone(), "other", Arc::new(View("second")), &[]).unwrap().unwrap();
        let other = slot(&u, crates["app"], "other");
        writer.record(&u, other, &[1; 4], &[], &[], 1);
        let mut write = session.snapshot(&mut writer).unwrap();
        assert_eq!(write.store().unwrap(), 2);
        drop((write, session, writer));
        assert!(sibling.lookup(&mut u, other).is_none());
        assert!(sibling.lookup(&mut u, id).is_some());
        drop(sibling);
        let generation = || *PoolGenerationLease::pin(readonly.clone()).unwrap().unwrap().selector();
        let before = generation();
        let mut moved = open(&u, Arc::new(View("changed"))).unwrap();
        assert_eq!(moved.slot_key(&u, id), Some(body));
        assert!(moved.lookup(&mut u, id).is_none());
        drop(moved);
        let view = Arc::new(View("second"));
        let source_ref = Arc::downgrade(&view);
        let mut reader = open(&u, view).unwrap();
        let pages = Arc::downgrade(reader.live.stores.as_ref().unwrap());
        assert_eq!(reader.mode, Mode::ReadOnly);
        assert!(!reader.writes_store() && !reader.takes_builds() && reader.pool_only());
        assert_eq!(reader.slot_key(&u, id), Some(body));
        assert_eq!(reader.lookup(&mut u, id).unwrap().0, [0; 4]);
        assert_eq!(reader.lookup(&mut u, other).unwrap().0, [1; 4]);
        assert_eq!(crate::sip::late_inputs(), ambient);
        reader.invalidate_lease();
        assert!(reader.lookup(&mut u, id).is_none());
        assert!(reader.is_linked(id) && reader.live.entry(body).is_some());
        reader.record(&u, id, &[1; 4], &[], &[], 1);
        assert!(reader.take_live().0.is_empty());
        assert_eq!(generation(), before);
        assert!(source_ref.upgrade().is_some() && pages.upgrade().is_some());
        drop(reader);
        assert!(source_ref.upgrade().is_none() && pages.upgrade().is_none());

        // An unrelated root can still use the unchanged dependency.
        std::fs::write(dir.join("client.rs"), "#![no_std] pub fn caller() -> u64 { app::leaf() }").unwrap();
        let (mut client, crates) = unit_over(&dir, &[("app", &[]), ("client", &["app"])]);
        let dep = slot(&client, crates["app"], "leaf");
        let caller = slot(&client, crates["client"], "caller");
        let mut reader = Cache::open_lease(&client, readonly.clone(), "client", Arc::new(View("second")), &[]).unwrap().unwrap();
        assert_eq!(reader.lookup(&mut client, dep).unwrap().0, [0; 4]);
        assert!(reader.lookup(&mut client, caller).is_none());
        drop(reader);
        client.retired = true;
        drop(client);

        // Even a different function in this leaf's crate invalidates its private key.
        std::fs::write(dir.join("app.rs"), "#![no_std]\npub fn leaf() -> u64 { 7 }\npub fn other() -> u64 { 2 }").unwrap();
        let (mut dirty, crates) = unit_over(&dir, &[("app", &[])]);
        let id = slot(&dirty, crates["app"], "leaf");
        let mut reader = open(&dirty, Arc::new(View("second"))).unwrap();
        assert_ne!(reader.slot_key(&dirty, id).unwrap(), body);
        assert!(reader.lookup(&mut dirty, id).is_none());
        drop(reader);
        u.retired = true;
        dirty.retired = true;
        drop((u, dirty, readonly, pool));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
