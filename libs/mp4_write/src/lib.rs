//! Write a fragmented MP4 into caller-owned buffers. Track indices are zero-based,
//! and decode times are in the individual track's ticks.

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrackKind {
    /// H.264, 4-byte length-prefixed samples. `avcc` is the AVCDecoderConfigurationRecord.
    Avc { width: u16, height: u16, avcc: Vec<u8> },
    /// Little-endian, interleaved integer PCM. One sample is one frame.
    Pcm { channels: u16, bits: u8 },
    /// AAC with an AudioSpecificConfig and encoder delay in frames.
    Aac { channels: u16, config: Vec<u8>, bitrate_bps: u32, priming: u32 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackSpec {
    pub kind: TrackKind,
    pub timescale: u32,
    pub enabled: bool,
    pub alternate_group: u16,
}

#[derive(Debug, PartialEq, Eq)]
pub enum WriteError {
    NoTracks,
    BadTrack(usize),
    TimeWentBack { track: usize },
    EmptySample,
    NotUniform,
    TooLarge,
}

fn word(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn words(out: &mut Vec<u8>, values: &[u32]) {
    for &value in values {
        word(out, value);
    }
}

fn begin(out: &mut Vec<u8>, kind: &[u8; 4]) -> usize {
    let start = out.len();
    word(out, 0);
    out.extend_from_slice(kind);
    start
}

fn begin_full(out: &mut Vec<u8>, kind: &[u8; 4], version_flags: u32) -> usize {
    let start = begin(out, kind);
    word(out, version_flags);
    start
}

fn end(out: &mut [u8], start: usize) -> Result<(), WriteError> {
    let size = u32::try_from(out.len() - start).map_err(|_| WriteError::TooLarge)?;
    out[start..start + 4].copy_from_slice(&size.to_be_bytes());
    Ok(())
}

fn full_words(out: &mut Vec<u8>, kind: &[u8; 4], version_flags: u32, fields: &[u32]) -> Result<(), WriteError> {
    let start = begin_full(out, kind, version_flags);
    words(out, fields);
    end(out, start)
}

const IDENTITY: [u32; 9] = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x40000000];

// MPEG-4 descriptors allow four 7-bit groups for the payload length. Reserve
// all four so an enclosing descriptor can be sized after writing its children.
fn descriptor(out: &mut Vec<u8>, tag: u8) -> usize {
    out.push(tag);
    let length_at = out.len();
    word(out, 0);
    length_at
}

fn end_descriptor(out: &mut [u8], length_at: usize) -> Result<(), WriteError> {
    let size = out.len() - (length_at + 4);
    if size > 0x0fff_ffff {
        return Err(WriteError::TooLarge);
    }
    for (byte, shift) in out[length_at..length_at + 4].iter_mut().zip([21, 14, 7, 0]) {
        *byte = ((size >> shift) & 0x7f) as u8 | if shift == 0 { 0 } else { 0x80 };
    }
    Ok(())
}

fn write_esds(out: &mut Vec<u8>, id: u16, config: &[u8], bitrate: u32) -> Result<(), WriteError> {
    let esds = begin_full(out, b"esds", 0);
    let es = descriptor(out, 3);
    out.extend_from_slice(&id.to_be_bytes());
    out.push(0); // ES flags
    let decoder = descriptor(out, 4);
    out.extend_from_slice(&[0x40, 0x15, 0, 0, 0]); // MPEG-4 Audio, AudioStream, bufferSizeDB
    words(out, &[bitrate, bitrate]);
    let specific = descriptor(out, 5);
    out.extend_from_slice(config);
    end_descriptor(out, specific)?;
    end_descriptor(out, decoder)?;
    out.extend_from_slice(&[6, 1, 2]); // SLConfigDescriptor, predefined 2
    end_descriptor(out, es)?;
    end(out, esds)
}

fn audio_fields(out: &mut Vec<u8>, channels: u16, bits: u8, rate: u32) {
    words(out, &[0, 0]);
    out.extend_from_slice(&channels.to_be_bytes());
    out.extend_from_slice(&u16::from(bits).to_be_bytes());
    words(out, &[0, rate << 16]);
}

fn sample_entry(out: &mut Vec<u8>, id: u32, spec: &TrackSpec) -> Result<(), WriteError> {
    let kind = match spec.kind {
        TrackKind::Avc { .. } => b"avc1",
        TrackKind::Aac { .. } => b"mp4a",
        TrackKind::Pcm { .. } => b"ipcm",
    };
    let entry = begin(out, kind);
    words(out, &[0, 1]); // six reserved bytes, data_reference_index 1
    match &spec.kind {
        TrackKind::Avc { width, height, avcc } => {
            words(out, &[0; 4]);
            out.extend_from_slice(&width.to_be_bytes());
            out.extend_from_slice(&height.to_be_bytes());
            words(out, &[0x0048_0000, 0x0048_0000, 0]); // 72 dpi
            out.extend_from_slice(&1u16.to_be_bytes()); // frame count
            out.extend_from_slice(&[0; 32]); // compressor name
            words(out, &[0x0018_ffff]); // depth 24, predefined -1
            let config = begin(out, b"avcC");
            out.extend_from_slice(avcc);
            end(out, config)?;
        }
        TrackKind::Aac { channels, config, bitrate_bps, .. } => {
            audio_fields(out, *channels, 16, spec.timescale);
            let es_id = u16::try_from(id).map_err(|_| WriteError::TooLarge)?;
            write_esds(out, es_id, config, *bitrate_bps)?;
        }
        TrackKind::Pcm { channels, bits } => {
            audio_fields(out, *channels, *bits, spec.timescale);
            let pcm = begin_full(out, b"pcmC", 0);
            out.extend_from_slice(&[1, *bits]); // little endian, sample size in bits
            end(out, pcm)?;
            let layout = begin_full(out, b"chnl", 0);
            out.push(1); // channel-structured stream
            if *channels <= 2 {
                out.push(*channels as u8); // defined layout 1 = mono, 2 = stereo
                out.extend_from_slice(&0u64.to_be_bytes()); // no omitted channels
            } else {
                out.push(0); // individual speaker positions, unspecified
                for _ in 0..*channels {
                    out.push(127);
                }
            }
            end(out, layout)?;
        }
    }
    end(out, entry)
}

fn write_trak(out: &mut Vec<u8>, id: u32, spec: &TrackSpec) -> Result<(), WriteError> {
    let trak = begin(out, b"trak");
    let (width, height, sound) = match spec.kind {
        TrackKind::Avc { width, height, .. } => (width, height, false),
        _ => (0, 0, true),
    };
    let tkhd = begin_full(out, b"tkhd", if spec.enabled { 7 } else { 0 });
    words(out, &[0, 0, id, 0, 0, 0, 0]);
    word(out, u32::from(spec.alternate_group)); // layer 0, alternate group
    word(out, if sound { 0x0100_0000 } else { 0 }); // volume, reserved
    words(out, &IDENTITY);
    words(out, &[u32::from(width) << 16, u32::from(height) << 16]);
    end(out, tkhd)?;
    if let TrackKind::Aac { priming, .. } = spec.kind {
        let edts = begin(out, b"edts");
        full_words(out, b"elst", 0, &[1, 0, priming, 0x0001_0000])?;
        end(out, edts)?;
    }
    let mdia = begin(out, b"mdia");
    full_words(out, b"mdhd", 0, &[0, 0, spec.timescale, 0, 0x55c4_0000])?; // language und
    let hdlr = begin_full(out, b"hdlr", 0);
    word(out, 0);
    out.extend_from_slice(if sound { b"soun" } else { b"vide" });
    words(out, &[0; 3]);
    out.push(0); // empty, NUL-terminated name
    end(out, hdlr)?;

    let minf = begin(out, b"minf");
    if sound {
        full_words(out, b"smhd", 0, &[0])?;
    } else {
        full_words(out, b"vmhd", 1, &[0, 0])?;
    }
    let dinf = begin(out, b"dinf");
    let dref = begin_full(out, b"dref", 0);
    word(out, 1);
    full_words(out, b"url ", 1, &[])?;
    end(out, dref)?;
    end(out, dinf)?;

    let stbl = begin(out, b"stbl");
    let stsd = begin_full(out, b"stsd", 0);
    word(out, 1);
    sample_entry(out, id, spec)?;
    end(out, stsd)?;
    if matches!(spec.kind, TrackKind::Aac { .. }) {
        let sgpd = begin_full(out, b"sgpd", 1 << 24);
        out.extend_from_slice(b"roll");
        words(out, &[2, 1]); // 2-byte descriptions, one entry
        out.extend_from_slice(&(-1i16).to_be_bytes());
        end(out, sgpd)?;
    }
    full_words(out, b"stts", 0, &[0])?;
    full_words(out, b"stsc", 0, &[0])?;
    full_words(out, b"stsz", 0, &[0, 0])?;
    full_words(out, b"stco", 0, &[0])?;
    end(out, stbl)?;
    end(out, minf)?;
    end(out, mdia)?;
    end(out, trak)
}

fn initialization(specs: &[TrackSpec]) -> Result<Vec<u8>, WriteError> {
    let next_id = u32::try_from(specs.len()).ok().and_then(|n| n.checked_add(1)).ok_or(WriteError::TooLarge)?;
    let mut out = Vec::new();
    let ftyp = begin(&mut out, b"ftyp");
    out.extend_from_slice(b"mp42\0\0\0\0mp42iso6isomavc1");
    end(&mut out, ftyp)?;
    let moov = begin(&mut out, b"moov");
    let mvhd = begin_full(&mut out, b"mvhd", 0);
    words(&mut out, &[0, 0, 1000, 0, 0x0001_0000, 0x0100_0000, 0, 0]);
    words(&mut out, &IDENTITY);
    words(&mut out, &[0; 6]);
    word(&mut out, next_id);
    end(&mut out, mvhd)?;
    for (i, spec) in specs.iter().enumerate() {
        let valid = match &spec.kind {
            TrackKind::Avc { width, height, avcc } => *width > 0 && *height > 0 && !avcc.is_empty(),
            TrackKind::Pcm { channels, bits } => *channels > 0 && *bits > 0 && spec.timescale <= u32::from(u16::MAX),
            TrackKind::Aac { channels, config, priming, .. } =>
                *channels > 0 && !config.is_empty() && *priming <= i32::MAX as u32 && spec.timescale <= u32::from(u16::MAX),
        };
        if !valid || spec.timescale == 0 {
            return Err(WriteError::BadTrack(i));
        }
        write_trak(&mut out, i as u32 + 1, spec)?;
    }
    let mvex = begin(&mut out, b"mvex");
    for id in 1..next_id {
        full_words(&mut out, b"trex", 0, &[id, 1, 0, 0, 0])?;
    }
    end(&mut out, mvex)?;
    end(&mut out, moov)?;
    Ok(out)
}

#[derive(Clone, Copy)]
struct Uniform {
    count: u32,
    size: u32,
}

struct Sample {
    time: u64,
    size: u32,
}

#[derive(Default)]
struct Track {
    clock: u64,
    has_roll_group: bool,
    payload: Vec<u8>,
    listed: Vec<Sample>,
    uniform: Option<Uniform>,
    // Position in the caller's buffer, filled once the moof and mdat header sizes are known.
    data_offset_at: usize,
}

impl Track {
    fn first_time(&self) -> Option<u64> {
        match self.uniform {
            Some(_) => Some(self.clock),
            None => self.listed.first().map(|s| s.time),
        }
    }

    fn samples(&self) -> usize {
        self.uniform.map_or(self.listed.len(), |run| run.count as usize)
    }

    fn clear(&mut self) {
        self.payload.clear();
        self.listed.clear();
        self.uniform = None;
    }

    fn write_traf(&mut self, index: usize, until: u64, out: &mut Vec<u8>) -> Result<(), WriteError> {
        let backward = || WriteError::TimeWentBack { track: index };
        if until < self.clock {
            return Err(backward());
        }
        let Some(first) = self.first_time() else { return Ok(()) };
        let traf = begin(out, b"traf");
        let id = index as u32 + 1;
        const SYNC: u32 = 0x0200_0000;
        if let Some(run) = self.uniform {
            if until - first < u64::from(run.count) {
                return Err(backward());
            }
            full_words(out, b"tfhd", 0x020038, &[id, 1, run.size, SYNC])?;
        } else {
            full_words(out, b"tfhd", 0x020020, &[id, SYNC])?;
        }
        let tfdt = begin_full(out, b"tfdt", 1 << 24);
        out.extend_from_slice(&first.to_be_bytes());
        end(out, tfdt)?;
        let trun = begin_full(out, b"trun", if self.uniform.is_some() { 1 } else { 0x301 });
        let sample_count = self.samples() as u32;
        word(out, sample_count);
        self.data_offset_at = out.len();
        word(out, 0);
        for (i, sample) in self.listed.iter().enumerate() {
            let next = self.listed.get(i + 1).map_or(until, |s| s.time);
            if next <= sample.time {
                return Err(backward());
            }
            let duration = u32::try_from(next - sample.time).map_err(|_| WriteError::TooLarge)?;
            words(out, &[duration, sample.size]);
        }
        end(out, trun)?;
        if self.has_roll_group {
            let sbgp = begin_full(out, b"sbgp", 0);
            out.extend_from_slice(b"roll");
            words(out, &[1, sample_count, 1]); // all samples use the first roll description
            end(out, sbgp)?;
        }
        end(out, traf)
    }
}

pub struct FragmentWriter {
    init: Vec<u8>,
    tracks: Vec<Track>,
    sequence: u32,
    finished: Vec<(u64, u64)>, // (moof offset, track 0's first decode time)
}

impl FragmentWriter {
    pub fn new(tracks: Vec<TrackSpec>) -> Result<Self, WriteError> {
        if tracks.is_empty() {
            return Err(WriteError::NoTracks);
        }
        let init = initialization(&tracks)?;
        let tracks = tracks.into_iter().map(|spec| Track {
            has_roll_group: matches!(spec.kind, TrackKind::Aac { .. }),
            ..Track::default()
        }).collect();
        Ok(Self { init, tracks, sequence: 0, finished: Vec::new() })
    }

    /// Append the ftyp and moov boxes.
    pub fn init(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.init);
    }

    /// Append one sample with an explicit decode time in track ticks.
    pub fn push(&mut self, track: usize, data: &[u8], time: u64) -> Result<(), WriteError> {
        let t = self.tracks.get_mut(track).ok_or(WriteError::BadTrack(track))?;
        if t.uniform.is_some() {
            return Err(WriteError::NotUniform);
        }
        if time < t.clock || t.listed.last().is_some_and(|s| time <= s.time) {
            return Err(WriteError::TimeWentBack { track });
        }
        if data.is_empty() {
            return Err(WriteError::EmptySample);
        }
        let size = u32::try_from(data.len()).map_err(|_| WriteError::TooLarge)?;
        if t.listed.len() == u32::MAX as usize {
            return Err(WriteError::TooLarge);
        }
        t.payload.extend_from_slice(data);
        t.listed.push(Sample { time, size });
        Ok(())
    }

    /// Append equally sized samples lasting one tick each, starting at the track clock
    /// or immediately after its preceding uniform samples in this fragment.
    pub fn push_uniform(&mut self, track: usize, data: &[u8], count: u32) -> Result<(), WriteError> {
        let t = self.tracks.get_mut(track).ok_or(WriteError::BadTrack(track))?;
        if !t.listed.is_empty() {
            return Err(WriteError::NotUniform);
        }
        if count == 0 || data.is_empty() {
            return Err(WriteError::EmptySample);
        }
        if data.len() % count as usize != 0 {
            return Err(WriteError::NotUniform);
        }
        let size = u32::try_from(data.len() / count as usize).map_err(|_| WriteError::TooLarge)?;
        let run = t.uniform.unwrap_or(Uniform { count: 0, size });
        if run.size != size {
            return Err(WriteError::NotUniform);
        }
        let count = run.count.checked_add(count).ok_or(WriteError::TooLarge)?;
        t.clock.checked_add(u64::from(count)).ok_or(WriteError::TooLarge)?;
        t.payload.extend_from_slice(data);
        t.uniform = Some(Uniform { count, size });
        Ok(())
    }

    /// Total payload bytes in the open fragment.
    pub fn open_bytes(&self) -> usize {
        self.tracks.iter().map(|t| t.payload.len()).sum()
    }

    pub fn open_samples(&self, track: usize) -> usize {
        self.tracks.get(track).map_or(0, Track::samples)
    }

    /// Append moof and mdat at file offset `at`, advancing every track to its end time.
    /// On error both the output and the open fragment can be used for a retry.
    pub fn finish_fragment(&mut self, at: u64, ends: &[u64], out: &mut Vec<u8>) -> Result<(), WriteError> {
        if ends.len() != self.tracks.len() {
            return Err(WriteError::BadTrack(ends.len().min(self.tracks.len())));
        }
        let sequence = self.sequence.checked_add(1).ok_or(WriteError::TooLarge)?;
        let first = self.tracks[0].first_time();
        if first.is_some() {
            let count = self.finished.len().checked_add(1).ok_or(WriteError::TooLarge)?;
            mfra_size(count)?;
        }
        let start = out.len();
        if let Err(error) = self.append_fragment(at, ends, sequence, out) {
            out.truncate(start);
            return Err(error);
        }
        if let Some(time) = first {
            self.finished.push((at, time));
        }
        for (track, &until) in self.tracks.iter_mut().zip(ends) {
            track.clock = until;
            track.clear();
        }
        self.sequence = sequence;
        Ok(())
    }

    fn append_fragment(&mut self, at: u64, ends: &[u64], sequence: u32, out: &mut Vec<u8>) -> Result<(), WriteError> {
        let moof = begin(out, b"moof");
        full_words(out, b"mfhd", 0, &[sequence])?;
        for (i, (track, &until)) in self.tracks.iter_mut().zip(ends).enumerate() {
            track.write_traf(i, until, out)?;
        }
        end(out, moof)?;
        let bytes = self.open_bytes();
        let header = if bytes > (u32::MAX - 8) as usize { 16 } else { 8 };
        let mdat_size = bytes.checked_add(header).ok_or(WriteError::TooLarge)?;
        let fragment_size = (out.len() - moof).checked_add(mdat_size).ok_or(WriteError::TooLarge)?;
        at.checked_add(fragment_size as u64).ok_or(WriteError::TooLarge)?;
        let mut offset = out.len() - moof + header;
        for track in &self.tracks {
            if !track.payload.is_empty() {
                let relative = i32::try_from(offset).map_err(|_| WriteError::TooLarge)?;
                out[track.data_offset_at..track.data_offset_at + 4].copy_from_slice(&relative.to_be_bytes());
                offset += track.payload.len(); // bounded by fragment_size
            }
        }
        out.try_reserve(mdat_size).map_err(|_| WriteError::TooLarge)?;
        word(out, if header == 16 { 1 } else { mdat_size as u32 });
        out.extend_from_slice(b"mdat");
        if header == 16 {
            out.extend_from_slice(&(mdat_size as u64).to_be_bytes());
        }
        for track in &self.tracks {
            out.extend_from_slice(&track.payload);
        }
        Ok(())
    }

    /// Discard the open samples, keeping the last finished clocks and buffer capacities.
    pub fn discard_fragment(&mut self) {
        for track in &mut self.tracks {
            track.clear();
        }
    }

    /// Append an mfra for the finished fragments whose moof starts below `limit`.
    pub fn random_access(&self, limit: u64, out: &mut Vec<u8>) {
        let entries = self.finished.iter().filter(|&&(at, _)| at < limit);
        let size = mfra_size(entries.clone().count()).expect("finished entries fit in mfra");
        write_mfra(1, entries.map(|&(at, time)| (time, at)), size, out);
    }
}

// mfra header (8), tfra with one-byte traf/trun/sample numbers (24 + 19n), mfro (16).
fn mfra_size(count: usize) -> Result<u32, WriteError> {
    u32::try_from(count).ok()
        .and_then(|n| n.checked_mul(19))
        .and_then(|n| n.checked_add(48))
        .ok_or(WriteError::TooLarge)
}

fn write_mfra(track_id: u32, entries: impl Iterator<Item = (u64, u64)>, size: u32, out: &mut Vec<u8>) {
    word(out, size);
    out.extend_from_slice(b"mfra");
    word(out, size - 24);
    out.extend_from_slice(b"tfra");
    words(out, &[1 << 24, track_id, 0, (size - 48) / 19]);
    for (time, at) in entries {
        out.extend_from_slice(&time.to_be_bytes());
        out.extend_from_slice(&at.to_be_bytes());
        out.extend_from_slice(&[1, 1, 1]);
    }
    word(out, 16);
    out.extend_from_slice(b"mfro");
    words(out, &[0, size]);
}

/// Append an mfra using (track decode time, moof file offset) pairs from a scan.
///
/// # Panics
/// The entries must fit in a single 32-bit mfra (`48 + 19 * entries.len()` bytes).
pub fn random_access(track_id: u32, entries: &[(u64, u64)], out: &mut Vec<u8>) {
    let size = mfra_size(entries.len()).expect("entries exceed the 32-bit mfra size");
    write_mfra(track_id, entries.iter().copied(), size, out);
}
