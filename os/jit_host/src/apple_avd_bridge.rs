//! Apple Silicon Direct-AP `AVD v4` hardware video decoder provider for `hwdec_bridge`.
//!
//! Discovers the kernel's CRC-32-verified `/sys/apple-avd-handoff` (`MKPAVD01`) record via
//! `pal.store_get` and registers [`AppleAvdHwDecProvider`] (`KIND_APPLE_AVD = 8`) behind the
//! platform-neutral `mkp_hwdec_*` host symbols so `platform/video` (`MakepadOsStreamDecoder`),
//! `libs/web/media_host`, and `apps/browser` automatically decode H.264 on `AVD v4`.
#![deny(unsafe_code)]

use crate::hwdec_bridge::{self, HwDecCaps, HwDecFrameMeta, HwDecProvider, KIND_APPLE_AVD};
use makepad_os_core::abi::KernelPalTable;

const ENODEV: i32 = 19;
const EIO: i32 = 5;

pub use makepad_os_apple_core::video_handoff::{
    AppleAvdHandoff, APPLE_AVD_HANDOFF_KEY, APPLE_AVD_HANDOFF_MAGIC,
    APPLE_AVD_HANDOFF_VERSION, APPLE_AVD_HANDOFF_BYTES,
};

/// Hardware backend contract implemented by the bare-metal Direct-AP `AVD v4` kernel engine
/// (or a host test double).
pub trait AppleAvdDecBackend: Send {
    fn is_healthy(&self) -> bool;
    fn codec_mask(&self) -> u32;
    fn max_width(&self) -> u32;
    fn max_height(&self) -> u32;
    fn flags(&self) -> u32;
    fn open(&mut self, codec: u32) -> Result<u64, i32>;
    fn decode(
        &mut self,
        session: u64,
        pkt: &[u8],
        pts_100ns: i64,
        out_nv12: &mut [u8],
        out_meta: &mut HwDecFrameMeta,
    ) -> Result<usize, i32>;
    fn flush(
        &mut self,
        session: u64,
        out_nv12: &mut [u8],
        out_meta: &mut HwDecFrameMeta,
    ) -> Result<usize, i32>;
    fn close(&mut self, session: u64) -> Result<(), i32>;
}

/// `HwDecProvider` exposing Apple Silicon Direct-AP `AVD v4` behind `mkp_hwdec_*`.
pub struct AppleAvdHwDecProvider<B> {
    backend: B,
}

impl<B: AppleAvdDecBackend> AppleAvdHwDecProvider<B> {
    pub fn new(backend: B) -> Self {
        Self { backend }
    }
}

impl<B: AppleAvdDecBackend> HwDecProvider for AppleAvdHwDecProvider<B> {
    fn caps(&self) -> Option<HwDecCaps> {
        self.backend.is_healthy().then(|| HwDecCaps {
            kind: KIND_APPLE_AVD,
            name: "Apple Silicon AVD v4",
            codec_mask: self.backend.codec_mask(),
            max_width: self.backend.max_width(),
            max_height: self.backend.max_height(),
            flags: self.backend.flags(),
        })
    }

    fn open(&mut self, codec: u32) -> Result<u64, i32> {
        if !self.backend.is_healthy() {
            return Err(-ENODEV);
        }
        self.backend.open(codec)
    }

    fn decode(
        &mut self,
        session: u64,
        pkt: &[u8],
        pts_100ns: i64,
        out_nv12: &mut [u8],
        out_meta: &mut HwDecFrameMeta,
    ) -> Result<usize, i32> {
        if !self.backend.is_healthy() {
            return Err(-ENODEV);
        }
        self.backend.decode(session, pkt, pts_100ns, out_nv12, out_meta)
    }

    fn flush(
        &mut self,
        session: u64,
        out_nv12: &mut [u8],
        out_meta: &mut HwDecFrameMeta,
    ) -> Result<usize, i32> {
        if !self.backend.is_healthy() {
            return Err(-ENODEV);
        }
        self.backend.flush(session, out_nv12, out_meta)
    }

