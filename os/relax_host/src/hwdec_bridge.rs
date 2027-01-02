//! Platform-neutral hardware video decoder seam for resident MakepadOS programs (`mkp_hwdec_*`).
//!
//! One board provider (such as Apple Silicon `AVD v4`, NVIDIA `NVDEC`, or Rockchip `RKVDEC`)
//! registers behind the `mkp_hwdec_*` host symbols. The symbols are registered on every MakepadOS
//! board and answer "no decoder" (`0` / `-ENODEV`) where none is active, so `platform/video`
//! probes once and falls back cleanly to software decoding.
//!
//! Surface-capable providers open one independent decoder per stream. Decode
//! exports a lease on two textures. Close stops submission, and the last
//! release unpins the session. A busy session returns `-EAGAIN` for retry.
//!
//! `kind` matches `makepad_os_video_codec::HwBackendKind::code`.
#![deny(unsafe_code)]

#[cfg(test)]
use crate as shim;
#[cfg(test)]
use crate::{domain, zone_alloc};
#[cfg(not(test))]
use {makepad_os_std_shim as shim, relax_compiler::{domain, zone_alloc}};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};

pub const KIND_NVIDIA_NVDEC: u32 = 1;
pub const KIND_RK3399_RKVDEC: u32 = 3;
pub const KIND_APPLE_AVD: u32 = 8;

pub const CODEC_H264: u32 = 1;
pub const CODEC_HEVC: u32 = 2;
pub const CODEC_VP9: u32 = 3;
pub const CODEC_AV1: u32 = 4;

pub const CODEC_MASK_H264: u32 = 1 << 0;
pub const CODEC_MASK_HEVC: u32 = 1 << 1;
pub const CODEC_MASK_VP9: u32 = 1 << 2;
pub const CODEC_MASK_AV1: u32 = 1 << 3;

const EIO: i32 = 5;
const EAGAIN: i32 = 11;
const ENODEV: i32 = 19;
const EINVAL: i32 = 22;
pub const ENOSPC: i32 = 28;
pub const EOPNOTSUPP: i32 = 95;

/// Surface formats the provider can open via `mkp_hwdec_open_surface_v1`.
pub const FLAG_SURFACE_NV12: u32 = 1 << 0;
pub const FLAG_SURFACE_P010: u32 = 1 << 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HwDecCaps {
    pub kind: u32,
    pub name: &'static str,
    pub codec_mask: u32,
    pub max_width: u32,
    pub max_height: u32,
    pub flags: u32,
}

/// C-ABI per-frame output metadata returned by `mkp_hwdec_decode` / `mkp_hwdec_flush`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HwDecFrameMeta {
    pub width: u32,
    pub height: u32,
    pub pts_100ns: i64,
    /// `0` = BT.601, `1` = BT.709, `2` = BT.2020.
    pub matrix: u32,
    /// `0` = Limited, `1` = Full.
    pub full_range: u32,
    /// Tightly-packed NV12 byte size (`width * height * 3 / 2`), zero for texture views.
    pub nv12_bytes: u32,
    /// Hardware decode latency in microseconds.
    pub decode_us: u32,
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SurfaceFormat {
    #[default]
    Nv12 = 3,
    P010 = 4,
}

/// The two plane views are opaque textures owned by the calling domain. Wait for
/// `ready_fence` on this GPU before sampling (zero means already complete).
/// Only metadata crosses the ABI. The driver owns pitch and tiling of each view.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HwDecSurface {
    pub meta: HwDecFrameMeta,
    pub format: SurfaceFormat,
    pub gpu_id: u16,
    pub slot: u16,
    pub y_texture: u64,
    pub uv_texture: u64,
    pub ready_fence: u64,
}

pub enum DecodeInput<'a> {
    /// An empty packet pops a queued frame without ending the stream.
    Packet(&'a [u8], i64),
    Flush,
}

