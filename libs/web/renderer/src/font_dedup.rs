//! Web font files shared by content across a process' tabs.
//!
//! On the UI thread, every `@font-face` whose file has the same bytes as another one registered
//! in the same `Cx` shares that face: one copy of the bytes, one `FontId` at its default
//! instance and one per weight instance a variable face was drawn at. Pages lease the face and
//! give it back; the last one to give it back unregisters every ID it had. A lease dropped
//! without `release_font` gives the face back too: the IDs it leaves wait for the next lease
//! taken or given back in that `Cx` (or [`flush_unregisters`]).
//!
//! On the site threads, [`WebFontBytes`] gives every site that loaded a file the same `Arc` of
//! its bytes, and holds none alive itself; files nobody holds are forgotten as their bucket is
//! next used, or all at once by [`WebFontBytes::prune`].
//!
//! A file is found by its length and a 128-bit hash, then compared byte for byte, so two
//! different files never share. Cost per put: two hash passes over the file, and one byte
//! comparison when a file with that key is held.
#![forbid(unsafe_code)]

use makepad_widgets::makepad_draw::shader::draw_text::{register_font_bytes_with_variations, unregister_font};
use makepad_widgets::makepad_draw::text::font::FontId;
use makepad_widgets::*;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hasher};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

/// The OpenType optical size axis.
const OPSZ_TAG: u32 = u32::from_be_bytes(*b"opsz");

/// A font file's length and a 128-bit hash of its bytes: only files with equal keys are
/// compared byte for byte.
type ContentKey = (usize, u128);

fn content_key(bytes: &[u8]) -> ContentKey {
    let pass = |seed: u64| {
        let mut hasher = DefaultHasher::new();
        hasher.write_u64(seed);
        hasher.write(bytes);
        hasher.finish()
    };
    (bytes.len(), u128::from(pass(0x243f_6a88_85a3_08d3)) << 64 | u128::from(pass(0x1319_8a2e_0370_7344)))
}

/// A font ID no other font in the process has: web fonts are in the top half of the ID space.
fn next_web_font_id() -> FontId {
    static NEXT_WEB_FONT_ID: AtomicU64 = AtomicU64::new(1);
    FontId::from(0x8000_0000_0000_0000 | NEXT_WEB_FONT_ID.fetch_add(1, Ordering::Relaxed))
}

/// One registered font file, held by every `@font-face` in the `Cx` that loaded its bytes.
struct SharedFace {
    key: ContentKey,
    bytes: HostBuf,
    /// The face at its default instance.
    base_id: FontId,
    /// Instances at `(weight, display optical size)`, registered on first use; every one shares
    /// `bytes`.
    variants: RefCell<HashMap<(u16, bool), FontId>>,
    /// Leases out.
    refcount: Cell<usize>,
    /// The registry of the `Cx` the IDs are registered in.
    registry: std::rc::Weak<RefCell<FontDedupRegistry>>,
}

/// The faces registered in one `Cx` by content; a `Cx` global, so every tab of a browser
/// shares it and separate `Cx`s never do.
#[derive(Default)]
pub(crate) struct FontDedupRegistry {
    faces: HashMap<ContentKey, Vec<Rc<SharedFace>>>,
    /// IDs of faces whose last lease was dropped, to unregister with the next `Cx` at hand.
    pending_unregisters: Vec<FontId>,
}

fn registry(cx: &mut Cx) -> Rc<RefCell<FontDedupRegistry>> {
    cx.global::<Rc<RefCell<FontDedupRegistry>>>().clone()
}

/// One page's hold on a shared face, given back with [`release_font`] or when dropped.
pub(crate) struct FontLease(Rc<SharedFace>);

