//! CPU NV12 to VP8/VP9 frames or AV1 temporal units using installed GStreamer
//! encoders. Prefer an accelerator and preserve every packet across drains.

use crate::linux_gst_sys::*;
use crate::stream_encoder::{EncodedPacket, EncoderCaps, StreamEncoderOs, StreamTile, StreamTuning, StreamVideoCodec, VideoStreamEncoderOptions};
use crate::{GpuCompletion, GpuPicture, SurfaceHandle, VideoFileError};
use std::collections::VecDeque;
use std::time::Instant;

pub(crate) struct LinuxStreamEncoder {
    io: Option<AppPipeline>,
    codec: PacketCodec,
    options: VideoStreamEncoderOptions,
    layout: Nv12Layout,
    element: &'static str,
    pending: VecDeque<i64>,
    next_ns: u64,
    restart: bool,
}

impl LinuxStreamEncoder {
    pub fn open_packet(options: &VideoStreamEncoderOptions, tile: StreamTile, codec: PacketCodec) -> Result<Self, VideoFileError> {
        if tile.x0 != 0 || tile.y0 != 0 || tile.engine != 0 || tile.source_height != options.height
            || options.full_chroma || options.constrained_baseline {
            return Err(VideoFileError::new("VP8, VP9 and AV1 encoders take whole NV12 pictures only"));
        }
        let gst = LibGst::get().ok_or_else(|| VideoFileError::new("GStreamer unavailable"))?;
        let layout = Nv12Layout::for_size(gst, options.width, options.height)?;
        let (io, element) = Self::pipeline(options, layout, codec)?;
        Ok(Self {
            io: Some(io), codec, options: *options, layout, element,
            pending: VecDeque::new(), next_ns: 0, restart: false,
        })
    }

