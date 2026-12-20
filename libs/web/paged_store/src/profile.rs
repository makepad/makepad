use crate::*;
use format::MetaPage;
use std::collections::HashMap;
use std::sync::Weak;

#[derive(Default)]
struct Registry {
    open: HashMap<String, Weak<Inner>>,
    states: HashMap<String, Weak<BlobState>>,
    deleted: HashMap<String, Weak<Inner>>,
}

/// Defaults to one shared 32 MiB cache and 16 MiB dirty-page allowance.
#[derive(Clone, Default)]
pub struct ProfileConfig {
    pub page_budget: Arc<ProfilePageBudget>,
}

/// One owner per physical root. The namespace mutex serializes promotion,
/// removal and cold opens. Transactions on open databases do not take it.
pub struct Profile {
    fs: Arc<dyn StorageFs>,
    pub(crate) page_budget: Arc<ProfilePageBudget>,
    _guard: Box<dyn fs::LockGuard>,
    registry: Mutex<Registry>,
}

fn db_path(origin: &str, name: &[u8]) -> String {
    let db = base32(&hash(&[b"MKPIDB-DB3\0", name])[..16]);
    format!("{origin}/d/{db}")
}

fn paths(origin: &[u8], name: &[u8]) -> (String, String) {
    let origin = Profile::origin_path(origin);
    let dir = db_path(&origin, name);
    (origin, dir)
}

fn is_tag(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
}

pub(crate) fn anchor(file: &dyn PageFile) -> Result<(Meta, u8)> {
    check(file.len()? >= 2*BLOCK, "truncated main file")?;
    let mut best: Option<(Meta, u8)> = None;
    for slot in 0..=1 {
        let mut p = MetaPage([0; PAGE_SIZE]);
        if !file.read_anchor(slot, &mut p.0)? { continue }
        if let Ok(meta) = p.decode(slot) {
            if let Some((old, _)) = &best {
                check(old.uuid == meta.uuid, "inconsistent meta UUID")?;
                if (meta.tx_id, meta.ckpt_seq) <= (old.tx_id, old.ckpt_seq) { continue }
            }
            best = Some((meta, slot));
        }
    }
    best.ok_or(StoreError::Corrupt("both meta slots invalid"))
}

impl Profile {
    /// Open with one shared [ProfilePageBudget] for all databases.
    pub fn open(fs: Arc<dyn StorageFs>) -> Result<Arc<Self>> {
        Self::open_with_config(fs, ProfileConfig::default())
    }

    /// Both open methods call [StorageFs::validate_root] before touching
    /// storage. The MakepadOS fallback allows a 111-byte absolute root,
    /// one separator and [MAX_REL_PATH_BYTES] within its 192-byte path limit.
    pub fn open_with_config(fs: Arc<dyn StorageFs>, config: ProfileConfig) -> Result<Arc<Self>> {
        fs.validate_root()?;
        let guard = fs.try_lock_exclusive("lock")?;
        fs.ensure_durable_dir_chain("o")?;
        let profile = Arc::new(Self {
            fs, page_budget: config.page_budget, _guard: guard, registry: Mutex::default(),
        });
        let fs = &profile.fs;
        for org in fs.list_dir("o")? {
            if !is_tag(&org, 26) { continue }
            let origin = format!("o/{org}");
            profile.ensure_origin(&origin)?;
            for tag in fs.list_dir(&format!("{origin}/p"))? {
                check(is_tag(&tag, 16), "staging name")?;
                profile.discard_stage(&origin, &tag)?;
            }
            for name in fs.list_dir(&format!("{origin}/b"))? {
                if name.starts_with("t.") { fs.remove_file(&format!("{origin}/b/{name}"))?; }
            }
        }
        profile.reap()?;
        Ok(profile)
    }

    fn ensure_origin(&self, origin: &str) -> Result<()> {
        for sub in ["d", "b", "p", "x"] {
            self.fs.ensure_durable_dir_chain(&format!("{origin}/{sub}"))?;
        }
        Ok(())
    }

