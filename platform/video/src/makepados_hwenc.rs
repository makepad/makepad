//! Host C-ABI bridge for zero-copy MakepadOS hardware H.264/HEVC surface encoding (`mkp_hwenc_*`).
//!
//! Linked only under `cfg(makepad_os)`, where `os/relax_host/src/hwenc_bridge.rs`
//! registers the encoder's resident host symbols.

use crate::StreamVideoCodec;

const FLAG_PIPELINED_SURFACE: u32 = 1 << 3;
const FLAG_FIXED_SIZE: u32 = 1 << 2;
pub const FLAG_HEVC: u32 = 1 << 1;
pub const FLAG_ZERO_COPY_SURFACE: u32 = 1 << 0;
pub const FORMAT_BGRA8888: u32 = 2;
pub const FORMAT_NV12: u32 = 3;

#[cfg(makepad_os)]
extern "C" {
    fn mkp_hwenc_surface_size(hevc: u32) -> u64;
    fn mkp_hwenc_caps(
        out_kind: *mut u32,
        out_kbps: *mut u32,
        out_flags: *mut u32,
        name_buf: *mut u8,
        name_cap: usize,
    ) -> i32;
    fn mkp_hwenc_encode_surface_at_rate(
        handle: u64,
        stride_bytes: u32,
        format: u32,
        w: u32,
        h: u32,
        force_key: u32,
        hevc: u32,
        kbps: u32,
        out: *mut u8,
        out_cap: usize,
        out_is_key: *mut u32,
    ) -> i64;
    fn mkp_hwenc_submit_surface_at_rate(
        handle: u64, stride_bytes: u32, format: u32, w: u32, h: u32,
        force_key: u32, hevc: u32, kbps: u32,
    ) -> i64;
    fn mkp_hwenc_finish_surface(ticket: u64, out: *mut u8, out_cap: usize, out_is_key: *mut u32) -> i64;
    fn mkp_hwenc_surface_idle();
}

#[cfg(all(test, not(makepad_os)))]
use tests::{
    mkp_hwenc_caps, mkp_hwenc_surface_size, mkp_hwenc_encode_surface_at_rate,
    mkp_hwenc_submit_surface_at_rate, mkp_hwenc_finish_surface, mkp_hwenc_surface_idle,
};

pub fn surface_size(codec: StreamVideoCodec) -> Option<[u32; 2]> {
    if !matches!(codec, StreamVideoCodec::H264 | StreamVideoCodec::Hevc) { return None; }
    // SAFETY: this reads the host's registered surface mode and takes no pointers.
    let packed = unsafe { mkp_hwenc_surface_size(u32::from(codec == StreamVideoCodec::Hevc)) };
    (packed != 0).then_some([(packed >> 32) as u32, packed as u32])
}

#[derive(Clone, Debug)]
pub struct HostHwEncCaps {
    pub codec: StreamVideoCodec,
    pub kind: u32,
    pub nominal_kbps: u32,
    pub fixed_size: bool,
    pub zero_copy_surface: bool,
    pub pipelined_surface: bool,
    pub name: String,
}

pub fn caps() -> Option<HostHwEncCaps> {
    let mut kind = 0u32;
    let mut kbps = 0u32;
    let mut flags = 0u32;
    let mut name_buf = [0u8; 96];
    // SAFETY: all out pointers are valid stack locals and `name_buf` has capacity `name_buf.len()`.
    let ok = unsafe {
        mkp_hwenc_caps(
            &mut kind,
            &mut kbps,
            &mut flags,
            name_buf.as_mut_ptr(),
            name_buf.len(),
        )
    };
    if ok != 1 {
        return None;
    }
    let nul = name_buf.iter().position(|&b| b == 0).unwrap_or(name_buf.len());
    let name = String::from_utf8_lossy(&name_buf[..nul]).into_owned();
    Some(HostHwEncCaps {
        codec: if flags & FLAG_HEVC != 0 { StreamVideoCodec::Hevc } else { StreamVideoCodec::H264 },
        kind,
        nominal_kbps: kbps,
        fixed_size: flags & FLAG_FIXED_SIZE != 0,
        zero_copy_surface: (flags & FLAG_ZERO_COPY_SURFACE) != 0,
        pipelined_surface: flags & FLAG_PIPELINED_SURFACE != 0,
        name,
    })
}