    fn close(&mut self, session: u64) -> Result<(), i32> {
        self.backend.close(session)
    }
}

pub fn register_apple_avd_provider<B: AppleAvdDecBackend + 'static>(backend: B) {
    hwdec_bridge::register_provider(Box::new(AppleAvdHwDecProvider::new(backend)));
}

#[allow(unsafe_code)]
mod handoff_abi {
    use super::*;

    type IsHealthyFn = extern "C" fn(ctx: u64) -> u32;
    type OpenFn = extern "C" fn(ctx: u64, codec: u32) -> i64;
    type DecodeFn = extern "C" fn(
        ctx: u64,
        session: u64,
        pkt_ptr: *const u8,
        pkt_len: usize,
        pts_100ns: i64,
        out_ptr: *mut u8,
        out_cap: usize,
        out_meta: *mut HwDecFrameMeta,
    ) -> i64;
    type FlushFn = extern "C" fn(
        ctx: u64,
        session: u64,
        out_ptr: *mut u8,
        out_cap: usize,
        out_meta: *mut HwDecFrameMeta,
    ) -> i64;
    type CloseFn = extern "C" fn(ctx: u64, session: u64) -> i32;

    pub fn call_is_healthy(h: &AppleAvdHandoff) -> bool {
        // SAFETY: the running kernel's entry point from this boot's `/sys/apple-avd-handoff`.
        let f: IsHealthyFn = unsafe { core::mem::transmute(h.is_healthy_fn as usize) };
        f(h.ctx) != 0
    }

    pub fn call_open(h: &AppleAvdHandoff, codec: u32) -> Result<u64, i32> {
        // SAFETY: CRC-32-verified kernel C-ABI entry point.
        let f: OpenFn = unsafe { core::mem::transmute(h.open_fn as usize) };
        let rc = f(h.ctx, codec);
        if rc <= 0 { Err(rc as i32) } else { Ok(rc as u64) }
    }

    pub fn call_decode(
        h: &AppleAvdHandoff,
        session: u64,
        pkt: &[u8],
        pts_100ns: i64,
        out_nv12: &mut [u8],
        out_meta: &mut HwDecFrameMeta,
    ) -> Result<usize, i32> {
        // SAFETY: CRC-32-verified kernel C-ABI entry point; slices and `out_meta` are valid for this call.
        let f: DecodeFn = unsafe { core::mem::transmute(h.decode_fn as usize) };
        let rc = f(
            h.ctx,
            session,
            if pkt.is_empty() { std::ptr::null() } else { pkt.as_ptr() },
            pkt.len(),
            pts_100ns,
            if out_nv12.is_empty() { std::ptr::null_mut() } else { out_nv12.as_mut_ptr() },
            out_nv12.len(),
            out_meta as *mut HwDecFrameMeta,
        );
        if rc < 0 {
            return Err(rc as i32);
        }
        let n = rc as usize;
        if n > out_nv12.len() {
            return Err(-EIO);
        }
        Ok(n)
    }

    pub fn call_flush(
        h: &AppleAvdHandoff,
        session: u64,
        out_nv12: &mut [u8],
        out_meta: &mut HwDecFrameMeta,
    ) -> Result<usize, i32> {
        // SAFETY: CRC-32-verified kernel C-ABI entry point; slice and `out_meta` are valid for this call.
        let f: FlushFn = unsafe { core::mem::transmute(h.flush_fn as usize) };
        let rc = f(
            h.ctx,
            session,
            if out_nv12.is_empty() { std::ptr::null_mut() } else { out_nv12.as_mut_ptr() },
            out_nv12.len(),
            out_meta as *mut HwDecFrameMeta,
        );
        if rc < 0 {
            return Err(rc as i32);
        }
        let n = rc as usize;
        if n > out_nv12.len() {
            return Err(-EIO);
        }
        Ok(n)
    }