    fn discard_stage(&self, origin: &str, tag: &str) -> Result<()> {
        self.fs.rename_dir(&format!("{origin}/p/{tag}"), &format!("{origin}/x/{tag}"))?;
        self.fs.sync_dir(&format!("{origin}/x"))?;
        self.fs.sync_dir(&format!("{origin}/p"))?;
        Ok(())
    }

    /// Called by the maintenance worker, including after releasing old pins.
    pub fn reap(&self) -> Result<()> {
        let mut r = self.registry.lock().unwrap();
        for org in self.fs.list_dir("o")? {
            if !is_tag(&org, 26) { continue }
            let origin = format!("o/{org}");
            let trash = format!("{origin}/x");
            for tag in self.fs.list_dir(&trash)? {
                check(is_tag(&tag, 16), "deletion marker")?;
                let key = format!("{origin}/{tag}");
                if let Some(db) = r.deleted.get(&key).and_then(Weak::upgrade) {
                    if !db.coord.lock().unwrap().active_readers.is_empty() { continue }
                }
                let state = r.states.get(&key).and_then(Weak::upgrade);
                self.fs.sync_dir(&format!("{origin}/d"))?;
                self.fs.sync_dir(&trash)?;
                if blob_store::reap(&*self.fs, &origin, &tag, state.as_deref())? {
                    r.deleted.remove(&key);
                    r.states.remove(&key);
                }
            }
        }
        r.open.retain(|_, db| db.strong_count() > 0);
        r.states.retain(|_, state| state.strong_count() > 0);
        Ok(())
    }

    fn fresh_uuid(&self, origin: &str) -> Result<Uuid> {
        let mut used = BTreeSet::new();
        for sub in ["p", "x"] {
            used.extend(self.fs.list_dir(&format!("{origin}/{sub}"))?);
        }
        for name in self.fs.list_dir(&format!("{origin}/d"))? {
            let main = self.fs.open_read_only(&format!("{origin}/d/{name}/m"))?;
            used.insert(base32(&anchor(&*main)?.0.uuid[..10]));
        }
        loop {
            let mut uuid = [0;16];
            makepad_network::os_random(&mut uuid)?;
            if !used.contains(&base32(&uuid[..10])) { return Ok(uuid) }
        }
    }

    pub fn storage(&self) -> &dyn StorageFs { self.fs.as_ref() }

    /// Share admission with other physical roots of the same browser profile.
    /// Page caches and their keys remain private to each database incarnation.
    pub fn page_budget(&self) -> Arc<ProfilePageBudget> { self.page_budget.clone() }

    pub fn origin_path(origin: &[u8]) -> String {
        let org = base32(&hash(&[b"MKPIDB-ORG3\0", origin])[..16]);
        format!("o/{org}")
    }

    /// Recover every database of a cold origin. The application header holds
    /// the unhashed database name, so no additional name catalog is needed.
    pub fn open_origin(self: &Arc<Self>, origin: &[u8], config: Config,
        validate: &ValidateHeader<'_>) -> Result<Vec<PagedDb>> {
        let origin = Self::origin_path(origin);
        let mut r = self.registry.lock().unwrap();
        self.ensure_origin(&origin)?;
        let mut databases = Vec::new();
        for tag in self.fs.list_dir(&format!("{origin}/d"))? {
            check(is_tag(&tag, 26), "database directory")?;
            let dir = format!("{origin}/d/{tag}");
            if r.open.get(&dir).and_then(Weak::upgrade).is_some() { return Err(StoreError::Busy) }
            let check_name = |header: &AppMetaHeader, snapshot: &ReadSnapshot| {
                check(db_path(&origin, &header.app_tag) == dir, "database name mismatch")?;
                validate(header, snapshot)
            };
            databases.push(self.load(&mut r, &origin, &dir, config, Some(&check_name))?);
        }
        Ok(databases)
    }

