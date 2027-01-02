#![forbid(unsafe_code)]
//! Fonts for site processes. The host's catalog mints immutable generations: every face
//! under the host's own id, in the host's fallback order, sealed once into a read-only
//! image. A site sends a missing family to the host and keeps shaping with its fallback;
//! it hears of the next generation through a sync the host answers only once that
//! generation exists. No layout call waits on the host and no site reads a font file.
//!
//! A site process shapes with `makepad_web_paint`'s catalog over the faces it received, the
//! code the host's own site threads shape with: both name a face by the hash of its bytes
//! and fall back in the pack's order.
use super::{invalid, Caller, Client, Replier, Result, WireIn, WireOut};
use crate::{ProcessIncarnation, SiteError, SiteTextMeasurerOps, WakeFn};
use makepad_web_paint::{FallbackOrder, FontFaceBytes, ScriptFace, ShaperCatalog, SiteTextMeasurer};
use makepad_web_types::{self as wt, TextMeasurer};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, OnceLock, RwLock, Weak};

pub(super) const FONT_LOOKUP: u8 = 48;
pub(super) const FONT_SYNC: u8 = 49;

const PACK_MAGIC: &[u8; 4] = b"MPFP";
const PACK_VERSION: u8 = 1;
const MAX_FAMILY_BYTES: usize = 256;

pub type FontLookup = Arc<dyn Fn(&str, u16, bool) + Send + Sync>;

/// One face as host and site both name it.
#[derive(Clone, Debug, PartialEq)]
pub struct BrokerFace {
    /// The host's id of the face, by which a sync names bytes it sent before. Shaped text
    /// names a face by the hash of its bytes, alike in host and site.
    pub id: u64,
    pub data: Arc<[u8]>,
    pub face_index: u32,
    pub weight: u16,
    pub italic: bool,
    pub family_lower: Arc<str>,
    /// Variation coordinates the host shapes the face with, as (tag, value).
    pub variations: Arc<[(u32, f32)]>,
}

/// A system family as CSS asks for it: lowercase name, bold, italic.
pub type FamilyKey = (String, bool, bool);

/// One generation of the host catalog: everything a site needs to pick the faces the host
/// picks, in the order the host tries them. Behind a style's bundled face a site tries the
/// script faces, then `fallbacks`: a host that tries its fallback faces first lists them at
/// the head of both script lists.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FontPack {
    pub generation: u64,
    /// CSS order: regular, bold, italic, bold italic, monospace. The same in every generation.
    pub bundled: Vec<BrokerFace>,
    /// Script fallbacks behind the regular and the bold bundled family.
    pub script: [Vec<BrokerFace>; 2],
    pub fallbacks: Vec<BrokerFace>,
    /// Settled system families. An empty list: the family is not installed.
    pub families: Vec<(FamilyKey, Vec<BrokerFace>)>,
}

impl FontPack {
    fn faces(&self) -> impl Iterator<Item = &BrokerFace> {
        self.bundled.iter().chain(self.script.iter().flatten()).chain(&self.fallbacks)
            .chain(self.families.iter().flat_map(|(_, faces)| faces))
    }

    /// Encodes the pack. Bytes are written for faces `sent` lacks, every other face by id.
    pub(crate) fn encode(&self, sent: Option<&HashSet<u64>>) -> Result<Vec<u8>> {
        let mut out = WireOut::default();
        out.raw(PACK_MAGIC).u8(PACK_VERSION).u64(self.generation);
        let mut written = HashSet::new();
        let mut faces = |out: &mut WireOut, list: &[BrokerFace]| {
            out.u32(list.len() as u32);
            for face in list {
                out.u64(face.id);
                let bytes = !sent.is_some_and(|sent| sent.contains(&face.id)) && written.insert(face.id);
                out.bool(bytes);
                if bytes {
                    out.bytes(&face.data).u32(face.face_index).u16(face.weight).bool(face.italic).str(&face.family_lower);
                    out.u32(face.variations.len() as u32);
                    for (tag, value) in face.variations.iter() { out.u32(*tag).f32(*value); }
                }
            }
        };
        faces(&mut out, &self.bundled);
        faces(&mut out, &self.script[0]);
        faces(&mut out, &self.script[1]);
        faces(&mut out, &self.fallbacks);
        out.u32(self.families.len() as u32);
        for ((family, bold, italic), list) in &self.families {
            out.str(family).bool(*bold).bool(*italic);
            faces(&mut out, list);
        }
        out.finish()
    }