/// One stream's decoder and picture pool. The driver keeps the pool alive
/// through its last read fence, even if the session has already been dropped.
pub trait HwDecSurfaceSession: Send {
    /// Return a picture and its private driver lease token, or None while buffered.
    fn decode(&mut self, input: DecodeInput<'_>) -> Result<Option<(HwDecSurface, u64)>, i32>;
    /// Retire the token after both decode and the consumer's last GPU read.
    /// A zero read fence means the consumer did not enqueue any outstanding use.
    fn release(&mut self, token: u64, read_fence: u64);
}

/// One hardware video decoder provider behind `mkp_hwdec_*`.
pub trait HwDecProvider: Send {
    /// `None` while the hardware decoder is absent, powered down, or faulted.
    fn caps(&self) -> Option<HwDecCaps>;

    /// A surface session owns its submission state independently of the provider lock.
    fn open_surface(&mut self, _owner: u64, _codec: u32, _format: SurfaceFormat)
        -> Result<Box<dyn HwDecSurfaceSession>, i32>
    {
        Err(-EOPNOTSUPP)
    }

    /// Opens a CPU-output session for `codec` (`CODEC_*`). Returns session handle `>= 1`.
    fn open(&mut self, _codec: u32) -> Result<u64, i32> { Err(-EOPNOTSUPP) }

    /// Feeds one encoded access unit (or an empty slice to pop a queued ready frame) and writes a
    /// tightly-packed pitch-linear NV12 frame into `out_nv12` if one is ready.
    /// Returns bytes written (`0` if buffered with no frame yet, `> 0` if frame emitted) or `-errno`.
    /// On `-ENOSPC`, fills `out_meta` with the required `nv12_bytes` while retaining the frame.
    fn decode(
        &mut self,
        _session: u64,
        _pkt: &[u8],
        _pts_100ns: i64,
        _out_nv12: &mut [u8],
        _out_meta: &mut HwDecFrameMeta,
    ) -> Result<usize, i32> { Err(-EOPNOTSUPP) }

    /// Pops one buffered display-order frame during stream flush (`0` once drained).
    fn flush(
        &mut self,
        _session: u64,
        _out_nv12: &mut [u8],
        _out_meta: &mut HwDecFrameMeta,
    ) -> Result<usize, i32> { Err(-EOPNOTSUPP) }

