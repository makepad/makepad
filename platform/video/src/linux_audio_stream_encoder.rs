//! AAC-LC encoding through the installed GStreamer plugins.

use crate::linux_decoder::BUS_LOOK_NS;
use crate::linux_gst_sys::*;
use crate::VideoFileError;
use std::{ptr, time::Instant};

pub(super) struct Encoder {
    pipe: AppPipeline,
    channels: usize,
    rate: u32,
    frames: u64,
}

impl Encoder {
    pub fn new(rate: u32, channels: u32, bitrate: u32) -> Result<Self, VideoFileError> {
        let gst = LibGst::get().ok_or_else(|| VideoFileError::new("GStreamer runtime unavailable"))?;
        let encoder = ["avenc_aac", "fdkaacenc", "voaacenc"].into_iter().find(|name| gst.has_element(name))
            .ok_or_else(|| VideoFileError::new("no GStreamer AAC encoder installed"))?;
        let format = if cfg!(target_endian = "little") { "F32LE" } else { "F32BE" };
        // Keep the native input rate. The output caps insist on one raw access
        // unit per buffer and exclude encoders that offer only ADTS or HE-AAC.
        let launch = format!(
            "appsrc name=src format=time is-live=true block=true caps=\"audio/x-raw,format={format},\
             layout=interleaved,rate={rate},channels={channels}\" ! audioconvert ! \
             {encoder} bitrate={bitrate} ! aacparse ! appsink name=sink sync=false async=false \
             caps=\"audio/mpeg,mpegversion=4,stream-format=raw,profile=lc,rate={rate},channels={channels}\""
        );
        let pipe = AppPipeline::open(gst, &launch, true)?;
        Ok(Self { pipe, channels: channels as usize, rate, frames: 0 })
    }

    fn check(&self) -> Result<(), VideoFileError> {
        if let Some(text) = self.pipe.gst.bus_drain(self.pipe.bus, false) {
            return Err(VideoFileError::new(format!("AAC encoder: {text}")));
        }
        Ok(())
    }

    fn send(&mut self, pcm: &[f32]) -> Result<(), VideoFileError> {
        let gst = self.pipe.gst;
        let size = std::mem::size_of_val(pcm);
        let ns = |n: u64| u64::try_from(u128::from(n) * 1_000_000_000 / u128::from(self.rate))
            .map_err(|_| VideoFileError::new("AAC input timestamp overflow"));
        let start = ns(self.frames)?;
        self.frames += (pcm.len() / self.channels) as u64;
        let duration = ns(self.frames)? - start;
        // SAFETY: this new buffer is writable, the slice holds size initialized
        // native-endian bytes and appsrc takes ownership even on a flow error.
        let flow = unsafe {
            let buffer = (gst.gst_buffer_new_allocate)(ptr::null_mut(), size, ptr::null_mut());
            if buffer.is_null() { return Err(VideoFileError::new("AAC input allocation failed")); }
            if (gst.gst_buffer_fill)(buffer, 0, pcm.as_ptr().cast(), size) != size {
                (gst.gst_mini_object_unref)(buffer.cast());
                return Err(VideoFileError::new("could not fill AAC input buffer"));
            }
            let repr = buffer.cast::<GstBufferRepr>();
            (*repr).pts = start;
            (*repr).dts = GST_CLOCK_TIME_NONE;
            (*repr).duration = duration;
            (gst.gst_app_src_push_buffer)(self.pipe.appsrc, buffer)
        };
        if flow != GST_FLOW_OK {
            self.check()?;
            return Err(VideoFileError::new("AAC encoder refused PCM"));
        }
        Ok(())
    }

    fn pull(&self, wait: u64) -> Result<Option<Vec<u8>>, VideoFileError> {
        let gst = self.pipe.gst;
        // SAFETY: the owned sample keeps its borrowed buffer alive through
        // unmap. Copy only a nonempty mapped slice and release every reference.
        unsafe {
            let sample = (gst.gst_app_sink_try_pull_sample)(self.pipe.appsink, wait);
            if sample.is_null() { return Ok(None); }
            let buffer = (gst.gst_sample_get_buffer)(sample);
            let mut map = GstMapInfo::default();
            let mut packet = None;
            if !buffer.is_null() && (gst.gst_buffer_map)(buffer, &mut map, GST_MAP_READ) != 0 {
                if !map.data.is_null() && (1..=isize::MAX as usize).contains(&map.size) {
                    packet = Some(std::slice::from_raw_parts(map.data, map.size).to_vec());
                }
                (gst.gst_buffer_unmap)(buffer, &mut map);
            }
            (gst.gst_mini_object_unref)(sample.cast());
            if packet.is_none() { return Err(VideoFileError::new("invalid AAC output buffer")); }
            Ok(packet)
        }
    }

    pub fn fill(&mut self, pcm: Option<&[f32]>) -> Result<Vec<Vec<u8>>, VideoFileError> {
        let mut packets = Vec::new();
        self.check()?;
        if let Some(pcm) = pcm {
            for block in pcm.chunks(1024 * self.channels) {
                self.send(block)?;
                while let Some(packet) = self.pull(0)? { packets.push(packet); }
                self.check()?;
            }
        } else {
            let gst = self.pipe.gst;
            // SAFETY: AppPipeline owns the source and sink through this drain.
            if unsafe { (gst.gst_app_src_end_of_stream)(self.pipe.appsrc) } != GST_FLOW_OK {
                return Err(VideoFileError::new("AAC encoder refused end of stream"));
            }
            let mut progress = Instant::now();
            loop {
                let packet = self.pull(BUS_LOOK_NS)?;
                self.check()?;
                if let Some(packet) = packet {
                    packets.push(packet);
                    progress = Instant::now();
                // SAFETY: the sink is still owned and pull found no sample.
                } else if unsafe { (gst.gst_app_sink_is_eos)(self.pipe.appsink) } != 0 {
                    break;
                } else if progress.elapsed() >= CODEC_STALL {
                    return Err(VideoFileError::new("AAC encoder stalled while draining"));
                }
            }
        }
        Ok(packets)
    }
}
