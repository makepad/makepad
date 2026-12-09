#![forbid(unsafe_code)]

//! Deterministic binary wire codec for future out-of-process GPU sandboxing.
//! Proves that all core `GpuBackend` / `GpuDevice` operations serialize cleanly as plain
//! bytes with zero external dependencies.

use makepad_web_types::{
    CanvasSurfaceDesc, GpuBufferDesc, GpuBufferId, GpuBufferUsage, GpuCanvasBacking,
    GpuCanvasSurface, GpuError, GpuSurfaceId, GpuTextureFormat, Web3dApi,
};

const WIRE_MAGIC: [u8; 4] = *b"MP3D";
const WIRE_VERSION: u16 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GpuWireRequest {
    CreateDevice { origin: String, api: Web3dApi },
    DestroyOrigin { origin: String },
    CreateBuffer { desc: GpuBufferDesc },
    WriteBuffer { id: GpuBufferId, offset: u64, data: Vec<u8> },
    ReadBuffer { id: GpuBufferId, offset: u64, len: u64 },
    CopyBuffer { src: GpuBufferId, src_off: u64, dst: GpuBufferId, dst_off: u64, len: u64 },
    ClearBuffer { id: GpuBufferId, offset: u64, len: u64 },
    CreateCanvasSurface { desc: CanvasSurfaceDesc },
    PresentCanvas { id: GpuSurfaceId },
    SignalFence { fence_id: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GpuWireResponse {
    Ok,
    BufferId(GpuBufferId),
    SurfaceId(GpuSurfaceId),
    Bytes(Vec<u8>),
    Presented(GpuCanvasSurface),
    Error(GpuError),
}

fn push_u16(out: &mut Vec<u8>, v: u16) { out.extend_from_slice(&v.to_le_bytes()); }
fn push_u32(out: &mut Vec<u8>, v: u32) { out.extend_from_slice(&v.to_le_bytes()); }
fn push_u64(out: &mut Vec<u8>, v: u64) { out.extend_from_slice(&v.to_le_bytes()); }
fn push_bytes(out: &mut Vec<u8>, b: &[u8]) {
    push_u32(out, b.len() as u32);
    out.extend_from_slice(b);
}
fn push_str(out: &mut Vec<u8>, s: &str) { push_bytes(out, s.as_bytes()); }

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Result<Self, GpuError> {
        if buf.len() < 6 || buf[0..4] != WIRE_MAGIC {
            return Err(GpuError::Validation("invalid GPU wire frame magic".into()));
        }
        let ver = u16::from_le_bytes([buf[4], buf[5]]);
        if ver != WIRE_VERSION {
            return Err(GpuError::Validation(format!("unsupported GPU wire version {ver}")));
        }
        Ok(Self { buf, pos: 6 })
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], GpuError> {
        let end = self.pos.checked_add(n).ok_or_else(|| GpuError::Validation("wire overflow".into()))?;
        let slice = self.buf.get(self.pos..end).ok_or_else(|| GpuError::Validation("wire truncated".into()))?;
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, GpuError> { Ok(self.take(1)?[0]) }
    fn u32(&mut self) -> Result<u32, GpuError> { Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap())) }
    fn u64(&mut self) -> Result<u64, GpuError> { Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap())) }
    fn bytes(&mut self) -> Result<Vec<u8>, GpuError> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }
    fn string(&mut self) -> Result<String, GpuError> {
        let b = self.bytes()?;
        String::from_utf8(b).map_err(|_| GpuError::Validation("invalid UTF-8 in GPU wire frame".into()))
    }
}

fn encode_api(api: Web3dApi) -> u8 {
    match api { Web3dApi::WebGl1 => 1, Web3dApi::WebGl2 => 2, Web3dApi::WebGpu => 3 }
}
fn decode_api(v: u8) -> Result<Web3dApi, GpuError> {
    match v {
        1 => Ok(Web3dApi::WebGl1),
        2 => Ok(Web3dApi::WebGl2),
        3 => Ok(Web3dApi::WebGpu),
        _ => Err(GpuError::Validation("invalid Web3dApi tag".into())),
    }
}