    /// Closes a session and releases all hardware DMA / DPB resources owned by it.
    fn close(&mut self, _session: u64) -> Result<(), i32> { Err(-EOPNOTSUPP) }
}

type Provider = Arc<Mutex<Box<dyn HwDecProvider>>>;

enum Decoder {
    // The original board ABI multiplexes its sessions on one device.
    Cpu { provider: Provider, id: u64 },
    Surface {
        decoder: Box<dyn HwDecSurfaceSession>,
        format: SurfaceFormat,
        // Public lease -> private driver token. Reuse the allocation as slots rotate.
        leases: Vec<(u64, u64)>,
    },
}

struct Session {
    decoder: Decoder,
    closed: bool,
}

impl Session {
    fn live(&mut self) -> Result<&mut Decoder, i32> {
        if self.closed { return Err(-EINVAL) }
        Ok(&mut self.decoder)
    }
}

struct Slot {
    provider: Option<Provider>,
    sessions: BTreeMap<(u64, u64), Arc<Mutex<Session>>>,
}

static SLOT: Mutex<Slot> = Mutex::new(Slot { provider: None, sessions: BTreeMap::new() });
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

// Sessions and leases never alias, including when a driver recycles a slot token.
fn next_id() -> Result<u64, i32> {
    NEXT_ID.try_update(Ordering::Relaxed, Ordering::Relaxed, |id| {
        (id <= i64::MAX as u64).then(|| id + 1)
    }).map_err(|_| -ENOSPC)
}

fn slot() -> MutexGuard<'static, Slot> {
    SLOT.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Installs `provider` as the machine's active hardware video decoder, replacing any previous one.
pub fn register_provider(provider: Box<dyn HwDecProvider>) {
    let old = slot().provider.replace(Arc::new(Mutex::new(provider)));
    drop(old);
}

/// Clears any registered hardware decoder provider (primarily for host tests).
#[cfg(test)]
pub fn clear_provider() {
    let old = slot().provider.take();
    drop(old);
}

pub fn caps() -> Option<HwDecCaps> {
    let provider = slot().provider.clone()?;
    let device = provider.lock().unwrap_or_else(|e| e.into_inner());
    device.caps()
}

fn open(codec: u32, format: Option<SurfaceFormat>) -> Result<u64, i32> {
    let owner = domain::relax_domain_base();
    let provider = slot().provider.clone().ok_or(-ENODEV)?;
    let sid = next_id()?;
    let mut device = provider.lock().unwrap_or_else(|e| e.into_inner());
    let decoder = if let Some(format) = format {
        let decoder = device.open_surface(owner, codec, format)?;
        Decoder::Surface { decoder, format, leases: Vec::new() }
    } else {
        Decoder::Cpu { id: device.open(codec)?, provider: provider.clone() }
    };
    drop(device);
    let session = Arc::new(Mutex::new(Session { decoder, closed: false }));
    slot().sessions.insert((owner, sid), session);
    Ok(sid)
}

/// No registry lock crosses a driver call. A handle stays bound to its original
/// device across provider replacement. Close permits only outstanding releases.
fn with_session<T>(sid: u64, f: impl FnOnce(&mut Session) -> Result<T, i32>) -> Result<T, i32> {
    let key = (domain::relax_domain_base(), sid);
    let entry = slot().sessions.get(&key).cloned().ok_or(-EINVAL)?;
    let mut session = match entry.try_lock() {
        Ok(session) => session,
        Err(TryLockError::Poisoned(err)) => err.into_inner(),
        Err(TryLockError::WouldBlock) => return Err(-EAGAIN),
    };
    let result = f(&mut session)?;
    if session.closed && !matches!(&session.decoder, Decoder::Surface { leases, .. } if !leases.is_empty()) {
        slot().sessions.remove(&key);
    }
    Ok(result)
}

/// Closes every session of a domain that has ended, its outstanding pictures with them: nobody is
/// left to release one. `owner` is its block's address. A call still in the driver keeps its session
/// until it returns, so no other owner waits here.
pub fn reap_owner(owner: u64) -> usize {
    let _kept = zone_alloc::kept();
    let gone: Vec<_> = {
        let mut slot = slot();
        let keys: Vec<_> = slot.sessions.range((owner, 0)..=(owner, u64::MAX)).map(|(&key, _)| key).collect();
        keys.iter().filter_map(|key| slot.sessions.remove(key)).collect()
    };
    for entry in &gone {
        let mut session = entry.lock().unwrap_or_else(|e| e.into_inner());
        if session.closed && matches!(session.decoder, Decoder::Cpu { .. }) { continue; }
        session.closed = true;
        match &mut session.decoder {
            Decoder::Cpu { provider, id } => {
                if let Err(e) = provider.lock().unwrap_or_else(|e| e.into_inner()).close(*id) {
                    println!("[hwdec] closing a session of an ended app: errno {}", -e);
                }
            }
            Decoder::Surface { decoder, leases, .. } => for (_, token) in leases.drain(..) { decoder.release(token, 0); },
        }
    }
    gone.len()
}

/// Held around a domain's main: what the domain left open closes with it.
pub struct Owner(u64);

impl Owner {
    /// The domain of the calling thread.
    pub fn current() -> Self { Self(domain::relax_domain_base()) }
}

impl Drop for Owner {
    fn drop(&mut self) {
        let left = reap_owner(self.0);
        if left != 0 { println!("[hwdec] closed {left} sessions an ended app left open"); }
    }
}

fn cpu_frame(sid: u64, input: DecodeInput<'_>, out: &mut [u8], meta: &mut HwDecFrameMeta) -> Result<usize, i32> {
    with_session(sid, |session| {
        let Decoder::Cpu { provider, id } = session.live()? else { return Err(-EINVAL) };
        let mut device = provider.lock().unwrap_or_else(|e| e.into_inner());
        match input {
            DecodeInput::Packet(pkt, pts) => device.decode(*id, pkt, pts, out, meta),
            DecodeInput::Flush => device.flush(*id, out, meta),
        }
    })
}

fn surface_frame(sid: u64, input: DecodeInput<'_>) -> Result<Option<(u64, HwDecSurface)>, i32> {
    with_session(sid, |session| {
        let Decoder::Surface { decoder, format, leases } = session.live()? else { return Err(-EINVAL) };
        let Some((frame, token)) = decoder.decode(input)? else { return Ok(None) };
        if frame.format != *format || frame.meta.width == 0 || frame.meta.height == 0
            || frame.y_texture == 0 || frame.uv_texture == 0 {
            decoder.release(token, 0);
            return Err(-EIO);
        }
        let id = next_id().inspect_err(|_| decoder.release(token, 0))?;
        leases.push((id, token));
        Ok(Some((id, frame)))
    })
}

#[allow(unsafe_code)]
mod abi {
    use super::*;