const MIN_SURFACE_OUT_CAP: usize = 3 * 1024 * 1024;
const EAGAIN: i64 = 11;

fn output_capacity(width: u32, height: u32) -> Result<usize, i32> {
    let yuv_cap = (width as usize).checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(3))
        .and_then(|bytes| (bytes / 2).checked_next_multiple_of(16384))
        .ok_or(-22)?;
    Ok(MIN_SURFACE_OUT_CAP.max(yuv_cap))
}

/// SAFETY: for a positive in-bounds return value, the host initialized `out[..rc]`.
unsafe fn access_unit(rc: i64, is_key: u32, out: &mut Vec<u8>) -> Result<Option<bool>, i32> {
    if rc == -EAGAIN || rc == 0 { return Ok(None); }
    if rc < 0 { return Err(rc as i32); }
    let written = usize::try_from(rc).map_err(|_| -5)?;
    if written > out.capacity() { return Err(-5); }
    // SAFETY: both host encoders initialized exactly the returned number of bytes.
    unsafe { out.set_len(written); }
    Ok(Some(is_key != 0))
}

/// A session stays live until the last outstanding ticket leaves the completion worker.
pub struct SurfaceSession;

impl Drop for SurfaceSession {
    fn drop(&mut self) {
        // SAFETY: this signals that the caller has finished using the host encoder.
        unsafe { mkp_hwenc_surface_idle(); }
    }
}

pub struct HostTicket {
    id: u64,
    capacity: usize,
    _session: std::sync::Arc<SurfaceSession>,
}

impl HostTicket {
    pub fn finish(mut self, out: &mut Vec<u8>) -> Result<bool, i32> {
        out.clear();
        out.reserve(self.capacity);
        let mut is_key = 0;
        // SAFETY: the ticket is consumed once and both output buffers are writable.
        let rc = unsafe {
            mkp_hwenc_finish_surface(self.id, out.as_mut_ptr(), out.capacity(), &mut is_key)
        };
        self.id = 0;
        // SAFETY: a successful finish returns the initialized access unit length.
        unsafe { access_unit(rc, is_key, out) }?.ok_or(-5)
    }
}

impl Drop for HostTicket {
    fn drop(&mut self) {
        if self.id != 0 {
            // SAFETY: the host retires the ticket even when the access unit doesn't fit.
            unsafe { mkp_hwenc_finish_surface(self.id, &mut 0, 1, &mut 0); }
        }
    }
}

pub fn submit_scanout(
    session: &mut Option<std::sync::Arc<SurfaceSession>>, width: u32, height: u32,
    force_key: bool, codec: StreamVideoCodec, kbps: u32,
) -> Result<Option<HostTicket>, i32> {
    let capacity = output_capacity(width, height)?;
    // SAFETY: the host resolves scanout handle zero and fences the GPU read itself.
    let rc = unsafe {
        mkp_hwenc_submit_surface_at_rate(0, 0, FORMAT_BGRA8888, width, height,
            u32::from(force_key), u32::from(codec == StreamVideoCodec::Hevc), kbps)
    };
    if rc == -EAGAIN || rc == 0 { return Ok(None); }
    if rc < 0 { return Err(rc as i32); }
    let session = session.get_or_insert_with(|| std::sync::Arc::new(SurfaceSession));
    Ok(Some(HostTicket { id: rc as u64, capacity, _session: session.clone() }))
}

pub fn encode_surface(
    handle: u64,
    stride_bytes: u32,
    format: u32,
    width: u32,
    height: u32,
    force_key: bool,
    codec: StreamVideoCodec,
    kbps: u32,
    out: &mut Vec<u8>,
) -> Result<Option<bool>, i32> {
    out.clear();
    out.reserve(output_capacity(width, height)?);
    let mut is_key = 0u32;
    // SAFETY: `out.as_mut_ptr()` has `out.capacity()` writable bytes and `is_key` is a valid stack `u32`.
    let rc = unsafe {
        mkp_hwenc_encode_surface_at_rate(
            handle,
            stride_bytes,
            format,
            width,
            height,
            u32::from(force_key),
            u32::from(codec == StreamVideoCodec::Hevc),
            kbps,
            out.as_mut_ptr(),
            out.capacity(),
            &mut is_key,
        )
    };
    // SAFETY: a successful encode returns the initialized access unit length.
    unsafe { access_unit(rc, is_key, out) }
}

