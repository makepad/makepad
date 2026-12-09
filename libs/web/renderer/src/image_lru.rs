//! The decoded-image budget of a [`WebResourceStore`]: pictures on the GPU that can decode again
//! are evicted least recently used first once they pass [`DEFAULT_IMAGE_BUDGET_BYTES`] (or the
//! budget set with [`WebResourceStore::set_image_budget_bytes`]), and decode-to-bounds
//! downscaling.
//!
//! A picture put from encoded bytes keeps those bytes (when they are small enough, within
//! [`DEFAULT_COMPRESSED_BUDGET_BYTES`]), so its texture can be dropped and decoded again by
//! [`WebResourceStore::ensure_image`] when it is drawn again. Eviction never loses a picture: one
//! without those bytes (pixels put with `put_image_rgba`, bytes too large to keep, or bytes
//! dropped for the compressed budget) stays on the GPU until it is removed, replaced or cleared,
//! even when that holds the resident bytes over the budget.
//!
//! Every count here changes only through [`ImageLru::admit`] and [`ImageLru::release`], which
//! bracket every change of an entry, so the byte counts cannot drift from the entries.
#![forbid(unsafe_code)]

use super::{decode_image, upload_image, DecodedImage, WebResourceStore, WebTexture};
use crate::wt::ImageHandle;
use makepad_widgets::*;
use std::cell::Cell;
use std::sync::Arc;

/// The decoded pictures a store keeps on the GPU by default: 64 MiB.
pub const DEFAULT_IMAGE_BUDGET_BYTES: usize = 64 * 1024 * 1024;
/// The encoded bytes a store keeps to decode evicted pictures again: 32 MiB.
pub const DEFAULT_COMPRESSED_BUDGET_BYTES: usize = 32 * 1024 * 1024;
/// Encoded pictures larger than this are not kept: such a picture stays on the GPU until it is
/// removed, replaced or cleared.
const MAX_RETAINED_COMPRESSED_BYTES: usize = 2 * 1024 * 1024;

/// What a store's pictures hold now, and how many textures it evicted since creation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImageMemoryStats {
    /// Pictures on the GPU.
    pub resident_textures: usize,
    /// Their decoded size, `width * height * 4` each.
    pub resident_bytes: usize,
    /// Pictures off the GPU that [`WebResourceStore::ensure_image`] decodes again.
    pub evicted_backed: usize,
    /// The encoded bytes kept for decoding again, resident and evicted pictures alike.
    pub compressed_bytes: usize,
    pub evictions: u64,
}

/// Decodes as [`decode_image`] does, then, when `max_dim > 0` and a side is larger than
/// `max_dim`, box-filters the picture down so its longer side is `max_dim`, aspect ratio kept
/// and at least 1x1. Colour is averaged weighted by alpha, so transparent pixels do not darken
/// the edges of what they surround.
pub fn decode_image_bounded(bytes: &[u8], max_dim: u32) -> Result<DecodedImage, String> {
    let image = decode_image(bytes)?;
    let (width, height) = bounded_size(image.width, image.height, max_dim);
    if (width, height) == (image.width, image.height) {
        return Ok(image);
    }
    Ok(downscale_box(&image, width, height))
}

/// The size `width x height` takes when neither side may pass `max_dim` (`0`: any size).
fn bounded_size(width: u32, height: u32, max_dim: u32) -> (u32, u32) {
    if max_dim == 0 || (width <= max_dim && height <= max_dim) {
        return (width, height);
    }
    let (long, short) = (u64::from(width.max(height)), u64::from(width.min(height)));
    let scaled = ((short * u64::from(max_dim) + long / 2) / long).max(1) as u32;
    if width >= height { (max_dim, scaled) } else { (scaled, max_dim) }
}

/// The box filter from `src` samples down to `dst`: for output sample `d`, the input samples
/// `taps[offsets[d]..offsets[d + 1]]` and the length each overlaps it, in units where an input
/// sample is `dst` long and an output sample `src` long (so each output's lengths sum to `src`).
fn box_taps(src: usize, dst: usize) -> (Vec<usize>, Vec<(usize, u64)>) {
    let mut offsets = Vec::with_capacity(dst + 1);
    let mut taps = Vec::with_capacity(src + dst);
    offsets.push(0);
    for d in 0..dst {
        let (start, end) = (d * src, (d + 1) * src);
        for s in start / dst..end.div_ceil(dst) {
            taps.push((s, (end.min((s + 1) * dst) - start.max(s * dst)) as u64));
        }
        offsets.push(taps.len());
    }
    (offsets, taps)
}