    /// Returns `1` when a healthy hardware video decoder is registered (filling non-null out
    /// pointers and NUL-terminated `name_buf`), or `0` otherwise.
    #[cfg_attr(not(test), no_mangle)]
    pub(super) extern "C" fn mkp_hwdec_caps(
        out_kind: *mut u32,
        out_codec_mask: *mut u32,
        out_max_w: *mut u32,
        out_max_h: *mut u32,
        out_flags: *mut u32,
        name_buf: *mut u8,
        name_cap: usize,
    ) -> i32 {
        let Some(c) = caps() else { return 0 };
        for (out, value) in [
            (out_kind, c.kind),
            (out_codec_mask, c.codec_mask),
            (out_max_w, c.max_width),
            (out_max_h, c.max_height),
            (out_flags, c.flags),
        ] {
            if !out.is_null() {
                // SAFETY: non-null out pointer belongs to the caller.
                unsafe { out.write_unaligned(value) };
            }
        }
        if !name_buf.is_null() && name_cap > 0 {
            let n = c.name.len().min(name_cap - 1);
            // SAFETY: caller owns `name_buf[..name_cap]` and `n < name_cap`.
            unsafe {
                std::ptr::copy_nonoverlapping(c.name.as_ptr(), name_buf, n);
                name_buf.add(n).write(0);
            }
        }
        1
    }

    #[cfg_attr(not(test), no_mangle)]
    pub(super) extern "C" fn mkp_hwdec_open(codec: u32) -> i64 {
        // The provider and registry keep session state past this call.
        let _kept = zone_alloc::kept();
        open(codec, None).map_or_else(i64::from, |id| id as i64)
    }

    #[cfg_attr(not(test), no_mangle)]
    pub(super) extern "C" fn mkp_hwdec_open_surface_v1(codec: u32, format: u32) -> i64 {
        let _kept = zone_alloc::kept();
        let format = match format {
            3 => SurfaceFormat::Nv12,
            4 => SurfaceFormat::P010,
            _ => return i64::from(-EOPNOTSUPP),
        };
        open(codec, Some(format)).map_or_else(i64::from, |id| id as i64)
    }

    /// Returns a positive lease to release after the last GPU read, zero while
    /// buffered or drained, or a negative errno. Retry contention on -EAGAIN.
    #[cfg_attr(not(test), no_mangle)]
    pub(super) extern "C" fn mkp_hwdec_decode_surface_v1(
        session: u64,
        pkt_ptr: *const u8,
        pkt_len: usize,
        pts_100ns: i64,
        flush: u32,
        out: *mut HwDecSurface,
    ) -> i64 {
        let _kept = zone_alloc::kept();
        if out.is_null() || pkt_len > isize::MAX as usize { return i64::from(-EINVAL) }
        let input = match (flush, pkt_len) {
            (1, 0) => DecodeInput::Flush,
            (0, 0) => DecodeInput::Packet(&[], pts_100ns),
            (0, _) if !pkt_ptr.is_null() => {
                // SAFETY: the caller holds these packet bytes until this call returns.
                DecodeInput::Packet(unsafe { std::slice::from_raw_parts(pkt_ptr, pkt_len) }, pts_100ns)
            }
            _ => return i64::from(-EINVAL),
        };
        match surface_frame(session, input) {
            Ok(Some((lease, frame))) => {
                // SAFETY: the caller supplied a writable v1 descriptor, checked non-null.
                unsafe { out.write_unaligned(frame) };
                lease as i64
            }
            Ok(None) => 0,
            Err(e) => i64::from(e),
        }
    }