    pub fn create(self: &Arc<Self>, origin: &[u8], name: &[u8], config: Config,
        init: impl FnOnce(&mut WriteTx<'_>) -> Result<()>) -> Result<PagedDb> {
        let stage = self.stage_in(&Self::origin_path(origin), name, config)?;
        let mut tx = stage.database().write()?;
        init(&mut tx)?;
        tx.commit(Durability::Relaxed)?;
        stage.promote()
    }

    /// Begin a bootstrap that can span multiple worker requests. A private
    /// migration root can be used to atomically install a set of databases.
    pub fn stage_in(self: &Arc<Self>, origin: &str, name: &[u8], config: Config) -> Result<StagedDb> {
        let tag = origin.strip_prefix("o/").or_else(|| origin.strip_prefix("p/"));
        if !tag.is_some_and(|s| !s.is_empty() && s.len() <= 30 && !s.contains('/')) {
            return Err(StoreError::Invalid("staging root"))
        }
        let dir = db_path(origin, name);
        let mut r = self.registry.lock().unwrap();
        self.ensure_origin(origin)?;
        if self.fs.list_dir(&format!("{origin}/d"))?.iter().any(|n| dir.ends_with(n)) {
            return Err(StoreError::Busy)
        }
        let uuid = self.fresh_uuid(origin)?;
        let tag = base32(&uuid[..10]);
        let stage = format!("{origin}/p/{tag}");
        self.fs.ensure_durable_dir_chain(&stage)?;
        let meta = Meta { uuid, next_page_id: 2, ..Meta::default() };
        let db = self.attach(&mut r, origin, &stage, config, meta, 0, Some(dir.clone()))?;
        Ok(StagedDb { db: Some(db), dir })
    }

    pub fn open_db(self: &Arc<Self>, origin: &[u8], name: &[u8], config: Config,
        validate_app_header: Option<&ValidateHeader<'_>>) -> Result<PagedDb> {
        let (origin, dir) = paths(origin, name);
        let mut r = self.registry.lock().unwrap();
        if r.open.get(&dir).and_then(Weak::upgrade).is_some() { return Err(StoreError::Busy) }
        // A previous promotion may have failed after the rename.
        self.fs.sync_dir(&format!("{origin}/d"))?;
        self.load(&mut r, &origin, &dir, config, validate_app_header)
    }

    fn load(self: &Arc<Self>, r: &mut Registry, origin: &str, dir: &str, config: Config,
        validate: Option<&ValidateHeader<'_>>) -> Result<PagedDb> {
        let file = self.fs.open_read_only(&format!("{dir}/m"))?;
        let (meta, slot) = anchor(&*file)?;
        let db = self.attach(r, origin, dir, config, meta, slot, None)?;
        wal::recover(&db)?;
        if let Some(validate) = validate {
            let snapshot = db.snapshot()?;
            validate(snapshot.app_header(), &snapshot)?;
        }
        blob_store::sweep(&db)?;
        r.open.insert(dir.to_string(), Arc::downgrade(&db.0));
        Ok(db)
    }

    fn attach(self: &Arc<Self>, r: &mut Registry, origin: &str, dir: &str,
        config: Config, meta: Meta, slot: u8, destination: Option<String>) -> Result<PagedDb> {
        let tag = base32(&meta.uuid[..10]);
        let key = format!("{origin}/{tag}");
        let blobs = r.states.get(&key).and_then(Weak::upgrade).unwrap_or_default();
        r.states.insert(key, Arc::downgrade(&blobs));
        let main = match &destination {
            Some(target) => self.fs.create_staged(&format!("{dir}/m"), &format!("{target}/m"))?,
            None => self.fs.open_page_file(&format!("{dir}/m"), false)?,
        };
        Ok(PagedDb(Arc::new(Inner {
            fs: self.fs.clone(), profile: self.clone(), main, config, uuid: meta.uuid,
            origin: origin.to_string(), dir: dir.to_string(), destination, tag, blobs,
            cache: Cache::new(config.cache_bytes, &self.page_budget),
            writing: Mutex::new(false), writable: Default::default(), checkpointer: Mutex::new(()), maintenance: Mutex::new(()),
            unlink_enabled: Arc::new(Mutex::new(true)),
            coord: Mutex::new(DbCoord {
                anchor_tx_id: meta.tx_id, durable_tx_id: meta.tx_id, max_gen: meta.wal_gen,
                durable_gen: 0, fenced: false, deleted: false, trimming: false, anchor: meta.clone(), anchor_slot: slot,
                published: Arc::new(Published { meta, wal_chain: Arc::from([]) }),
                active_readers: BTreeMap::new(), pinned_wal: BTreeMap::new(), allocator: Allocator::default(),
            }),
        })))
    }
}

/// A private bootstrap directory. Aborted stages become ordinary trash so
/// incarnation-scoped blob pins protect them exactly as for a deleted DB.
pub struct StagedDb {
    db: Option<PagedDb>,
    dir: String,
}

impl StagedDb {
    pub fn database(&self) -> &PagedDb { self.db.as_ref().unwrap() }

