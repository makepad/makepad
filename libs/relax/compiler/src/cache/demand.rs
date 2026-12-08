//! Demand parts reference exact sections of per-crate front images. A planning
//! stream can differ from the parser's stream (or belong to an unselected file);
//! only those missing sections are written, in the same existing crate store.
use super::*;
use crate::crate_image::{DemandSlice, DemandWriter};
use crate::image::{Reader, Writer};
use crate::lexer::Tok;
use std::sync::Arc;

/// The stores one parallel job's crates read, each opened once: every crate's part names the same
/// run store, and opening one copies its index.
pub(super) struct OpenStores(relax_session::sync::Mutex<HashMap<String, Arc<Store>>>);

impl OpenStores {
    pub(super) fn new() -> Self {
        Self(relax_session::sync::Mutex::new(HashMap::new()))
    }

    /// The store `name` under `dir` with `key`'s place in its index. A key it lacks may have been
    /// committed since it was opened: only then is it opened again.
    fn find(&self, dir: &std::path::Path, name: &str, key: u128) -> Option<(Arc<Store>, usize)> {
        let at = |st: &Store| st.index.binary_search_by_key(&key, |e| e.key).ok();
        let mut stores = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(st) = stores.get(name) {
            if let Some(i) = at(st) { return Some((st.clone(), i)); }
        }
        let st = Arc::new(Store::open(&dir.join(name))?);
        stores.insert(name.to_owned(), st.clone());
        let i = at(&st)?;
        Some((st, i))
    }
}

pub(super) struct Images<'a> {
    name: String,
    path: PathBuf,
    store: Arc<Store>,
    pending: Vec<NewEntry>,
    keys: HashSet<u128>,
    definitions: HashMap<usize, (u128, usize)>,
    /// per file image key: the store and entry holding it (the crate store's own, or the run
    /// store its reference names, mapped here: never the process's zone-scoped front mappings)
    main: HashMap<u128, Option<(Arc<Store>, usize)>>,
    runs: &'a OpenStores,
    reused_src: usize,
    written: usize,
}

impl<'a> Images<'a> {
    pub(super) fn open(dir: &std::path::Path, name: String, runs: &'a OpenStores) -> Option<Self> {
        let path = dir.join(&name);
        Some(Self { name, store: Arc::new(Store::open(&path)?), path,
            pending: Vec::new(), keys: HashSet::new(), definitions: HashMap::new(), main: HashMap::new(), runs, reused_src: 0, written: 0 })
    }

    fn add(&mut self, key: u128, image: Writer<'_>) {
        if self.keys.insert(key) && !self.store.index.binary_search_by_key(&key, |e| e.key).ok()
            .is_some_and(|ix| self.store.index[ix].kind == KIND_FRONT && self.store.verify_at(ix)) {
            let payload = image.finish();
            self.written += payload.len();
            self.pending.push(NewEntry { key, kind: KIND_FRONT, payload });
        }
    }

    /// The file image `key` of this crate store: inline, or in the run store its reference
    /// names; checksummed.
    fn file_image(&mut self, key: u128) -> Option<(Arc<Store>, usize)> {
        let ix = self.store.index.binary_search_by_key(&key, |e| e.key).ok()?;
        let (kind, b) = self.store.get_mapped_at(ix, key)?;
        let (st, i) = match kind {
            KIND_FRONT => (self.store.clone(), ix),
            KIND_FRONT_REF => {
                let (name, k) = front_run::decode_ref(b)?;
                if !crate::store::name_ours(name) { return None; }
                self.runs.find(self.path.parent()?, name, k)?
            }
            _ => return None,
        };
        (st.index[i].kind == KIND_FRONT && st.verify_at(i)).then_some((st, i))
    }

    pub(super) fn finish(self, profile: bool, name: &str) -> Option<()> {
        if profile {
            eprintln!("rust-demand-image-bytes: crate={name} reused_src={} added={}", self.reused_src, self.written);
        }
        if !self.pending.is_empty() { crate::store::append(&self.path, self.pending, false).ok()?; }
        Some(())
    }
}