impl Drop for FontLease {
    /// The last lease takes the face out of its registry; its IDs are unregistered at the next
    /// [`flush_unregisters`] in that `Cx`.
    fn drop(&mut self) {
        let face = &self.0;
        let left = face.refcount.get().saturating_sub(1);
        face.refcount.set(left);
        if left > 0 {
            return;
        }
        let Some(registry) = face.registry.upgrade() else { return };
        let mut registry = registry.borrow_mut();
        if let Some(bucket) = registry.faces.get_mut(&face.key) {
            bucket.retain(|held| !Rc::ptr_eq(held, face));
            if bucket.is_empty() {
                registry.faces.remove(&face.key);
            }
        }
        let variants = face.variants.borrow();
        registry.pending_unregisters.extend(std::iter::once(face.base_id).chain(variants.values().copied()));
    }
}

impl FontLease {
    /// The face at its default instance.
    pub(crate) fn id(&self) -> FontId {
        self.0.base_id
    }

    /// The face's instance at `weight` and the text or display optical size, registered on
    /// first use and shared by every lease of the face; the default instance if it fails, or
    /// if `cx` is not the one the face was registered in (where it could never be unregistered).
    pub(crate) fn resolve_variant_id(&self, cx: &mut Cx, weight: u16, opsz_display: bool) -> FontId {
        let face = &self.0;
        // A warm variant is valid only in the registry that owns its FontId.
        if !std::rc::Weak::ptr_eq(&face.registry, &Rc::downgrade(&registry(cx))) {
            return face.base_id;
        }
        let key = (weight, opsz_display);
        if let Some(&id) = face.variants.borrow().get(&key) {
            return id;
        }
        let id = next_web_font_id();
        let opsz = if opsz_display { 28.0 } else { 17.0 };
        if !register_font_bytes_with_variations(cx, id, face.bytes.clone(), Some(f32::from(weight)), vec![(OPSZ_TAG, opsz)]) {
            return face.base_id;
        }
        face.variants.borrow_mut().insert(key, id);
        id
    }

    /// Leases of this face out, this one counted.
    #[cfg(test)]
    pub(crate) fn refcount(&self) -> usize {
        self.0.refcount.get()
    }

    /// A lease of no registered face, drawn as `id`: for tests that need no fonts.
    #[cfg(test)]
    pub(crate) fn unregistered(id: FontId) -> Self {
        Self(Rc::new(SharedFace { key: (0, 0), bytes: HostBuf::from_vec(Vec::new()), base_id: id,
            variants: RefCell::default(), refcount: Cell::new(1), registry: std::rc::Weak::new() }))
    }
}

/// A lease of the face of `sfnt_bytes`: the one registered with the same bytes, or a new one.
/// `None` when the bytes do not register as a font.
pub(crate) fn acquire_font(cx: &mut Cx, sfnt_bytes: &[u8]) -> Option<FontLease> {
    flush_unregisters(cx);
    let key = content_key(sfnt_bytes);
    let registry = registry(cx);
    let held = registry.borrow().faces.get(&key)
        .and_then(|bucket| bucket.iter().find(|face| face.bytes.as_slice() == sfnt_bytes).cloned());
    if let Some(face) = held {
        face.refcount.set(face.refcount.get() + 1);
        return Some(FontLease(face));
    }
    let base_id = next_web_font_id();
    let bytes = HostBuf::from_vec(sfnt_bytes.to_vec());
    if !register_font_bytes_with_variations(cx, base_id, bytes.clone(), None, Vec::new()) {
        return None;
    }
    let face = Rc::new(SharedFace { key, bytes, base_id, variants: RefCell::default(), refcount: Cell::new(1),
        registry: Rc::downgrade(&registry) });
    registry.borrow_mut().faces.entry(key).or_default().push(face.clone());
    Some(FontLease(face))
}

/// Gives a lease back; the last one unregisters the face and all its instances.
pub(crate) fn release_font(cx: &mut Cx, lease: FontLease) {
    drop(lease);
    flush_unregisters(cx);
}

/// Unregisters the IDs of the faces whose last lease was dropped.
pub(crate) fn flush_unregisters(cx: &mut Cx) {
    let ids = std::mem::take(&mut registry(cx).borrow_mut().pending_unregisters);
    for id in ids {
        unregister_font(cx, id);
    }
}

