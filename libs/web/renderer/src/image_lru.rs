//! The decoded-image budget of a [`WebResourceStore`], and the queue that decodes its pictures
//! off the thread that paints.
//!
//! The budgets follow the hardware: each paint (and each poll between paints) reads
//! [`Cx::hardware_budgets`], so a store made before the GPU reported itself, holding the
//! `DEFAULT_*` budgets, takes the device's as soon as it paints. A budget set explicitly
//! ([`WebResourceStore::set_image_budget_bytes`], [`WebResourceStore::set_compressed_budget_bytes`],
//! [`WebResourceStore::set_image_upload_bytes`]) wins over the hardware's from then on.
//!
//! Pictures on the GPU are held to the texture cache budget: past it the least recently used
//! ones that can decode again leave the GPU, and decode-to-bounds downscaling keeps each small.
//! The pictures used since the last paint began are on screen and stay, so a page that shows
//! more than the budget does not blink.
//!
//! A picture put from encoded bytes keeps those bytes (when they are small enough, within the
//! compressed budget). Pixels put without any are encoded on a worker once the
//! store is over its budget, and can leave the GPU from then on. Eviction never loses a picture:
//! one without encoded bytes (not encoded yet, bytes too large to keep, or bytes dropped for the
//! compressed budget) stays on the GPU until it is removed, replaced or cleared.
//!
//! Nothing decodes on the thread that paints. A picture that is only encoded bytes (admitted
//! with [`WebResourceStore::put_image_encoded`], or evicted) is decoded by a worker when a paint
//! asks for it ([`WebResourceStore::ensure_image_for_paint`], the last request first) or, while
//! the budget has room, as soon as it is admitted. The paint that asked draws without it; its
//! pixels are uploaded at the start of a later paint, a bounded number of bytes per paint
//! ([`WebResourceStore::upload_decoded_images`]). How many decode at once, and how many decoded
//! bytes may wait for their upload, follow the hardware too.
//!
//! Use order is a ring of `(tick, picture)` in tick order: a use appends, eviction takes from
//! the front and skips the items a later use made stale, so both are amortized constant time.
//!
//! Every count here changes only through [`ImageLru::admit`] and [`ImageLru::release`], which
//! bracket every change of an entry, so the byte counts cannot drift from the entries.
#![forbid(unsafe_code)]

use super::{check_rgba, upload_image, IMAGE_LIMITS, DecodedImage, WebResourceStore, WebTexture};
use crate::wt::ImageHandle;
use makepad_widgets::*;
use makepad_widgets::makepad_platform::thread::{Class, SignalToUI, TaskHandle, ToUIReceiver};
use makepad_widgets::makepad_platform::HardwareBudgets;
use makepad_image_decode::Animation;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

/// The decoded pictures a store keeps on the GPU until it follows the hardware's budget (its
/// first paint): 64 MiB, a device's that has not reported its size.
pub const DEFAULT_IMAGE_BUDGET_BYTES: usize = 64 * 1024 * 1024;
/// The encoded bytes a store keeps to decode evicted pictures again, until it follows the
/// hardware's budget: 32 MiB.
pub const DEFAULT_COMPRESSED_BUDGET_BYTES: usize = 32 * 1024 * 1024;
/// The decoded bytes one paint uploads until the store follows the hardware's budget: about 2 ms
/// of copying pixels to a modest GPU. A paint with pictures waiting always uploads one, whatever
/// its size.
pub const DEFAULT_IMAGE_UPLOAD_BYTES: usize = 8 * 1024 * 1024;

/// Decodes on workers at once, until the store follows the hardware.
const DECODES_IN_FLIGHT: usize = 4;
/// The decoded pixels that may wait for their upload before more decodes start, until the
/// store follows the hardware.
const DECODED_WAITING_BYTES: u64 = 32 * 1024 * 1024;
/// Encodes of pictures without encoded bytes on workers at once, until the store follows the
/// hardware.
const BACKINGS_IN_FLIGHT: usize = 2;

/// What a store's pictures hold now, and how many textures it evicted since creation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImageMemoryStats {
    /// Pictures on the GPU.
    pub resident_textures: usize,
    /// Their decoded size, `width * height * 4` each.
    pub resident_bytes: usize,
    /// Pictures off the GPU that a worker decodes again when a paint asks.
    pub evicted_backed: usize,
    /// The encoded bytes kept for decoding again, resident and evicted pictures alike.
    pub compressed_bytes: usize,
    pub evictions: u64,
}

/// What a store's workers have to do now, and what they did since creation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImageWorkStats {
    /// Decodes asked for whose pictures are not uploaded yet: waiting, on a worker, or decoded.
    pub pending: usize,
    /// Of those, the decoded pictures that wait for a paint to upload them.
    pub decoded_waiting: usize,
    /// Pictures without encoded bytes a worker encodes now.
    pub encoding: usize,
    /// Decodes handed to a worker.
    pub dispatched: u64,
    /// Decodes this store ran on its own thread: [`WebResourceStore::put_encoded_image`], and
    /// every decode of a Cx without workers. Never one inside a paint.
    pub ui_decodes: u64,
    /// Decoded pictures uploaded.
    pub uploaded: u64,
    /// The most pictures one paint uploaded.
    pub most_uploads_in_a_paint: usize,
    /// Decodes that failed: their pictures stay undrawn.
    pub failed: u64,
    /// Results dropped because their picture was replaced, removed or shed meanwhile.
    pub discarded: u64,
    /// Pictures put as pixels that a worker gave encoded bytes.
    pub backed: u64,
    /// Items of the use ring eviction looked at.
    pub lru_steps: u64,
}