impl DemandWriter for Images<'_> {
    fn store_name(&self) -> &str { &self.name }

    fn surface(&mut self, path: &str, hash: u128, src: &[u8], toks: &[Tok]) -> Option<(DemandSlice, DemandSlice)> {
        // The source is the file's own image's (a crate store reference to it, front_run.rs)
        // when that holds the same bytes. Demand-specific sections are decoded only while
        // replanning; the main file image stays mappable by normal warm loads.
        let main = Cache::front_key(path, hash);
        if !self.main.contains_key(&main) {
            let found = self.file_image(main);
            self.main.insert(main, found);
        }
        let matches = self.main[&main].as_ref().and_then(|(st, i)| {
            let (_, b) = st.get_mapped_at(*i, st.index[*i].key)?;
            // SAFETY: the readers are dropped here. self.main owns the verified mapping.
            let b: &'static [u8] = unsafe { std::slice::from_raw_parts(b.as_ptr(), b.len()) };
            let r = Reader::new(b)?;
            // (in whichever form the image keeps them: raw, LZ4-framed or on the disk; compact)
            Some((crate::front::image_matches_src(&r, src), crate::front::image_matches_toks(&r, toks)))
        });
        let (same_src, same_toks) = matches.unwrap_or_default();
        let src_hash = crate::crate_image::file_hash("", src);
        let toks_hash = crate::crate_image::demand_token_hash(toks);
        let mut key = Sip128::new();
        key.str("demand-front-surface-v4"); key.str(&crate::dirs::anchored(path)); key.u128(hash);
        // the worktree: payloads still hold its absolute paths (Target B removes this per payload)
        key.u128(crate::dirs::anchors_key());
        key.u128(src_hash); key.u128(toks_hash);
        key.u8(same_src as u8); key.u8(same_toks as u8);
        let key = key.finish128();
        if !same_src || !same_toks {
            self.add(key, crate::crate_image::demand_surface_image(
                if same_src { &[] } else { src }, if same_toks { &[] } else { toks }));
        }
        if same_src { self.reused_src += src.len(); }
        Some((DemandSlice { image: if same_src { main } else { key }, start: 0, len: src.len(), hash: src_hash },
            DemandSlice { image: if same_toks { main } else { key }, start: 0, len: toks.len(), hash: toks_hash }))
    }

    fn definition(&mut self, def: &crate::macros::MacroDef) -> Option<(u128, usize)> {
        // Definitions are immutable and owned by the part for this entire encode.
        // Share repeated deferred-table references without serializing them again.
        let identity = def as *const crate::macros::MacroDef as usize;
        if let Some(value) = self.definitions.get(&identity) { return Some(*value); }
        let bytes = crate::crate_image::encode(def);
        let key = crate::crate_image::file_hash("demand-front-definition-v1", &bytes);
        let value = (key, bytes.len());
        let mut image = Writer::default();
        image.add_bytes(3, bytes);
        self.add(key, image);
        self.definitions.insert(identity, value);
        Some(value)
    }
}

/// Each part reader owns its memo. A retained part names the original store, not the
/// edited graph's new fingerprint. Missing/pruned images invalidate that part; stale parts
/// can still be read solely for boundary comparison.
pub(super) struct ReadImages<'a> {
    stores: &'a OpenStores,
    images: HashMap<(String, u128), &'static [u8]>,
}
impl<'a> ReadImages<'a> {
    pub(super) fn new(stores: &'a OpenStores) -> Self {
        Self { stores, images: HashMap::new() }
    }

