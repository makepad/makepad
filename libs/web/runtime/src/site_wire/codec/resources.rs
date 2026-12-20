#![forbid(unsafe_code)]
//! Native media is snapshotted under its lease. A host reference travels as metadata only.
use super::*;
use wt::{media::*, GpuCanvasBacking, GpuCanvasSurface};

use wt::gpu_surface::{SurfaceSlotId, SurfaceLeaseToken};

newtype!(wt::GpuSurfaceId);
fields!(SurfaceSlotId, surface_id, surface_incarnation, slot_index);
fields!(SurfaceLeaseToken, context_id, process_incarnation, slot, frame_seq, backing_alloc);

fn lease_token(input: &mut Decoder<'_>) -> Result<Option<SurfaceLeaseToken>> {
    let token = Option::<SurfaceLeaseToken>::get(input)?;
    if token.is_some_and(|t| [t.context_id, t.process_incarnation, t.slot.surface_id.0,
        t.slot.surface_incarnation, t.frame_seq, t.backing_alloc].contains(&0)) {
        return Err(invalid("invalid lease identity"));
    }
    Ok(token)
}

variants!(VideoRotation { 0 => Deg0, 1 => Deg90, 2 => Deg180, 3 => Deg270 });
variants!(VideoPixelLayout {
    0 => CpuNv12, 1 => CpuRgba8, 2 => GpuBiplanarNv12, 3 => GpuBiplanarP010, 4 => GpuExternalVideo,
});
variants!(VideoColorMatrix { 0 => Bt709, 1 => Bt601, 2 => Bt2020 });
variants!(VideoColorRange { 0 => Limited, 1 => Full });
variants!(VideoColorPrimaries { 0 => Bt709, 1 => Smpte170m, 2 => Bt470bg, 3 => Bt2020 });
variants!(VideoColorTransfer { 0 => Sdr, 1 => Pq, 2 => Hlg });
fields!(VideoOrientation, rotation, mirrored);
fields!(VideoColorSpace, matrix, range, primaries, transfer);

pub(super) fn check_pixels(width: u32, height: u32, rgba: bool, bytes: &[u8]) -> Result<()> {
    let area = u64::from(width) * u64::from(height);
    let len = if rgba { area.checked_mul(4) } else {
        let chroma = u64::from(width.div_ceil(2)) * u64::from(height.div_ceil(2)) * 2;
        area.checked_add(chroma)
    };
    if len == Some(bytes.len() as u64) { Ok(()) } else { Err(invalid("pixel dimensions")) }
}

fn pixels(out: &mut Vec<u8>, width: u32, height: u32, rgba: bool, data: &[u8]) -> Result<()> {
    check_pixels(width, height, rgba, data)?;
    data.len().put(out)?;
    out.extend_from_slice(data);
    Ok(())
}

impl Wire for GpuCanvasSurface {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        self.frame_id.put(out)?;
        self.lease_token().put(out)?;
        let readback;
        let (width, height, flip_y, data) = match &self.backing {
            GpuCanvasBacking::CpuRgba8 { pixels, flip_y } => (self.width, self.height, *flip_y, pixels.as_slice()),
            GpuCanvasBacking::SharedNative { .. } => {
                let (w, h, rgba) = self.lease.as_ref().and_then(|lease| lease.read_rgba8())
                    .ok_or_else(|| invalid("GPU canvas has no CPU readback"))?;
                readback = rgba;
                (w, h, false, readback.as_slice())
            }
        };
        width.put(out)?;
        height.put(out)?;
        flip_y.put(out)?;
        pixels(out, width, height, true, data)
    }

    fn get(input: &mut Decoder<'_>) -> Result<Self> {
        let frame_id = u64::get(input)?;
        let lease = lease_token(input)?.map(wt::GpuSurfaceLease::from_token);
        let (width, height) = Wire::get(input)?;
        let flip_y = bool::get(input)?;
        let data = bytes(input)?;
        check_pixels(width, height, true, data)?;
        Ok(Self { frame_id, width, height, backing: GpuCanvasBacking::CpuRgba8 { pixels: Arc::new(data.to_vec()), flip_y }, lease })
    }
}

/// Decoder pools can also use ordinary non-GPU FrameLease guards. Keep
/// transferable identity separate from the process-local decoder callback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoFramePacket {
    pub frame: VideoFrameSurface,
    pub lease_token: Option<SurfaceLeaseToken>,
}