#[cfg(all(test, not(makepad_os)))]
mod tests {
    use super::*;
    use crate::makepados_stream_encoder::{MakepadOsStreamEncoder, SurfacePipeline};
    use crate::stream_encoder::{StreamEncoderOs, StreamTuning};
    use crate::{GpuCompletion, StreamTile, SurfaceFormat, SurfaceHandle, SurfaceKind, VideoStreamEncoderOptions};
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    // Each test thread represents a separate host with a single resident scanout encoder.
    thread_local! {
        static FLAGS: Cell<u32> = const { Cell::new(0) };
        static PRESENTED: Cell<bool> = const { Cell::new(false) };
        static LAST_RATE: Cell<u32> = const { Cell::new(0) };
        static NEXT: Cell<u64> = const { Cell::new(1) };
        static PENDING: RefCell<VecDeque<(u64, u32)>> = const { RefCell::new(VecDeque::new()) };
        static IDLE: Cell<u32> = const { Cell::new(0) };
        static FINISH_ERROR: Cell<i64> = const { Cell::new(0) };
    }

    pub(super) unsafe fn mkp_hwenc_caps(kind: *mut u32, kbps: *mut u32, flags: *mut u32, _: *mut u8, _: usize) -> i32 {
        // SAFETY: caps() supplies writable locals.
        unsafe { kind.write(7); kbps.write(35000); flags.write(FLAGS.get()); }
        1
    }

    pub(super) unsafe fn mkp_hwenc_surface_size(hevc: u32) -> u64 {
        let flags = FLAGS.get();
        if flags & FLAG_ZERO_COPY_SURFACE != 0 && (flags & FLAG_HEVC != 0) == (hevc != 0) {
            (3840 << 32) | 2400
        } else { 0 }
    }

    pub(super) unsafe fn mkp_hwenc_encode_surface_at_rate(handle: u64, stride: u32, format: u32, w: u32, h: u32,
        key: u32, hevc: u32, kbps: u32, out: *mut u8, cap: usize, is_key: *mut u32) -> i64 {
        assert_eq!((handle, stride, format, w, h), (0, 0, FORMAT_BGRA8888, 3840, 2400));
        assert_eq!(hevc != 0, FLAGS.get() & FLAG_HEVC != 0);
        if !PRESENTED.get() { return -EAGAIN; }
        LAST_RATE.set(kbps);
        let au = [0, 0, 0, 1, if key != 0 { 0x28 } else { 0x02 }, 1];
        assert!(cap >= au.len());
        // SAFETY: encode_surface supplies writable output storage and the key flag.
        unsafe { out.copy_from_nonoverlapping(au.as_ptr(), au.len()); is_key.write(key); }
        au.len() as i64
    }

    pub(super) unsafe fn mkp_hwenc_submit_surface_at_rate(handle: u64, stride: u32, format: u32, w: u32, h: u32,
        key: u32, hevc: u32, kbps: u32) -> i64 {
        assert_eq!((handle, stride, format, w, h, hevc), (0, 0, FORMAT_BGRA8888, 3840, 2400, 0));
        if !PRESENTED.get() || PENDING.with(|q| q.borrow().len()) == 2 { return -EAGAIN; }
        let id = NEXT.get();
        NEXT.set(id + 1);
        LAST_RATE.set(kbps);
        PENDING.with(|q| q.borrow_mut().push_back((id, key)));
        id as i64
    }

    pub(super) unsafe fn mkp_hwenc_finish_surface(id: u64, out: *mut u8, cap: usize, is_key: *mut u32) -> i64 {
        let (front, key) = PENDING.with(|q| q.borrow_mut().pop_front()).unwrap();
        assert_eq!(front, id);
        let err = FINISH_ERROR.replace(0);
        if err != 0 { return err; }
        if cap < 2 { return -28; }
        // SAFETY: the completion worker provided two writable bytes and a key flag.
        unsafe { out.write(id as u8); out.add(1).write(key as u8); is_key.write(key); }
        2
    }