    /// Decodes a pack. A face sent by id resolves from `known`, the faces a site holds.
    pub(crate) fn decode(bytes: &[u8], known: &HashMap<u64, BrokerFace>) -> Result<Self> {
        let mut input = WireIn::new(bytes);
        if input.raw(4)? != PACK_MAGIC || input.u8()? != PACK_VERSION { return Err(invalid()); }
        let generation = input.u64()?;
        let mut fresh = HashMap::<u64, BrokerFace>::new();
        let mut faces = |input: &mut WireIn<'_>| -> Result<Vec<BrokerFace>> {
            let count = input.count(9)?;
            let mut list = Vec::with_capacity(count);
            for _ in 0..count {
                let id = input.u64()?;
                let face = if input.bool()? {
                    let data: Arc<[u8]> = input.bytes()?.into();
                    let (face_index, weight, italic) = (input.u32()?, input.u16()?, input.bool()?);
                    let family_lower: Arc<str> = input.str()?.into();
                    let variations = (0..input.count(8)?).map(|_| -> Result<(u32, f32)> { Ok((input.u32()?, input.f32()?)) })
                        .collect::<Result<Arc<[_]>>>()?;
                    let face = BrokerFace { id, data, face_index, weight, italic, family_lower, variations };
                    if fresh.insert(id, face.clone()).is_some() { return Err(invalid()); }
                    face
                } else {
                    fresh.get(&id).or_else(|| known.get(&id)).cloned().ok_or_else(invalid)?
                };
                list.push(face);
            }
            Ok(list)
        };
        let bundled = faces(&mut input)?;
        let script = [faces(&mut input)?, faces(&mut input)?];
        let fallbacks = faces(&mut input)?;
        let families = (0..input.count(11)?).map(|_| -> Result<(FamilyKey, Vec<BrokerFace>)> {
            let key = (input.str()?.to_owned(), input.bool()?, input.bool()?);
            Ok((key, faces(&mut input)?))
        }).collect::<Result<Vec<_>>>()?;
        input.end()?;
        Ok(Self { generation, bundled, script, fallbacks, families })
    }
}

/// The host catalog as the font broker reads it. The embedder adapts its renderer catalog.
pub trait HostFontSource: Send + Sync {
    /// The current generation, cheap to ask.
    fn generation(&self) -> u64;
    /// The current generation with all its faces.
    fn pack(&self) -> FontPack;
    /// Starts looking up a family. `Some` once settled (empty: not installed), `None` while pending.
    fn lookup(&self, family: &str, weight: u16, italic: bool) -> Option<Vec<BrokerFace>>;
    /// `changed` runs after every generation change, outside the catalog's locks.
    fn watch(&self, changed: Arc<dyn Fn() + Send + Sync>);
}

/// A generation written once into an image nobody can change afterwards. On Linux a sealed
/// memfd, on macOS an unlinked file of which only a read-only handle stays open; every site
/// process can map the same pages.
pub struct SealedFontPack {
    generation: u64,
    image: Image,
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
struct Image {
    file: std::fs::File,
    len: usize,
}

// Without a site sandbox there is no other process to share pages with.
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "android")))]
struct Image(Arc<[u8]>);

impl SealedFontPack {
    pub fn seal(pack: &FontPack) -> std::io::Result<Self> {
        let bytes = pack.encode(None).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
        let image = Image { file: super::sandbox::sealed_file(&bytes)?, len: bytes.len() };
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "android")))]
        let image = Image(bytes.into());
        Ok(Self { generation: pack.generation, image })
    }

    pub fn generation(&self) -> u64 { self.generation }

    /// The image as written.
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
    pub fn bytes(&self) -> std::io::Result<Vec<u8>> {
        use std::os::unix::fs::FileExt;
        let mut bytes = vec![0; self.image.len];
        self.image.file.read_exact_at(&mut bytes, 0)?;
        Ok(bytes)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "android")))]
    pub fn bytes(&self) -> std::io::Result<Vec<u8>> { Ok(self.image.0.to_vec()) }

    /// The read-only descriptor a site process maps.
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
    pub fn file(&self) -> &std::fs::File { &self.image.file }
}

/// Whether the host answers for `family`: a family name, never a path or a list. Font files
/// stay out of reach.
fn askable(family: &str) -> bool {
    !family.is_empty() && family.len() <= MAX_FAMILY_BYTES
        && !family.chars().any(|c| c.is_control() || matches!(c, '/' | '\\' | ','))
}

#[derive(Default)]
struct FontState {
    sealed: Option<Arc<SealedFontPack>>,
    pack: Option<FontPack>,
    // Each waits for a generation newer than the one its process holds.
    waiting: Vec<(ProcessIncarnation, u64, Replier)>,
    sent: HashMap<ProcessIncarnation, HashSet<u64>>,
}

#[derive(Default)]
pub(super) struct Broker {
    source: Option<Arc<dyn HostFontSource>>,
    state: Arc<Mutex<FontState>>,
}

impl Broker {
    pub(super) fn new(source: Arc<dyn HostFontSource>) -> Self {
        let state = Arc::new(Mutex::new(FontState::default()));
        // The source keeps the hook; the hook keeps neither the source nor the broker alive.
        let (watched, weak) = (Arc::downgrade(&source), Arc::downgrade(&state));
        source.watch(Arc::new(move || {
            if let (Some(source), Some(state)) = (watched.upgrade(), weak.upgrade()) { Self::changed(&*source, &state); }
        }));
        Self { source: Some(source), state }
    }

    /// The sealed image of the current generation, minted once per generation.
    pub(super) fn sealed(&self) -> Option<Arc<SealedFontPack>> {
        let source = self.source.as_ref()?;
        let mut state = self.state.lock().unwrap();
        Self::refresh(&**source, &mut state);
        state.sealed.clone()
    }