/// Decodes as [`decode_image`] does, then, when `max_dim > 0` and a side is larger than
/// `max_dim`, box-filters the picture down so its longer side is `max_dim`, aspect ratio kept
/// and at least 1x1. Colour is averaged weighted by alpha, so transparent pixels do not darken
/// the edges of what they surround.
pub fn decode_image_bounded(bytes: &[u8], max_dim: u32) -> Result<DecodedImage, String> {
    let decoded = makepad_image_decode::decode_bounded(bytes, max_dim, &IMAGE_LIMITS).map_err(|e| e.to_string())?;
    let (width, height) = (decoded.width, decoded.height);
    if decoded.frames.is_empty() { return Err("image has no frames".into()); }
    let rgba = decoded.into_first_frame();
    check_rgba(width, height, rgba.len())?;
    Ok(DecodedImage { width: width as u32, height: height as u32, rgba })
}

/// One task per playing picture. The worker owns its decoder between advances,
/// and at most one future frame waits behind the displayed texture.
type Advance = Result<(Animation, Vec<u8>, u64, u64), String>;

#[derive(Default)]
pub(super) struct Playback {
    decoder: Option<Animation>,
    pending: Option<TaskHandle<Advance>>,
    due: Option<u64>,
}

impl WebResourceStore {
    pub fn has_animated_images(&self) -> bool { !self.playing.is_empty() }

    pub fn tick_animated_images(&mut self, cx: &mut Cx, now: u64) -> bool {
        if self.playing.is_empty() { return false; }
        let mut changed = false;
        let mut playing = std::mem::take(&mut self.playing);
        playing.retain(|&id, play| {
            let Some(entry) = self.images.get(&id) else { return false };
            let Some(source) = entry.compressed().cloned() else { return false };
            let Some(texture) = entry.texture() else { return true };
            let (w, h, bound) = (texture.width, texture.height, entry.max_dim);
            if play.due.is_some_and(|due| now < due) { return true; }
            if let Some(task) = &mut play.pending {
                let Some(result) = task.try_take() else { return true };
                play.pending = None;
                let (decoder, pixels, initial, delay) = match result {
                    Ok(Ok(frame)) => frame,
                    error => {
                        if let Ok(Err(reason)) = error { log!("web image {}: {reason}", id.0); }
                        return false;
                    }
                };
                if initial > 0 && play.due.is_none() {
                    play.due = Some(now.saturating_add(initial));
                } else {
                    let Ok(texture) = upload_image(cx, w, h, &pixels) else { return false };
                    let generation = self.next_generation();
                    if let Some(ImageEntry { state: ImageState::Resident { texture: shown, .. }, .. }) = self.images.get_mut(&id) {
                        shown.texture = texture;
                        shown.generation = generation;
                    }
                    changed = true;
                    play.due = Some(now.saturating_add(delay));
                }
                play.decoder = Some(decoder);
            }
            let decoder = play.decoder.take();
            let advance = move || -> Advance {
                let ns = |delay: f64| (delay * 1e9) as u64;
                let open = || Animation::new(source.clone(), bound, &IMAGE_LIMITS).map_err(|e| e.to_string());
                let mut animation = match decoder {
                    Some(decoder) => decoder,
                    None => {
                        let mut decoder = open()?;
                        let (_, delay) = decoder.next_frame().map_err(|e| e.to_string())?.ok_or("no first frame")?;
                        return Ok((decoder, Vec::new(), ns(delay).max(1), 0));
                    }
                };
                let (pixels, delay) = match animation.next_frame().map_err(|e| e.to_string())? {
                    Some(frame) => frame,
                    None => {
                        animation = open()?;
                        animation.next_frame().map_err(|e| e.to_string())?.ok_or("empty animation")?
                    }
                };
                Ok((animation, pixels, 0, ns(delay)))
            };
            match cx.task_pool().submit_named(Class::Visible, "web image frame", advance) {
                Ok(task) => play.pending = Some(task),
                Err(err) => {
                    log!("web image {} deferred: {err:?}", id.0);
                    play.due = None;
                }
            }
            true
        });
        self.playing = playing;
        changed
    }
}

fn texture_bytes(width: u32, height: u32) -> u64 {
    u64::from(width) * u64::from(height) * 4
}

/// Where a stored picture is.
pub(super) enum ImageState {
    /// On the GPU, with the encoded bytes it came from when they are kept.
    Resident { texture: WebTexture, compressed: Option<Arc<[u8]>> },
    /// Only as encoded bytes: a worker decodes it when a paint asks, and it is uploaded with
    /// this generation. The size is the one it had or was announced with.
    Evicted { compressed: Arc<[u8]>, width: u32, height: u32, generation: u64 },
}

/// Where an entry's work on a worker stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Work {
    #[default]
    Idle,
    /// Its decode waits, admitted while the budget had room.
    Prefetch,
    /// Its decode waits for a paint that asked.
    Wanted,
    /// A worker decodes or encodes it.
    Running,
    /// Its decoded pixels wait for a paint to upload them.
    Decoded,
    /// On the GPU without encoded bytes, set aside to be encoded while the store is over budget.
    Unbacked,
    /// Its bytes do not decode, or no encoded bytes can be kept for it: not tried again.
    Failed,
}

/// One stored `<img>` picture.
pub(super) struct ImageEntry {
    pub(super) state: ImageState,
    /// The bound its encoded bytes decode under (`0`: none).
    pub(super) max_dim: u32,
    /// The store's access tick when it was last put or looked up.
    pub(super) last_used: Cell<u64>,
    work: Cell<Work>,
}

impl ImageEntry {
    fn new(state: ImageState, max_dim: u32) -> Self {
        Self { state, max_dim, last_used: Cell::new(0), work: Cell::new(Work::Idle) }
    }

    pub(super) fn texture(&self) -> Option<&WebTexture> {
        match &self.state {
            ImageState::Resident { texture, .. } => Some(texture),
            ImageState::Evicted { .. } => None,
        }
    }

    pub(super) fn compressed(&self) -> Option<&Arc<[u8]>> {
        match &self.state {
            ImageState::Resident { compressed, .. } => compressed.as_ref(),
            ImageState::Evicted { compressed, .. } => Some(compressed),
        }
    }

    fn resident_bytes(&self) -> u64 {
        self.texture().map_or(0, |texture| texture_bytes(texture.width, texture.height))
    }