    pub fn call_close(h: &AppleAvdHandoff, session: u64) -> Result<(), i32> {
        // SAFETY: CRC-32-verified kernel C-ABI entry point.
        let f: CloseFn = unsafe { core::mem::transmute(h.close_fn as usize) };
        let rc = f(h.ctx, session);
        if rc < 0 { Err(rc) } else { Ok(()) }
    }
}

/// Live `AppleAvdDecBackend` backed by the kernel-resident Direct-AP `AVD v4` engine.
pub struct HandoffAppleAvdBackend {
    handoff: AppleAvdHandoff,
}

impl HandoffAppleAvdBackend {
    pub fn new(handoff: AppleAvdHandoff) -> Self {
        Self { handoff }
    }
}

impl AppleAvdDecBackend for HandoffAppleAvdBackend {
    fn is_healthy(&self) -> bool {
        handoff_abi::call_is_healthy(&self.handoff)
    }
    fn codec_mask(&self) -> u32 {
        self.handoff.codec_mask
    }
    fn max_width(&self) -> u32 {
        self.handoff.max_width
    }
    fn max_height(&self) -> u32 {
        self.handoff.max_height
    }
    fn flags(&self) -> u32 {
        self.handoff.flags
    }
    fn open(&mut self, codec: u32) -> Result<u64, i32> {
        handoff_abi::call_open(&self.handoff, codec)
    }
    fn decode(
        &mut self,
        session: u64,
        pkt: &[u8],
        pts_100ns: i64,
        out_nv12: &mut [u8],
        out_meta: &mut HwDecFrameMeta,
    ) -> Result<usize, i32> {
        handoff_abi::call_decode(&self.handoff, session, pkt, pts_100ns, out_nv12, out_meta)
    }
    fn flush(
        &mut self,
        session: u64,
        out_nv12: &mut [u8],
        out_meta: &mut HwDecFrameMeta,
    ) -> Result<usize, i32> {
        handoff_abi::call_flush(&self.handoff, session, out_nv12, out_meta)
    }
    fn close(&mut self, session: u64) -> Result<(), i32> {
        handoff_abi::call_close(&self.handoff, session)
    }
}