    fn refresh(source: &dyn HostFontSource, state: &mut FontState) {
        if state.pack.as_ref().is_some_and(|held| held.generation == source.generation()) { return; }
        let pack = source.pack();
        state.sealed = match SealedFontPack::seal(&pack) {
            Ok(sealed) => Some(Arc::new(sealed)),
            Err(e) => {
                // Syncs still carry the generation inline.
                eprintln!("font generation {} not sealed: {e}", pack.generation);
                None
            }
        };
        state.pack = Some(pack);
    }

    fn changed(source: &dyn HostFontSource, state: &Mutex<FontState>) {
        let ready = {
            let mut state = state.lock().unwrap();
            Self::refresh(source, &mut state);
            let generation = state.pack.as_ref().map_or(0, |pack| pack.generation);
            let (ready, waiting) = std::mem::take(&mut state.waiting).into_iter()
                .partition::<Vec<_>, _>(|(_, have, _)| generation > *have);
            state.waiting = waiting;
            ready.into_iter().map(|(process, _, reply)| (Self::reply(&mut state, process), reply)).collect::<Vec<_>>()
        };
        for (bytes, reply) in ready { reply.send(bytes); }
    }

    fn reply(state: &mut FontState, process: ProcessIncarnation) -> Result<Vec<u8>> {
        let pack = state.pack.as_ref().ok_or(SiteError::Disconnected)?;
        let sent = state.sent.entry(process).or_default();
        let bytes = pack.encode(Some(sent))?;
        sent.extend(pack.faces().map(|face| face.id));
        Ok(bytes)
    }

    pub(super) fn call(&self, caller: &Caller, packet: super::Packet, reply: Replier) {
        let Some(source) = &self.source else { return reply.send(Err(SiteError::Disconnected)) };
        let process = caller.peer.process_incarnation;
        match packet.kind {
            // Answered once the site lacks the current generation, a process' first sync at
            // once; deltas count only on earlier syncs.
            FONT_SYNC => {
                let Ok(have) = packet.bytes.as_slice().try_into().map(u64::from_le_bytes) else { return reply.send(Err(invalid())) };
                let mut state = self.state.lock().unwrap();
                Self::refresh(&**source, &mut state);
                if !state.sent.contains_key(&process) || state.pack.as_ref().is_some_and(|pack| pack.generation > have) {
                    let bytes = Self::reply(&mut state, process);
                    drop(state);
                    return reply.send(bytes);
                }
                state.waiting.push((process, have, reply));
            }
            FONT_LOOKUP => {
                let request = (|| {
                    let mut input = WireIn::new(&packet.bytes);
                    let (family, weight, italic) = (input.str()?, input.u16()?, input.bool()?);
                    input.end()?;
                    if !askable(family) || !(1..=1000).contains(&weight) { return Err(invalid()); }
                    Ok((family.to_lowercase(), weight, italic))
                })();
                let Ok((family, weight, italic)) = request else { return reply.send(Err(invalid())) };
                let faces = source.lookup(&family, weight, italic);
                let mut out = WireOut::default();
                match faces {
                    None => { out.u8(0); }
                    Some(faces) => {
                        // Whole faces: a sync decoding meanwhile must not count on them.
                        let pack = FontPack { families: vec![((family, weight >= 600, italic), faces)], ..FontPack::default() };
                        match pack.encode(None) {
                            Ok(bytes) => { out.u8(1).raw(&bytes); }
                            Err(e) => return reply.send(Err(e)),
                        }
                    }
                }
                reply.send(out.finish());
            }
            _ => reply.send(Err(invalid())),
        }
    }

    pub(super) fn retire_process(&self, process: ProcessIncarnation) {
        let dropped = {
            let mut state = self.state.lock().unwrap();
            state.sent.remove(&process);
            let (dropped, waiting) = std::mem::take(&mut state.waiting).into_iter()
                .partition::<Vec<_>, _>(|(owner, ..)| *owner == process);
            state.waiting = waiting;
            dropped
        };
        drop(dropped);
    }
}

thread_local! {
    // The fonts of the renderer whose site thread this is. `install` binds them on that
    // thread as it makes its documents, and the thread's measurer shapes with them.
    static SITE_FONTS: RefCell<Option<Arc<SiteLink>>> = const { RefCell::new(None) };
}

/// Runs on the site thread for each document it makes. The first one brings the host's
/// current generation; a site of a host without a catalog keeps the fixed measurer.
pub(super) fn install(client: &Client, config: &mut crate::RuntimeConfig) {
    let wire = client.clone();
    let call: Exchange = Arc::new(move |kind, bytes| wire.call(kind, bytes));
    SITE_FONTS.with(|fonts| {
        let mut fonts = fonts.borrow_mut();
        match &*fonts {
            Some(link) => link.bind(call, config.wake.as_ref()),
            None => *fonts = SiteLink::start(call, config.wake.as_ref()),
        }
    });
}

/// The site thread's measurer: paint's shaper over the faces `install` brought.
pub(super) fn measurer(_: &Client) -> Box<dyn SiteTextMeasurerOps> {
    Box::new(BrokeredMeasurer::default())
}

type Exchange = Arc<dyn Fn(u8, Vec<u8>) -> Result<Vec<u8>> + Send + Sync>;

struct Wire {
    call: Exchange,
    // The document's wake, gone once the document is.
    wake: Option<Weak<dyn Fn() + Send + Sync>>,
}