    pub(super) unsafe fn mkp_hwenc_surface_idle() {
        assert!(PENDING.with(|q| q.borrow().is_empty()));
        IDLE.set(IDLE.get() + 1);
    }

    fn scanout() -> (VideoStreamEncoderOptions, SurfaceHandle) {
        FLAGS.set(FLAG_ZERO_COPY_SURFACE | FLAG_FIXED_SIZE | FLAG_PIPELINED_SURFACE);
        PRESENTED.set(true);
        NEXT.set(1);
        IDLE.set(0);
        let options = VideoStreamEncoderOptions { width: 3840, height: 2400, ..Default::default() };
        let surface = SurfaceHandle::new(0, SurfaceKind::DirectScanout, [3840, 2400], SurfaceFormat::Bgra8);
        (options, surface)
    }

    struct Pending;
    impl crate::CompletionSource for Pending {
        fn poll(&self) -> Option<crate::SourceAnswer> { None }
        fn wait(&self, _: std::time::Duration) -> Option<crate::SourceAnswer> { None }
    }

    #[test]
    fn scanout_submits_two_gpu_fenced_pictures_and_finishes_the_idle_tail_in_order() {
        let (options, mut surface) = scanout();
        FLAGS.set(FLAG_ZERO_COPY_SURFACE | FLAG_FIXED_SIZE);
        assert!(SurfacePipeline::<u32>::open(&options, &surface).unwrap().is_none());
        FLAGS.set(FLAGS.get() | FLAG_PIPELINED_SURFACE);
        let (mut encoder, mut completions) = SurfacePipeline::open(&options, &surface).unwrap().unwrap();
        surface.id = 1;
        assert!(!encoder.is_pipelined_surface(&surface));
        surface.id = 0;
        assert!(!encoder.is_pipelined_surface(&surface.with(surface.size, SurfaceFormat::Nv12)));
        let ready = GpuCompletion::from_source(std::sync::Arc::new(Pending));
        assert!(encoder.submit_surface(&surface, &ready, 10, false, 35000, 1));
        assert!(encoder.submit_surface(&surface, &ready, 20, false, 24000, 2));
        assert_eq!(LAST_RATE.get(), 24000);
        assert!(ready.poll().is_none());
        assert_eq!(PENDING.with(|q| q.borrow().len()), 2);
        assert!(encoder.submit_surface(&surface, &ready, 30, true, 0, 3));
        let (tag, result) = completions.finish().unwrap();
        let packet = result.unwrap().pop().unwrap();
        assert_eq!((tag, packet.pts_100ns, packet.is_key, packet.data), (1, 10, true, vec![1, 1]));
        assert!(encoder.submit_surface(&surface, &ready, 40, false, 0, 4));
        drop(encoder);
        let (tag, result) = completions.finish().unwrap();
        let packet = result.unwrap().pop().unwrap();
        assert_eq!((tag, packet.pts_100ns, packet.is_key, packet.data), (2, 20, false, vec![2, 0]));
        let (tag, result) = completions.finish().unwrap();
        assert_eq!(tag, 3);
        assert!(result.unwrap().is_empty());
        assert_eq!(IDLE.get(), 0);
        let (tag, result) = completions.finish().unwrap();
        let packet = result.unwrap().pop().unwrap();
        assert_eq!((tag, packet.pts_100ns, packet.is_key, packet.data), (4, 40, true, vec![3, 1]));
        assert!(completions.finish().is_none());
        assert_eq!(IDLE.get(), 1);
    }

    #[test]
    fn failed_finish_and_disconnected_worker_both_retire_the_slot() {
        let (options, surface) = scanout();
        let (mut encoder, mut completions) = SurfacePipeline::open(&options, &surface).unwrap().unwrap();
        assert!(encoder.submit_surface(&surface, &GpuCompletion::done(), 10, false, 0, ()));
        FINISH_ERROR.set(-110);
        assert_eq!(completions.finish().unwrap().1.unwrap_err().code, Some(-110));
        drop(completions);
        assert!(!encoder.submit_surface(&surface, &GpuCompletion::done(), 20, false, 0, ()));
        drop(encoder);
        assert_eq!(IDLE.get(), 1);
    }