    pub(super) fn get(&mut self, dir: &std::path::Path, name: &str, key: u128) -> Option<&'static [u8]> {
        let id = (name.to_owned(), key);
        if let Some(bytes) = self.images.get(&id) { return Some(*bytes); }
        // The encoded name is a basename, never a path supplied to the filesystem.
        if !name.ends_with(".rcs") || std::path::Path::new(name).components().count() != 1
            || !matches!(std::path::Path::new(name).components().next(), Some(std::path::Component::Normal(_))) { return None; }
        let (store, ix) = self.stores.find(dir, name, key)?;
        // Do not expose unchecked native token discriminants to a planning worker.
        let bytes = checked_front_entry(&store, ix, key)?;
        self.images.insert(id, bytes);
        Some(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file image that keeps its source LZ4-framed and its tokens compact still serves a demand
    /// surface: both slices name the file's own image, and nothing is written again.
    #[test]
    fn surface_reuses_phase5b2_lz4_and_compact_toks() {
        let dir = std::env::temp_dir().join(format!("relax-demand-5b2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let name = "front_run-00000000005b2c0d.rcs";
        let sess = &Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let path = "demand_5b2.rs";
        let mut text = String::from("#![allow(unused)]\n");
        for i in 0..80u32 {
            text.push_str(&format!("pub fn plain_{i}(a: u32, b: u32) -> u32 {{ let s = a + b + {i}; s * 2 }}\n"));
        }
        let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", path, "test", &cfg));
        let table = Arc::new(crate::macros::MacroTable::default());
        let (mut cold, _) = crate::parser::parse_owned_ctx(sess, text.as_bytes().to_vec(), None, 2021, Some(crate::macros::MacroScope::new(table)), "test", Some(ctx), true).unwrap();
        crate::program::prepare_file(&mut cold, &cfg);
        let image = crate::front::encode(&cold);
        {
            let mapped: &'static [u8] = Box::leak(image.clone().into_boxed_slice());
            let r = Reader::new(mapped).unwrap();
            assert!(r.slice::<u8>(0, 1).is_none() && r.slice::<u32>(1, 2).is_none(), "the image holds neither raw source nor raw tokens");
        }
        let src = cold.src.to_vec();
        let toks: Vec<Tok> = cold.toks.iter().collect();
        let hash = crate::crate_image::file_hash(path, &src[..cold.src_len as usize]);
        let key = Cache::front_key(path, hash);
        crate::store::append(&dir.join(name), vec![NewEntry { key, kind: KIND_FRONT, payload: image }], false).unwrap();
        let stores = OpenStores::new();
        let mut images = Images::open(&dir, name.into(), &stores).unwrap();
        let (source, tokens) = images.surface(path, hash, &src, &toks).unwrap();
        assert_eq!((source.image, tokens.image), (key, key), "same_src and same_toks: both slices are the file's own image");
        assert_eq!(images.reused_src, src.len());
        assert!(images.pending.is_empty() && images.written == 0, "no duplicate KIND_FRONT bytes");
        // a token stream that is not the image's still gets its own
        let (source, tokens) = images.surface(path, hash, &src, &toks[1..]).unwrap();
        assert_eq!(source.image, key);
        assert_ne!(tokens.image, key);
        drop(images);
        drop(stores);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One open for a whole job, however many crates ask; a key committed after that open is found.
    #[test]
    fn a_store_is_opened_once_and_again_for_a_newer_key() {
        let dir = std::env::temp_dir().join(format!("relax-open-stores-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let name = "front_run-0123456789abcdef.rcs";
        let put = |key: u128| crate::store::append(&dir.join(name), vec![NewEntry { key, kind: KIND_FRONT, payload: vec![key as u8; 16] }], false).unwrap();
        put(1);
        let stores = OpenStores::new();
        let (a, _) = stores.find(&dir, name, 1).unwrap();
        let (b, _) = stores.find(&dir, name, 1).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        assert!(stores.find(&dir, name, 2).is_none());
        put(2);
        let (c, i) = stores.find(&dir, name, 2).unwrap();
        assert_eq!(c.get_mapped_at(i, 2).unwrap().1, [2u8; 16]);
        let path = "src/lib.rs";
        let src = b"abc def";
        let toks = [crate::lexer::Tok { kind: crate::lexer::T::Ident, lo: 0, hi: 3 },
            crate::lexer::Tok { kind: crate::lexer::T::Ident, lo: 4, hi: 7 }];
        let packed = crate::packed::PackedToks::encode(&toks);
        let mut main = Writer::default();
        main.add(1, src);
        main.add(2, packed.words());
        let hash = crate::crate_image::file_hash(path, src);
        let key = Cache::front_key(path, hash);
        crate::store::append(&dir.join(name), vec![NewEntry { key, kind: KIND_FRONT, payload: main.finish() }], false).unwrap();
        let mut images = Images::open(&dir, name.into(), &stores).unwrap();
        let (source, tokens) = images.surface(path, hash, src, &toks[..1]).unwrap();
        assert_eq!((source.image, tokens.image), (key, key));
        assert!(images.pending.is_empty(), "both prefixes live in the main image");
        let (source, tokens) = images.surface(path, hash, src, &toks[1..]).unwrap();
        assert_eq!(source.image, key);
        assert_ne!(tokens.image, key, "different tokens use the delta image");
        drop(images);
        drop((a, b, c, stores));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
