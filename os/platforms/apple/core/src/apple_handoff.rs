#![forbid(unsafe_code)]
//! Binary kernel -> `makepad-relax` hardware handoff envelope (`MKPAPL01`) for Apple Silicon.
//!
//! Written to `/sys/apple-handoff` in the mounted store by the bare-metal Apple Silicon kernel
//! before launching the stored resident, avoiding any `KernelPalTable` ABI churn.

use makepad_os_core::crc32::crc32_ieee;

pub const APPLE_HANDOFF_KEY: &str = "/sys/apple-handoff";
pub const APPLE_HANDOFF_MAGIC: [u8; 8] = *b"MKPAPL01";
pub const APPLE_HANDOFF_VERSION: u32 = 1;
pub const MAX_CARVEOUT_WINDOWS: usize = 14;
pub const MAX_SCANOUT_BUFFERS: usize = 4;
/// Released through `hdmi_release_fn` in place of a slot: the GPU is lost for good. The kernel
/// starts its GPU deadline, which nothing stops any more, whether or not a buffer is free.
pub const APPLE_GPU_LOST_SLOT: u32 = u32::MAX;

pub const APPLE_FB_FORMAT_BGRA8: u32 = 0;
pub const APPLE_FB_FORMAT_RGBA8: u32 = 1;