/// Area-averages `image` down to `width x height` (each no larger than the source's). One output
/// row at a time: memory is two rows of sums, and each input pixel is read about once.
fn downscale_box(image: &DecodedImage, width: u32, height: u32) -> DecodedImage {
    let (sw, sh, dw, dh) = (image.width as usize, image.height as usize, width as usize, height as usize);
    let (x_offsets, x_taps) = box_taps(sw, dw);
    let (y_offsets, y_taps) = box_taps(sh, dh);
    // Each output pixel's weights sum to `sw * sh`. Sums of alpha and of alpha-weighted colour
    // stay below 255 * 255 * sw * sh, which fits u64 for any size `IMAGE_LIMITS` lets through.
    let total = (sw * sh) as u64;
    let mut sums = vec![[0u64; 4]; dw];
    let mut rgba = Vec::with_capacity(dw * dh * 4);
    for dy in 0..dh {
        sums.fill([0; 4]);
        for &(sy, wy) in &y_taps[y_offsets[dy]..y_offsets[dy + 1]] {
            let row = &image.rgba[sy * sw * 4..(sy + 1) * sw * 4];
            for (dx, sum) in sums.iter_mut().enumerate() {
                let mut line = [0u64; 4];
                for &(sx, wx) in &x_taps[x_offsets[dx]..x_offsets[dx + 1]] {
                    let px = &row[sx * 4..sx * 4 + 4];
                    let aw = u64::from(px[3]) * wx;
                    line[0] += u64::from(px[0]) * aw;
                    line[1] += u64::from(px[1]) * aw;
                    line[2] += u64::from(px[2]) * aw;
                    line[3] += aw;
                }
                for (sum, line) in sum.iter_mut().zip(line) {
                    *sum += line * wy;
                }
            }
        }
        for &[r, g, b, a] in &sums {
            if a == 0 {
                rgba.extend_from_slice(&[0; 4]);
            } else {
                let colour = |c: u64| ((c + a / 2) / a) as u8;
                rgba.extend_from_slice(&[colour(r), colour(g), colour(b), ((a + total / 2) / total) as u8]);
            }
        }
    }
    DecodedImage { width, height, rgba }
}

fn texture_bytes(width: u32, height: u32) -> u64 {
    u64::from(width) * u64::from(height) * 4
}

/// Where a stored picture is.
pub(super) enum ImageState {
    /// On the GPU, with the encoded bytes it came from when they are kept.
    Resident { texture: WebTexture, compressed: Option<Arc<[u8]>> },
    /// Only as encoded bytes: [`WebResourceStore::ensure_image`] decodes and uploads it again,
    /// with the same size and generation.
    Evicted { compressed: Arc<[u8]>, width: u32, height: u32, generation: u64 },
}

/// One stored `<img>` picture.
pub(super) struct ImageEntry {
    pub(super) state: ImageState,
    /// The bound its encoded bytes decode under (`0`: none).
    pub(super) max_dim: u32,
    /// The store's access tick when it was last put or looked up.
    pub(super) last_used: Cell<u64>,
}

impl ImageEntry {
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
}

/// A store's image budgets, what its entries hold against them, and its access clock.
pub(super) struct ImageLru {
    pub(super) image_budget_bytes: usize,
    pub(super) compressed_budget_bytes: usize,
    pub(super) resident_image_bytes: u64,
    pub(super) resident_textures: usize,
    pub(super) compressed_bytes: u64,
    /// The resident entries [`ImageEntry::is_evictable`]: when none but the one to keep is, a
    /// store over its budget skips the scan for pictures to evict.
    pub(super) evictable_textures: usize,
    access_tick: Cell<u64>,
    evictions: u64,
}