pub fn encode_request(req: &GpuWireRequest) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&WIRE_MAGIC);
    push_u16(&mut out, WIRE_VERSION);
    match req {
        GpuWireRequest::CreateDevice { origin, api } => {
            out.push(1);
            push_str(&mut out, origin);
            out.push(encode_api(*api));
        }
        GpuWireRequest::DestroyOrigin { origin } => {
            out.push(2);
            push_str(&mut out, origin);
        }
        GpuWireRequest::CreateBuffer { desc } => {
            out.push(3);
            push_u64(&mut out, desc.size);
            push_u32(&mut out, desc.usage.0);
            match &desc.label {
                Some(l) => { out.push(1); push_str(&mut out, l); }
                None => out.push(0),
            }
        }
        GpuWireRequest::WriteBuffer { id, offset, data } => {
            out.push(4);
            push_u64(&mut out, id.0);
            push_u64(&mut out, *offset);
            push_bytes(&mut out, data);
        }
        GpuWireRequest::ReadBuffer { id, offset, len } => {
            out.push(5);
            push_u64(&mut out, id.0);
            push_u64(&mut out, *offset);
            push_u64(&mut out, *len);
        }
        GpuWireRequest::CopyBuffer { src, src_off, dst, dst_off, len } => {
            out.push(6);
            push_u64(&mut out, src.0);
            push_u64(&mut out, *src_off);
            push_u64(&mut out, dst.0);
            push_u64(&mut out, *dst_off);
            push_u64(&mut out, *len);
        }
        GpuWireRequest::ClearBuffer { id, offset, len } => {
            out.push(7);
            push_u64(&mut out, id.0);
            push_u64(&mut out, *offset);
            push_u64(&mut out, *len);
        }
        GpuWireRequest::CreateCanvasSurface { desc } => {
            out.push(8);
            push_u32(&mut out, desc.width);
            push_u32(&mut out, desc.height);
            out.push(if desc.format == GpuTextureFormat::Rgba8Unorm { 1 } else { 0 });
            let flags = (desc.alpha as u8)
                | ((desc.depth as u8) << 1)
                | ((desc.stencil as u8) << 2)
                | ((desc.antialias as u8) << 3)
                | ((desc.premultiplied_alpha as u8) << 4)
                | ((desc.preserve_drawing_buffer as u8) << 5);
            out.push(flags);
        }
        GpuWireRequest::PresentCanvas { id } => {
            out.push(9);
            push_u64(&mut out, id.0);
        }
        GpuWireRequest::SignalFence { fence_id } => {
            out.push(10);
            push_u64(&mut out, *fence_id);
        }
    }
    out
}

pub fn decode_request(bytes: &[u8]) -> Result<GpuWireRequest, GpuError> {
    let mut r = Reader::new(bytes)?;
    match r.u8()? {
        1 => Ok(GpuWireRequest::CreateDevice { origin: r.string()?, api: decode_api(r.u8()?)? }),
        2 => Ok(GpuWireRequest::DestroyOrigin { origin: r.string()? }),
        3 => {
            let size = r.u64()?;
            let usage = GpuBufferUsage(r.u32()?);
            let label = if r.u8()? != 0 { Some(r.string()?) } else { None };
            Ok(GpuWireRequest::CreateBuffer { desc: GpuBufferDesc { size, usage, label } })
        }
        4 => Ok(GpuWireRequest::WriteBuffer { id: GpuBufferId(r.u64()?), offset: r.u64()?, data: r.bytes()? }),
        5 => Ok(GpuWireRequest::ReadBuffer { id: GpuBufferId(r.u64()?), offset: r.u64()?, len: r.u64()? }),
        6 => Ok(GpuWireRequest::CopyBuffer {
            src: GpuBufferId(r.u64()?), src_off: r.u64()?,
            dst: GpuBufferId(r.u64()?), dst_off: r.u64()?, len: r.u64()?,
        }),
        7 => Ok(GpuWireRequest::ClearBuffer { id: GpuBufferId(r.u64()?), offset: r.u64()?, len: r.u64()? }),
        8 => {
            let width = r.u32()?;
            let height = r.u32()?;
            let format = if r.u8()? == 1 { GpuTextureFormat::Rgba8Unorm } else { GpuTextureFormat::Bgra8Unorm };
            let flags = r.u8()?;
            Ok(GpuWireRequest::CreateCanvasSurface {
                desc: CanvasSurfaceDesc {
                    width, height, format,
                    alpha: flags & 1 != 0,
                    depth: flags & 2 != 0,
                    stencil: flags & 4 != 0,
                    antialias: flags & 8 != 0,
                    premultiplied_alpha: flags & 16 != 0,
                    preserve_drawing_buffer: flags & 32 != 0,
                },
            })
        }
        9 => Ok(GpuWireRequest::PresentCanvas { id: GpuSurfaceId(r.u64()?) }),
        10 => Ok(GpuWireRequest::SignalFence { fence_id: r.u64()? }),
        tag => Err(GpuError::Validation(format!("unknown GPU wire request tag {tag}"))),
    }
}