const WINDOW_BYTES: usize = 24;
const FB_BYTES: usize = 40;
pub const APPLE_HANDOFF_BYTES: usize = 112 + MAX_CARVEOUT_WINDOWS * WINDOW_BYTES + MAX_SCANOUT_BUFFERS * FB_BYTES + 88;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AppleHandoffWindow {
    pub pa: u64,
    pub va: u64,
    pub len: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AppleHandoffFb {
    pub pa: u64,
    pub va: u64,
    pub gpu_va: u64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppleHandoff {
    pub chip_id: u32,
    pub sgx_va: u64,
    pub sgx_len: u32,
    pub asc_len: u32,
    pub asc_va: u64,
    pub ttbat_pa: u64,
    pub root_pa: u64,
    pub text_pa: u64,
    pub data_pa: u64,
    pub data_size: u64,
    pub sapt_pa: u64,
    pub sapt_entries: u64,
    /// `u32::MAX` when absent in ADT.
    pub turbo_mode: u32,
    pub window_count: u32,
    pub fb_count: u32,
    pub windows: [AppleHandoffWindow; MAX_CARVEOUT_WINDOWS],
    pub fbs: [AppleHandoffFb; MAX_SCANOUT_BUFFERS],
    /// Kernel-owned guarded MMIO helpers:
    /// - `mmio_r32_fn`: `extern "C" fn(base_va: u64, len: u32, off: u32) -> u32`
    /// - `mmio_w32_fn`: `extern "C" fn(base_va: u64, len: u32, off: u32, val: u32)`
    /// - `mmio_r64_fn`: `extern "C" fn(base_va: u64, len: u32, off: u32) -> u64`
    /// - `mmio_w64_fn`: `extern "C" fn(base_va: u64, len: u32, off: u32, val: u64)`
    pub mmio_r32_fn: u64,
    pub mmio_w32_fn: u64,
    pub mmio_r64_fn: u64,
    pub mmio_w64_fn: u64,
    /// Kernel-owned HDMI swapchain helpers:
    /// - `hdmi_acquire_fn`: `extern "C" fn() -> i32` (`>= 0` slot, `-1` busy)
    /// - `hdmi_present_fn`: `extern "C" fn(slot: u32) -> i32` (`0` ok, `< 0` err)
    /// - `hdmi_release_fn`: `extern "C" fn(slot: u32)` (or [`APPLE_GPU_LOST_SLOT`])
    pub hdmi_acquire_fn: u64,
    pub hdmi_present_fn: u64,
    pub hdmi_release_fn: u64,
    /// Kernel-owned 16 KiB UAT page allocator (below `GPTBAT_PA_LIMIT`, zeroed + cleaned):
    /// - `gpu_alloc_16k_fn`: `extern "C" fn(out_pa: *mut u64, out_va: *mut u64) -> i32`
    /// - `gpu_free_16k_fn`: `extern "C" fn(pa: u64) -> i32`
    pub gpu_alloc_16k_fn: u64,
    pub gpu_free_16k_fn: u64,
    /// Kernel-owned `extern "C" fn() -> u32` returning cumulative guarded-MMIO seam faults.
    pub seam_faults_fn: u64,
    /// Optional GPU trace v1 callback, signed displacement from seam_faults_fn.
    /// Uses the CRC-covered reserved word so older clients can ignore it.
    pub gpu_trace_v1_delta: i32,
}

impl Default for AppleHandoff {
    fn default() -> Self {
        Self {
            chip_id: 0,
            sgx_va: 0,
            sgx_len: 0,
            asc_len: 0,
            asc_va: 0,
            ttbat_pa: 0,
            root_pa: 0,
            text_pa: 0,
            data_pa: 0,
            data_size: 0,
            sapt_pa: 0,
            sapt_entries: 0,
            turbo_mode: u32::MAX,
            window_count: 0,
            fb_count: 0,
            windows: [AppleHandoffWindow::default(); MAX_CARVEOUT_WINDOWS],
            fbs: [AppleHandoffFb::default(); MAX_SCANOUT_BUFFERS],
            mmio_r32_fn: 0,
            mmio_w32_fn: 0,
            mmio_r64_fn: 0,
            mmio_w64_fn: 0,
            hdmi_acquire_fn: 0,
            hdmi_present_fn: 0,
            hdmi_release_fn: 0,
            gpu_alloc_16k_fn: 0,
            gpu_free_16k_fn: 0,
            seam_faults_fn: 0,
            gpu_trace_v1_delta: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppleHandoffError {
    BadLength,
    BadMagic,
    BadVersion,
    BadCrc,
    BadCounts,
}

impl AppleHandoff {
    pub fn turbo_mode_opt(&self) -> Option<u32> {
        (self.turbo_mode != u32::MAX).then_some(self.turbo_mode)
    }

    pub fn windows_slice(&self) -> &[AppleHandoffWindow] {
        let n = (self.window_count as usize).min(MAX_CARVEOUT_WINDOWS);
        &self.windows[..n]
    }

    pub fn fbs_slice(&self) -> &[AppleHandoffFb] {
        let n = (self.fb_count as usize).min(MAX_SCANOUT_BUFFERS);
        &self.fbs[..n]
    }

    pub fn push_window(&mut self, pa: u64, va: u64, len: u64) -> bool {
        let idx = self.window_count as usize;
        if idx >= MAX_CARVEOUT_WINDOWS {
            return false;
        }
        self.windows[idx] = AppleHandoffWindow { pa, va, len };
        self.window_count += 1;
        true
    }

    /// The CRC32 that closes [`Self::to_bytes`]: names this boot's handoff to companion records.
    pub fn crc(&self) -> u32 {
        let bytes = self.to_bytes();
        u32::from_le_bytes(bytes[APPLE_HANDOFF_BYTES - 8..APPLE_HANDOFF_BYTES - 4].try_into().unwrap())
    }

    pub fn to_bytes(&self) -> [u8; APPLE_HANDOFF_BYTES] {
        let mut out = [0u8; APPLE_HANDOFF_BYTES];
        let mut off = 0usize;
        let put_bytes = |dst: &mut [u8], pos: &mut usize, src: &[u8]| {
            dst[*pos..*pos + src.len()].copy_from_slice(src);
            *pos += src.len();
        };
        let put_u32 = |dst: &mut [u8], pos: &mut usize, v: u32| put_bytes(dst, pos, &v.to_le_bytes());
        let put_u64 = |dst: &mut [u8], pos: &mut usize, v: u64| put_bytes(dst, pos, &v.to_le_bytes());

        put_bytes(&mut out, &mut off, &APPLE_HANDOFF_MAGIC);
        put_u32(&mut out, &mut off, APPLE_HANDOFF_VERSION);
        put_u32(&mut out, &mut off, self.chip_id);
        put_u64(&mut out, &mut off, self.sgx_va);
        put_u32(&mut out, &mut off, self.sgx_len);
        put_u32(&mut out, &mut off, self.asc_len);
        put_u64(&mut out, &mut off, self.asc_va);
        put_u64(&mut out, &mut off, self.ttbat_pa);
        put_u64(&mut out, &mut off, self.root_pa);
        put_u64(&mut out, &mut off, self.text_pa);
        put_u64(&mut out, &mut off, self.data_pa);
        put_u64(&mut out, &mut off, self.data_size);
        put_u64(&mut out, &mut off, self.sapt_pa);
        put_u64(&mut out, &mut off, self.sapt_entries);
        put_u32(&mut out, &mut off, self.turbo_mode);
        put_u32(&mut out, &mut off, self.window_count);
        put_u32(&mut out, &mut off, self.fb_count);
        put_u32(&mut out, &mut off, self.gpu_trace_v1_delta as u32);
        debug_assert_eq!(off, 112);

        for w in &self.windows {
            put_u64(&mut out, &mut off, w.pa);
            put_u64(&mut out, &mut off, w.va);
            put_u64(&mut out, &mut off, w.len);
        }
        for fb in &self.fbs {
            put_u64(&mut out, &mut off, fb.pa);
            put_u64(&mut out, &mut off, fb.va);
            put_u64(&mut out, &mut off, fb.gpu_va);
            put_u32(&mut out, &mut off, fb.width);
            put_u32(&mut out, &mut off, fb.height);
            put_u32(&mut out, &mut off, fb.stride);
            put_u32(&mut out, &mut off, fb.format);
        }
        put_u64(&mut out, &mut off, self.mmio_r32_fn);
        put_u64(&mut out, &mut off, self.mmio_w32_fn);
        put_u64(&mut out, &mut off, self.mmio_r64_fn);
        put_u64(&mut out, &mut off, self.mmio_w64_fn);
        put_u64(&mut out, &mut off, self.hdmi_acquire_fn);
        put_u64(&mut out, &mut off, self.hdmi_present_fn);
        put_u64(&mut out, &mut off, self.hdmi_release_fn);
        put_u64(&mut out, &mut off, self.gpu_alloc_16k_fn);
        put_u64(&mut out, &mut off, self.gpu_free_16k_fn);
        put_u64(&mut out, &mut off, self.seam_faults_fn);
        let crc = crc32_ieee(&out[..off]);
        put_u32(&mut out, &mut off, crc);
        put_u32(&mut out, &mut off, 0);
        debug_assert_eq!(off, APPLE_HANDOFF_BYTES);
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, AppleHandoffError> {
        if bytes.len() != APPLE_HANDOFF_BYTES {
            return Err(AppleHandoffError::BadLength);
        }
        let crc_at = APPLE_HANDOFF_BYTES - 8;
        let stored_crc = u32::from_le_bytes(bytes[crc_at..crc_at + 4].try_into().unwrap());
        if stored_crc != crc32_ieee(&bytes[..crc_at]) {
            return Err(AppleHandoffError::BadCrc);
        }
        if bytes[0..8] != APPLE_HANDOFF_MAGIC {
            return Err(AppleHandoffError::BadMagic);
        }
        let mut off = 8usize;
        let get_u32 = |pos: &mut usize| -> u32 {
            let v = u32::from_le_bytes(bytes[*pos..*pos + 4].try_into().unwrap());
            *pos += 4;
            v
        };
        let get_u64 = |pos: &mut usize| -> u64 {
            let v = u64::from_le_bytes(bytes[*pos..*pos + 8].try_into().unwrap());
            *pos += 8;
            v
        };
        let version = get_u32(&mut off);
        if version != APPLE_HANDOFF_VERSION {
            return Err(AppleHandoffError::BadVersion);
        }
        let mut h = Self {
            chip_id: get_u32(&mut off),
            sgx_va: get_u64(&mut off),
            sgx_len: get_u32(&mut off),
            asc_len: get_u32(&mut off),
            asc_va: get_u64(&mut off),
            ttbat_pa: get_u64(&mut off),
            root_pa: get_u64(&mut off),
            text_pa: get_u64(&mut off),
            data_pa: get_u64(&mut off),
            data_size: get_u64(&mut off),
            sapt_pa: get_u64(&mut off),
            sapt_entries: get_u64(&mut off),
            turbo_mode: get_u32(&mut off),
            window_count: get_u32(&mut off),
            fb_count: get_u32(&mut off),
            ..Self::default()
        };
        h.gpu_trace_v1_delta = get_u32(&mut off) as i32;
        if h.window_count as usize > MAX_CARVEOUT_WINDOWS || h.fb_count as usize > MAX_SCANOUT_BUFFERS {
            return Err(AppleHandoffError::BadCounts);
        }
        for w in &mut h.windows {
            w.pa = get_u64(&mut off);
            w.va = get_u64(&mut off);
            w.len = get_u64(&mut off);
        }
        for fb in &mut h.fbs {
            fb.pa = get_u64(&mut off);
            fb.va = get_u64(&mut off);
            fb.gpu_va = get_u64(&mut off);
            fb.width = get_u32(&mut off);
            fb.height = get_u32(&mut off);
            fb.stride = get_u32(&mut off);
            fb.format = get_u32(&mut off);
        }
        h.mmio_r32_fn = get_u64(&mut off);
        h.mmio_w32_fn = get_u64(&mut off);
        h.mmio_r64_fn = get_u64(&mut off);
        h.mmio_w64_fn = get_u64(&mut off);
        h.hdmi_acquire_fn = get_u64(&mut off);
        h.hdmi_present_fn = get_u64(&mut off);
        h.hdmi_release_fn = get_u64(&mut off);
        h.gpu_alloc_16k_fn = get_u64(&mut off);
        h.gpu_free_16k_fn = get_u64(&mut off);
        h.seam_faults_fn = get_u64(&mut off);
        debug_assert_eq!(off, crc_at);
        Ok(h)
    }
}

pub const APPLE_DISPLAY_MODES_KEY: &str = "/sys/apple-display-modes";
pub const APPLE_DISPLAY_MODES_MAGIC: [u8; 8] = *b"MKPADM01";
pub const APPLE_DISPLAY_MODES_VERSION: u32 = 1;
pub const APPLE_DISPLAY_NAME_BYTES: usize = 64;
/// `active_index` / `native_index` when no catalog entry qualifies.
pub const APPLE_DISPLAY_NO_MODE: u32 = u32::MAX;
/// [`AppleDisplayModeEntry::flags`]: the monitor's preferred timing.
pub const APPLE_MODE_PREFERRED: u32 = 1 << 0;
/// [`AppleDisplayCatalog::flags`]: identity and fingerprint come from the monitor's raw EDID.
pub const APPLE_DISPLAY_HAS_EDID: u32 = 1 << 0;

const CATALOG_HEADER_BYTES: usize = 72 + APPLE_DISPLAY_NAME_BYTES;
const MODE_ENTRY_BYTES: usize = 24;

/// One mode the DCP can drive: an `A413` timing with its best colour mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AppleDisplayModeEntry {
    pub timing_id: u32,
    pub color_id: u32,
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
    pub flags: u32,
}

/// Companion of [`AppleHandoff`] (`MKPADM01`): the monitor's identity and every mode it exports.
///
/// Written to `/sys/apple-display-modes` next to the handoff, as the display is at boot; a
/// mode switch reports what it changed in [`AppleAppliedMode`].
/// The entries follow the fixed header; a CRC32 closes the record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppleDisplayCatalog {
    /// Counts the mode switches that were applied.
    pub generation: u32,
    pub active_index: u32,
    pub native_index: u32,
    /// The timing on the wire.
    pub output_width: u32,
    pub output_height: u32,
    /// The swapchain the renderer draws; the DCP scales it to the output.
    pub render_width: u32,
    pub render_height: u32,
    pub width_mm: u32,
    pub height_mm: u32,
    /// Optional mode-set callback as a signed displacement from [`AppleHandoff::seam_faults_fn`],
    /// zero when the kernel has none:
    /// `extern "C" fn(timing_id: u32, color_id: u32, out: *mut AppleAppliedMode) -> i32`.
    /// It never blocks: the first call starts the switch, later calls with the same ids poll
    /// it. See [`APPLE_SET_MODE_PENDING`] and the `APPLE_SET_MODE_ERR_*` codes.
    pub hdmi_set_mode_delta: i32,
    /// Stable per-monitor identity, zero when unknown.
    pub fingerprint: u64,
    pub flags: u32,
    /// [`AppleHandoff::crc`] of the handoff this boot wrote. A catalog an earlier boot left in
    /// the store names another kernel's callback: a reader ignores one that does not match.
    pub handoff_crc: u32,
    /// NUL-padded UTF-8.
    pub monitor_name: [u8; APPLE_DISPLAY_NAME_BYTES],
}

impl Default for AppleDisplayCatalog {
    fn default() -> Self {
        Self {
            generation: 0,
            active_index: APPLE_DISPLAY_NO_MODE,
            native_index: APPLE_DISPLAY_NO_MODE,
            output_width: 0,
            output_height: 0,
            render_width: 0,
            render_height: 0,
            width_mm: 0,
            height_mm: 0,
            hdmi_set_mode_delta: 0,
            fingerprint: 0,
            flags: 0,
            handoff_crc: 0,
            monitor_name: [0; APPLE_DISPLAY_NAME_BYTES],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppleDisplayCatalogError {
    BadLength,
    BadMagic,
    BadVersion,
    BadCrc,
    BadIndex,
}

/// The mode entries of a decoded catalog, read in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppleDisplayModes<'a>(&'a [u8]);

impl<'a> AppleDisplayModes<'a> {
    pub fn len(&self) -> usize {
        self.0.len() / MODE_ENTRY_BYTES
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, index: usize) -> Option<AppleDisplayModeEntry> {
        let b = self.0.chunks_exact(MODE_ENTRY_BYTES).nth(index)?;
        let word = |i: usize| u32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().unwrap());
        Some(AppleDisplayModeEntry { timing_id: word(0), color_id: word(1), width: word(2), height: word(3), refresh_mhz: word(4), flags: word(5) })
    }

    pub fn iter(&self) -> impl Iterator<Item = AppleDisplayModeEntry> + 'a {
        let modes = *self;
        (0..modes.len()).filter_map(move |i| modes.get(i))
    }
}

impl AppleDisplayCatalog {
    pub const fn encoded_len(mode_count: usize) -> usize {
        CATALOG_HEADER_BYTES + mode_count * MODE_ENTRY_BYTES + 4
    }

    /// Stores as much of `name` as fits, cut on a character boundary.
    pub fn set_name(&mut self, name: &str) {
        let mut n = name.len().min(APPLE_DISPLAY_NAME_BYTES);
        while !name.is_char_boundary(n) {
            n -= 1;
        }
        self.monitor_name = [0; APPLE_DISPLAY_NAME_BYTES];
        self.monitor_name[..n].copy_from_slice(&name.as_bytes()[..n]);
    }

    pub fn name(&self) -> &str {
        let n = self.monitor_name.iter().position(|&b| b == 0).unwrap_or(APPLE_DISPLAY_NAME_BYTES);
        core::str::from_utf8(&self.monitor_name[..n]).unwrap_or("")
    }

    /// Writes the record into `out` and returns its length, [`Self::encoded_len`] of `modes`.
    pub fn encode(&self, modes: &[AppleDisplayModeEntry], out: &mut [u8]) -> Result<usize, AppleDisplayCatalogError> {
        let total = Self::encoded_len(modes.len());
        let count = u32::try_from(modes.len()).map_err(|_| AppleDisplayCatalogError::BadLength)?;
        if out.len() < total {
            return Err(AppleDisplayCatalogError::BadLength);
        }
        if !Self::index_ok(self.active_index, count) || !Self::index_ok(self.native_index, count) {
            return Err(AppleDisplayCatalogError::BadIndex);
        }
        let out = &mut out[..total];
        let mut off = 0usize;
        let mut put = |src: &[u8]| {
            out[off..off + src.len()].copy_from_slice(src);
            off += src.len();
        };
        put(&APPLE_DISPLAY_MODES_MAGIC);
        for word in [
            APPLE_DISPLAY_MODES_VERSION, count, self.generation, self.active_index, self.native_index,
            self.output_width, self.output_height, self.render_width, self.render_height,
            self.width_mm, self.height_mm, self.hdmi_set_mode_delta as u32,
        ] {
            put(&word.to_le_bytes());
        }
        put(&self.fingerprint.to_le_bytes());
        put(&self.flags.to_le_bytes());
        put(&self.handoff_crc.to_le_bytes());
        put(&self.monitor_name);
        for m in modes {
            for word in [m.timing_id, m.color_id, m.width, m.height, m.refresh_mhz, m.flags] {
                put(&word.to_le_bytes());
            }
        }
        debug_assert_eq!(off, total - 4);
        let crc = crc32_ieee(&out[..total - 4]);
        out[total - 4..].copy_from_slice(&crc.to_le_bytes());
        Ok(total)
    }

    pub fn decode(bytes: &[u8]) -> Result<(Self, AppleDisplayModes<'_>), AppleDisplayCatalogError> {
        if bytes.len() < Self::encoded_len(0) {
            return Err(AppleDisplayCatalogError::BadLength);
        }
        let crc_at = bytes.len() - 4;
        if u32::from_le_bytes(bytes[crc_at..].try_into().unwrap()) != crc32_ieee(&bytes[..crc_at]) {
            return Err(AppleDisplayCatalogError::BadCrc);
        }
        if bytes[..8] != APPLE_DISPLAY_MODES_MAGIC {
            return Err(AppleDisplayCatalogError::BadMagic);
        }
        let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        if word(8) != APPLE_DISPLAY_MODES_VERSION {
            return Err(AppleDisplayCatalogError::BadVersion);
        }
        let count = word(12);
        if usize::try_from(count).ok().and_then(|n| n.checked_mul(MODE_ENTRY_BYTES)) != Some(crc_at - CATALOG_HEADER_BYTES) {
            return Err(AppleDisplayCatalogError::BadLength);
        }
        let catalog = Self {
            generation: word(16),
            active_index: word(20),
            native_index: word(24),
            output_width: word(28),
            output_height: word(32),
            render_width: word(36),
            render_height: word(40),
            width_mm: word(44),
            height_mm: word(48),
            hdmi_set_mode_delta: word(52) as i32,
            fingerprint: u64::from_le_bytes(bytes[56..64].try_into().unwrap()),
            flags: word(64),
            handoff_crc: word(68),
            monitor_name: bytes[72..CATALOG_HEADER_BYTES].try_into().unwrap(),
        };
        if !Self::index_ok(catalog.active_index, count) || !Self::index_ok(catalog.native_index, count) {
            return Err(AppleDisplayCatalogError::BadIndex);
        }
        Ok((catalog, AppleDisplayModes(&bytes[CATALOG_HEADER_BYTES..crc_at])))
    }

    fn index_ok(index: u32, count: u32) -> bool {
        index == APPLE_DISPLAY_NO_MODE || index < count
    }
}

/// The display state after a mode-set request settled, as the kernel reports it.
///
/// On an error the fields describe the mode that was kept or restored, with no swapchain.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AppleAppliedMode {
    pub generation: u32,
    pub active_index: u32,
    pub output_width: u32,
    pub output_height: u32,
    pub refresh_mhz: u32,
    /// The swapchain to draw from now on, zero when it stays the one the renderer has. A
    /// buffer keeps its `gpu_va` for the whole session.
    pub fb_count: u32,
    pub fbs: [AppleHandoffFb; MAX_SCANOUT_BUFFERS],
}

impl AppleAppliedMode {
    pub fn fbs_slice(&self) -> &[AppleHandoffFb] {
        &self.fbs[..(self.fb_count as usize).min(MAX_SCANOUT_BUFFERS)]
    }
}

/// The mode is on screen and `out` is filled.
pub const APPLE_SET_MODE_DONE: i32 = 0;
/// The switch is running; call again with the same ids.
pub const APPLE_SET_MODE_PENDING: i32 = 1;
/// Another request is running, or the renderer still holds a backbuffer.
pub const APPLE_SET_MODE_ERR_BUSY: i32 = -1;
pub const APPLE_SET_MODE_ERR_UNKNOWN_MODE: i32 = -2;
/// The DCP refused the mode; the previous one is back on screen.
pub const APPLE_SET_MODE_ERR_REFUSED: i32 = -3;
/// No frame reached the screen in the new mode; the previous one is back on screen.
pub const APPLE_SET_MODE_ERR_NO_SIGNAL: i32 = -4;
/// No swapchain could be built for the new size; the mode was never changed.
pub const APPLE_SET_MODE_ERR_NO_MEMORY: i32 = -5;
pub const APPLE_SET_MODE_ERR_UNAVAILABLE: i32 = -6;
/// The switch failed and the previous mode could not be proven back on screen.
pub const APPLE_SET_MODE_ERR_ROLLBACK_FAILED: i32 = -7;

pub fn apple_set_mode_error(code: i32) -> &'static str {
    match code {
        APPLE_SET_MODE_ERR_BUSY => "the display is busy with another mode change",
        APPLE_SET_MODE_ERR_UNKNOWN_MODE => "the display does not export this mode",
        APPLE_SET_MODE_ERR_REFUSED => "the display refused the mode; the previous mode was restored",
        APPLE_SET_MODE_ERR_NO_SIGNAL => "the mode showed no picture; the previous mode was restored",
        APPLE_SET_MODE_ERR_NO_MEMORY => "no memory for a swapchain of this size",
        APPLE_SET_MODE_ERR_UNAVAILABLE => "the display has no modesetting",
        APPLE_SET_MODE_ERR_ROLLBACK_FAILED => "the mode failed and the previous mode did not come back",
        _ => "the mode change failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apple_handoff_roundtrip_and_crc_validation() {
        let mut h = AppleHandoff {
            gpu_trace_v1_delta: -128,
            chip_id: 0x8132,
            sgx_va: 0xffff_ffc0_0001_0000,
            sgx_len: 0x400_0000,
            asc_len: 0x10_0000,
            asc_va: 0xffff_ffc0_0401_0000,
            ttbat_pa: 0x10_0000_0000,
            root_pa: 0x10_0000_4000,
            text_pa: 0x10_0100_0000,
            data_pa: 0x10_0200_0000,
            data_size: 0x40_0000,
            sapt_pa: 0x10_0300_0000,
            sapt_entries: 0x800,
            turbo_mode: 1,
            fb_count: 2,
            mmio_r32_fn: 0xffff_ffff_8000_1000,
            hdmi_present_fn: 0xffff_ffff_8000_2000,
            ..AppleHandoff::default()
        };
        assert!(h.push_window(0x10_0000_0000, 0xffff_8010_0000_0000, 0x10000));
        h.fbs[0] = AppleHandoffFb {
            pa: 0x8_1000_0000,
            va: 0xffff_8008_1000_0000,
            gpu_va: 0x20_0000_0000,
            width: 1920,
            height: 1080,
            stride: 7680,
            format: APPLE_FB_FORMAT_BGRA8,
        };
        let bytes = h.to_bytes();
        assert_eq!(AppleHandoff::from_bytes(&bytes), Ok(h));
        let mut bad = bytes;
        bad[40] ^= 1;
        assert_eq!(AppleHandoff::from_bytes(&bad), Err(AppleHandoffError::BadCrc));
        assert_eq!(AppleHandoff::from_bytes(&bytes[..bytes.len() - 1]), Err(AppleHandoffError::BadLength));
    }
    #[test]
    fn display_catalog_roundtrip_and_crc_validation() {
        let modes = [
            AppleDisplayModeEntry { timing_id: 71, color_id: 4, width: 3840, height: 2160, refresh_mhz: 60_000, flags: APPLE_MODE_PREFERRED },
            AppleDisplayModeEntry { timing_id: 64, color_id: 4, width: 1920, height: 1080, refresh_mhz: 119_880, flags: 0 },
            AppleDisplayModeEntry { timing_id: 63, color_id: 2, width: 1920, height: 1080, refresh_mhz: 60_000, flags: 0 },
        ];
        let mut catalog = AppleDisplayCatalog {
            generation: 7,
            active_index: 2,
            native_index: 0,
            output_width: 1920,
            output_height: 1080,
            render_width: 3840,
            render_height: 2160,
            width_mm: 600,
            height_mm: 340,
            hdmi_set_mode_delta: -0x1240,
            fingerprint: 0x1234_5678_9abc_def0,
            flags: APPLE_DISPLAY_HAS_EDID,
            handoff_crc: AppleHandoff::default().crc(),
            ..AppleDisplayCatalog::default()
        };
        assert_eq!(AppleHandoff::default().to_bytes()[APPLE_HANDOFF_BYTES - 8..][..4], catalog.handoff_crc.to_le_bytes());
        assert_ne!(AppleHandoff { seam_faults_fn: 8, ..AppleHandoff::default() }.crc(), catalog.handoff_crc);
        catalog.set_name("MKP HDMI");
        let mut buf = [0u8; AppleDisplayCatalog::encoded_len(3) + 8];
        let len = catalog.encode(&modes, &mut buf).unwrap();
        assert_eq!(len, AppleDisplayCatalog::encoded_len(3));
        let (back, entries) = AppleDisplayCatalog::decode(&buf[..len]).unwrap();
        assert_eq!((back, back.name(), entries.len()), (catalog, "MKP HDMI", 3));
        assert!(entries.iter().eq(modes));
        assert_eq!(entries.get(3), None);

        for at in [9, 53, 69, 80, len - 30, len - 1] {
            let mut bad = buf;
            bad[at] ^= 0x10;
            assert_eq!(AppleDisplayCatalog::decode(&bad[..len]).err(), Some(AppleDisplayCatalogError::BadCrc), "byte {at}");
        }
        assert_eq!(AppleDisplayCatalog::decode(&buf[..len - 24]).err(), Some(AppleDisplayCatalogError::BadCrc));
        assert_eq!(AppleDisplayCatalog::decode(&buf[..40]).err(), Some(AppleDisplayCatalogError::BadLength));
        assert_eq!(catalog.encode(&modes, &mut buf[..len - 1]), Err(AppleDisplayCatalogError::BadLength));
        assert_eq!(AppleDisplayCatalog { active_index: 3, ..catalog }.encode(&modes, &mut buf), Err(AppleDisplayCatalogError::BadIndex));

        // A valid CRC over a count that does not match the record length is still refused.
        let len = catalog.encode(&modes, &mut buf).unwrap();
        buf[12] = 2;
        let crc = crc32_ieee(&buf[..len - 4]);
        buf[len - 4..len].copy_from_slice(&crc.to_le_bytes());
        assert_eq!(AppleDisplayCatalog::decode(&buf[..len]).err(), Some(AppleDisplayCatalogError::BadLength));

        // No monitor identity and no modes is a valid, empty catalog.
        let empty = AppleDisplayCatalog::default();
        let len = empty.encode(&[], &mut buf).unwrap();
        let (back, entries) = AppleDisplayCatalog::decode(&buf[..len]).unwrap();
        assert_eq!((back, entries.is_empty(), back.name()), (empty, true, ""));

        // A long name is cut on a character boundary.
        let mut long = AppleDisplayCatalog::default();
        long.set_name(&"\u{00e9}".repeat(40));
        assert_eq!(long.name().chars().count(), 32);
        assert!(apple_set_mode_error(APPLE_SET_MODE_ERR_REFUSED).contains("restored"));
    }
}