    #[cfg_attr(not(test), no_mangle)]
    pub(super) extern "C" fn mkp_hwdec_release_surface_v1(session: u64, lease: u64, read_fence: u64) -> i32 {
        let _kept = zone_alloc::kept();
        with_session(session, |session| {
            let Decoder::Surface { decoder, leases, .. } = &mut session.decoder else { return Err(-EINVAL) };
            let index = leases.iter().position(|&(id, _)| id == lease).ok_or(-EINVAL)?;
            let (_, token) = leases.swap_remove(index);
            decoder.release(token, read_fence);
            Ok(0)
        }).unwrap_or_else(|e| e)
    }

    #[cfg_attr(not(test), no_mangle)]
    pub(super) extern "C" fn mkp_hwdec_decode(
        session: u64,
        pkt_ptr: *const u8,
        pkt_len: usize,
        pts_100ns: i64,
        out_nv12_ptr: *mut u8,
        out_cap: usize,
        out_meta: *mut HwDecFrameMeta,
    ) -> i64 {
        let _kept = zone_alloc::kept();
        if out_meta.is_null() || (pkt_len > 0 && pkt_ptr.is_null()) || (out_cap > 0 && out_nv12_ptr.is_null()) {
            return i64::from(-EINVAL);
        }
        // SAFETY: caller owns `pkt_ptr[..pkt_len]` and `out_nv12_ptr[..out_cap]` for this call.
        let pkt = if pkt_len == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(pkt_ptr, pkt_len) }
        };
        let out_nv12 = if out_cap == 0 {
            &mut []
        } else {
            unsafe { std::slice::from_raw_parts_mut(out_nv12_ptr, out_cap) }
        };
        let mut meta = HwDecFrameMeta::default();
        let res = cpu_frame(session, DecodeInput::Packet(pkt, pts_100ns), out_nv12, &mut meta);
        // SAFETY: `out_meta` checked non-null above; written even on `-ENOSPC` so caller learns required size.
        unsafe { out_meta.write_unaligned(meta) };
        match res {
            Ok(n) => n as i64,
            Err(errno) => i64::from(errno),
        }
    }

    #[cfg_attr(not(test), no_mangle)]
    pub(super) extern "C" fn mkp_hwdec_flush(
        session: u64,
        out_nv12_ptr: *mut u8,
        out_cap: usize,
        out_meta: *mut HwDecFrameMeta,
    ) -> i64 {
        let _kept = zone_alloc::kept();
        if out_meta.is_null() || (out_cap > 0 && out_nv12_ptr.is_null()) {
            return i64::from(-EINVAL);
        }
        // SAFETY: caller owns `out_nv12_ptr[..out_cap]` for this call.
        let out_nv12 = if out_cap == 0 {
            &mut []
        } else {
            unsafe { std::slice::from_raw_parts_mut(out_nv12_ptr, out_cap) }
        };
        let mut meta = HwDecFrameMeta::default();
        let res = cpu_frame(session, DecodeInput::Flush, out_nv12, &mut meta);
        // SAFETY: `out_meta` checked non-null above.
        unsafe { out_meta.write_unaligned(meta) };
        match res {
            Ok(n) => n as i64,
            Err(errno) => i64::from(errno),
        }
    }

    #[cfg_attr(not(test), no_mangle)]
    pub(super) extern "C" fn mkp_hwdec_close(session: u64) -> i32 {
        let _kept = zone_alloc::kept();
        with_session(session, |session| {
            if let Decoder::Cpu { provider, id } = session.live()? {
                provider.lock().unwrap_or_else(|e| e.into_inner()).close(*id)?;
            }
            session.closed = true;
            Ok(0)
        }).unwrap_or_else(|e| e)
    }
}