/// The web font files the site threads hold, one `Arc` per distinct file.
#[derive(Default)]
pub(crate) struct WebFontBytes {
    files: Mutex<HashMap<ContentKey, Vec<Weak<[u8]>>>>,
}

impl WebFontBytes {
    /// `bytes` as the copy every holder of an equal file shares; files of its key nobody holds
    /// any more are forgotten.
    pub(crate) fn intern(&self, bytes: &[u8]) -> Arc<[u8]> {
        let key = content_key(bytes);
        let mut files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        let bucket = files.entry(key).or_default();
        bucket.retain(|file| file.strong_count() > 0);
        if let Some(file) = bucket.iter().filter_map(Weak::upgrade).find(|file| **file == *bytes) {
            return file;
        }
        let file = Arc::<[u8]>::from(bytes);
        bucket.push(Arc::downgrade(&file));
        file
    }

    /// Forgets every file nobody holds any more: one pass over the files known.
    pub(crate) fn prune(&self) {
        self.files.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, bucket| {
            bucket.retain(|file| file.strong_count() > 0);
            !bucket.is_empty()
        });
    }

    /// Distinct files held.
    #[cfg(test)]
    fn len(&self) -> usize {
        let files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        files.values().flatten().filter(|file| file.strong_count() > 0).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FontCatalog, FontFaceBytes, WebResourceStore};
    use makepad_widgets::makepad_draw::text::fonts::Fonts;
    use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};
    use crate::wt::FontSpec;

    fn fixture(path: &str) -> Vec<u8> {
        std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../widgets").join(path))
            .expect("workspace font fixture")
    }

    #[test]
    fn webfont_dedup_shares_font_id_across_tabs_and_unregisters_on_last_drop() {
        on_test_cx(|| {
            let mut cx = checkout_test_cx(|vm| { makepad_widgets::script_mod(vm); crate::script_mod(vm); });
            let known = |cx: &mut Cx, id: FontId| cx.get_global::<Rc<RefCell<Fonts>>>().borrow().is_font_known(id);
            // A file no other test of this crate loads, so the shared test `Cx` holds no lease of it.
            let caveat = fixture("sheets/resources/Caveat-Variable.ttf");
            let copy = caveat.clone();
            let spec = |weight| FontSpec { families: FontSpec::families_from_strs(&["Hand"]), weight, size_px: 24.0, ..Default::default() };
            let names = vec!["Hand".to_string()];
            let (mut a, mut b) = (WebResourceStore::new(), WebResourceStore::new());
            a.put_font(&mut cx, 1, "Hand", 400, 700, false, vec![], &caveat).unwrap();
            b.put_font(&mut cx, 9, "hand", 400, 700, false, vec![], &copy).unwrap();
            let id = a.matching_fonts(&spec(400))[0];
            assert_eq!(b.matching_fonts(&spec(400)), [id], "two tabs with one file share its FontId");
            assert_eq!(a.font_lease(1).map(FontLease::refcount), Some(2));
            let variant = a.matching_names_with_cx(&mut cx, &names, &spec(600));
            assert_eq!(b.matching_names_with_cx(&mut cx, &names, &spec(600)), variant, "and its weight instances");
            let [(0, variant)] = variant[..] else { panic!("one face: {variant:?}") };
            assert!(variant != id && known(&mut cx, id) && known(&mut cx, variant));

            // Replacing a handle with the same bytes takes the new lease before giving the old one.
            a.put_font(&mut cx, 1, "Hand", 400, 700, false, vec![], &caveat).unwrap();
            assert_eq!((a.matching_fonts(&spec(400)), a.font_lease(1).map(FontLease::refcount)), (vec![id], Some(2)));
            a.clear_with_cx(&mut cx);
            assert!(known(&mut cx, id) && known(&mut cx, variant), "the other tab still draws with it");
            assert_eq!(b.font_lease(9).map(FontLease::refcount), Some(1));
            b.clear_with_cx(&mut cx);
            assert!(!known(&mut cx, id) && !known(&mut cx, variant), "the last tab unregistered the face and its instances");
            assert!(!registry(&mut cx).borrow().faces.contains_key(&content_key(&caveat)), "and left the registry");

            // Loaded again, it is a new face.
            b.put_font(&mut cx, 9, "hand", 400, 700, false, vec![], &copy).unwrap();
            assert_ne!(b.matching_fonts(&spec(400)), [id]);
            b.clear_with_cx(&mut cx);

            // Stores dropped without `clear_with_cx` give their leases back all the same.
            let (mut a, mut b) = (WebResourceStore::new(), WebResourceStore::new());
            a.put_font(&mut cx, 1, "Hand", 400, 700, false, vec![], &caveat).unwrap();
            b.put_font(&mut cx, 9, "hand", 400, 700, false, vec![], &copy).unwrap();
            let id = a.matching_fonts(&spec(400))[0];
            let [(0, variant)] = a.matching_names_with_cx(&mut cx, &names, &spec(600))[..] else { panic!("one face") };
            drop(a);
            assert_eq!(b.font_lease(9).map(FontLease::refcount), Some(1), "a dropped store gave its lease back");
            b.clear_with_cx(&mut cx);
            assert!(!known(&mut cx, id) && !known(&mut cx, variant), "and the last release unregistered the face");
            b.put_font(&mut cx, 9, "hand", 400, 700, false, vec![], &copy).unwrap();
            let id = b.matching_fonts(&spec(400))[0];
            let [(0, variant)] = b.matching_names_with_cx(&mut cx, &names, &spec(600))[..] else { panic!("one face") };
            drop(b);
            assert!(!registry(&mut cx).borrow().faces.contains_key(&content_key(&caveat)), "the last drop left the registry");
            assert!(known(&mut cx, id) && known(&mut cx, variant), "its IDs wait for a `Cx`");
            WebResourceStore::new().clear_with_cx(&mut cx);
            assert!(!known(&mut cx, id) && !known(&mut cx, variant), "the next store's clear unregistered them");
            assert!(registry(&mut cx).borrow().pending_unregisters.is_empty());
        });

        // Site threads share one copy of the bytes per file and hold none alive themselves.
        let empty = FontFaceBytes { data: Arc::default(), face_index: 0, weight: 400, italic: false, family_lower: "none".into() };
        let catalog = FontCatalog::new(std::array::from_fn(|_| empty.clone()));
        let file = fixture("sheets/resources/Caveat-Variable.ttf");
        let first = catalog.intern_web_font_bytes(&file);
        let second = catalog.intern_web_font_bytes(&file.clone());
        let other = catalog.intern_web_font_bytes(&file[..file.len() - 1]);
        assert!(Arc::ptr_eq(&first, &second) && !Arc::ptr_eq(&first, &other) && *first == *file);
        assert_eq!((Arc::strong_count(&first), Arc::strong_count(&other)), (2, 1), "the catalog holds no file");
        let weak = Arc::downgrade(&first);
        drop((first, second));
        assert!(weak.upgrade().is_none(), "the last site's drop frees the file");
        assert_eq!(&*catalog.intern_web_font_bytes(&file), &file[..]);

        // A file nobody holds any more is forgotten when its bucket is next used, or by `prune`.
        let files = WebFontBytes::default();
        let kept = files.intern(b"one");
        drop(files.intern(b"two"));
        drop(files.intern(b"four"));
        assert_eq!(files.len(), 1);
        let three = files.intern(b"three");
        assert_eq!((files.len(), files.files.lock().unwrap().len()), (2, 4), "an intern only prunes its own bucket");
        drop(files.intern(b"two"));
        let bucket = files.files.lock().unwrap().get(&content_key(b"two")).map(Vec::len);
        assert_eq!(bucket, Some(1), "its stale entry went before the new one came in");
        files.prune();
        assert_eq!((files.len(), files.files.lock().unwrap().len()), (2, 2), "prune forgets every stale file");
        assert!(Arc::ptr_eq(&kept, &files.intern(b"one")) && *three == *b"three");
    }
}