pub fn encode_response(resp: &GpuWireResponse) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&WIRE_MAGIC);
    push_u16(&mut out, WIRE_VERSION);
    match resp {
        GpuWireResponse::Ok => out.push(0),
        GpuWireResponse::BufferId(id) => { out.push(1); push_u64(&mut out, id.0); }
        GpuWireResponse::SurfaceId(id) => { out.push(2); push_u64(&mut out, id.0); }
        GpuWireResponse::Bytes(b) => { out.push(3); push_bytes(&mut out, b); }
        GpuWireResponse::Presented(s) => {
            out.push(4);
            push_u64(&mut out, s.frame_id);
            push_u32(&mut out, s.width);
            push_u32(&mut out, s.height);
            match &s.backing {
                GpuCanvasBacking::SharedNative { handle, flip_y } => {
                    out.push(0);
                    push_u64(&mut out, *handle);
                    out.push(*flip_y as u8);
                }
                GpuCanvasBacking::CpuRgba8 { pixels, flip_y } => {
                    out.push(1);
                    push_bytes(&mut out, pixels);
                    out.push(*flip_y as u8);
                }
            }
        }
        GpuWireResponse::Error(err) => {
            out.push(5);
            let (kind, msg) = match err {
                GpuError::ContextLost(m) => (0u8, m),
                GpuError::OutOfMemory(m) => (1, m),
                GpuError::QuotaExceeded(m) => (2, m),
                GpuError::Validation(m) => (3, m),
                GpuError::ShaderCompile(m) => (4, m),
                GpuError::Unsupported(m) => (5, m),
            };
            out.push(kind);
            push_str(&mut out, msg);
        }
    }
    out
}

pub fn decode_response(bytes: &[u8]) -> Result<GpuWireResponse, GpuError> {
    let mut r = Reader::new(bytes)?;
    match r.u8()? {
        0 => Ok(GpuWireResponse::Ok),
        1 => Ok(GpuWireResponse::BufferId(GpuBufferId(r.u64()?))),
        2 => Ok(GpuWireResponse::SurfaceId(GpuSurfaceId(r.u64()?))),
        3 => Ok(GpuWireResponse::Bytes(r.bytes()?)),
        4 => {
            let frame_id = r.u64()?;
            let width = r.u32()?;
            let height = r.u32()?;
            let backing = match r.u8()? {
                0 => GpuCanvasBacking::SharedNative { handle: r.u64()?, flip_y: r.u8()? != 0 },
                1 => GpuCanvasBacking::CpuRgba8 { pixels: std::sync::Arc::new(r.bytes()?), flip_y: r.u8()? != 0 },
                _ => return Err(GpuError::Validation("invalid canvas backing tag".into())),
            };
            Ok(GpuWireResponse::Presented(GpuCanvasSurface {
                frame_id, width, height, backing, lease: None,
            }))
        }
        5 => {
            let kind = r.u8()?;
            let msg = r.string()?;
            let err = match kind {
                0 => GpuError::ContextLost(msg),
                1 => GpuError::OutOfMemory(msg),
                2 => GpuError::QuotaExceeded(msg),
                3 => GpuError::Validation(msg),
                4 => GpuError::ShaderCompile(msg),
                _ => GpuError::Unsupported(msg),
            };
            Ok(GpuWireResponse::Error(err))
        }
        tag => Err(GpuError::Validation(format!("unknown GPU wire response tag {tag}"))),
    }
}