    /// On the GPU with its encoded bytes kept: its texture can be dropped and decoded again.
    pub(super) fn is_evictable(&self) -> bool {
        matches!(self.state, ImageState::Resident { compressed: Some(_), .. })
    }

    /// Off the GPU with this generation, its work at `work`: what a worker's result is for.
    fn awaits(&self, generation: u64, work: Work) -> bool {
        self.work.get() == work && matches!(self.state, ImageState::Evicted { generation: g, .. } if g == generation)
    }
}

/// A store's image budgets, what its entries hold against them, and their order of use.
pub(super) struct ImageLru {
    /// The budgets in force: the hardware's, or the ones set explicitly.
    pub(super) image_budget_bytes: usize,
    pub(super) compressed_budget_bytes: usize,
    /// The budgets set explicitly, which the hardware's do not replace.
    image_budget_override: Option<usize>,
    compressed_budget_override: Option<usize>,
    pub(super) resident_image_bytes: u64,
    pub(super) resident_textures: usize,
    pub(super) compressed_bytes: u64,
    /// The resident entries [`ImageEntry::is_evictable`].
    pub(super) evictable_textures: usize,
    access_tick: Cell<u64>,
    /// The uses of resident pictures in tick order. An item stands for its picture while the
    /// picture is on the GPU and that use is its last; the others are stale and skipped.
    ring: RefCell<VecDeque<(u64, ImageHandle)>>,
    /// The access tick when the last paint began: what was used since is on screen.
    painted_from: Option<u64>,
    evictions: u64,
    steps: u64,
}

impl Default for ImageLru {
    fn default() -> Self {
        Self {
            image_budget_bytes: DEFAULT_IMAGE_BUDGET_BYTES,
            compressed_budget_bytes: DEFAULT_COMPRESSED_BUDGET_BYTES,
            image_budget_override: None,
            compressed_budget_override: None,
            resident_image_bytes: 0,
            resident_textures: 0,
            compressed_bytes: 0,
            evictable_textures: 0,
            access_tick: Cell::new(0),
            ring: RefCell::default(),
            painted_from: None,
            evictions: 0,
            steps: 0,
        }
    }
}

impl ImageLru {
    /// Marks `entry`, the picture `id`, as the most recently used.
    pub(super) fn touch(&self, id: ImageHandle, entry: &ImageEntry) {
        let tick = self.access_tick.get().saturating_add(1);
        self.access_tick.set(tick);
        entry.last_used.set(tick);
        if entry.texture().is_none() { return; }
        let mut ring = self.ring.borrow_mut();
        match ring.back_mut() {
            Some(last) if last.1 == id => last.0 = tick,
            _ => ring.push_back((tick, id)),
        }
    }

    /// Drops the stale items once they outnumber the pictures: a use pays for at most two.
    pub(super) fn trim(&self, images: &HashMap<ImageHandle, ImageEntry>) {
        let mut ring = self.ring.borrow_mut();
        if ring.len() <= 2 * self.resident_textures + 64 { return; }
        ring.retain(|&(tick, id)| images.get(&id).is_some_and(|entry| entry.texture().is_some() && entry.last_used.get() == tick));
    }

    /// A paint begins: the pictures used from here on are on screen until the next one begins.
    pub(super) fn begin_paint(&mut self) {
        self.painted_from = Some(self.access_tick.get());
    }

    /// Counts `entry` in: called when it enters the store or after it changes.
    fn admit(&mut self, entry: &ImageEntry) {
        self.resident_image_bytes += entry.resident_bytes();
        self.resident_textures += usize::from(entry.texture().is_some());
        self.compressed_bytes += entry.compressed().map_or(0, |bytes| bytes.len() as u64);
        self.evictable_textures += usize::from(entry.is_evictable());
    }

    /// Counts `entry` out: called when it leaves the store or before it changes.
    fn release(&mut self, entry: &ImageEntry) {
        self.resident_image_bytes -= entry.resident_bytes();
        self.resident_textures -= usize::from(entry.texture().is_some());
        self.compressed_bytes -= entry.compressed().map_or(0, |bytes| bytes.len() as u64);
        self.evictable_textures -= usize::from(entry.is_evictable());
    }

    /// Every entry left the store at once.
    fn released_all(&mut self) {
        (self.resident_image_bytes, self.resident_textures, self.compressed_bytes, self.evictable_textures) = (0, 0, 0, 0);
        self.ring.get_mut().clear();
    }
}

/// A picture decoded for its texture on a worker, its mip chain built.
struct Pixels {
    buffer: ImageBuffer,
    width: u32,
    height: u32,
    animated: bool,
}

fn decode_for_texture(bytes: &[u8], max_dim: u32) -> Result<Pixels, String> {
    let image = decode_image_bounded(bytes, max_dim)?;
    let mut buffer = ImageBuffer::new(&image.rgba, image.width as usize, image.height as usize).map_err(|err| err.to_string())?;
    buffer.prepare_for_texture();
    Ok(Pixels { buffer, width: image.width, height: image.height, animated: makepad_image_decode::is_animated_image(bytes) })
}

/// A texture's pixels (`0xAARRGGBB`) as a lossless encoded picture.
fn encode_pixels(width: u32, height: u32, pixels: &[u32]) -> Result<Vec<u8>, String> {
    let mut rgba = Vec::with_capacity(pixels.len() * 4);
    for &px in pixels {
        rgba.extend_from_slice(&[(px >> 16) as u8, (px >> 8) as u8, px as u8, (px >> 24) as u8]);
    }
    makepad_image_decode::encode_qoi_rgba(width, height, &rgba).map_err(|err| err.to_string())
}

/// The full-size pixels a texture keeps on the CPU.
fn texture_pixels(cx: &mut Cx, texture: &WebTexture) -> Option<Vec<u32>> {
    let pixels = texture.width as usize * texture.height as usize;
    match texture.texture.get_format(cx) {
        TextureFormat::VecBGRAu8_32 { data: Some(data), .. } => data.get(..pixels).map(<[u32]>::to_vec),
        TextureFormat::VecMipBGRAu8_32 { data: Some(data), .. } => data.get(..pixels).map(<[u32]>::to_vec),
        _ => None,
    }
}