impl Default for ImageLru {
    fn default() -> Self {
        Self {
            image_budget_bytes: DEFAULT_IMAGE_BUDGET_BYTES,
            compressed_budget_bytes: DEFAULT_COMPRESSED_BUDGET_BYTES,
            resident_image_bytes: 0,
            resident_textures: 0,
            compressed_bytes: 0,
            evictable_textures: 0,
            access_tick: Cell::new(0),
            evictions: 0,
        }
    }
}

impl ImageLru {
    /// Marks `entry` as the most recently used.
    pub(super) fn touch(&self, entry: &ImageEntry) {
        let tick = self.access_tick.get().saturating_add(1);
        self.access_tick.set(tick);
        entry.last_used.set(tick);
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
    pub(super) fn released_all(&mut self) {
        (self.resident_image_bytes, self.resident_textures, self.compressed_bytes, self.evictable_textures) = (0, 0, 0, 0);
    }
}

impl WebResourceStore {
    /// As [`Self::put_encoded_image`], but a picture with a side larger than `max_dim` is
    /// box-filtered down to fit ([`decode_image_bounded`]; `0` keeps every size). Returns the
    /// size stored. Encoded bytes up to 2 MiB are kept, within the compressed budget, so the
    /// picture decodes again under the same bound after its texture is evicted.
    pub fn put_encoded_image_bounded(&mut self, cx: &mut Cx, id: ImageHandle, bytes: &[u8], max_dim: u32) -> Result<(u32, u32), String> {
        let image = decode_image_bounded(bytes, max_dim)?;
        let texture = upload_image(cx, image.width, image.height, &image.rgba)?;
        let keep = bytes.len() <= MAX_RETAINED_COMPRESSED_BYTES && bytes.len() <= self.lru.compressed_budget_bytes;
        self.store_image(id, texture, image.width, image.height, keep.then(|| Arc::from(bytes)), max_dim);
        Ok((image.width, image.height))
    }

    /// Sets the decoded bytes the store keeps on the GPU, and evicts the least recently used
    /// pictures that can decode again down to it now (the others stay).
    pub fn set_image_budget_bytes(&mut self, max_bytes: usize) {
        self.lru.image_budget_bytes = max_bytes;
        self.evict_textures_over_budget(None);
    }

    /// The texture of `id`, decoded and uploaded again first if it was evicted (other pictures
    /// may be evicted to make room; never `id`). Counts as an [`Self::image`] lookup. `None`
    /// when the store has no such picture, or its kept bytes no longer decode (it is removed).
    pub fn ensure_image(&mut self, cx: &mut Cx, id: ImageHandle) -> Option<&WebTexture> {
        let evicted = match self.images.get(&id) {
            Some(ImageEntry { state: ImageState::Evicted { compressed, width, height, generation }, max_dim, .. }) => {
                Some((compressed.clone(), *width, *height, *generation, *max_dim))
            }
            _ => None,
        };
        if let Some((compressed, width, height, generation, max_dim)) = evicted {
            // The same bytes under the same bound give the same size, which the page laid out.
            let upload = decode_image_bounded(&compressed, max_dim).and_then(|image| match (image.width, image.height) {
                size if size == (width, height) => upload_image(cx, width, height, &image.rgba),
                (w, h) => Err(format!("decoded to {w}x{h}, not {width}x{height}")),
            });
            match upload {
                Ok(texture) => {
                    if let Some(entry) = self.images.get_mut(&id) {
                        self.lru.release(entry);
                        let texture = WebTexture { texture, width, height, generation, flip_y: false };
                        entry.state = ImageState::Resident { texture, compressed: Some(compressed) };
                        self.lru.admit(entry);
                    }
                    self.evict_textures_over_budget(Some(id));
                }
                Err(err) => {
                    log!("web image {} could not be decoded again: {err}", id.0);
                    self.forget_image(id);
                }
            }
        }
        self.image(id)
    }