/// The documents a renderer's font calls travel with. The host answers a font call for a
/// live document only, so every call goes out with the newest one that still lives.
#[derive(Default)]
struct Wires(Mutex<Vec<Wire>>);

impl Wires {
    // The wires of the documents that still live.
    fn live(&self) -> MutexGuard<'_, Vec<Wire>> {
        let mut wires = self.0.lock().unwrap();
        wires.retain(|wire| wire.wake.as_ref().is_none_or(|wake| wake.strong_count() > 0));
        wires
    }

    fn bind(&self, call: Exchange, wake: Option<&WakeFn>) {
        self.live().push(Wire { call, wake: wake.map(Arc::downgrade) });
    }

    /// A document that closed since its wire was read is refused: the next one answers.
    fn call(&self, kind: u8, bytes: Vec<u8>) -> Result<Vec<u8>> {
        let calls: Vec<Exchange> = self.live().iter().rev().map(|wire| wire.call.clone()).collect();
        calls.iter().find_map(|call| call(kind, bytes.clone()).ok()).ok_or(SiteError::Disconnected)
    }

    /// Wakes the site thread through its newest document.
    fn wake(&self) {
        let wake = self.live().iter().rev().find_map(|wire| wire.wake.as_ref()?.upgrade());
        if let Some(wake) = wake { wake(); }
    }
}

fn face_bytes(face: &BrokerFace) -> FontFaceBytes {
    FontFaceBytes { data: face.data.clone().into(), face_index: face.face_index, weight: face.weight, italic: face.italic,
        family_lower: face.family_lower.clone() }
}

/// A renderer's fonts: its view of the host catalog and the catalog its site thread shapes
/// with, made over the bundled faces of the first generation.
struct SiteLink {
    wires: Arc<Wires>,
    client: Arc<FontCatalogClient>,
    shaper: Arc<ShaperCatalog>,
}

impl SiteLink {
    /// Takes the host's current generation with the first document. `None`: the host has no
    /// catalog for its sites.
    fn start(call: Exchange, wake: Option<&WakeFn>) -> Option<Arc<Self>> {
        let wires = Arc::new(Wires::default());
        wires.bind(call, wake);
        let (exchange, changed) = (wires.clone(), wires.clone());
        let client = FontCatalogClient::start(Arc::new(move |kind, bytes| exchange.call(kind, bytes)),
            Some(Arc::new(move || changed.wake()))).ok()?;
        let pack = client.pack();
        let mut bundled = pack.bundled.iter().map(face_bytes);
        // The pack lists its script and fallback faces in the order the host tries them.
        let shaper = ShaperCatalog::new(std::array::from_fn(|_| bundled.next().unwrap_or_else(|| FontFaceBytes::empty(""))),
            FallbackOrder::SystemFirst);
        // A miss during layout only queues the family for the host.
        let asks = Arc::downgrade(&client);
        shaper.set_lookup_hook(Arc::new(move |family: &str, weight: u16, italic: bool| {
            if let Some(client) = asks.upgrade() { client.lookup_system_family(family, weight, italic); }
        }));
        Some(Arc::new(Self { wires, client, shaper }))
    }

    /// A further document: what waited for a live one goes out again.
    fn bind(&self, call: Exchange, wake: Option<&WakeFn>) {
        self.wires.bind(call, wake);
        self.client.resume();
        for ask in self.shaper.pending_lookups() {
            self.client.lookup_system_family(&ask.family, ask.weight, ask.italic);
        }
    }
}

/// The shaper as the site thread measures with it, and which of the client's faces it holds.
struct Shaping {
    link: Arc<SiteLink>,
    measurer: SiteTextMeasurer,
    changes: u64,
    fallbacks: Vec<u64>,
    families: HashMap<FamilyKey, Vec<u64>>,
    // The shaper generation the site thread last heard of.
    told: u64,
}

impl Shaping {
    fn new(link: Arc<SiteLink>) -> Self {
        let measurer = SiteTextMeasurer::new(link.shaper.clone());
        let mut shaping = Self { link, measurer, changes: 0, fallbacks: Vec::new(), families: HashMap::new(), told: 0 };
        shaping.sync();
        shaping
    }

    /// Takes up the faces that arrived since the last call, between two layouts. True when
    /// the shaper's faces changed since then: what was laid out is laid out again.
    fn sync(&mut self) -> bool {
        let shaper = &self.link.shaper;
        let fonts = self.link.client.fonts.read().unwrap();
        if fonts.changes != self.changes {
            self.changes = fonts.changes;
            let ids = |faces: &[BrokerFace]| faces.iter().map(|face| face.id).collect::<Vec<_>>();
            let fallbacks = ids(&fonts.pack.fallbacks);
            if fallbacks != self.fallbacks {
                shaper.set_fallback_faces(fonts.pack.fallbacks.iter().map(face_bytes).collect());
                self.fallbacks = fallbacks;
            }
            // Keeps its generation when the lists hold the faces they held.
            shaper.set_script_faces(fonts.pack.script.each_ref().map(|faces| faces.iter()
                .map(|face| ScriptFace { face: face_bytes(face), settings: face.variations.clone() }).collect()));
            for (key, faces) in &fonts.families {
                let held = ids(faces);
                if self.families.get(key) != Some(&held) {
                    shaper.register_system_family(&key.0, key.1, key.2, Some(faces.iter().map(face_bytes).collect()));
                    self.families.insert(key.clone(), held);
                }
            }
        }
        drop(fonts);
        self.measurer.sync_generation();
        let generation = shaper.generation();
        std::mem::replace(&mut self.told, generation) != generation
    }
}