/// What a worker sends back, for the picture and generation it was started for.
enum Done {
    Decoded(ImageHandle, u64, Result<Pixels, String>),
    Encoded(ImageHandle, u64, Result<Vec<u8>, String>),
}

struct Job {
    id: ImageHandle,
    generation: u64,
    /// The decoded bytes a prefetch holds against the budget until its result is taken.
    reserved: u64,
    task: TaskHandle<()>,
    ended: bool,
}

/// The work a store's pictures wait for on workers. Requests are deduplicated by the entry's
/// [`Work`]; an item whose entry moved on is skipped when it is reached.
#[derive(Default)]
pub(super) struct ImageWork {
    /// Decodes a paint asked for: the last request is taken first.
    wanted: Vec<ImageHandle>,
    /// Decodes of admitted pictures, oldest first, each with the bytes it reserved.
    prefetch: VecDeque<(ImageHandle, u64)>,
    /// The decoded bytes the waiting and running prefetches will add to the GPU.
    reserved: u64,
    decoding: Vec<Job>,
    /// Decoded pictures in the order they finished, with their generation.
    decoded: VecDeque<(ImageHandle, u64, Pixels)>,
    decoded_bytes: u64,
    /// Pictures without encoded bytes that eviction passed over, least recently used first.
    unbacked: VecDeque<ImageHandle>,
    encoding: Vec<Job>,
    done: ToUIReceiver<Done>,
    /// The bytes a paint uploads, set explicitly.
    upload_bytes: Option<usize>,
    /// The hardware's budgets as the last paint or poll read them; `None` before the store saw
    /// a Cx.
    hardware: Option<HardwareBudgets>,
    /// The Cx has no workers: its decodes run on this thread, one per poll between paints.
    inline: bool,
    dispatched: u64,
    uploaded: u64,
    most_uploads: usize,
    failed: u64,
    discarded: u64,
    backed: u64,
}

impl ImageWork {
    fn take_job(jobs: &mut Vec<Job>, id: ImageHandle, generation: u64) -> Option<Job> {
        let at = jobs.iter().position(|job| job.id == id && job.generation == generation)?;
        Some(jobs.swap_remove(at))
    }

    /// The decoded bytes one paint uploads.
    pub(super) fn upload_budget(&self) -> u64 {
        let hardware = self.hardware.map(|budgets| budgets.texture_upload_bytes_per_frame);
        self.upload_bytes.or(hardware).unwrap_or(DEFAULT_IMAGE_UPLOAD_BYTES) as u64
    }

    pub(super) fn decodes_in_flight(&self) -> usize {
        self.hardware.map_or(DECODES_IN_FLIGHT, |budgets| budgets.decode_concurrency)
    }

    pub(super) fn decoded_waiting_bytes(&self) -> u64 {
        self.hardware.map_or(DECODED_WAITING_BYTES, |budgets| budgets.decoded_staging_bytes as u64)
    }

    pub(super) fn encodes_in_flight(&self) -> usize {
        self.hardware.map_or(BACKINGS_IN_FLIGHT, |budgets| budgets.encode_concurrency)
    }

    /// Stops everything: results still to come find no job and are dropped.
    fn cancel(&mut self) {
        for job in self.decoding.drain(..).chain(self.encoding.drain(..)) {
            job.task.cancel();
        }
        self.wanted.clear();
        self.prefetch.clear();
        self.decoded.clear();
        self.unbacked.clear();
        (self.reserved, self.decoded_bytes) = (0, 0);
    }
}

impl WebResourceStore {
    /// As [`Self::put_encoded_image`], but a picture with a side larger than `max_dim` is
    /// box-filtered down to fit ([`decode_image_bounded`]; `0` keeps every size). Returns the
    /// size stored. Encoded bytes are kept within the compressed budget, so the
    /// picture decodes again under the same bound after its texture is evicted.
    ///
    /// Decodes on the calling thread, which is counted ([`Self::initial_ui_decodes`]): for
    /// callers off the UI thread's frame, like tools and tests. A page's pictures come in
    /// through [`Self::put_image_encoded`].
    pub fn put_encoded_image_bounded(&mut self, cx: &mut Cx, id: ImageHandle, bytes: &[u8], max_dim: u32) -> Result<(u32, u32), String> {
        self.initial_ui_decodes += 1;
        let image = decode_image_bounded(bytes, max_dim)?;
        self.put_image_rgba_with_encoded(cx, id, image.width, image.height, &image.rgba, bytes, max_dim)?;
        Ok((image.width, image.height))
    }

    /// The site already decoded this exact source at this bound. Keep it
    /// under the same retention policy as encoded-only uploads.
    pub fn put_image_rgba_with_encoded(&mut self, cx: &mut Cx, id: ImageHandle, width: u32, height: u32,
        rgba: &[u8], encoded: &[u8], max_dim: u32) -> Result<(), String>
    {
        let texture = upload_image(cx, width, height, rgba)?;
        let keep = !encoded.is_empty() && encoded.len() <= self.lru.compressed_budget_bytes;
        self.store_image(id, texture, width, height, keep.then(|| Arc::from(encoded)), max_dim);
        if keep && makepad_image_decode::is_animated_image(encoded) {
            self.playing.insert(id, Playback::default());
        }
        Ok(())
    }