    /// Frees what a page in a background tab does not need: drops the texture of every picture
    /// that can decode again (leaving it evicted for [`Self::ensure_image`]), resets the lookup
    /// counts and shrinks the store's tables. Returns the decoded bytes freed.
    pub fn shed_background_memory(&mut self) -> usize {
        let backed: Vec<ImageHandle> = self.images.iter()
            .filter(|(_, entry)| entry.is_evictable())
            .map(|(&id, _)| id)
            .collect();
        let freed: u64 = backed.into_iter().map(|id| self.evict_texture(id)).sum();
        self.image_lookups.set([0; 2]);
        self.images.shrink_to_fit();
        self.canvases.shrink_to_fit();
        self.gpu_canvases.shrink_to_fit();
        self.videos.shrink_to_fit();
        self.svgs.shrink_to_fit();
        usize::try_from(freed).unwrap_or(usize::MAX)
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
        let generation = self.next_generation();
        let texture = WebTexture { texture, width, height, generation, flip_y: false };
        let entry = ImageEntry { state: ImageState::Resident { texture, compressed }, max_dim, last_used: Cell::new(0) };
        self.lru.touch(&entry);
        if let Some(old) = self.images.get(&id) {
            self.lru.release(old);
        }
        self.lru.admit(&entry);
        self.images.insert(id, entry);
        self.evict_textures_over_budget(Some(id));
        self.evict_compressed_over_budget(id);
    }

    pub(super) fn forget_image(&mut self, id: ImageHandle) {
        if let Some(old) = self.images.remove(&id) {
            self.lru.release(&old);
        }
    }

    /// The pictures `pick` chooses, other than `keep`, least recently used first. Ties (none in
    /// practice: every touch takes a new tick) go by handle, so the order never depends on the
    /// table's.
    fn lru_order(&self, keep: Option<ImageHandle>, pick: impl Fn(&ImageEntry) -> bool) -> Vec<ImageHandle> {
        let mut order: Vec<(u64, u64)> = self.images.iter()
            .filter(|&(&id, entry)| Some(id) != keep && pick(entry))
            .map(|(id, entry)| (entry.last_used.get(), id.0))
            .collect();
        order.sort_unstable();
        order.into_iter().map(|(_, id)| ImageHandle(id)).collect()
    }

    /// Evicts the least recently used textures that can decode again, never `keep`'s, until the
    /// resident ones fit the budget or none is left; pictures without encoded bytes stay. Returns
    /// at once, without a scan, when no picture but `keep` could be evicted.
    fn evict_textures_over_budget(&mut self, keep: Option<ImageHandle>) {
        let budget = u64::try_from(self.lru.image_budget_bytes).unwrap_or(u64::MAX);
        if self.lru.resident_image_bytes <= budget {
            return;
        }
        let keep_evictable = keep
            .and_then(|id| self.images.get(&id))
            .is_some_and(ImageEntry::is_evictable);
        if self.lru.evictable_textures <= usize::from(keep_evictable) {
            return;
        }
        for id in self.lru_order(keep, ImageEntry::is_evictable) {
            if self.lru.resident_image_bytes <= budget {
                break;
            }
            self.evict_texture(id);
        }
    }

    /// Drops the least recently used kept encoded bytes, never `keep`'s, until they fit their
    /// budget. An evicted picture without them is gone; a resident one stays on the GPU, no
    /// longer evicted.
    fn evict_compressed_over_budget(&mut self, keep: ImageHandle) {
        let budget = u64::try_from(self.lru.compressed_budget_bytes).unwrap_or(u64::MAX);
        if self.lru.compressed_bytes <= budget {
            return;
        }
        for id in self.lru_order(Some(keep), |entry| entry.compressed().is_some()) {
            if self.lru.compressed_bytes <= budget {
                break;
            }
            let Some(entry) = self.images.get_mut(&id) else { continue };
            self.lru.release(entry);
            match &mut entry.state {
                ImageState::Resident { compressed, .. } => {
                    *compressed = None;
                    self.lru.admit(entry);
                }
                ImageState::Evicted { .. } => {
                    self.images.remove(&id);
                }
            }
        }
    }

    /// Drops the texture of `id` if its encoded bytes are kept, leaving it evicted for
    /// [`Self::ensure_image`]. A picture without them is left as it is: eviction never drops
    /// one. Returns the decoded bytes freed.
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
        entry.state = ImageState::Evicted { compressed, width, height, generation };
        self.lru.admit(entry);
        freed
    }
}
