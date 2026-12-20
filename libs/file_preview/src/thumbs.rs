//! Share one Thumbs across views. Supply metadata already in the listing,
//! and a reader for a virtual filesystem if paths are not native.
use makepad_widgets::*;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{detect, picture::{self, Picture, MAX_IMAGE_BYTES}, worker::Pool, PreviewKind};

pub const THUMB_PX: usize = 192;
pub const THUMB_CACHE_CAP: usize = 256;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ThumbKey {
    pub path: PathBuf,
    pub len: u64,
    pub mtime_ns: u128,
}

#[derive(Clone)]
pub enum Thumbnail {
    Raster { texture: Texture, size: Vec2d },
    Vector(Arc<makepad_draw::svg::SvgDocument>),
}

struct Slot {
    thumbnail: Option<Thumbnail>,
    tick: u64,
}

pub struct Thumbs {
    pool: Pool<ThumbKey, Option<Picture>>,
    slots: HashMap<ThumbKey, Slot>,
    inflight: HashSet<ThumbKey>,
    pending: VecDeque<ThumbKey>,
    tick: u64,
}

impl Thumbs {
    pub fn new(cx: &Cx) -> Self {
        Self::with_reader(cx, |path| File::open(path))
    }

    /// The opener and the returned reader run exclusively on workers.
    pub fn with_reader<R: Read>(cx: &Cx, open: impl Fn(&Path) -> io::Result<R> + Send + Sync + 'static) -> Self {
        let pool = Pool::new(cx, move |key: &ThumbKey, stale| {
            let mut reader = open(&key.path).ok()?;
            let mut bytes = Vec::new();
            crate::extend(&mut reader, &mut bytes, MAX_IMAGE_BYTES, stale).ok()?;
            let vector = detect::detect(&key.path, &bytes[..bytes.len().min(crate::HEX_BYTES)]).kind == PreviewKind::Svg;
            picture::decode(&key.path, &bytes, vector, THUMB_PX, stale).ok().map(|(picture, _)| picture)
        });
        Self { pool, slots: HashMap::new(), inflight: HashSet::new(), pending: VecDeque::new(), tick: 0 }
    }

    /// Call on folder or viewport replacement. Keep valid resident entries.
    pub fn cancel(&mut self) {
        self.pool.cancel();
        self.inflight.clear();
        self.pending.clear();
    }

    pub fn get_or_request(&mut self, key: &ThumbKey) -> Option<Thumbnail> {
        self.tick += 1;
        if let Some(slot) = self.slots.get_mut(key) {
            slot.tick = self.tick;
            return slot.thumbnail.clone();
        }
        if key.len > MAX_IMAGE_BYTES as u64 || !self.pool.available() || self.inflight.contains(key) {
            return None;
        }
        // A redraw after every completion retries visible misses. Don't
        // accumulate a queue for every item ever scrolled past.
        if self.pending.len() < THUMB_CACHE_CAP {
            self.inflight.insert(key.clone());
            if let Err(key) = self.pool.submit(key.clone()) {
                self.pending.push_back(key);
            }
        }
        None
    }

    /// Drain on Event::Signal. A failed decode is also a cache entry.
    pub fn drain(&mut self, cx: &mut Cx) -> bool {
        let mut changed = false;
        self.pool.drain(|_, key, picture| {
            self.inflight.remove(&key);
            let thumbnail = picture.map(|p| match p {
                Picture::Raster(pixels) => Thumbnail::Raster { size: dvec2(pixels.width as f64, pixels.height as f64), texture: pixels.into_texture(cx) },
                Picture::Vector(doc) => Thumbnail::Vector(doc),
            });
            self.tick += 1;
            self.slots.insert(key, Slot { thumbnail, tick: self.tick });
            changed = true;
        });
        while self.slots.len() > THUMB_CACHE_CAP {
            let Some((oldest, _)) = self.slots.iter().min_by_key(|(_, slot)| slot.tick) else { break };
            self.slots.remove(&oldest.clone());
        }
        while let Some(key) = self.pending.pop_front() {
            if let Err(key) = self.pool.submit(key) {
                self.pending.push_front(key);
                break;
            }
        }
        changed
    }

    pub fn resident(&self) -> usize {
        self.slots.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_invalidates_and_recent_hits_survive_eviction() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut cache = Thumbs::with_reader(&cx, |_| Ok(io::empty()));
        let key = |n| ThumbKey { path: "picture.png".into(), len: 20, mtime_ns: n };
        for n in 0..THUMB_CACHE_CAP as u128 {
            cache.tick += 1;
            cache.slots.insert(key(n), Slot { thumbnail: None, tick: cache.tick });
        }
        assert!(cache.get_or_request(&key(0)).is_none());
        assert!(cache.inflight.is_empty());
        cache.tick += 1;
        cache.slots.insert(key(1000), Slot { thumbnail: None, tick: cache.tick });
        cache.drain(&mut cx);
        assert_eq!(cache.resident(), THUMB_CACHE_CAP);
        assert!(cache.slots.contains_key(&key(0)));
        assert!(!cache.slots.contains_key(&key(1)));
        let changed = ThumbKey { len: 21, ..key(0) };
        cache.get_or_request(&changed);
        cache.get_or_request(&key(1));
        assert_eq!(cache.inflight.len(), 2);
        cache.cancel();
        assert!(cache.inflight.is_empty());
        assert_eq!(cache.resident(), THUMB_CACHE_CAP);
    }
}