    fn pipeline(options: &VideoStreamEncoderOptions, layout: Nv12Layout, codec: PacketCodec) -> Result<(AppPipeline, &'static str), VideoFileError> {
        let gst = LibGst::get().ok_or_else(|| VideoFileError::new("GStreamer unavailable"))?;
        let (encoders, output): (&[&'static str], _) = match codec {
            PacketCodec::Vp8 => (&["vp8enc"], "video/x-vp8"),
            PacketCodec::Stream(StreamVideoCodec::Vp9) => (&["vavp9enc", "vp9enc"], "vp9parse ! video/x-vp9,alignment=super-frame"),
            PacketCodec::Stream(StreamVideoCodec::Av1) => (&["nvav1enc", "vaav1enc", "av1enc"], "av1parse ! video/x-av1,stream-format=obu-stream,alignment=tu"),
            _ => return Err(VideoFileError::new("unsupported GStreamer packet format")),
        };
        let mut errors = Vec::new();
        let kbps = options.bitrate_kbps;
        let (w, h, fps) = (options.width, options.height, options.fps);
        for &element in encoders {
            if !gst.has_element(element) { continue; }
            let mut settings = match element {
                "vp8enc" | "vp9enc" => format!("deadline=1 lag-in-frames=0 target-bitrate={}", kbps.saturating_mul(1000)),
                "av1enc" => format!("cpu-used=8 target-bitrate={kbps}"),
                _ => format!("bitrate={kbps}"),
            };
            if options.keyint != 0 {
                let property = match element {
                    "vp8enc" | "vp9enc" | "av1enc" => "keyframe-max-dist",
                    "nvav1enc" => "gop-size",
                    _ => "key-int-max",
                };
                settings.push_str(&format!(" {property}={}", options.keyint));
            }
            let launch = format!("appsrc name=src is-live=true block=true max-bytes={} format=time \
                caps=\"video/x-raw,format=NV12,width={w},height={h},framerate={fps}/1,colorimetry=bt709\" ! \
                videoconvert ! {element} name=enc {settings} ! {output} ! appsink name=sink async=false sync=false wait-on-eos=false",
                layout.size(h));
            match AppPipeline::open(gst, &launch, true) {
                Ok(io) => return Ok((io, element)),
                Err(e) => errors.push(format!("{element}: {e}")),
            }
        }
        Err(VideoFileError::new(format!("no {codec:?} encoder opened ({})", errors.join(", "))))
    }

    fn collect(&mut self, drain: bool, out: &mut Vec<EncodedPacket>) -> Result<(), VideoFileError> {
        let Some(io) = self.io.as_ref() else { return Ok(()) };
        let gst = io.gst;
        let mut last_packet = Instant::now();
        let wait = drain || self.codec == PacketCodec::Vp8;
        let wait_ns = if wait { crate::linux_decoder::BUS_LOOK_NS } else { 0 };
        loop {
            if !drain && self.pending.is_empty() { return Ok(()); }
            if let Some(text) = gst.bus_drain(io.bus, false) {
                return Err(VideoFileError::new(format!("{}: {text}", self.element)));
            }
            // SAFETY: the owned pipeline holds the sink. Each sample remains
            // referenced until its mapped packet has been copied and unmapped.
            unsafe {
                let sample = (gst.gst_app_sink_try_pull_sample)(io.appsink, wait_ns);
                if sample.is_null() {
                    if !wait { return Ok(()); }
                    if (gst.gst_app_sink_is_eos)(io.appsink) != 0 {
                        if self.pending.is_empty() { return Ok(()); }
                        return Err(VideoFileError::new(format!("{} ended with {} missing packets", self.element, self.pending.len())));
                    }
                    if last_packet.elapsed() >= CODEC_STALL {
                        return Err(VideoFileError::new(format!("{} stalled while draining", self.element)));
                    }
                    continue;
                }
                let buffer = (gst.gst_sample_get_buffer)(sample);
                let mut map = GstMapInfo::default();
                if buffer.is_null() || (gst.gst_buffer_map)(buffer, &mut map, GST_MAP_READ) == 0 {
                    (gst.gst_mini_object_unref)(sample);
                    return Err(VideoFileError::new("could not map encoded packet"));
                }
                let data = if map.size == 0 || map.data.is_null() { Vec::new() } else {
                    std::slice::from_raw_parts(map.data, map.size).to_vec()
                };
                const GST_BUFFER_FLAG_DELTA_UNIT: u32 = 1 << 13;
                let is_key = (*(buffer as *const GstBufferRepr)).mini.flags & GST_BUFFER_FLAG_DELTA_UNIT == 0;
                (gst.gst_buffer_unmap)(buffer, &mut map);
                (gst.gst_mini_object_unref)(sample);
                if data.is_empty() { return Err(VideoFileError::new("empty encoded packet")); }
                // The parser emits one temporal unit per display frame, grouping
                // hidden alt-reference pictures with the frame that shows them.
                let pts_100ns = self.pending.pop_front().ok_or_else(|| VideoFileError::new("unexpected encoded packet"))?;
                out.push(EncodedPacket { data, pts_100ns, is_key });
                last_packet = Instant::now();
            }
        }
    }
}

impl StreamEncoderOs for LinuxStreamEncoder {
    fn caps() -> EncoderCaps {
        EncoderCaps { engines: 1, tiles: false, full_chroma: false, hevc: false }
    }

    fn open(options: &VideoStreamEncoderOptions, tile: StreamTile, _: StreamTuning) -> Result<Self, VideoFileError> {
        Self::open_packet(options, tile, options.codec.into())
    }

    fn encode_surface(&mut self, _: &SurfaceHandle, _: StreamTile, _: &GpuCompletion, _: i64) -> Result<Vec<EncodedPacket>, VideoFileError> {
        Err(VideoFileError::new("this encoder takes NV12 pictures, not texture handles"))
    }

    fn encode_picture(&mut self, picture: &GpuPicture, pts_100ns: i64) -> Result<Vec<EncodedPacket>, VideoFileError> {
        self.encode_nv12(&picture.nv12, pts_100ns)
    }

    fn encode_nv12(&mut self, bytes: &[u8], pts_100ns: i64) -> Result<Vec<EncodedPacket>, VideoFileError> {
        let duration = (1_000_000_000 / u64::from(self.options.fps)).max(1);
        // Starting a fresh sequence guarantees an independently decodable
        // access unit even when the previous encoder has delayed output.
        let mut out = if self.restart { self.flush()? } else { Vec::new() };
        if self.io.is_none() {
            let (io, element) = Self::pipeline(&self.options, self.layout, self.codec)?;
            self.io = Some(io);
            self.element = element;
        }
        let io = self.io.as_ref().unwrap();
        // SAFETY: the layout and the two live references belong to this
        // pipeline. The backend copies all bytes before returning.
        unsafe {
            self.layout.push(io.gst, io.appsrc, io.bus, [self.options.width, self.options.height],
                bytes, self.next_ns, duration)?;
        }
        self.pending.push_back(pts_100ns);
        self.next_ns += duration;
        self.collect(false, &mut out)?;
        Ok(out)
    }