    /// Admits the picture `id` as its encoded bytes, replacing an earlier one, and decodes
    /// nothing here: a worker decodes it under `max_dim` (`0` keeps every size) when a paint
    /// asks for it, or right away while the image budget has room for its announced
    /// `width x height`. Until its pixels are uploaded the picture draws nothing; bytes that do
    /// not decode are logged and leave it undrawn.
    pub fn put_image_encoded(&mut self, cx: &mut Cx, id: ImageHandle, width: u32, height: u32, encoded: &[u8], max_dim: u32) -> Result<(), String> {
        if encoded.is_empty() { return Err("an encoded picture without bytes".into()); }
        IMAGE_LIMITS.checked_pixel_count(width as usize, height as usize).map_err(|err| err.to_string())?;
        self.playing.remove(&id);
        let generation = self.next_generation();
        let entry = ImageEntry::new(ImageState::Evicted { compressed: Arc::from(encoded), width, height, generation }, max_dim);
        if let Some(old) = self.images.get(&id) {
            self.lru.release(old);
        }
        self.lru.admit(&entry);
        self.lru.touch(id, &entry);
        self.images.insert(id, entry);
        self.request_decode(cx, id, false);
        Ok(())
    }

    /// Sets the decoded bytes the store keeps on the GPU, in place of the hardware's budget, and
    /// evicts the least recently used pictures that can decode again down to it now (the others
    /// stay; inside a paint frame, when the frame ends).
    pub fn set_image_budget_bytes(&mut self, max_bytes: usize) {
        self.lru.image_budget_override = Some(max_bytes);
        self.apply_image_budget(max_bytes);
    }

    /// Sets the encoded bytes the store keeps to decode evicted pictures again, in place of the
    /// hardware's budget, and drops the copies resident pictures do not need down to it now.
    pub fn set_compressed_budget_bytes(&mut self, max_bytes: usize) {
        self.lru.compressed_budget_override = Some(max_bytes);
        self.apply_compressed_budget(max_bytes);
    }

    /// Sets the decoded bytes one paint uploads, in place of the hardware's budget. A paint with
    /// pictures waiting uploads one even when it is larger.
    pub fn set_image_upload_bytes(&mut self, bytes: usize) {
        self.work.upload_bytes = Some(bytes);
    }

    /// Takes the hardware's budgets for those not set explicitly, evicting down to smaller ones
    /// now. Cheap when they did not change: every paint and poll calls it.
    pub(super) fn follow_hardware(&mut self, budgets: HardwareBudgets) {
        if self.work.hardware == Some(budgets) { return; }
        self.work.hardware = Some(budgets);
        if self.lru.compressed_budget_override.is_none() {
            self.apply_compressed_budget(budgets.compressed_image_cache_bytes);
        }
        if self.lru.image_budget_override.is_none() {
            self.apply_image_budget(budgets.texture_cache_bytes);
        }
    }

    /// Puts `bytes` in force as the image budget and evicts down to it now. Inside a paint frame,
    /// which lifts the budget, it takes force when the frame ends.
    pub(super) fn apply_image_budget(&mut self, bytes: usize) {
        match &mut self.saved_frame_budget {
            Some(saved) => *saved = bytes,
            None => {
                self.lru.image_budget_bytes = bytes;
                self.evict_textures_over_budget(None);
            }
        }
    }

    fn apply_compressed_budget(&mut self, bytes: usize) {
        self.lru.compressed_budget_bytes = bytes;
        self.evict_compressed_over_budget(None);
    }

    /// The texture of `id` for a paint, which never waits: a picture off the GPU gives `None`
    /// and its decode is asked of a worker, ahead of the requests made before. The paint draws
    /// without it; once decoded it is uploaded at the start of a later paint
    /// ([`Self::upload_decoded_images`]). Counts as an [`Self::image`] lookup.
    pub fn ensure_image_for_paint(&mut self, cx: &mut Cx, id: ImageHandle) -> Option<&WebTexture> {
        if self.images.get(&id).is_some_and(|entry| entry.texture().is_none()) {
            self.request_decode(cx, id, true);
        }
        self.image(id)
    }

    /// Takes what the workers finished and starts what waits, without uploading: for the
    /// events between paints. True when decoded pictures wait for a paint, which the caller
    /// then asks for.
    pub fn poll_image_work(&mut self, cx: &mut Cx) -> bool {
        self.follow_hardware(cx.hardware_budgets());
        self.collect_work();
        if self.work.inline {
            if let Some((id, _, _)) = self.next_decode() {
                self.decode_inline(id);
            }
        }
        self.start_decodes(cx);
        self.start_encodes(cx);
        !self.work.decoded.is_empty()
    }

    /// Uploads the pictures workers decoded, oldest first, up to the bytes one paint may
    /// upload and at least one; the rest wait for the next paint, which a UI signal asks for.
    /// Called as a paint starts. Each uploaded picture may evict others to make room, never
    /// itself and never the ones on screen. Returns the pictures uploaded.
    pub fn upload_decoded_images(&mut self, cx: &mut Cx) -> usize {
        self.follow_hardware(cx.hardware_budgets());
        self.collect_work();
        let budget = self.work.upload_budget();
        let (mut uploads, mut spent) = (0, 0u64);
        while let Some((_, _, pixels)) = self.work.decoded.front() {
            let bytes = texture_bytes(pixels.width, pixels.height);
            if uploads > 0 && spent + bytes > budget { break; }
            let Some((id, generation, pixels)) = self.work.decoded.pop_front() else { break };
            self.work.decoded_bytes -= bytes;
            let Some(entry) = self.images.get_mut(&id).filter(|entry| entry.awaits(generation, Work::Decoded)) else {
                self.work.discarded += 1;
                continue;
            };
            let ImageState::Evicted { compressed, .. } = &entry.state else { continue };
            let compressed = Arc::clone(compressed);
            let texture = WebTexture { texture: pixels.buffer.into_new_texture(cx), width: pixels.width, height: pixels.height, generation, flip_y: false };
            self.lru.release(entry);
            entry.state = ImageState::Resident { texture, compressed: Some(compressed) };
            entry.work.set(Work::Idle);
            self.lru.admit(entry);
            self.lru.touch(id, entry);
            if pixels.animated {
                self.playing.insert(id, Playback::default());
            }
            (uploads, spent) = (uploads + 1, spent + bytes);
            self.evict_compressed_over_budget(Some(id));
            self.evict_textures_over_budget(Some(id));
        }
        if uploads > 0 {
            // The draws recorded without these pictures are stale.
            self.next_generation();
            self.image_restorations = self.image_restorations.saturating_add(uploads as u64);
            self.work.uploaded += uploads as u64;
            self.work.most_uploads = self.work.most_uploads.max(uploads);
            self.lru.trim(&self.images);
        }
        self.start_decodes(cx);
        self.start_encodes(cx);
        if !self.work.decoded.is_empty() {
            SignalToUI::set_ui_signal();
        }
        uploads
    }