    pub fn promote(mut self) -> Result<PagedDb> {
        let db = self.database();
        let profile = db.profile.clone();
        let mut r = profile.registry.lock().unwrap();
        if Arc::strong_count(&db.0) != 1 { return Err(StoreError::Busy) }
        let (origin, stage, config) = (db.origin.clone(), db.dir.clone(), db.config);
        let fs = &profile.fs;
        anchor(&*db.main)?;
        fs.sync_dir(&stage)?;
        // Close before renaming, including on filesystems without open-file rename.
        drop(self.db.take());
        fs.rename_dir(&stage, &self.dir)?;
        fs.sync_dir(&format!("{origin}/d"))?;
        fs.sync_dir(&format!("{origin}/p"))?;
        if fs.caps().namespace_durability != NamespaceDurability::PosixDirSync {
            fs.open_page_file(&format!("{}/m", self.dir), false)?.sync_all()?;
        }
        profile.load(&mut r, &origin, &self.dir, config, None)
    }
}

impl Drop for StagedDb {
    fn drop(&mut self) {
        let Some(db) = self.db.take() else { return };
        let (profile, origin, tag) = (db.profile.clone(), db.origin.clone(), db.tag.clone());
        drop(db);
        let _registry = profile.registry.lock().unwrap();
        if let Err(e) = profile.discard_stage(&origin, &tag) {
            eprintln!("staging cleanup deferred: {e}");
        }
    }
}

impl PagedDb {
    pub fn delete_database(&self) -> Result<()> {
        let mut r = self.profile.registry.lock().unwrap();
        let _maintenance = self.maintenance.lock().unwrap();
        let _checkpoint = self.checkpointer.lock().unwrap();
        let _writer = self.writer(true)?;
        self.coord.lock().unwrap().available()?;
        let mut enabled = self.unlink_enabled.lock().unwrap();
        let trash = format!("{}/x", self.origin);
        self.fs.rename_dir(&self.dir, &format!("{trash}/{}", self.tag))?;
        *enabled = false;
        self.coord.lock().unwrap().deleted = true;
        self.cache.retire();
        r.open.remove(&self.dir);
        r.deleted.insert(format!("{}/{}", self.origin, self.tag), Arc::downgrade(&self.0));
        self.fs.sync_dir(&format!("{}/d", self.origin))?;
        self.fs.sync_dir(&trash)?;
        Ok(())
    }
}

#[test]
fn path_budget() {
    let (origin, db) = paths(b"origin", b"name");
    let tag = base32(&[0;10]);
    let h = base32(&[0;16]);
    for (path, expected) in [
        (format!("{db}/m"), 59),
        (format!("{db}/w.{:x}", u64::MAX), 76),
        (format!("{db}/s.{:x}", u64::MAX), 76),
        (format!("{origin}/b/{tag}_{h}"), 74),
        (format!("{origin}/b/t.{tag}.{:x}.{:x}", u64::MAX, u32::MAX), 75),
        (format!("{origin}/p/{tag}/m"), 49),
        (format!("{origin}/x/{tag}/w.{:x}", u64::MAX), 66),
        (format!("p/mig_{h}/b/{tag}_{h}"), 78),
    ] {
        assert_eq!(path.len(), expected);
        assert!(expected <= MAX_REL_PATH_BYTES);
    }
}