/// A renderer's measurer: paint's shaper over the host's faces, and the fixed measurer for
/// as long as the host has sent none.
#[derive(Default)]
struct BrokeredMeasurer(Option<Shaping>);

impl BrokeredMeasurer {
    // Bound at the first call after the site thread got its fonts: one thread-local read
    // a call until then.
    fn shaping(&mut self) -> Option<&mut Shaping> {
        if self.0.is_none() {
            self.0 = SITE_FONTS.with(|fonts| fonts.borrow().clone()).map(Shaping::new);
        }
        self.0.as_mut()
    }
}

impl TextMeasurer for BrokeredMeasurer {
    fn font_metrics(&mut self, font: &wt::FontSpec) -> wt::FontMetrics {
        match self.shaping() {
            Some(shaping) => shaping.measurer.font_metrics(font),
            None => wt::FixedTextMeasurer.font_metrics(font),
        }
    }

    fn measure_width(&mut self, font: &wt::FontSpec, text: &str) -> f32 {
        match self.shaping() {
            Some(shaping) => shaping.measurer.measure_width(font, text),
            None => wt::FixedTextMeasurer.measure_width(font, text),
        }
    }
}

impl SiteTextMeasurerOps for BrokeredMeasurer {
    fn put_web_font(&mut self, family: String, weight: u16, italic: bool, data: Arc<[u8]>) {
        if let Some(shaping) = self.shaping() { shaping.measurer.put_web_font(family, weight, italic, data); }
    }

    fn put_web_font_with_range(&mut self, family: String, weight_min: u16, weight_max: u16, italic: bool, data: Arc<[u8]>) {
        if let Some(shaping) = self.shaping() {
            shaping.measurer.put_web_font_with_range(family, weight_min, weight_max, italic, data);
        }
    }

    fn clear_web_fonts(&mut self) {
        if let Some(shaping) = self.shaping() { shaping.measurer.clear_web_fonts(); }
    }

    fn sync_generation(&mut self) -> bool { self.take_delivered_faces() }

    fn take_delivered_faces(&mut self) -> bool { self.shaping().is_some_and(Shaping::sync) }

    fn intern_web_font(&self, bytes: &[u8]) -> Arc<[u8]> {
        match &self.0 {
            Some(shaping) => shaping.measurer.intern_web_font_bytes(bytes),
            None => Arc::from(bytes),
        }
    }

    fn prune_web_fonts(&self) {
        if let Some(shaping) = &self.0 { shaping.measurer.prune_web_fonts(); }
    }

    fn shaper_catalog(&self) -> Option<Arc<ShaperCatalog>> {
        self.0.as_ref().map(|shaping| shaping.link.shaper.clone())
    }
}

#[derive(Default)]
struct SiteFonts {
    generation: u64,
    faces: HashMap<u64, BrokerFace>,
    pack: Arc<FontPack>,
    families: HashMap<FamilyKey, Arc<[BrokerFace]>>,
    pending: HashSet<FamilyKey>,
    // Counts the arrivals of faces, for the shaper that takes them up.
    changes: u64,
}

impl SiteFonts {
    fn install(&mut self, pack: FontPack) {
        self.faces = pack.faces().map(|face| (face.id, face.clone())).chain(self.families.values().flat_map(|faces| {
            faces.iter().map(|face| (face.id, face.clone()))
        })).collect();
        for (key, faces) in &pack.families {
            self.pending.remove(key);
            self.families.insert(key.clone(), faces.as_slice().into());
        }
        self.generation = self.generation.max(pack.generation);
        self.pack = Arc::new(pack);
        self.changes += 1;
    }
}

/// A site's view of the host catalog: the newest generation it received and the families it
/// asked for. Lookups never block the caller; `changed` runs when faces arrive.
pub struct FontCatalogClient {
    exchange: Exchange,
    fonts: RwLock<SiteFonts>,
    lookups: mpsc::Sender<(String, u16, bool)>,
    changed: Option<WakeFn>,
    // The thread of the standing sync, parked while no channel reaches the host.
    syncing: OnceLock<std::thread::Thread>,
}

impl FontCatalogClient {
    /// Takes the current generation over `exchange` (a site's broker channel), then keeps one
    /// sync and the lookups going in the background. Neither ends on a failed exchange: the
    /// sync waits for [`resume`](Self::resume) and a failed lookup may be asked again.
    pub fn start(exchange: Exchange, changed: Option<WakeFn>) -> Result<Arc<Self>> {
        let (lookups, requests) = mpsc::channel::<(String, u16, bool)>();
        let this = Arc::new(Self { exchange, fonts: RwLock::default(), lookups, changed, syncing: OnceLock::new() });
        this.sync()?;
        let weak = Arc::downgrade(&this);
        let sync = std::thread::Builder::new().name("renderer-font-sync".into()).spawn(move || {
            while let Some(this) = weak.upgrade() {
                if this.sync().is_err() {
                    drop(this);
                    std::thread::park();
                }
            }
        }).map_err(super::crash)?;
        let _ = this.syncing.set(sync.thread().clone());
        let weak = Arc::downgrade(&this);
        std::thread::Builder::new().name("renderer-font-lookups".into()).spawn(move || {
            for (family, weight, italic) in requests {
                let Some(this) = weak.upgrade() else { break };
                if this.lookup(&family, weight, italic).is_err() {
                    this.fonts.write().unwrap().pending.remove(&(family, weight >= 600, italic));
                }
            }
        }).map_err(super::crash)?;
        Ok(this)
    }