/// Discovers `/sys/apple-avd-handoff` (`MKPAVD01`) via `pal.store_get`, verifies CRC-32, that
/// this boot (`AppleHandoff::crc` = `handoff_crc`) wrote it, and health, and registers
/// [`AppleAvdHwDecProvider`] (`KIND_APPLE_AVD = 8`) on `hwdec_bridge`.
pub fn init_apple_avd_decoder(pal: &'static KernelPalTable, handoff_crc: u32) -> Result<AppleAvdHandoff, String> {
    let mut buf = [0u8; APPLE_AVD_HANDOFF_BYTES];
    let key = APPLE_AVD_HANDOFF_KEY.as_bytes();
    let got = (pal.store_get)(key.as_ptr(), key.len(), buf.as_mut_ptr(), buf.len());
    if got < 0 {
        return Err(format!("read {APPLE_AVD_HANDOFF_KEY} failed: errno {}", -got));
    }
    if got as usize != APPLE_AVD_HANDOFF_BYTES {
        return Err(format!(
            "unexpected {APPLE_AVD_HANDOFF_KEY} size {got} (expected {APPLE_AVD_HANDOFF_BYTES})"
        ));
    }
    let handoff = AppleAvdHandoff::decode(&buf, handoff_crc).map_err(String::from)?;
    let backend = HandoffAppleAvdBackend::new(handoff);
    if !backend.is_healthy() {
        return Err(String::from("Apple Silicon AVD v4 decoder reported unhealthy"));
    }
    register_apple_avd_provider(backend);
    Ok(handoff)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hwdec_bridge::{CODEC_H264, CODEC_MASK_H264, ENOSPC, EOPNOTSUPP};

    #[test]
    fn apple_avd_handoff_roundtrip_crc_and_c_abi_backend_work() {
        extern "C" fn test_healthy(ctx: u64) -> u32 {
            u32::from(ctx == 0xfeed_face)
        }
        extern "C" fn test_open(ctx: u64, codec: u32) -> i64 {
            if ctx != 0xfeed_face { return -i64::from(ENODEV); }
            if codec != CODEC_H264 { return -i64::from(EOPNOTSUPP); }
            7
        }
        extern "C" fn test_decode(
            ctx: u64,
            session: u64,
            _pkt: *const u8,
            _pkt_len: usize,
            pts: i64,
            out_ptr: *mut u8,
            out_cap: usize,
            out_meta: *mut HwDecFrameMeta,
        ) -> i64 {
            if ctx != 0xfeed_face || session != 7 {
                return -22;
            }
            let need = 384usize;
            let meta = HwDecFrameMeta {
                width: 16,
                height: 16,
                pts_100ns: pts,
                matrix: 1,
                full_range: 0,
                nv12_bytes: need as u32,
                decode_us: 95,
            };
            #[allow(unsafe_code)]
            unsafe { out_meta.write_unaligned(meta) };
            if out_cap < need {
                return -i64::from(ENOSPC);
            }
            #[allow(unsafe_code)]
            unsafe { core::ptr::write_bytes(out_ptr, 0x42, need) };
            need as i64
        }
        extern "C" fn test_flush(
            _ctx: u64,
            _session: u64,
            _out_ptr: *mut u8,
            _out_cap: usize,
            _out_meta: *mut HwDecFrameMeta,
        ) -> i64 {
            0
        }
        extern "C" fn test_close(ctx: u64, session: u64) -> i32 {
            if ctx == 0xfeed_face && session == 7 { 0 } else { -22 }
        }

        let h = AppleAvdHandoff {
            chip_id: 0x8132,
            avd_version: 0x0004_0010,
            avd_caps: 0x000f_3144,
            codec_mask: CODEC_MASK_H264,
            max_width: 4096,
            max_height: 4096,
            flags: 0,
            ctx: 0xfeed_face,
            is_healthy_fn: test_healthy as *const () as usize as u64,
            open_fn: test_open as *const () as usize as u64,
            decode_fn: test_decode as *const () as usize as u64,
            flush_fn: test_flush as *const () as usize as u64,
            close_fn: test_close as *const () as usize as u64,
        };
        let mut raw = h.encode(0x5eed_b007);
        assert_eq!(AppleAvdHandoff::decode(&raw, 0x5eed_b007), Ok(h));
        assert!(AppleAvdHandoff::decode(&raw, 0x5eed_b006).is_err(), "another boot's entry points");
        raw[20] ^= 0x55;
        assert!(AppleAvdHandoff::decode(&raw, 0x5eed_b007).is_err(), "corrupt CRC must be rejected");

        let mut prov = AppleAvdHwDecProvider::new(HandoffAppleAvdBackend::new(h));
        let caps = prov.caps().expect("healthy AVD handoff");
        assert_eq!(caps.kind, KIND_APPLE_AVD);
        assert_eq!(caps.codec_mask, CODEC_MASK_H264);
        assert_eq!((caps.max_width, caps.max_height), (4096, 4096));

        let sid = prov.open(CODEC_H264).unwrap();
        assert_eq!(sid, 7);
        let mut small = [0u8; 4];
        let mut meta = HwDecFrameMeta::default();
        assert_eq!(prov.decode(sid, &[0, 0, 0, 1, 0x65], 999, &mut small, &mut meta), Err(-ENOSPC));
        assert_eq!(meta.nv12_bytes, 384);

        let mut out = vec![0u8; 384];
        assert_eq!(prov.decode(sid, &[0, 0, 0, 1, 0x65], 999, &mut out, &mut meta), Ok(384));
        assert_eq!(meta.pts_100ns, 999);
        assert!(out.iter().all(|&b| b == 0x42));
        assert_eq!(prov.flush(sid, &mut out, &mut meta), Ok(0));
        assert_eq!(prov.close(sid), Ok(()));
    }
}