    #[test]
    fn synchronous_scanout_still_reports_fence_errors_and_uses_the_host_fence_when_pending() {
        struct Failed;
        impl crate::CompletionSource for Failed {
            fn poll(&self) -> Option<crate::SourceAnswer> { Some(Err("device lost".into())) }
            fn wait(&self, _: std::time::Duration) -> Option<crate::SourceAnswer> { self.poll() }
        }
        let (options, surface) = scanout();
        let tile = StreamTile { x0: 0, y0: 0, engine: 0, source_height: options.height };
        let mut encoder = MakepadOsStreamEncoder::open(&options, tile, StreamTuning::default()).unwrap();
        let failed = GpuCompletion::from_source(std::sync::Arc::new(Failed));
        let err = encoder.encode_surface(&surface, tile, &failed, 0).unwrap_err();
        assert!(err.context.contains("device lost"));
        let pending = GpuCompletion::from_source(std::sync::Arc::new(Pending));
        let soon = std::time::Duration::from_millis(1);
        assert!(crate::makepados_stream_encoder::completed(&failed, soon).is_err());
        assert!(!crate::makepados_stream_encoder::completed(&pending, soon).unwrap(), "late work is no error");
        assert!(crate::makepados_stream_encoder::completed(&GpuCompletion::done(), soon).unwrap());
        let packets = encoder.encode_surface(&surface, tile, &pending, 1).unwrap();
        assert!(packets[0].is_key);
        assert_eq!(packets[0].pts_100ns, 1);
        assert!(pending.poll().is_none());
        drop(encoder);
        assert_eq!(IDLE.get(), 1);
    }

    #[test]
    fn resident_codec_first_present_reconnect_and_bitrate() {
        let size = [3840, 2400];
        let tile = StreamTile { x0: 0, y0: 0, engine: 0, source_height: size[1] };
        let open = |codec| MakepadOsStreamEncoder::open(&VideoStreamEncoderOptions {
            codec, width: size[0], height: size[1], fps: 120, bitrate_kbps: 35000, ..Default::default()
        }, tile, StreamTuning::default());
        FLAGS.set(FLAG_ZERO_COPY_SURFACE);
        assert!(!MakepadOsStreamEncoder::caps().hevc);
        assert!(open(StreamVideoCodec::H264).unwrap().description().contains("h264-hw"));
        assert!(open(StreamVideoCodec::Hevc).is_err());
        FLAGS.set(FLAG_ZERO_COPY_SURFACE | FLAG_HEVC | FLAG_FIXED_SIZE);
        assert!(MakepadOsStreamEncoder::caps().hevc);
        assert_eq!(MakepadOsStreamEncoder::max_size(StreamVideoCodec::Hevc, false), Some(size));
        assert_eq!(MakepadOsStreamEncoder::max_size(StreamVideoCodec::Hevc, true), None);
        assert!(open(StreamVideoCodec::H264).is_err());
        let surface = SurfaceHandle::new(0, SurfaceKind::DirectScanout, size, SurfaceFormat::Bgra8);
        let ready = GpuCompletion::done();
        let push = |encoder: &mut MakepadOsStreamEncoder| encoder.encode_surface(&surface, tile, &ready, 0).unwrap();
        let mut encoder = open(StreamVideoCodec::Hevc).unwrap();
        assert!(encoder.description().contains("hevc-hw"));
        PRESENTED.set(false);
        assert!(push(&mut encoder).is_empty());
        PRESENTED.set(true);
        assert!(push(&mut encoder)[0].is_key);
        assert_eq!(LAST_RATE.get(), 35000);
        encoder.set_bitrate_kbps(24000);
        let delta = push(&mut encoder);
        assert!(!delta[0].is_key);
        assert_eq!(delta[0].data, [0, 0, 0, 1, 0x02, 1]);
        assert_eq!(LAST_RATE.get(), 24000);
        drop(encoder);
        assert!(push(&mut open(StreamVideoCodec::Hevc).unwrap())[0].is_key);
    }
}