    /// Takes the standing sync up again once a channel reaches the host.
    pub fn resume(&self) {
        if let Some(sync) = self.syncing.get() { sync.unpark(); }
    }

    fn sync(&self) -> Result<()> {
        let have = self.generation();
        let bytes = (self.exchange)(FONT_SYNC, have.to_le_bytes().to_vec())?;
        let pack = FontPack::decode(&bytes, &self.fonts.read().unwrap().faces)?;
        self.fonts.write().unwrap().install(pack);
        if let Some(changed) = &self.changed { changed(); }
        Ok(())
    }

    fn lookup(&self, family: &str, weight: u16, italic: bool) -> Result<()> {
        let mut out = WireOut::default();
        out.str(family).u16(weight).bool(italic);
        let bytes = (self.exchange)(FONT_LOOKUP, out.finish()?)?;
        let (settled, rest) = bytes.split_first().ok_or_else(invalid)?;
        if *settled == 0 { return Ok(()); }
        let pack = FontPack::decode(rest, &self.fonts.read().unwrap().faces)?;
        let mut fonts = self.fonts.write().unwrap();
        for (key, faces) in pack.families {
            for face in &faces { fonts.faces.insert(face.id, face.clone()); }
            fonts.pending.remove(&key);
            fonts.families.insert(key, faces.into());
        }
        fonts.changes += 1;
        drop(fonts);
        if let Some(changed) = &self.changed { changed(); }
        Ok(())
    }

    pub fn generation(&self) -> u64 { self.fonts.read().unwrap().generation }

    /// The newest generation's bundled, script and fallback faces in host order.
    pub fn pack(&self) -> Arc<FontPack> { self.fonts.read().unwrap().pack.clone() }

    /// Same answer as the host catalog: an empty slice is a family known to be missing,
    /// `None` one still pending, which this call has sent to the host.
    pub fn lookup_system_family(&self, family: &str, weight: u16, italic: bool) -> Option<Arc<[BrokerFace]>> {
        let key = (family.to_lowercase(), weight >= 600, italic);
        let fonts = self.fonts.read().unwrap();
        if let Some(faces) = fonts.families.get(&key) { return Some(faces.clone()); }
        if fonts.pending.contains(&key) { return None; }
        drop(fonts);
        // The host refuses such a name: no family of it is installed.
        if !askable(&key.0) {
            let mut fonts = self.fonts.write().unwrap();
            fonts.families.insert(key, Arc::default());
            fonts.changes += 1;
            drop(fonts);
            if let Some(changed) = &self.changed { changed(); }
            return Some(Arc::default());
        }
        if self.fonts.write().unwrap().pending.insert(key.clone()) {
            let _ = self.lookups.send((key.0, weight.clamp(1, 1000), italic));
        }
        None
    }
}