    pub fn image_work_stats(&self) -> ImageWorkStats {
        let work = &self.work;
        ImageWorkStats {
            pending: work.wanted.len() + work.prefetch.len() + work.decoding.len() + work.decoded.len(),
            decoded_waiting: work.decoded.len(),
            encoding: work.encoding.len(),
            dispatched: work.dispatched,
            ui_decodes: self.initial_ui_decodes,
            uploaded: work.uploaded,
            most_uploads_in_a_paint: work.most_uploads,
            failed: work.failed,
            discarded: work.discarded,
            backed: work.backed,
            lru_steps: self.lru.steps,
        }
    }

    /// Asks a worker for the decode of `id` if it is off the GPU and not asked for already:
    /// for a paint (`visible`) ahead of every earlier request, otherwise behind them and only
    /// while the image budget has room for it.
    fn request_decode(&mut self, cx: &mut Cx, id: ImageHandle, visible: bool) {
        let Some(entry) = self.images.get(&id) else { return };
        let ImageState::Evicted { width, height, .. } = &entry.state else { return };
        match (entry.work.get(), visible) {
            (Work::Idle | Work::Prefetch, true) => {
                entry.work.set(Work::Wanted);
                self.work.wanted.push(id);
            }
            (Work::Running, true) => {
                if let Some(job) = self.work.decoding.iter().find(|job| job.id == id) {
                    job.task.raise(Class::Visible);
                }
                return;
            }
            (Work::Idle, false) => {
                let bytes = texture_bytes(*width, *height);
                let held = self.lru.resident_image_bytes + self.work.decoded_bytes + self.work.reserved + bytes;
                if held > u64::try_from(self.lru.image_budget_bytes).unwrap_or(u64::MAX) { return; }
                entry.work.set(Work::Prefetch);
                self.work.reserved += bytes;
                self.work.prefetch.push_back((id, bytes));
            }
            _ => return,
        }
        self.start_decodes(cx);
    }

    /// The next decode to start, with its class and the bytes it reserved: the paint request
    /// made last, then the oldest prefetch.
    fn next_decode(&mut self) -> Option<(ImageHandle, Class, u64)> {
        while let Some(id) = self.work.wanted.pop() {
            if self.images.get(&id).is_some_and(|entry| entry.work.get() == Work::Wanted) {
                return Some((id, Class::Visible, 0));
            }
        }
        while let Some((id, bytes)) = self.work.prefetch.pop_front() {
            self.work.reserved -= bytes;
            if self.images.get(&id).is_some_and(|entry| entry.work.get() == Work::Prefetch) {
                return Some((id, Class::Background, bytes));
            }
        }
        None
    }

    /// Hands waiting decodes to workers while fewer than the hardware's decode concurrency run
    /// and the decoded pictures waiting for their upload are within its staging bytes.
    fn start_decodes(&mut self, cx: &mut Cx) {
        if self.work.inline {
            if !(self.work.wanted.is_empty() && self.work.prefetch.is_empty()) {
                SignalToUI::set_ui_signal();
            }
            return;
        }
        while self.work.decoding.len() < self.work.decodes_in_flight() && self.work.decoded_bytes < self.work.decoded_waiting_bytes() {
            let Some((id, class, reserved)) = self.next_decode() else { break };
            let Some(entry) = self.images.get(&id) else { continue };
            let ImageState::Evicted { compressed, generation, .. } = &entry.state else { continue };
            let (bytes, generation, max_dim) = (Arc::clone(compressed), *generation, entry.max_dim);
            let done = self.work.done.sender();
            let decode = move || {
                let _ = done.send(Done::Decoded(id, generation, decode_for_texture(&bytes, max_dim)));
            };
            match cx.task_pool().submit_named(class, "web image decode", decode) {
                Ok(task) => {
                    entry.work.set(Work::Running);
                    self.work.reserved += reserved;
                    self.work.dispatched += 1;
                    self.work.decoding.push(Job { id, generation, reserved, task, ended: false });
                }
                Err(err) => {
                    log!("web images decode between paints on the UI thread: {err}");
                    self.work.inline = true;
                    if class == Class::Visible {
                        self.work.wanted.push(id);
                    } else {
                        self.work.reserved += reserved;
                        self.work.prefetch.push_front((id, reserved));
                    }
                    SignalToUI::set_ui_signal();
                    break;
                }
            }
        }
    }

    /// Decodes `id` here: only a Cx without workers does, and never inside a paint.
    fn decode_inline(&mut self, id: ImageHandle) {
        let Some(entry) = self.images.get(&id) else { return };
        let ImageState::Evicted { compressed, generation, .. } = &entry.state else { return };
        let (bytes, generation) = (Arc::clone(compressed), *generation);
        entry.work.set(Work::Running);
        self.initial_ui_decodes += 1;
        let decoded = decode_for_texture(&bytes, entry.max_dim);
        self.decode_done(id, generation, decoded);
    }