/// Registers the `mkp_hwdec_*` host functions on every MakepadOS machine.
pub fn register_symbols() -> Result<(), String> {
    let symbols = [
        ("mkp_hwdec_caps", abi::mkp_hwdec_caps as *const () as usize),
        ("mkp_hwdec_open", abi::mkp_hwdec_open as *const () as usize),
        ("mkp_hwdec_decode", abi::mkp_hwdec_decode as *const () as usize),
        ("mkp_hwdec_flush", abi::mkp_hwdec_flush as *const () as usize),
        ("mkp_hwdec_close", abi::mkp_hwdec_close as *const () as usize),
        ("mkp_hwdec_open_surface_v1", abi::mkp_hwdec_open_surface_v1 as *const () as usize),
        ("mkp_hwdec_decode_surface_v1", abi::mkp_hwdec_decode_surface_v1 as *const () as usize),
        ("mkp_hwdec_release_surface_v1", abi::mkp_hwdec_release_surface_v1 as *const () as usize),
    ];
    for (name, addr) in symbols {
        if !shim::register_host_symbol(name, addr) {
            return Err(format!("no place left to register the host function {name}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_REGISTRY: Mutex<()> = Mutex::new(());
    type Releases = Arc<Mutex<Vec<(SurfaceFormat, u64, u64)>>>;

    struct MockDecProvider {
        healthy: bool,
        next_id: u64,
        open_id: Option<u64>,
        pending: Option<(i64, Vec<u8>)>,
        releases: Option<Releases>,
    }

    struct MockStream {
        format: SurfaceFormat,
        releases: Releases,
    }

    impl HwDecSurfaceSession for MockStream {
        fn decode(&mut self, input: DecodeInput<'_>) -> Result<Option<(HwDecSurface, u64)>, i32> {
            let DecodeInput::Packet(pkt, pts_100ns) = input else { return Ok(None) };
            let Some(&y) = pkt.first() else { return Ok(None) };
            let frame = HwDecSurface {
                meta: HwDecFrameMeta { width: 16, height: 16, pts_100ns, ..Default::default() },
                format: self.format,
                gpu_id: 2,
                slot: 1,
                y_texture: u64::from(y),
                uv_texture: u64::from(y) + 1,
                ready_fence: 13,
            };
            // Both streams recycle the same private token.
            Ok(Some((frame, 7)))
        }

        fn release(&mut self, token: u64, read_fence: u64) {
            self.releases.lock().unwrap().push((self.format, token, read_fence));
        }
    }

    impl HwDecProvider for MockDecProvider {
        fn caps(&self) -> Option<HwDecCaps> {
            self.healthy.then_some(HwDecCaps {
                kind: KIND_APPLE_AVD,
                name: "Mock HW H.264",
                codec_mask: CODEC_MASK_H264,
                max_width: 3840,
                max_height: 2160,
                flags: if self.releases.is_some() { FLAG_SURFACE_NV12 | FLAG_SURFACE_P010 } else { 0 },
            })
        }
        fn open_surface(&mut self, owner: u64, codec: u32, format: SurfaceFormat)
            -> Result<Box<dyn HwDecSurfaceSession>, i32>
        {
            if owner != 1 || codec != CODEC_H264 { return Err(-EINVAL) }
            let releases = self.releases.clone().ok_or(-EOPNOTSUPP)?;
            Ok(Box::new(MockStream { format, releases }))
        }
        fn open(&mut self, codec: u32) -> Result<u64, i32> {
            if !self.healthy { return Err(-ENODEV); }
            if codec != CODEC_H264 { return Err(-EOPNOTSUPP); }
            let id = self.next_id;
            self.next_id += 1;
            self.open_id = Some(id);
            Ok(id)
        }
        fn decode(
            &mut self,
            session: u64,
            pkt: &[u8],
            pts_100ns: i64,
            out_nv12: &mut [u8],
            out_meta: &mut HwDecFrameMeta,
        ) -> Result<usize, i32> {
            if self.open_id != Some(session) { return Err(-EINVAL); }
            if !pkt.is_empty() {
                self.pending = Some((pts_100ns, vec![0x5a; 16 * 16 * 3 / 2]));
            }
            let Some((pts, data)) = self.pending.as_ref() else {
                return Ok(0);
            };
            *out_meta = HwDecFrameMeta {
                width: 16,
                height: 16,
                pts_100ns: *pts,
                matrix: 1,
                full_range: 0,
                nv12_bytes: data.len() as u32,
                decode_us: 120,
            };
            if out_nv12.len() < data.len() {
                return Err(-ENOSPC);
            }
            let (_, data) = self.pending.take().unwrap();
            out_nv12[..data.len()].copy_from_slice(&data);
            Ok(data.len())
        }
        fn flush(
            &mut self,
            session: u64,
            out_nv12: &mut [u8],
            out_meta: &mut HwDecFrameMeta,
        ) -> Result<usize, i32> {
            self.decode(session, &[], 0, out_nv12, out_meta)
        }
        fn close(&mut self, session: u64) -> Result<(), i32> {
            if self.open_id == Some(session) {
                self.open_id = None;
                self.pending = None;
                Ok(())
            } else {
                Err(-EINVAL)
            }
        }
    }

    #[test]
    fn hwdec_bridge_c_abi_roundtrip_and_enospc_retry() {
        let _guard = TEST_REGISTRY.lock().unwrap();
        clear_provider();
        assert_eq!(abi::mkp_hwdec_caps(std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), 0), 0);
        assert_eq!(abi::mkp_hwdec_open(CODEC_H264), i64::from(-ENODEV));

        register_provider(Box::new(MockDecProvider {
            healthy: true,
            next_id: 1,
            open_id: None,
            pending: None,
            releases: None,
        }));

        let (mut kind, mut mask, mut mw, mut mh, mut flags) = (0u32, 0u32, 0u32, 0u32, 0u32);
        let mut name = [0u8; 64];
        assert_eq!(
            abi::mkp_hwdec_caps(&mut kind, &mut mask, &mut mw, &mut mh, &mut flags, name.as_mut_ptr(), name.len()),
            1
        );
        assert_eq!((kind, mask, mw, mh, flags), (KIND_APPLE_AVD, CODEC_MASK_H264, 3840, 2160, 0));
        let nul = name.iter().position(|&b| b == 0).unwrap();
        assert_eq!(&name[..nul], b"Mock HW H.264");

        assert_eq!(abi::mkp_hwdec_open(CODEC_HEVC), i64::from(-EOPNOTSUPP));
        assert_eq!(abi::mkp_hwdec_open_surface_v1(CODEC_H264, 3), i64::from(-EOPNOTSUPP));
        let sid = abi::mkp_hwdec_open(CODEC_H264);
        assert!(sid >= 1);

        // First call with too-small output buffer returns `-ENOSPC` and populates required `nv12_bytes`.
        let pkt = [0u8, 0, 0, 1, 0x65, 0x88];
        let mut small = [0u8; 8];
        let mut meta = HwDecFrameMeta::default();
        let rc = abi::mkp_hwdec_decode(sid as u64, pkt.as_ptr(), pkt.len(), 777, small.as_mut_ptr(), small.len(), &mut meta);
        assert_eq!(rc, i64::from(-ENOSPC));
        assert_eq!((meta.width, meta.height, meta.nv12_bytes), (16, 16, 384));

        // Retry with empty pkt + resized buffer pops retained frame without re-decoding.
        let mut big = vec![0u8; meta.nv12_bytes as usize];
        let rc2 = abi::mkp_hwdec_decode(sid as u64, std::ptr::null(), 0, 0, big.as_mut_ptr(), big.len(), &mut meta);
        assert_eq!(rc2, 384);
        assert_eq!(meta.pts_100ns, 777);
        assert!(big.iter().all(|&b| b == 0x5a));

        assert_eq!(abi::mkp_hwdec_flush(sid as u64, big.as_mut_ptr(), big.len(), &mut meta), 0);
        assert_eq!(abi::mkp_hwdec_close(sid as u64), 0);
        clear_provider();
    }

    #[test]
    fn an_ended_domain_leaves_no_session() {
        let _guard = TEST_REGISTRY.lock().unwrap();
        let releases = Releases::default();
        register_provider(Box::new(MockDecProvider {
            healthy: true, next_id: 1, open_id: None, pending: None, releases: Some(releases.clone()),
        }));
        domain::OWNER.set(2);
        let other = abi::mkp_hwdec_open(CODEC_H264) as u64;
        domain::OWNER.set(1);
        let surface = abi::mkp_hwdec_open_surface_v1(CODEC_H264, SurfaceFormat::Nv12 as u32) as u64;
        let mut frame = HwDecSurface::default();
        assert!(abi::mkp_hwdec_decode_surface_v1(surface, &2, 1, 5, 0, &mut frame) > 0);
        drop(Owner::current());
        assert_eq!(*releases.lock().unwrap(), [(SurfaceFormat::Nv12, 7, 0)], "the picture it still held");
        assert_eq!(abi::mkp_hwdec_close(surface), -EINVAL);
        assert_eq!(slot().sessions.keys().copied().collect::<Vec<_>>(), [(2, other)]);
        assert_eq!(reap_owner(2), 1);
        assert_eq!(reap_owner(2), 0);
        // the driver's session is closed: a close of the same one is refused
        assert_eq!(slot().provider.clone().unwrap().lock().unwrap().close(1), Err(-EINVAL));
        clear_provider();
        domain::OWNER.set(1);
    }

    #[test]
    fn surface_leases_are_domain_and_stream_local_and_outlive_close() {
        use abi::{mkp_hwdec_close as close, mkp_hwdec_decode_surface_v1 as decode,
            mkp_hwdec_open_surface_v1 as open, mkp_hwdec_release_surface_v1 as release};
        use SurfaceFormat::{Nv12, P010};
        let _guard = TEST_REGISTRY.lock().unwrap();
        register_symbols().unwrap();
        let releases = Releases::default();
        register_provider(Box::new(MockDecProvider {
            healthy: true, next_id: 1, open_id: None, pending: None, releases: Some(releases.clone()),
        }));
        assert_eq!(caps().unwrap().flags, FLAG_SURFACE_NV12 | FLAG_SURFACE_P010);
        let a = open(CODEC_H264, Nv12 as u32);
        let b = open(CODEC_H264, P010 as u32);
        assert!(a > 0 && b > 0 && a != b);
        let (a, b) = (a as u64, b as u64);
        // Existing sessions run independently of the registered device and each other.
        clear_provider();
        let mut frame = HwDecSurface::default();
        let entry = slot().sessions[&(1, a)].clone();
        let lock = entry.lock().unwrap();
        assert_eq!(decode(a, &2, 1, 5, 0, &mut frame), i64::from(-EAGAIN));
        let lb = decode(b, &4, 1, 6, 0, &mut frame);
        assert_eq!((frame.format, frame.meta.pts_100ns, frame.ready_fence), (P010, 6, 13));
        assert_eq!((frame.gpu_id, frame.slot, frame.y_texture, frame.uv_texture), (2, 1, 4, 5));
        drop(lock);
        drop(entry);
        assert_eq!(decode(a, &0, 1, 5, 0, &mut frame), i64::from(-EIO));
        let la = decode(a, &2, 1, 5, 0, &mut frame);
        assert!(la > 0 && lb > 0 && la != lb);
        assert_eq!((frame.format, frame.meta.pts_100ns, frame.meta.nv12_bytes), (Nv12, 5, 0));
        assert_eq!(decode(a, std::ptr::null(), 0, 0, 1, &mut frame), 0);
        let (la, lb) = (la as u64, lb as u64);
        assert_eq!(release(b, la, 20), -EINVAL);
        domain::OWNER.set(2);
        assert_eq!(release(a, la, 20), -EINVAL);
        assert_eq!(close(a), -EINVAL);
        domain::OWNER.set(1);
        assert_eq!(release(a, la, 23), 0);
        assert_eq!(release(a, la, 23), -EINVAL);
        assert_eq!(close(a), 0);
        assert_eq!(close(b), 0);
        assert_eq!(decode(b, &4, 1, 6, 0, &mut frame), i64::from(-EINVAL));
        assert_eq!(release(b, lb, 37), 0);
        assert!(slot().sessions.is_empty());
        assert_eq!(Arc::strong_count(&releases), 1);
        assert_eq!(*releases.lock().unwrap(), [(Nv12, 7, 0), (Nv12, 7, 23), (P010, 7, 37)]);
    }
}
