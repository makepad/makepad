//! Platform-neutral host C-ABI bridge for MakepadOS hardware video decoding (`mkp_hwdec_*`).
//!
//! Linked under `cfg(makepad_os)`, where the OS host registers `mkp_hwdec_{caps,open,decode,flush,close}`
//! as resident symbols. Outside `cfg(makepad_os)` (host CI builds with `makepados-bridge`),
//! reports unavailable unless a test backend is installed in unit tests.

use crate::color::{VideoColor, VideoMatrix, VideoPrimaries, VideoRange, VideoTransfer};
use crate::stream_encoder::StreamVideoCodec;

pub const CODEC_H264: u32 = 1;
pub const CODEC_HEVC: u32 = 2;
pub const CODEC_VP9: u32 = 3;
pub const CODEC_AV1: u32 = 4;

pub const CODEC_MASK_H264: u32 = 1 << 0;
pub const CODEC_MASK_HEVC: u32 = 1 << 1;
pub const CODEC_MASK_VP9: u32 = 1 << 2;
pub const CODEC_MASK_AV1: u32 = 1 << 3;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostHwDecFrameMeta {
    pub width: u32,
    pub height: u32,
    pub pts_100ns: i64,
    /// `0` = BT.601, `1` = BT.709, `2` = BT.2020.
    pub matrix: u32,
    /// `0` = Limited, `1` = Full.
    pub full_range: u32,
    /// Tightly-packed NV12 byte length (`width * height * 3 / 2`).
    pub nv12_bytes: u32,
    /// Hardware decode latency in microseconds.
    pub decode_us: u32,
}