    /// Takes the results the workers sent. A job that ended without one lost its worker.
    fn collect_work(&mut self) {
        for job in self.work.decoding.iter_mut().chain(self.work.encoding.iter_mut()) {
            job.ended |= job.task.try_take().is_some();
        }
        while let Ok(done) = self.work.done.try_recv() {
            match done {
                Done::Decoded(id, generation, decoded) => {
                    let Some(job) = ImageWork::take_job(&mut self.work.decoding, id, generation) else { continue };
                    self.work.reserved -= job.reserved;
                    self.decode_done(id, generation, decoded);
                }
                Done::Encoded(id, generation, encoded) => {
                    if ImageWork::take_job(&mut self.work.encoding, id, generation).is_none() { continue; }
                    self.encode_done(id, generation, encoded);
                }
            }
        }
        while let Some(at) = self.work.decoding.iter().position(|job| job.ended) {
            let job = self.work.decoding.swap_remove(at);
            self.work.reserved -= job.reserved;
            self.decode_done(job.id, job.generation, Err("its worker was lost".into()));
        }
        while let Some(at) = self.work.encoding.iter().position(|job| job.ended) {
            let job = self.work.encoding.swap_remove(at);
            self.encode_done(job.id, job.generation, Err("its worker was lost".into()));
        }
    }

    fn decode_done(&mut self, id: ImageHandle, generation: u64, decoded: Result<Pixels, String>) {
        let Some(entry) = self.images.get(&id).filter(|entry| entry.awaits(generation, Work::Running)) else {
            self.work.discarded += 1;
            return;
        };
        match decoded {
            Ok(pixels) => {
                entry.work.set(Work::Decoded);
                self.work.decoded_bytes += texture_bytes(pixels.width, pixels.height);
                self.work.decoded.push_back((id, generation, pixels));
            }
            Err(reason) => {
                log!("web image {} could not be decoded: {reason}", id.0);
                entry.work.set(Work::Failed);
                self.work.failed += 1;
            }
        }
    }

    /// While the store is over its image budget, hands the least recently used pictures
    /// without encoded bytes to workers that encode their pixels, so they can leave the GPU.
    fn start_encodes(&mut self, cx: &mut Cx) {
        let budget = u64::try_from(self.lru.image_budget_bytes).unwrap_or(u64::MAX);
        let compressed_budget = u64::try_from(self.lru.compressed_budget_bytes).unwrap_or(u64::MAX);
        while self.lru.resident_image_bytes > budget && self.lru.compressed_bytes < compressed_budget
            && self.work.encoding.len() < self.work.encodes_in_flight()
        {
            let Some(id) = self.work.unbacked.pop_front() else { break };
            let Some(entry) = self.images.get(&id).filter(|entry| entry.work.get() == Work::Unbacked) else { continue };
            let ImageState::Resident { texture, compressed: None } = &entry.state else {
                entry.work.set(Work::Idle);
                continue;
            };
            let (width, height, generation) = (texture.width, texture.height, texture.generation);
            let Some(pixels) = texture_pixels(cx, texture) else {
                entry.work.set(Work::Failed);
                continue;
            };
            let done = self.work.done.sender();
            let encode = move || {
                let _ = done.send(Done::Encoded(id, generation, encode_pixels(width, height, &pixels)));
            };
            match cx.task_pool().submit_named(Class::Background, "web image encode", encode) {
                Ok(task) => {
                    entry.work.set(Work::Running);
                    self.work.encoding.push(Job { id, generation, reserved: 0, task, ended: false });
                }
                // A Cx without workers keeps these pictures on the GPU.
                Err(_) => entry.work.set(Work::Failed),
            }
        }
    }

    /// Keeps the encoded bytes of a picture put as pixels, within the compressed budget, and
    /// evicts down to the image budget now that it can leave the GPU.
    fn encode_done(&mut self, id: ImageHandle, generation: u64, encoded: Result<Vec<u8>, String>) {
        let Some(entry) = self.images.get_mut(&id).filter(|entry| entry.work.get() == Work::Running) else { return };
        if !matches!(&entry.state, ImageState::Resident { texture, compressed: None } if texture.generation == generation) { return; }
        let room = u64::try_from(self.lru.compressed_budget_bytes).unwrap_or(u64::MAX).saturating_sub(self.lru.compressed_bytes);
        match encoded {
            Ok(bytes) if bytes.len() as u64 <= room => {
                self.lru.release(entry);
                if let ImageState::Resident { compressed, .. } = &mut entry.state {
                    *compressed = Some(Arc::from(bytes));
                }
                entry.work.set(Work::Idle);
                self.lru.admit(entry);
                let tick = entry.last_used.get();
                let ring = self.lru.ring.get_mut();
                let at = ring.partition_point(|&(used, _)| used < tick);
                ring.insert(at, (tick, id));
                self.work.backed += 1;
                self.evict_textures_over_budget(None);
            }
            Ok(_) => entry.work.set(Work::Failed),
            Err(reason) => {
                log!("web image {} could not be encoded: {reason}", id.0);
                entry.work.set(Work::Failed);
            }
        }
    }

    /// Frees what a page in a background tab does not need: drops the texture of every picture
    /// that can decode again (leaving it evicted for a worker to decode when a paint asks),
    /// stops the decodes under way, resets the lookup counts and shrinks the store's tables.
    /// Returns the decoded bytes freed.
    pub fn shed_background_memory(&mut self) -> usize {
        self.stop_image_work();
        let backed: Vec<ImageHandle> = self.images.iter()
            .filter(|(_, entry)| entry.is_evictable())
            .map(|(&id, _)| id)
            .collect();
        let freed: u64 = backed.into_iter().map(|id| self.evict_texture(id)).sum();
        // Every picture still on the GPU takes its place in the use order again.
        let mut uses: Vec<(u64, ImageHandle)> = self.images.iter()
            .filter(|(_, entry)| entry.texture().is_some())
            .map(|(&id, entry)| (entry.last_used.get(), id))
            .collect();
        uses.sort_unstable_by_key(|&(tick, id)| (tick, id.0));
        *self.lru.ring.get_mut() = uses.into();
        self.image_lookups.set([0; 2]);
        self.images.shrink_to_fit();
        self.canvases.shrink_to_fit();
        // A shown canvas owns its texture independently of this reuse cache.
        self.imports = HashMap::new();
        if let Some(table) = self.pictures.as_mut() { table.shrink_to_fit(); }
        self.svgs.shrink_to_fit();
        usize::try_from(freed).unwrap_or(usize::MAX)
    }