impl Drop for FontCatalogClient {
    // A sync parked without a channel sees that its client is gone.
    fn drop(&mut self) { self.resume(); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process_transport::{tests::test_authority, Packet};
    use crate::{AuthenticatedPeer, BrowserContextId, CapabilityBroker};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    fn face(id: u64, family: &str, weight: u16) -> BrokerFace {
        BrokerFace { id, data: vec![id as u8; 32].into(), face_index: 0, weight, italic: false,
            family_lower: family.into(), variations: [(u32::from_be_bytes(*b"wght"), weight as f32)].into() }
    }

    #[derive(Default)]
    struct Catalog {
        pack: Mutex<FontPack>,
        installed: Mutex<HashMap<String, Vec<BrokerFace>>>,
        asked: Mutex<Vec<String>>,
        watch: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    }

    impl Catalog {
        fn new() -> Arc<Self> {
            let catalog = Self::default();
            *catalog.pack.lock().unwrap() = FontPack {
                generation: 1, bundled: (1..=5).map(|id| face(id, "sans-serif", 400)).collect(),
                script: [vec![face(6, "", 400)], vec![]], fallbacks: vec![face(7, "emoji", 400), face(8, "cjk", 400)],
                families: vec![],
            };
            Arc::new(catalog)
        }

        // The UI's lookup lands: the family settles and the generation moves.
        fn settle(&self, family: &str, faces: Vec<BrokerFace>) {
            let mut pack = self.pack.lock().unwrap();
            pack.generation += 1;
            pack.families.push(((family.into(), false, false), faces.clone()));
            drop(pack);
            self.installed.lock().unwrap().insert(family.into(), faces);
            let watch = self.watch.lock().unwrap().clone();
            if let Some(changed) = watch { changed(); }
        }
    }

    impl HostFontSource for Catalog {
        fn generation(&self) -> u64 { self.pack.lock().unwrap().generation }
        fn pack(&self) -> FontPack { self.pack.lock().unwrap().clone() }
        fn lookup(&self, family: &str, _: u16, _: bool) -> Option<Vec<BrokerFace>> {
            self.asked.lock().unwrap().push(family.into());
            self.installed.lock().unwrap().get(family).cloned()
        }
        fn watch(&self, changed: Arc<dyn Fn() + Send + Sync>) { *self.watch.lock().unwrap() = Some(changed); }
    }

    #[test]
    fn sealed_generation_round_trips_with_host_ids_and_order_and_refuses_writes() {
        let catalog = Catalog::new();
        let pack = catalog.pack();
        let sealed = SealedFontPack::seal(&pack).unwrap();
        assert_eq!(sealed.generation(), 1);
        let image = sealed.bytes().unwrap();
        let site = FontPack::decode(&image, &HashMap::new()).unwrap();
        assert_eq!(site, pack, "the site holds the host's face ids, fallback order and generation");
        assert_eq!(image, pack.encode(None).unwrap(), "the sealed image is the sync reply a first sync gets");
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
        {
            use std::os::unix::fs::FileExt;
            assert!(sealed.file().write_at(b"x", 0).is_err(), "nobody writes a sealed generation");
            assert_eq!(sealed.bytes().unwrap(), image);
        }
        // A face the site already holds travels by id alone.
        let sent: HashSet<u64> = (1..=8).collect();
        let delta = pack.encode(Some(&sent)).unwrap();
        assert!(delta.len() < 200 && image.len() > 8 * 32);
        let known = site.faces().map(|f| (f.id, f.clone())).collect();
        assert_eq!(FontPack::decode(&delta, &known).unwrap(), pack);
        assert!(FontPack::decode(&delta, &HashMap::new()).is_err(), "an id the site never received is refused");
        assert!(FontPack::decode(&image[..image.len() - 1], &HashMap::new()).is_err());
    }

    #[test]
    fn family_misses_resolve_asynchronously_and_syncs_wait_for_the_next_generation() {
        let catalog = Catalog::new();
        let host = Arc::new(crate::process_transport::HostTransportServices::default().with_font_source(catalog.clone()));
        let peer = AuthenticatedPeer { context_id: BrowserContextId(3), process_incarnation: ProcessIncarnation(41) };
        let authority = Arc::new(test_authority(peer, Arc::new(CapabilityBroker::new()), Arc::new(makepad_web_net::MockTransport::default()), host));
        authority.tabs.lock().unwrap().insert(1, makepad_web_net::Url::parse("https://a.test/").unwrap().origin());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (exchange, log) = (authority.clone(), calls.clone());
        let client = FontCatalogClient::start(Arc::new(move |kind, bytes| {
            log.lock().unwrap().push(kind);
            let (send, answer) = mpsc::sync_channel(1);
            exchange.dispatch(Packet::new(kind, 1, bytes), Replier::new(move |r| { let _ = send.send(r); }));
            answer.recv_timeout(Duration::from_secs(5)).map_err(|_| SiteError::Timeout)?
        }), None).unwrap();
        assert_eq!(client.generation(), 1);
        assert_eq!(*client.pack(), catalog.pack());
        assert_eq!(client.lookup_system_family("Arial", 400, false), None, "a miss never waits on the host");
        assert_eq!(client.lookup_system_family("arial", 400, false), None);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while catalog.asked.lock().unwrap().is_empty() { assert!(std::time::Instant::now() < deadline); std::thread::yield_now(); }
        assert_eq!(*catalog.asked.lock().unwrap(), ["arial"], "one lookup per family");
        catalog.settle("arial", vec![face(9, "arial", 400)]);
        while client.generation() < 2 { assert!(std::time::Instant::now() < deadline); std::thread::yield_now(); }
        let faces = client.lookup_system_family("Arial", 400, false).unwrap();
        assert_eq!(faces.iter().map(|f| f.id).collect::<Vec<_>>(), [9]);
        assert_eq!(*client.pack(), catalog.pack(), "host and site hold one generation");

        // Faces sent once never travel again, and a forged name is refused.
        let sealed = authority.host.sealed_fonts().unwrap();
        assert_eq!(sealed.generation(), 2);
        let (send, answer) = mpsc::sync_channel(1);
        let mut out = WireOut::default();
        out.str("../../etc/fonts").u16(400).bool(false);
        authority.dispatch(Packet::new(FONT_LOOKUP, 1, out.finish().unwrap()), Replier::new(move |r| { let _ = send.send(r); }));
        assert!(answer.recv_timeout(Duration::from_secs(5)).unwrap().is_err());
        while authority.host.fonts.state.lock().unwrap().waiting.is_empty() { assert!(std::time::Instant::now() < deadline); std::thread::yield_now(); }
        authority.host.retire_process(peer.process_incarnation);
        assert!(authority.host.fonts.state.lock().unwrap().waiting.is_empty(), "a dead process's sync is dropped");
    }

    // A face as a host catalog hands it out, its id the hash of its file.
    fn font(path: &str, family: &str) -> BrokerFace {
        let data: Arc<[u8]> = std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../widgets").join(path))
            .expect("workspace font fixture").into();
        BrokerFace { id: makepad_web_paint::shaper_catalog::face_id(&data), data, face_index: 0, weight: 400, italic: false,
            family_lower: family.into(), variations: Arc::default() }
    }

    #[test]
    fn site_measurer_shapes_with_the_hosts_faces_and_takes_up_families_as_they_arrive() {
        let (plex, anton) = (font("resources/IBMPlexSans-Text.ttf", "sans-serif"), font("sheets/resources/Anton-Regular.ttf", "brand"));
        let catalog = Arc::new(Catalog::default());
        // A catalog nothing has changed yet is at generation 0: a first sync brings it all the same.
        *catalog.pack.lock().unwrap() = FontPack { bundled: vec![plex.clone(); 5], ..FontPack::default() };
        let host = Arc::new(crate::process_transport::HostTransportServices::default().with_font_source(catalog.clone()));
        let peer = AuthenticatedPeer { context_id: BrowserContextId(3), process_incarnation: ProcessIncarnation(43) };
        let authority = Arc::new(test_authority(peer, Arc::new(CapabilityBroker::new()), Arc::new(makepad_web_net::MockTransport::default()), host));
        authority.tabs.lock().unwrap().insert(1, makepad_web_net::Url::parse("https://a.test/").unwrap().origin());
        let wire = |id: u64| -> Exchange {
            let authority = authority.clone();
            Arc::new(move |kind, bytes| {
                let (send, answer) = mpsc::sync_channel(1);
                authority.dispatch(Packet::new(kind, id, bytes), Replier::new(move |r| { let _ = send.send(r); }));
                answer.recv_timeout(Duration::from_secs(5)).map_err(|_| SiteError::Timeout)?
            })
        };
        let woken = Arc::new(AtomicUsize::new(0));
        let wake = || -> WakeFn {
            let woken = woken.clone();
            Arc::new(move || { woken.fetch_add(1, Ordering::Relaxed); })
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let spec = |family: &str| wt::FontSpec { families: wt::FontSpec::families_from_strs(&[family]), ..Default::default() };

        // No fonts on this thread yet: the fixed measurer.
        let mut site = BrokeredMeasurer::default();
        assert_eq!(site.measure_width(&spec("Brand"), "Office"), wt::FixedTextMeasurer.measure_width(&spec("Brand"), "Office"));
        assert!(site.shaper_catalog().is_none() && !site.sync_generation());

        // The first document brings the host's faces. A second one the host has no tab for is
        // refused, so calls fall to the first; its wire goes once its wake does.
        let (first, second) = (wake(), wake());
        let link = SiteLink::start(wire(1), Some(&first)).expect("the host's generation");
        link.bind(wire(2), Some(&second));
        assert_eq!((link.client.generation(), link.wires.live().len(), woken.load(Ordering::Relaxed)), (0, 2, 1));
        SITE_FONTS.with(|fonts| *fonts.borrow_mut() = Some(link.clone()));

        // The site shapes as the host's catalog does over the same faces.
        let host_catalog = ShaperCatalog::new(std::array::from_fn(|_| face_bytes(&plex)), FallbackOrder::SystemFirst);
        let mut host_site = SiteTextMeasurer::new(host_catalog.clone());
        let baseline = site.measure_width(&spec("Brand"), "Office");
        assert!(baseline > 0.0 && baseline == host_site.measure_width(&spec("Brand"), "Office"));
        assert_eq!(site.font_metrics(&spec("Brand")), host_site.font_metrics(&spec("Brand")));
        assert!(Arc::ptr_eq(&site.shaper_catalog().unwrap(), &link.shaper));
        assert!(!site.sync_generation(), "the first generation was taken up when the fonts were bound");

        // The miss went to the host without a wait; the family arrives with the next generation.
        while catalog.asked.lock().unwrap().is_empty() { assert!(std::time::Instant::now() < deadline); std::thread::yield_now(); }
        drop(second);
        assert_eq!(link.wires.live().len(), 1);
        let before = woken.load(Ordering::Relaxed);
        catalog.settle("brand", vec![anton.clone()]);
        while woken.load(Ordering::Relaxed) == before { assert!(std::time::Instant::now() < deadline); std::thread::yield_now(); }
        assert_eq!(site.measure_width(&spec("Brand"), "Office"), baseline, "faces are taken up between layouts");
        assert!(site.sync_generation() && !site.sync_generation());
        host_catalog.register_system_family("brand", false, false, Some(vec![face_bytes(&anton)]));
        let branded = site.measure_width(&spec("Brand"), "Office");
        assert!((branded - baseline).abs() > 1.0 && branded == host_site.measure_width(&spec("Brand"), "Office"));

        // A name the host would refuse settles here as not installed and is never sent.
        let before = woken.load(Ordering::Relaxed);
        assert_eq!(site.measure_width(&spec("../fonts"), "Office"), baseline);
        assert_eq!(woken.load(Ordering::Relaxed), before + 1);
        assert!(site.sync_generation() && link.shaper.pending_lookups().is_empty());
        assert_eq!(*catalog.asked.lock().unwrap(), ["brand"]);
        SITE_FONTS.with(|fonts| fonts.borrow_mut().take());
    }
}