impl HostHwDecFrameMeta {
    pub fn video_color(&self) -> VideoColor {
        let (matrix, primaries) = match self.matrix {
            0 => (VideoMatrix::Bt601, VideoPrimaries::Smpte170m),
            2 => (VideoMatrix::Bt2020, VideoPrimaries::Bt2020),
            _ => (VideoMatrix::Bt709, VideoPrimaries::Bt709),
        };
        VideoColor {
            matrix,
            range: if self.full_range != 0 {
                VideoRange::Full
            } else {
                VideoRange::Limited
            },
            primaries,
            transfer: VideoTransfer::Sdr,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostHwDecCaps {
    pub kind: u32,
    pub codec_mask: u32,
    pub max_width: u32,
    pub max_height: u32,
    pub flags: u32,
    pub name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostHwDecError {
    /// The picture needs `required_bytes` of output; the host keeps it for a call with more room.
    BufferTooSmall { required_bytes: usize },
    /// The access unit outgrows the hardware's bitstream buffer: the host dropped it.
    InputTooLarge,
    Unsupported,
    Io(i32),
}

/// `-ENODEV`: no hardware decoder answers any longer.
const NO_DEVICE: i32 = -19;

impl HostHwDecError {
    /// A `mkp_hwdec_*` call's negative errno for an output of `out_cap` bytes: `-ENOSPC` with a
    /// picture larger than `out_cap` asks for `meta.nv12_bytes` of room, and is otherwise an access
    /// unit too large for the hardware; `-EOPNOTSUPP` refuses the stream.
    fn from_errno(err: i32, meta: &HostHwDecFrameMeta, out_cap: usize) -> Self {
        const NO_SPACE: i32 = -28;
        const NOT_SUPPORTED: i32 = -95;
        match err {
            NO_SPACE if meta.nv12_bytes as usize > out_cap => Self::BufferTooSmall { required_bytes: meta.nv12_bytes as usize },
            NO_SPACE => Self::InputTooLarge,
            NOT_SUPPORTED => Self::Unsupported,
            _ => Self::Io(err),
        }
    }

    /// Whether the session decodes again from the next key picture: the host dropped one access
    /// unit (a hardware fault it recovered from, a malformed or oversized unit, a busy session).
    /// A refused stream, or a decoder that is gone (`-ENODEV`), never decodes again.
    pub fn recoverable(&self) -> bool {
        match self {
            Self::BufferTooSmall { .. } | Self::InputTooLarge => true,
            Self::Unsupported => false,
            Self::Io(err) => *err != NO_DEVICE,
        }
    }
}

pub fn codec_code(codec: StreamVideoCodec) -> u32 {
    match codec {
        StreamVideoCodec::H264 => CODEC_H264,
        StreamVideoCodec::Hevc => CODEC_HEVC,
        StreamVideoCodec::Vp9 => CODEC_VP9,
        StreamVideoCodec::Av1 => CODEC_AV1,
    }
}

pub fn codec_mask_bit(codec: StreamVideoCodec) -> u32 {
    match codec {
        StreamVideoCodec::H264 => CODEC_MASK_H264,
        StreamVideoCodec::Hevc => CODEC_MASK_HEVC,
        StreamVideoCodec::Vp9 => CODEC_MASK_VP9,
        StreamVideoCodec::Av1 => CODEC_MASK_AV1,
    }
}

#[cfg(makepad_os)]
mod sys {
    use super::*;

    extern "C" {
        fn mkp_hwdec_caps(
            out_kind: *mut u32,
            out_codec_mask: *mut u32,
            out_max_w: *mut u32,
            out_max_h: *mut u32,
            out_flags: *mut u32,
            name_buf: *mut u8,
            name_cap: usize,
        ) -> i32;
        fn mkp_hwdec_open(codec: u32) -> i64;
        fn mkp_hwdec_decode(
            session: u64,
            pkt_ptr: *const u8,
            pkt_len: usize,
            pts_100ns: i64,
            out_nv12: *mut u8,
            out_cap: usize,
            out_meta: *mut HostHwDecFrameMeta,
        ) -> i64;
        fn mkp_hwdec_flush(
            session: u64,
            out_nv12: *mut u8,
            out_cap: usize,
            out_meta: *mut HostHwDecFrameMeta,
        ) -> i64;
        fn mkp_hwdec_close(session: u64) -> i32;
    }

    pub fn caps() -> Option<HostHwDecCaps> {
        let (mut kind, mut codec_mask, mut max_width, mut max_height, mut flags) = (0, 0, 0, 0, 0);
        let mut name_buf = [0u8; 96];
        // SAFETY: all out pointers are valid stack locals and `name_buf` has capacity `name_buf.len()`.
        let ok = unsafe {
            mkp_hwdec_caps(
                &mut kind,
                &mut codec_mask,
                &mut max_width,
                &mut max_height,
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
        Some(HostHwDecCaps { kind, codec_mask, max_width, max_height, flags, name })
    }

    pub fn open(codec: u32) -> Result<u64, i32> {
        // SAFETY: host C-ABI entry point registered by the MakepadOS runtime.
        let rc = unsafe { mkp_hwdec_open(codec) };
        if rc <= 0 { Err(rc as i32) } else { Ok(rc as u64) }
    }

    pub fn decode(
        session: u64,
        pkt: &[u8],
        pts_100ns: i64,
        out: &mut Vec<u8>,
    ) -> Result<Option<HostHwDecFrameMeta>, HostHwDecError> {
        out.clear();
        let mut meta = HostHwDecFrameMeta::default();
        // SAFETY: `pkt` and `out.as_mut_ptr()[..out.capacity()]` are valid for the call; `meta` is stack local.
        let rc = unsafe {
            mkp_hwdec_decode(
                session,
                if pkt.is_empty() { std::ptr::null() } else { pkt.as_ptr() },
                pkt.len(),
                pts_100ns,
                if out.capacity() == 0 { std::ptr::null_mut() } else { out.as_mut_ptr() },
                out.capacity(),
                &mut meta,
            )
        };
        if rc < 0 {
            return Err(HostHwDecError::from_errno(rc as i32, &meta, out.capacity()));
        }
        if rc == 0 {
            return Ok(None);
        }
        let written = (rc as usize).min(out.capacity());
        // SAFETY: `mkp_hwdec_decode` initialized `out[..written]` and `written <= out.capacity()`.
        unsafe { out.set_len(written) };
        Ok(Some(meta))
    }

    pub fn flush(
        session: u64,
        out: &mut Vec<u8>,
    ) -> Result<Option<HostHwDecFrameMeta>, HostHwDecError> {
        out.clear();
        let mut meta = HostHwDecFrameMeta::default();
        // SAFETY: `out.as_mut_ptr()[..out.capacity()]` is writable and `meta` is a valid stack local.
        let rc = unsafe {
            mkp_hwdec_flush(
                session,
                if out.capacity() == 0 { std::ptr::null_mut() } else { out.as_mut_ptr() },
                out.capacity(),
                &mut meta,
            )
        };
        if rc < 0 {
            return Err(HostHwDecError::from_errno(rc as i32, &meta, out.capacity()));
        }
        if rc == 0 {
            return Ok(None);
        }
        let written = (rc as usize).min(out.capacity());
        // SAFETY: `mkp_hwdec_flush` initialized `out[..written]` and `written <= out.capacity()`.
        unsafe { out.set_len(written) };
        Ok(Some(meta))
    }

    pub fn close(session: u64) {
        // SAFETY: host C-ABI entry point registered by the MakepadOS runtime.
        let _ = unsafe { mkp_hwdec_close(session) };
    }
}

#[cfg(all(not(makepad_os), test))]
pub(crate) mod test_hook {
    use super::*;
    use std::cell::RefCell;

    pub(crate) trait TestHwDecHost {
        fn caps(&self) -> Option<HostHwDecCaps>;
        fn open(&mut self, codec: u32) -> Result<u64, i32>;
        fn decode(
            &mut self,
            session: u64,
            pkt: &[u8],
            pts_100ns: i64,
            out_cap: usize,
            out: &mut Vec<u8>,
        ) -> Result<Option<HostHwDecFrameMeta>, HostHwDecError>;
        fn flush(
            &mut self,
            session: u64,
            out_cap: usize,
            out: &mut Vec<u8>,
        ) -> Result<Option<HostHwDecFrameMeta>, HostHwDecError>;
        fn close(&mut self, session: u64);
    }

    thread_local! {
        static TEST_HOST: RefCell<Option<Box<dyn TestHwDecHost>>> = RefCell::new(None);
    }

    pub(crate) fn install(host: Option<Box<dyn TestHwDecHost>>) {
        TEST_HOST.with(|cell| *cell.borrow_mut() = host);
    }

    pub fn caps() -> Option<HostHwDecCaps> {
        TEST_HOST.with(|cell| cell.borrow().as_ref()?.caps())
    }

    pub fn open(codec: u32) -> Result<u64, i32> {
        TEST_HOST.with(|cell| cell.borrow_mut().as_deref_mut().ok_or(-19)?.open(codec))
    }

    pub fn decode(
        session: u64,
        pkt: &[u8],
        pts_100ns: i64,
        out: &mut Vec<u8>,
    ) -> Result<Option<HostHwDecFrameMeta>, HostHwDecError> {
        out.clear();
        let cap = out.capacity();
        TEST_HOST.with(|cell| {
            cell.borrow_mut()
                .as_deref_mut()
                .ok_or(HostHwDecError::Io(-19))?
                .decode(session, pkt, pts_100ns, cap, out)
        })
    }

    pub fn flush(
        session: u64,
        out: &mut Vec<u8>,
    ) -> Result<Option<HostHwDecFrameMeta>, HostHwDecError> {
        out.clear();
        let cap = out.capacity();
        TEST_HOST.with(|cell| {
            cell.borrow_mut()
                .as_deref_mut()
                .ok_or(HostHwDecError::Io(-19))?
                .flush(session, cap, out)
        })
    }

    pub fn close(session: u64) {
        TEST_HOST.with(|cell| {
            if let Some(h) = cell.borrow_mut().as_deref_mut() {
                h.close(session);
            }
        });
    }
}

#[cfg(all(not(makepad_os), not(test)))]
mod sys {
    use super::*;
    pub fn caps() -> Option<HostHwDecCaps> { None }
    pub fn open(_codec: u32) -> Result<u64, i32> { Err(-19) }
    pub fn decode(
        _session: u64,
        _pkt: &[u8],
        _pts_100ns: i64,
        _out: &mut Vec<u8>,
    ) -> Result<Option<HostHwDecFrameMeta>, HostHwDecError> {
        Err(HostHwDecError::from_errno(NO_DEVICE, &HostHwDecFrameMeta::default(), 0))
    }
    pub fn flush(
        _session: u64,
        _out: &mut Vec<u8>,
    ) -> Result<Option<HostHwDecFrameMeta>, HostHwDecError> {
        Err(HostHwDecError::from_errno(NO_DEVICE, &HostHwDecFrameMeta::default(), 0))
    }
    pub fn close(_session: u64) {}
}

#[cfg(all(not(makepad_os), test))]
use test_hook as sys;

pub fn caps() -> Option<HostHwDecCaps> {
    sys::caps()
}

pub fn supports(codec: StreamVideoCodec) -> bool {
    caps().is_some_and(|c| (c.codec_mask & codec_mask_bit(codec)) != 0)
}

/// Owned hardware decoder session wrapping the host C-ABI handle and closing it on drop.
pub struct HostHwDecSession {
    session_id: u64,
    name: String,
    last_nv12_bytes: usize,
}

impl HostHwDecSession {
    pub fn open(codec: StreamVideoCodec) -> Option<Self> {
        let c = caps()?;
        if (c.codec_mask & codec_mask_bit(codec)) == 0 {
            return None;
        }
        let session_id = sys::open(codec_code(codec)).ok()?;
        Some(Self {
            session_id,
            name: c.name,
            last_nv12_bytes: 0,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn last_nv12_bytes(&self) -> usize {
        self.last_nv12_bytes
    }

    pub fn decode(
        &mut self,
        pkt: &[u8],
        pts_100ns: i64,
        out: &mut Vec<u8>,
    ) -> Result<Option<HostHwDecFrameMeta>, HostHwDecError> {
        let res = sys::decode(self.session_id, pkt, pts_100ns, out);
        match &res {
            Ok(Some(meta)) => {
                self.last_nv12_bytes = self.last_nv12_bytes.max(meta.nv12_bytes as usize);
            }
            Err(HostHwDecError::BufferTooSmall { required_bytes }) => {
                self.last_nv12_bytes = self.last_nv12_bytes.max(*required_bytes);
            }
            _ => {}
        }
        res
    }

    pub fn flush(&mut self, out: &mut Vec<u8>) -> Result<Option<HostHwDecFrameMeta>, HostHwDecError> {
        let res = sys::flush(self.session_id, out);
        match &res {
            Ok(Some(meta)) => {
                self.last_nv12_bytes = self.last_nv12_bytes.max(meta.nv12_bytes as usize);
            }
            Err(HostHwDecError::BufferTooSmall { required_bytes }) => {
                self.last_nv12_bytes = self.last_nv12_bytes.max(*required_bytes);
            }
            _ => {}
        }
        res
    }
}

impl Drop for HostHwDecSession {
    fn drop(&mut self) {
        sys::close(self.session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_errno_names_the_room_a_picture_needs_an_oversized_unit_and_a_refused_stream() {
        let meta = HostHwDecFrameMeta { nv12_bytes: 115_200, ..Default::default() };
        assert_eq!(HostHwDecError::from_errno(-28, &meta, 65_536), HostHwDecError::BufferTooSmall { required_bytes: 115_200 });
        // Without a picture past the output's room, `-ENOSPC` is the bitstream outgrowing the hardware.
        assert_eq!(HostHwDecError::from_errno(-28, &HostHwDecFrameMeta::default(), 65_536), HostHwDecError::InputTooLarge);
        assert_eq!(HostHwDecError::from_errno(-28, &meta, 115_200), HostHwDecError::InputTooLarge);
        assert_eq!(HostHwDecError::from_errno(-95, &meta, 0), HostHwDecError::Unsupported);
        assert_eq!(HostHwDecError::from_errno(-19, &meta, 0), HostHwDecError::Io(-19));
        // A fault the hardware recovered from, a malformed or oversized unit: the next key picture decodes.
        for err in [HostHwDecError::Io(-5), HostHwDecError::Io(-22), HostHwDecError::Io(-11), HostHwDecError::InputTooLarge] {
            assert!(err.recoverable(), "{err:?}");
        }
        assert!(!HostHwDecError::Io(-19).recoverable() && !HostHwDecError::Unsupported.recoverable());
    }
}