    /// Stops the work under way and forgets what waited: every picture is as if never asked for.
    fn stop_image_work(&mut self) {
        self.work.cancel();
        for entry in self.images.values() {
            if !matches!(entry.work.get(), Work::Idle | Work::Failed) {
                entry.work.set(Work::Idle);
            }
        }
    }

    pub fn image_memory_stats(&self) -> ImageMemoryStats {
        ImageMemoryStats {
            resident_textures: self.lru.resident_textures,
            resident_bytes: usize::try_from(self.lru.resident_image_bytes).unwrap_or(usize::MAX),
            evicted_backed: self.images.len() - self.lru.resident_textures,
            compressed_bytes: usize::try_from(self.lru.compressed_bytes).unwrap_or(usize::MAX),
            evictions: self.lru.evictions,
        }
    }

    /// Stores an uploaded picture as `id`, replacing an earlier one, and brings the store back
    /// within its budgets without evicting it.
    pub(super) fn store_image(&mut self, id: ImageHandle, texture: Texture, width: u32, height: u32, compressed: Option<Arc<[u8]>>, max_dim: u32) {
        self.playing.remove(&id);
        let generation = self.next_generation();
        let texture = WebTexture { texture, width, height, generation, flip_y: false };
        let entry = ImageEntry::new(ImageState::Resident { texture, compressed }, max_dim);
        if let Some(old) = self.images.get(&id) {
            self.lru.release(old);
        }
        self.lru.admit(&entry);
        self.lru.touch(id, &entry);
        self.images.insert(id, entry);
        self.lru.trim(&self.images);
        self.evict_compressed_over_budget(Some(id));
        self.evict_textures_over_budget(Some(id));
    }

    pub(super) fn forget_image(&mut self, id: ImageHandle) {
        self.playing.remove(&id);
        if let Some(old) = self.images.remove(&id) {
            self.lru.release(&old);
        }
    }

    /// Every picture leaves the store at once.
    pub(super) fn forget_images(&mut self) {
        self.images.clear();
        self.playing.clear();
        self.lru.released_all();
        self.work.cancel();
    }

    /// Evicts the least recently used textures that can decode again, never `keep`'s and never
    /// one used since the last paint began, until the resident ones fit the budget or none is
    /// left. A picture without encoded bytes stays and is set aside to be encoded. Takes use
    /// items from the front of the ring, each at most once.
    fn evict_textures_over_budget(&mut self, keep: Option<ImageHandle>) {
        let budget = u64::try_from(self.lru.image_budget_bytes).unwrap_or(u64::MAX);
        // The place in the ring: past `keep`'s item, which stays where it is.
        let mut at = 0;
        while self.lru.resident_image_bytes > budget {
            let Some(&(tick, id)) = self.lru.ring.get_mut().get(at) else { break };
            if self.lru.painted_from.is_some_and(|from| tick > from) { break; }
            self.lru.steps += 1;
            let evictable = self.images.get(&id)
                .filter(|entry| entry.texture().is_some() && entry.last_used.get() == tick)
                .map(ImageEntry::is_evictable);
            if evictable.is_some() && Some(id) == keep {
                at += 1;
                continue;
            }
            self.lru.ring.get_mut().remove(at);
            match evictable {
                Some(true) => { self.evict_texture(id); }
                Some(false) => {
                    if let Some(entry) = self.images.get(&id).filter(|entry| entry.work.get() == Work::Idle) {
                        entry.work.set(Work::Unbacked);
                        self.work.unbacked.push_back(id);
                    }
                }
                None => {}
            }
        }
    }

    /// Never discard the only copy of an evicted picture. If the stubs fill
    /// the budget, the incoming picture `keep` stays resident without a second copy.
    /// Walks the use ring, and only while the encoded bytes are over their budget.
    fn evict_compressed_over_budget(&mut self, keep: Option<ImageHandle>) {
        let budget = u64::try_from(self.lru.compressed_budget_bytes).unwrap_or(u64::MAX);
        if self.lru.compressed_bytes <= budget { return; }
        let keep_evictable = keep.and_then(|keep| self.images.get(&keep)).is_some_and(ImageEntry::is_evictable);
        let mut at = 0;
        while self.lru.compressed_bytes > budget && self.lru.evictable_textures > usize::from(keep_evictable) {
            let Some(&(tick, id)) = self.lru.ring.get_mut().get(at) else { break };
            at += 1;
            if Some(id) == keep { continue; }
            let Some(entry) = self.images.get_mut(&id).filter(|entry| entry.is_evictable() && entry.last_used.get() == tick) else { continue };
            self.lru.release(entry);
            if let ImageState::Resident { compressed, .. } = &mut entry.state {
                *compressed = None;
            }
            self.lru.admit(entry);
        }
        if self.lru.compressed_bytes <= budget { return; }
        let Some(entry) = keep.and_then(|keep| self.images.get_mut(&keep)).filter(|entry| entry.is_evictable()) else { return };
        self.lru.release(entry);
        if let ImageState::Resident { compressed, .. } = &mut entry.state {
            *compressed = None;
        }
        self.lru.admit(entry);
    }

    /// Drops the texture of `id` if its encoded bytes are kept, leaving it evicted for a worker
    /// to decode when a paint asks. A picture without them is left as it is: eviction never
    /// drops one. Returns the decoded bytes freed.
    fn evict_texture(&mut self, id: ImageHandle) -> u64 {
        let Some(entry) = self.images.get_mut(&id) else { return 0 };
        let freed = entry.resident_bytes();
        let ImageState::Resident { texture, compressed: Some(compressed) } = &mut entry.state else {
            return 0;
        };
        let (width, height, generation) = (texture.width, texture.height, texture.generation);
        let compressed = Arc::clone(compressed);
        self.lru.release(entry);
        self.lru.evictions = self.lru.evictions.saturating_add(1);
        self.playing.remove(&id);
        entry.state = ImageState::Evicted { compressed, width, height, generation };
        entry.work.set(Work::Idle);
        self.lru.admit(entry);
        freed
    }
}