impl Wire for VideoFrameSurface {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        put_video(self, None, out)
    }

    fn get(input: &mut Decoder<'_>) -> Result<Self> {
        let VideoFramePacket { mut frame, lease_token } = VideoFramePacket::get(input)?;
        frame.lease = lease_token.map(|t| FrameLease::new(Arc::new(wt::GpuSurfaceLease::from_token(t))));
        Ok(frame)
    }
}

// Tags 0 and 1 retain the inline NV12/RGBA boolean encoding.
const HOST_FRAME: u8 = 2;

fn put_video(frame: &VideoFrameSurface, token: Option<SurfaceLeaseToken>, out: &mut Vec<u8>) -> Result<()> {
    (frame.frame_id, frame.pts_ns, frame.duration_ns).put(out)?;
    token.put(out)?;
    frame.orientation.put(out)?;
    frame.color.put(out)?;
    let readback;
    let (w, h, rgba, data) = match &frame.backing {
        VideoFrameBacking::HostRef(id) => {
            if token.is_some() { return Err(invalid("host frame with lease token")); }
            (frame.width, frame.height, HOST_FRAME).put(out)?;
            return (frame.layout, *id).put(out);
        }
        VideoFrameBacking::CpuBytes(b) => (frame.width, frame.height, frame.layout == VideoPixelLayout::CpuRgba8, b.as_slice()),
        VideoFrameBacking::GpuHandle { .. } => {
            let (w, h, data) = frame.lease.as_ref().and_then(|lease| lease.read_rgba8())
                .ok_or_else(|| invalid("GPU video has no CPU readback"))?;
            readback = data;
            (w, h, true, readback.as_slice())
        }
    };
    (w, h, rgba).put(out)?;
    pixels(out, w, h, rgba, data)
}

impl Wire for VideoFramePacket {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        put_video(&self.frame, self.lease_token, out)
    }

    fn get(input: &mut Decoder<'_>) -> Result<Self> {
        let (frame_id, pts_ns, duration_ns) = Wire::get(input)?;
        let lease_token = lease_token(input)?;
        let orientation = Wire::get(input)?;
        let color = Wire::get(input)?;
        let (width, height, tag) = Wire::get(input)?;
        let (layout, backing) = match tag {
            0 | 1 => {
                let data = bytes(input)?;
                check_pixels(width, height, tag == 1, data)?;
                let layout = if tag == 1 { VideoPixelLayout::CpuRgba8 } else { VideoPixelLayout::CpuNv12 };
                (layout, VideoFrameBacking::CpuBytes(Arc::new(data.to_vec())))
            }
            HOST_FRAME if lease_token.is_none() => (VideoPixelLayout::get(input)?, VideoFrameBacking::HostRef(u64::get(input)?)),
            _ => return Err(invalid("video backing")),
        };
        let frame = VideoFrameSurface { frame_id, pts_ns, duration_ns, orientation, color, width, height, layout,
            backing, lease: None };
        Ok(Self { frame, lease_token })
    }
}

#[test]
fn host_frame_carries_only_metadata_and_rejects_unknown_backings() {
    let packet = VideoFramePacket {
        frame: VideoFrameSurface {
            frame_id: 17, pts_ns: -4, duration_ns: 20, width: 3840, height: 2160,
            orientation: VideoOrientation { rotation: VideoRotation::Deg90, mirrored: true },
            color: VideoColorSpace::BT709, layout: VideoPixelLayout::GpuBiplanarP010,
            backing: VideoFrameBacking::HostRef(u64::MAX), lease: None,
        },
        lease_token: None,
    };
    let mut bytes = encode_video_frame(&packet).unwrap();
    assert!(bytes.len() <= 64);
    let decoded = decode_video_frame(&bytes).unwrap();
    assert_eq!(decoded, packet);
    assert_eq!(decoded.frame.duration_ns, 20);
    assert_eq!(decoded.frame.layout, VideoPixelLayout::GpuBiplanarP010);
    assert!(matches!(decoded.frame.backing, VideoFrameBacking::HostRef(u64::MAX)));
    assert!(decoded.frame.lease.is_none());
    let layout = bytes.len() - 9;
    bytes[layout] = 255;
    assert!(decode_video_frame(&bytes).is_err());
    bytes[layout] = 0;
    bytes[layout - 1] = 255;
    assert!(decode_video_frame(&bytes).is_err());
}