    fn flush(&mut self) -> Result<Vec<EncodedPacket>, VideoFileError> {
        let mut out = Vec::new();
        // Every VP8 push has already delivered its packet. Keep the sequence
        // alive across a caller's drain unless it requested a fresh key.
        if self.codec == PacketCodec::Vp8 && self.pending.is_empty() && !self.restart { return Ok(out); }
        self.restart = false;
        if let Some(io) = self.io.as_ref() {
            if self.next_ns > 0 {
                // SAFETY: the source belongs to the live pipeline until after drain.
                if unsafe { (io.gst.gst_app_src_end_of_stream)(io.appsrc) } != GST_FLOW_OK {
                    return Err(VideoFileError::new("encoder refused end of stream"));
                }
                self.collect(true, &mut out)?;
            }
            self.io = None;
            self.next_ns = 0;
        }
        Ok(out)
    }

    fn in_flight(&self) -> usize { self.pending.len() }

    fn set_bitrate_kbps(&mut self, kbps: u32) {
        if self.options.bitrate_kbps == kbps { return; }
        self.options.bitrate_kbps = kbps;
        let Some(io) = self.io.as_ref() else { return };
        // The VPx encoders allow live rate changes. Restarting on every
        // congestion update would turn most of the stream into keyframes.
        if matches!(self.element, "vp8enc" | "vp9enc") {
            let gst = io.gst;
            // SAFETY: the lookup returns a new reference to our own element.
            unsafe {
                let enc = (gst.gst_bin_get_by_name)(io.pipeline, c"enc".as_ptr());
                if !enc.is_null() {
                    let updated = gst.set_uint_in_range(enc, "target-bitrate", kbps.saturating_mul(1000));
                    (gst.gst_object_unref)(enc);
                    if updated.is_some() { return; }
                }
            }
        }
        self.restart = true;
    }

    fn request_keyframe(&mut self) { self.restart |= self.next_ns != 0; }

    fn description(&self) -> String { format!("GStreamer {}", self.element) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{VideoStreamDecoder, VideoStreamEncoder};

    #[test]
    fn packet_encoders_produce_independent_keys_and_preserve_pts() {
        for codec in [StreamVideoCodec::Vp9, StreamVideoCodec::Av1] {
            let options = VideoStreamEncoderOptions { codec, width: 320, height: 240, ..Default::default() };
            let result = VideoStreamEncoder::new(options);
            let backend = LibGst::get().unwrap();
            let software = if codec == StreamVideoCodec::Vp9 { "vp9enc" } else { "av1enc" };
            if result.is_err() && !backend.has_element(software) {
                assert!(!VideoStreamEncoder::encodes(options));
                continue;
            }
            let mut encoder = result.unwrap();
            assert!(VideoStreamEncoder::encodes(options));
            eprintln!("{codec:?} encoder: {}", encoder.description());
            let mut packets = Vec::new();
            for i in 0..3 {
                if i == 2 { encoder.request_keyframe(); }
                let mut frame = vec![128; 320 * 240 * 3 / 2];
                frame[..320 * 240].fill(32 + 64 * i);
                packets.extend(encoder.push_frame_nv12(&frame, i64::from(i) * 333333 - 7).unwrap());
            }
            packets.extend(encoder.flush().unwrap());
            assert_eq!(encoder.in_flight(), 0);
            assert!(encoder.flush().unwrap().is_empty());
            assert_eq!(packets.len(), 3);
            for (i, packet) in packets.iter().enumerate() {
                assert_eq!(packet.pts_100ns, i as i64 * 333333 - 7);
                if i == 1 { continue; }
                assert!(packet.is_key);
                let mut decoder = VideoStreamDecoder::new(codec).unwrap();
                let mut decoded = decoder.push_packet(&packet.data, 8).unwrap();
                decoder.flush_into(&mut decoded).unwrap();
                assert_eq!(decoded.len(), 1);
                assert!(decoded[0].nv12[20].abs_diff(32 + 64 * i as u8) < 3);
            }
        }
    }
}
