use super::{
    aac_setup, be_u16, be_u32, be_u64, child, children, first_sample_entry, first_valid, full_box,
    need, parse_box_header, take, track_dimensions, track_orientation, video_codec, whole_box,
    AacTrack, Mp4Error, Mp4Index, Sample, TrackOrientation, TrackSample, HNS_PER_SECOND,
    MAX_MOOV_BYTES, MAX_SAMPLES,
};
use std::collections::HashMap;

/// Largest `moof` read whole (a parse guard against hostile sizes, not a recording limit: a
/// half-second fragment of 4K60 video has a moof under 1 KB). Media payloads are skipped.
pub const MAX_MOOF_BYTES: u64 = 16 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FragmentSample {
    pub size: u32,
    pub duration: u32,
    pub cts: i32,
    pub sync: bool,
}

/// A trun's contiguous samples, starting at a file offset and a decode time in track ticks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    pub offset: u64,
    pub time: u64,
    pub count: u32,
    /// First entry in the track's samples. Uniform runs have no entries.
    pub listed: Option<usize>,
    pub size: u32,
    pub duration: u32,
    /// Every sample's sync bit in a uniform run. False for listed runs.
    pub sync: bool,
}

/// Integer PCM as `ipcm` with `pcmC` describes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcmFormat {
    pub rate: u32,
    pub channels: u16,
    pub bits: u8,
    pub little_endian: bool,
}

/// A stretch of PCM that is contiguous in the file and in time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcmRun {
    pub offset: u64,
    pub bytes: u64,
    /// Start time in track ticks.
    pub time: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FragmentTrack {
    pub id: u32,
    pub handler: [u8; 4],
    pub timescale: u32,
    pub enabled: bool,
    /// The whole sample description box, including its header.
    pub stsd: Vec<u8>,
    /// Track dimensions in pixels.
    pub width: u32,
    pub height: u32,
    pub orientation: TrackOrientation,
    pub runs: Vec<Run>,
    pub samples: Vec<FragmentSample>,
    /// Decode time after the last sample, in track ticks.
    pub end_time: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SampleAt {
    pub run: usize,
    pub nth: u32,
    pub offset: u64,
    pub size: u32,
    pub time: u64,
    pub duration: u32,
    pub sync: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Defaults {
    duration: u32,
    size: u32,
    flags: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Fragments {
    pub tracks: Vec<FragmentTrack>,
    /// File offset and first video decode time (track ticks) of each moof.
    pub moofs: Vec<(u64, u64)>,
    end: u64,
    // Counts listed samples expanded from first-sample flags alone (no per-sample input bytes).
    expanded_defaults: usize,
    // Track ID to track index and the defaults supplied by its trex.
    defaults: HashMap<u32, (usize, Defaults)>,
}

fn required<'a>(boxes: &[([u8; 4], &'a [u8])], kind: &[u8; 4], name: &'static str) -> Result<&'a [u8], Mp4Error> {
    child(boxes, kind).ok_or(Mp4Error::Missing(name))
}

fn init_track(trak: &[u8]) -> Result<FragmentTrack, Mp4Error> {
    let boxes = children(trak)?;
    let tkhd = required(&boxes, b"tkhd", "tkhd")?;
    let (version, body) = full_box(tkhd, "tkhd")?;
    let id_at = match version {
        0 => 8,
        1 => 16,
        _ => return Err(Mp4Error::Malformed("tkhd version")),
    };
    need(body, id_at, 4, "tkhd track ID")?;
    let id = be_u32(body, id_at);
    let (width, height) = track_dimensions(Some(tkhd))?;
    let orientation = track_orientation(Some(tkhd))?;
    let mdia = children(required(&boxes, b"mdia", "mdia")?)?;
    let (version, mdhd) = full_box(required(&mdia, b"mdhd", "mdhd")?, "mdhd")?;
    let scale_at = match version {
        0 => 8,
        1 => 16,
        _ => return Err(Mp4Error::Malformed("mdhd version")),
    };
    need(mdhd, scale_at, 4, "mdhd timescale")?;
    let timescale = be_u32(mdhd, scale_at);
    if timescale == 0 {
        return Err(Mp4Error::Malformed("mdhd timescale"));
    }
    let (_, hdlr) = full_box(required(&mdia, b"hdlr", "hdlr")?, "hdlr")?;
    need(hdlr, 4, 4, "hdlr handler")?;
    let minf = children(required(&mdia, b"minf", "minf")?)?;
    let stbl = children(required(&minf, b"stbl", "stbl")?)?;
    let stsd = whole_box(b"stsd", required(&stbl, b"stsd", "stsd")?);
    Ok(FragmentTrack {
        id, handler: [hdlr[4], hdlr[5], hdlr[6], hdlr[7]], timescale,
        enabled: tkhd[3] & 1 != 0, stsd, width, height, orientation, ..Default::default()
    })
}

fn word(data: &mut &[u8], what: &'static str) -> Result<u32, Mp4Error> {
    Ok(be_u32(take(data, 4, what)?, 0))
}

fn defaulted_word(data: &mut &[u8], present: bool, default: u32, what: &'static str) -> Result<u32, Mp4Error> {
    if present { word(data, what) } else { Ok(default) }
}

fn add(a: u64, b: u64, what: &'static str) -> Result<u64, Mp4Error> {
    a.checked_add(b).ok_or(Mp4Error::Malformed(what))
}

impl Fragments {
    /// Start with the moov payload and the file offset immediately after that box.
    pub fn new(moov: &[u8], first: u64) -> Result<Self, Mp4Error> {
        if moov.len() as u64 > MAX_MOOV_BYTES {
            return Err(Mp4Error::TooLarge);
        }
        let boxes = children(moov)?;
        let mvex = children(required(&boxes, b"mvex", "mvex")?)?;
        let mut trex = HashMap::new();
        for (_, payload) in mvex.iter().filter(|(kind, _)| kind == b"trex") {
            let (_, data) = full_box(payload, "trex")?;
            need(data, 0, 20, "trex defaults")?;
            let values = Defaults { duration: be_u32(data, 8), size: be_u32(data, 12), flags: be_u32(data, 16) };
            if trex.insert(be_u32(data, 0), values).is_some() {
                return Err(Mp4Error::Malformed("duplicate trex"));
            }
        }
        let mut tracks = Vec::new();
        let mut defaults = HashMap::new();
        for (_, trak) in boxes.iter().filter(|(kind, _)| kind == b"trak") {
            let track = init_track(trak)?;
            let values = trex.get(&track.id).ok_or(Mp4Error::Missing("trex"))?;
            if defaults.insert(track.id, (tracks.len(), *values)).is_some() {
                return Err(Mp4Error::Malformed("duplicate track ID"));
            }
            tracks.push(track);
        }
        Ok(Self { tracks, defaults, expanded_defaults: 0, moofs: Vec::new(), end: first })
    }

    pub fn end(&self) -> u64 {
        self.end
    }

    /// Index whole fragments whose sample data are below the exclusive byte limit.
    pub fn extend(&mut self, limit: u64, read: &mut dyn FnMut(u64, usize) -> Result<Vec<u8>, String>) -> Result<usize, Mp4Error> {
        if limit < self.end {
            return Err(Mp4Error::Malformed("limit before indexed end"));
        }
        let before = self.moofs.len();
        while limit - self.end >= 8 {
            let left = limit - self.end;
            let pos = self.end;
            let len = left.min(16) as usize;
            let head = read(pos, len).map_err(|_| Mp4Error::Malformed("read box header"))?;
            if head.len() != len {
                return Err(Mp4Error::Malformed("short box header read"));
            }
            if be_u32(&head, 0) == 1 && left < 16 {
                break; // Only part of the extended header has arrived.
            }
            let header = parse_box_header(&head, pos)?;
            let Some(size) = header.size else { break };
            let end = add(pos, size, "box size")?;
            if end > limit {
                break;
            }
            if &header.kind == b"moof" {
                if size > MAX_MOOF_BYTES {
                    return Err(Mp4Error::TooLarge);
                }
                let bytes = read(pos, size as usize).map_err(|_| Mp4Error::Malformed("read moof"))?;
                if bytes.len() != size as usize {
                    return Err(Mp4Error::Malformed("short moof read"));
                }
                if !self.adopt_moof(&bytes[header.header_len as usize..], pos, limit)? {
                    break;
                }
            }
            self.end = end;
        }
        Ok(self.moofs.len() - before)
    }

    fn adopt_moof(&mut self, moof: &[u8], pos: u64, limit: u64) -> Result<bool, Mp4Error> {
        let mut pending = HashMap::<usize, Pending>::new();
        let mut expanded_defaults = self.expanded_defaults;
        let mut previous_data_end = pos;
        let mut video_time = None;
        for (_, traf) in children(moof)?.into_iter().filter(|(kind, _)| kind == b"traf") {
            let boxes = children(traf)?;
            let tfhd = required(&boxes, b"tfhd", "tfhd")?;
            let (version, mut body) = full_box(tfhd, "tfhd")?;
            if version != 0 {
                return Err(Mp4Error::Malformed("tfhd version"));
            }
            let flags = be_u32(tfhd, 0);
            let id = word(&mut body, "tfhd track ID")?;
            let &(index, mut defaults) = self.defaults.get(&id).ok_or(Mp4Error::Malformed("tfhd track ID"))?;
            let track = self.tracks.get(index).ok_or(Mp4Error::Malformed("tfhd track ID"))?;
            let base = if flags & 1 != 0 {
                be_u64(take(&mut body, 8, "tfhd base data offset")?, 0)
            } else if flags & 0x020000 != 0 {
                pos
            } else {
                previous_data_end
            };
            if flags & 2 != 0 { word(&mut body, "tfhd sample description index")?; }
            if flags & 8 != 0 { defaults.duration = word(&mut body, "tfhd duration")?; }
            if flags & 16 != 0 { defaults.size = word(&mut body, "tfhd size")?; }
            if flags & 32 != 0 { defaults.flags = word(&mut body, "tfhd flags")?; }

            let delta = pending.entry(index).or_insert_with(|| Pending {
                end_time: track.end_time, committed: track.samples.len(), ..Default::default()
            });
            if let Some(tfdt) = child(&boxes, b"tfdt") {
                let (version, mut data) = full_box(tfdt, "tfdt")?;
                let start = match version {
                    0 => u64::from(word(&mut data, "tfdt time")?),
                    1 => be_u64(take(&mut data, 8, "tfdt time")?, 0),
                    _ => return Err(Mp4Error::Malformed("tfdt version")),
                };
                if start < delta.end_time {
                    return Err(Mp4Error::Malformed("fragment time went back"));
                }
                delta.end_time = start;
            }
            if &track.handler == b"vide" {
                video_time.get_or_insert(delta.end_time);
            }
            let mut offset = base;
            let mut data_end = None::<u64>;
            for (_, trun) in boxes.into_iter().filter(|(kind, _)| kind == b"trun") {
                offset = delta.read_run(trun, defaults, base, offset, limit, &mut expanded_defaults)?;
                if offset > limit {
                    return Ok(false);
                }
                data_end = Some(data_end.unwrap_or(0).max(offset));
            }
            previous_data_end = data_end.unwrap_or(base);
        }
        let time = video_time.unwrap_or_else(|| self.tracks.iter().find(|t| &t.handler == b"vide").map_or(0, |t| t.end_time));
        for (index, delta) in pending {
            let track = &mut self.tracks[index];
            track.runs.extend(delta.runs);
            track.samples.extend(delta.samples);
            track.end_time = delta.end_time;
        }
        self.expanded_defaults = expanded_defaults;
        self.moofs.push((pos, time));
        Ok(true)
    }

    /// The first video track that indexes, in decode order.
    pub fn video_index(&self) -> Result<Mp4Index, Mp4Error> {
        Ok(self.indexed_video(true)?.0)
    }

    /// The timescale of the track `video_index` uses and its first presentation time in
    /// that track's ticks: what `video_index` subtracts to start at zero.
    pub fn video_origin(&self) -> Result<(u32, i64), Mp4Error> {
        let (index, origin) = self.indexed_video(false)?;
        Ok((index.timescale, i64::try_from(origin).map_err(|_| Mp4Error::Malformed("fragment timestamp"))?))
    }

    fn indexed_video(&self, collect_samples: bool) -> Result<(Mp4Index, i128), Mp4Error> {
        first_valid(self.tracks.iter().filter(|t| &t.handler == b"vide").map(|t| t.index(collect_samples)))
    }
}

// Scratch for one track in one moof, including any earlier traf for that track.
#[derive(Default)]
struct Pending {
    committed: usize,
    end_time: u64,
    runs: Vec<Run>,
    samples: Vec<FragmentSample>,
}

impl Pending {
    fn read_run(
        &mut self, trun: &[u8], defaults: Defaults, base: u64, previous: u64,
        limit: u64, expanded_defaults: &mut usize,
    ) -> Result<u64, Mp4Error> {
        let (version, mut data) = full_box(trun, "trun")?;
        if version > 1 {
            return Err(Mp4Error::Malformed("trun version"));
        }
        let flags = be_u32(trun, 0) & 0xffffff;
        let count = word(&mut data, "trun count")?;
        let offset = if flags & 1 != 0 {
            let relative = word(&mut data, "trun data offset")? as i32;
            base.checked_add_signed(i64::from(relative)).ok_or(Mp4Error::Malformed("trun data offset"))?
        } else {
            previous
        };
        let first_flags = if flags & 4 != 0 { Some(word(&mut data, "trun first sample flags")?) } else { None };
        let fields = flags & 0xf00;
        if first_flags.is_some() && fields & 0x400 != 0 {
            return Err(Mp4Error::Malformed("conflicting trun sample flags"));
        }
        let entry_len = fields.count_ones() as usize * 4;
        let entries = (count as usize).checked_mul(entry_len).ok_or(Mp4Error::TooLarge)?;
        need(data, 0, entries, "trun entries")?;
        let mut run = Run {
            offset, time: self.end_time, count, listed: None, size: defaults.size,
            duration: defaults.duration, sync: defaults.flags & 0x10000 == 0,
        };
        if fields == 0 {
            // The product of two u32 values fits in u64.
            let end = add(offset, u64::from(count) * u64::from(defaults.size), "trun byte extent")?;
            if end > limit { return Ok(end); }
            if first_flags.is_none() {
                self.end_time = add(run.time, u64::from(count) * u64::from(defaults.duration), "trun time extent")?;
                self.runs.push(run);
                return Ok(end);
            }
            // No entry bytes bound this listed run. Apply the existing expansion guard
            // across all such runs, even if a file spreads them over many tracks or moofs.
            *expanded_defaults = expanded_defaults.checked_add(count as usize).ok_or(Mp4Error::TooLarge)?;
            if *expanded_defaults > MAX_SAMPLES { return Err(Mp4Error::TooLarge); }
        }

        let first = self.committed.checked_add(self.samples.len()).ok_or(Mp4Error::TooLarge)?;
        first.checked_add(count as usize).ok_or(Mp4Error::TooLarge)?;
        run.listed = Some(first);
        run.sync = false;
        self.samples.try_reserve(count as usize).map_err(|_| Mp4Error::TooLarge)?;
        let mut end = offset;
        for nth in 0..count {
            let duration = defaulted_word(&mut data, fields & 0x100 != 0, defaults.duration, "trun duration")?;
            let size = defaulted_word(&mut data, fields & 0x200 != 0, defaults.size, "trun size")?;
            let default_flags = if nth == 0 { first_flags.unwrap_or(defaults.flags) } else { defaults.flags };
            let flags = defaulted_word(&mut data, fields & 0x400 != 0, default_flags, "trun flags")?;
            let raw = defaulted_word(&mut data, fields & 0x800 != 0, 0, "trun composition offset")?;
            let cts = if version == 1 { raw as i32 } else {
                i32::try_from(raw).map_err(|_| Mp4Error::Malformed("trun composition offset"))?
            };
            end = add(end, u64::from(size), "trun byte extent")?;
            self.end_time = add(self.end_time, u64::from(duration), "trun time extent")?;
            self.samples.push(FragmentSample { size, duration, cts, sync: flags & 0x10000 == 0 });
        }
        self.runs.push(run);
        Ok(end)
    }
}

impl Run {
    fn uniform_position(&self, time: u64) -> Option<(u32, u64)> {
        if self.listed.is_some() { return None; }
        let nth = u32::try_from(time.checked_sub(self.time)?.checked_div(u64::from(self.duration))?).ok()?;
        if nth >= self.count { return None; }
        Some((nth, self.offset.checked_add(u64::from(nth) * u64::from(self.size))?))
    }
}

impl FragmentTrack {
    fn entry(&self, run: &Run, nth: u32) -> Option<FragmentSample> {
        if nth >= run.count { return None; }
        match run.listed {
            Some(first) => self.samples.get(first.checked_add(nth as usize)?).copied(),
            None => Some(FragmentSample { size: run.size, duration: run.duration, cts: 0, sync: run.sync }),
        }
    }

    fn at(&self, index: usize, nth: u32, offset: u64, time: u64) -> Option<SampleAt> {
        let sample = self.entry(self.runs.get(index)?, nth)?;
        Some(SampleAt { run: index, nth, offset, time, size: sample.size, duration: sample.duration, sync: sample.sync })
    }

    fn run_at(&self, time: u64) -> Option<(usize, &Run)> {
        if time >= self.end_time { return None; }
        let index = self.runs.partition_point(|r| r.time <= time).checked_sub(1)?;
        Some((index, &self.runs[index]))
    }

    /// Sample spanning this decode time. Gaps and the end of the track give None.
    pub fn sample_at(&self, time: u64) -> Option<SampleAt> {
        let (index, run) = self.run_at(time)?;
        if run.listed.is_none() {
            let (nth, offset) = run.uniform_position(time)?;
            let start = run.time.checked_add(u64::from(nth) * u64::from(run.duration))?;
            return self.at(index, nth, offset, start);
        }
        let (mut pos, mut start) = (run.offset, run.time);
        for nth in 0..run.count {
            let at = self.at(index, nth, pos, start)?;
            start = start.checked_add(u64::from(at.duration))?;
            if time < start { return Some(at); }
            pos = pos.checked_add(u64::from(at.size))?;
        }
        None
    }

    /// Next sample in decode order, including across run boundaries and time gaps.
    pub fn next(&self, at: &SampleAt) -> Option<SampleAt> {
        let run = self.runs.get(at.run)?;
        if at.nth >= run.count { return None; }
        let nth = at.nth.checked_add(1)?;
        if nth < run.count {
            return self.at(at.run, nth, at.offset.checked_add(u64::from(at.size))?, at.time.checked_add(u64::from(at.duration))?);
        }
        let (index, run) = self.runs.iter().enumerate().skip(at.run.checked_add(1)?).find(|(_, r)| r.count != 0)?;
        self.at(index, 0, run.offset, run.time)
    }

    /// File offset, samples left, sample size and sync bit at a time in a uniform run.
    pub fn uniform_at(&self, time: u64) -> Option<(u64, u32, u32, bool)> {
        let (_, run) = self.run_at(time)?;
        let (nth, offset) = run.uniform_position(time)?;
        Some((offset, run.count - nth, run.size, run.sync))
    }

    fn sample_count(&self) -> Result<usize, Mp4Error> {
        let count = self.runs.iter().try_fold(0usize, |n, r| n.checked_add(r.count as usize)).ok_or(Mp4Error::TooLarge)?;
        if count > MAX_SAMPLES { return Err(Mp4Error::TooLarge); }
        Ok(count)
    }

    /// The track's AAC setup and its samples as a flat track gives them; None if not `mp4a`.
    pub fn aac(&self) -> Result<Option<AacTrack>, Mp4Error> {
        if &self.handler != b"soun" { return Ok(None); }
        let Some(mut aac) = aac_setup(&self.stsd, self.timescale)? else { return Ok(None) };
        aac.samples.try_reserve_exact(self.sample_count()?).map_err(|_| Mp4Error::TooLarge)?;
        for run in &self.runs {
            let mut offset = run.offset;
            for nth in 0..run.count {
                let entry = self.entry(run, nth).ok_or(Mp4Error::Malformed("trun samples"))?;
                aac.samples.push(TrackSample {
                    offset, size: entry.size, duration: entry.duration, cts: entry.cts, sync: entry.sync,
                });
                offset = add(offset, u64::from(entry.size), "trun byte extent")?;
            }
        }
        Ok(Some(aac))
    }

    /// The track's PCM format and runs; None if not `ipcm`. A run is one `trun`: a uniform
    /// run is `count * size` bytes, a listed run the sum of its sizes.
    pub fn pcm(&self) -> Result<Option<(PcmFormat, Vec<PcmRun>)>, Mp4Error> {
        if &self.handler != b"soun" { return Ok(None); }
        let (kind, entry) = first_sample_entry(self.stsd.get(8..).ok_or(Mp4Error::Malformed("stsd"))?)?;
        if &kind != b"ipcm" { return Ok(None); }
        need(entry, 0, 28, "ipcm")?;
        let channels = be_u16(entry, 16);
        let rate = be_u32(entry, 24) >> 16;
        let ext = children(&entry[28..])?;
        let (version, pcm) = full_box(child(&ext, b"pcmC").ok_or(Mp4Error::Malformed("missing pcmC"))?, "pcmC")?;
        need(pcm, 0, 2, "pcmC")?;
        let bits = pcm[1];
        if version != 0 || !matches!(bits, 16 | 24 | 32) || channels == 0 || rate == 0 || self.timescale == 0 {
            return Err(Mp4Error::Malformed("ipcm format"));
        }
        let format = PcmFormat { rate, channels, bits, little_endian: pcm[0] & 1 != 0 };
        let frame_bytes = u64::from(channels) * u64::from(bits / 8);
        let mut runs = Vec::with_capacity(self.runs.len());
        // Scale ticks by the sample rate so sub-tick frame durations compare exactly.
        let mut previous_end = 0u128;
        for run in &self.runs {
            let (bytes, ticks) = if let Some(first) = run.listed {
                let listed = self.samples.get(first..).and_then(|s| s.get(..run.count as usize))
                    .ok_or(Mp4Error::Malformed("trun samples"))?;
                // At most u32::MAX entries, each size and duration a u32.
                listed.iter().fold((0u64, 0u64), |(bytes, ticks), s| {
                    (bytes + u64::from(s.size), ticks + u64::from(s.duration))
                })
            } else {
                (u64::from(run.count) * u64::from(run.size), u64::from(run.count) * u64::from(run.duration))
            };
            if bytes % frame_bytes != 0 { return Err(Mp4Error::Malformed("partial PCM frame")); }
            let start = u128::from(run.time) * u128::from(rate);
            if start < previous_end { return Err(Mp4Error::Malformed("overlapping PCM runs")); }
            let frames = bytes / frame_bytes;
            previous_end = start + (u128::from(frames) * u128::from(self.timescale)).max(u128::from(ticks) * u128::from(rate));
            add(run.offset, bytes, "trun byte extent")?;
            runs.push(PcmRun { offset: run.offset, bytes, time: run.time });
        }
        Ok(Some((format, runs)))
    }

    fn index(&self, collect_samples: bool) -> Result<(Mp4Index, i128), Mp4Error> {
        let (codec, width, height) = video_codec(self.stsd.get(8..), (self.width, self.height))?;
        let count = self.sample_count()?;
        let hns = |ticks: i128| {
            let scaled = (ticks * i128::from(HNS_PER_SECOND)).checked_div(i128::from(self.timescale)).ok_or(Mp4Error::Malformed("timescale"))?;
            i64::try_from(scaled).map_err(|_| Mp4Error::Malformed("fragment timestamp"))
        };
        let mut min_pts = None::<i128>;
        for run in &self.runs {
            let mut time = run.time;
            let n = if run.listed.is_some() { run.count } else { run.count.min(1) };
            for nth in 0..n {
                let entry = self.entry(run, nth).ok_or(Mp4Error::Malformed("trun samples"))?;
                let pts = i128::from(time) + i128::from(entry.cts);
                min_pts = Some(min_pts.map_or(pts, |min| min.min(pts)));
                time = add(time, u64::from(entry.duration), "trun time extent")?;
            }
        }
        let mut samples = Vec::with_capacity(if collect_samples { count } else { 0 });
        let min_pts = min_pts.unwrap_or(0);
        for run in &self.runs {
            let (mut offset, mut time) = (run.offset, run.time);
            for nth in 0..run.count {
                let entry = self.entry(run, nth).ok_or(Mp4Error::Malformed("trun samples"))?;
                let sample = Sample {
                    offset, size: entry.size, sync: entry.sync, dts_100ns: hns(i128::from(time))?,
                    pts_100ns: hns(i128::from(time) + i128::from(entry.cts) - min_pts)?,
                };
                if collect_samples { samples.push(sample); }
                offset = add(offset, u64::from(entry.size), "trun byte extent")?;
                time = add(time, u64::from(entry.duration), "trun time extent")?;
            }
        }
        let first = self.runs.first().map_or(0, |run| run.time);
        let duration_100ns = hns(i128::from(self.end_time) - i128::from(first))?.max(samples.last().map_or(0, |s| s.pts_100ns));
        Ok((Mp4Index { timescale: self.timescale, duration_100ns, width, height, orientation: self.orientation, codec, samples }, min_pts))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::tests::{avc1, bx, full, u32s};

    const DURATION: u32 = 250_000; // Four pictures in 100 ms, in 100 ns ticks.
    const FRAMES: u32 = 4_800;
    const PICTURE_SIZES: [u32; 4] = [3, 5, 4, 6];

    fn flagged(kind: &[u8; 4], flags: u32, data: &[u8]) -> Vec<u8> {
        bx(kind, &[flags.to_be_bytes().as_slice(), data].concat())
    }

    fn init() -> Vec<u8> {
        init_tracks([
            (1, b"vide", HNS_PER_SECOND as u32, avc1()),
            (2, b"soun", 48_000, bx(b"ipcm", &[0; 28])),
        ])
    }

    fn init_tracks<const N: usize>(tracks: [(u32, &[u8; 4], u32, Vec<u8>); N]) -> Vec<u8> {
        let mut moov = full(b"mvhd", 0, &[u32s(&[0, 0, 1000, 0]), vec![0; 80]].concat());
        let mut mvex = Vec::new();
        for (id, handler, scale, entry) in tracks {
            let mut tkhd = vec![0; 80];
            tkhd[8..12].copy_from_slice(&id.to_be_bytes());
            let mdhd = full(b"mdhd", 0, &u32s(&[0, 0, scale, 0, 0]));
            let hdlr = full(b"hdlr", 0, &[&[0; 4][..], handler, &[0; 12], b"\0"].concat());
            let stbl = bx(b"stbl", &[
                full(b"stsd", 0, &[u32s(&[1]), entry].concat()),
                full(b"stts", 0, &u32s(&[0])), full(b"stsc", 0, &u32s(&[0])),
                full(b"stsz", 0, &u32s(&[0, 0])), full(b"stco", 0, &u32s(&[0])),
            ].concat());
            let mdia = bx(b"mdia", &[mdhd, hdlr, bx(b"minf", &stbl)].concat());
            moov.extend(bx(b"trak", &[flagged(b"tkhd", u32::from(id == 1), &tkhd), mdia].concat()));
            let defaults = if id == 1 { [DURATION, 3, 0] } else { [1, 4, 0x10000] };
            mvex.extend(full(b"trex", 0, &u32s(&[id, 1, defaults[0], defaults[1], defaults[2]])));
        }
        moov.extend(bx(b"mvex", &mvex));
        moov
    }

    fn fragment(number: u32) -> Vec<u8> {
        let video_bytes = PICTURE_SIZES.iter().sum::<u32>();
        let moof = |data_offset| {
            let mut pictures = u32s(&[4, data_offset]);
            for size in PICTURE_SIZES {
                pictures.extend(u32s(&[DURATION, size]));
            }
            let video = bx(b"traf", &[
                flagged(b"tfhd", 0x020020, &u32s(&[1, 0x02000000])),
                full(b"tfdt", 1, &u64::from(number * 4 * DURATION).to_be_bytes()),
                flagged(b"trun", 0x301, &pictures),
            ].concat());
            let audio = bx(b"traf", &[
                flagged(b"tfhd", 0x020038, &u32s(&[2, 1, 4, 0])),
                full(b"tfdt", 0, &u32s(&[number * FRAMES])),
                flagged(b"trun", 1, &u32s(&[FRAMES, data_offset + video_bytes])),
            ].concat());
            bx(b"moof", &[full(b"mfhd", 0, &u32s(&[number + 1])), video, audio].concat())
        };
        let offset = moof(0).len() as u32 + 8;
        [moof(offset), bx(b"mdat", &vec![0; (video_bytes + 4 * FRAMES) as usize])].concat()
    }

    pub(crate) fn movie(count: u32) -> (Vec<u8>, usize) {
        let mut bytes = [bx(b"ftyp", b"iso6\0\0\0\0iso6"), bx(b"moov", &init())].concat();
        let first = bytes.len();
        for n in 0..count {
            bytes.extend(fragment(n));
        }
        (bytes, first)
    }

    fn extend(fragments: &mut Fragments, bytes: &[u8], limit: usize) -> Result<usize, Mp4Error> {
        fragments.extend(limit as u64, &mut |offset, len| {
            let end = usize::try_from(offset).unwrap().checked_add(len).unwrap();
            assert!(end <= limit, "read at {offset} for {len} crossed {limit}");
            Ok(bytes[offset as usize..end].to_vec())
        })
    }

    #[test]
    fn a_fragments_sound_track_describes_itself() {
        let audio_entry = |kind, rate: u32, channels: u16, bits: u8, config: Vec<u8>| {
            let mut entry = vec![0; 28];
            entry[7] = 1; // data_reference_index
            entry[16..18].copy_from_slice(&channels.to_be_bytes());
            entry[18..20].copy_from_slice(&u16::from(bits).to_be_bytes());
            entry[24..28].copy_from_slice(&(rate << 16).to_be_bytes());
            entry.extend(config);
            bx(kind, &entry)
        };
        let ipcm = |rate, channels, bits, endian| {
            audio_entry(b"ipcm", rate, channels, bits, full(b"pcmC", 0, &[endian, bits]))
        };
        // ES descriptor, DecoderConfig (MPEG-4 audio), then DecoderSpecificInfo (AAC-LC).
        let esds = [&[3, 22, 0, 3, 0, 4, 17, 0x40, 0x15][..], &[0; 11], &[5, 2, 0x11, 0x90]].concat();
        let moov = init_tracks([
            (1, b"vide", HNS_PER_SECOND as u32, avc1()),
            (2, b"soun", 48_000, ipcm(48_000, 2, 16, 1)),
            (3, b"soun", 90_000, audio_entry(b"mp4a", 48_000, 2, 16, full(b"esds", 0, &esds))),
        ]);
        let moof = |data| bx(b"moof", &[
            bx(b"traf", &[
                flagged(b"tfhd", 0x020000, &u32s(&[1])),
                full(b"tfdt", 0, &u32s(&[100])),
                flagged(b"trun", 0x801, &u32s(&[2, data, 0, 0])),
            ].concat()),
            bx(b"traf", &[
                flagged(b"tfhd", 0x020000, &u32s(&[2])),
                full(b"tfdt", 0, &u32s(&[41])),
                flagged(b"trun", 1, &u32s(&[2, data + 6])),
                flagged(b"trun", 0, &u32s(&[1])),
                flagged(b"trun", 0x300, &u32s(&[2, 1, 4, 2, 8])),
            ].concat()),
            bx(b"traf", &[
                flagged(b"tfhd", 0x020038, &u32s(&[3, 1024, 4, 0])),
                flagged(b"trun", 1, &u32s(&[2, data + 30])),
                flagged(b"trun", 0x01000f01, &u32s(&[1, data + 40, 960, 3, 0x10000, u32::MAX])),
            ].concat()),
        ].concat());
        let data = moof(0).len() as u32 + 8;
        let bytes = [moof(data), bx(b"mdat", &[0; 43])].concat();
        let mut fragments = Fragments::new(&moov, 0).unwrap();
        assert_eq!(extend(&mut fragments, &bytes, bytes.len()), Ok(1));
        let data = u64::from(data);
        let sound = &fragments.tracks[1];
        assert_eq!(sound.aac(), Ok(None));
        assert_eq!(sound.pcm(), Ok(Some((
            PcmFormat { rate: 48_000, channels: 2, bits: 16, little_endian: true },
            vec![
                PcmRun { offset: data + 6, bytes: 8, time: 41 },
                PcmRun { offset: data + 14, bytes: 4, time: 43 },
                PcmRun { offset: data + 18, bytes: 12, time: 44 },
            ],
        ))));
        let aac = &fragments.tracks[2];
        assert_eq!(aac.pcm(), Ok(None));
        assert_eq!(aac.aac(), Ok(Some(AacTrack {
            config: vec![0x11, 0x90], object_type: 2, sample_rate: 48_000, channels: 2, timescale: 90_000,
            samples: vec![
                TrackSample { offset: data + 30, size: 4, duration: 1024, cts: 0, sync: true },
                TrackSample { offset: data + 34, size: 4, duration: 1024, cts: 0, sync: true },
                TrackSample { offset: data + 40, size: 3, duration: 960, cts: -1, sync: false },
            ],
        })));
        let mut pcm = sound.clone();
        let pcm_stsd = |rate, channels, bits, endian| {
            full(b"stsd", 0, &[u32s(&[1]), ipcm(rate, channels, bits, endian)].concat())
        };
        for (rate, channels, bits) in [(0, 2, 16), (48_000, 0, 16), (48_000, 2, 20)] {
            pcm.stsd = pcm_stsd(rate, channels, bits, 1);
            assert!(matches!(pcm.pcm(), Err(Mp4Error::Malformed(_))), "format {rate}/{channels}/{bits}");
        }
        pcm.stsd = sound.stsd.clone();
        pcm.samples[1].size -= 1;
        assert!(matches!(pcm.pcm(), Err(Mp4Error::Malformed(_))), "partial frame in listed run");
        pcm.samples[1].size += 1;
        pcm.runs[0].size = 8; // Four frames of sound occupy the two ticks before the next run.
        assert!(matches!(pcm.pcm(), Err(Mp4Error::Malformed(_))), "PCM runs overlap in time");
        pcm.runs.truncate(1);
        for bits in [24, 32] {
            pcm.stsd = pcm_stsd(48_000, 3, bits, 0);
            pcm.runs[0].size = 3 * u32::from(bits / 8);
            assert_eq!(pcm.pcm().unwrap().unwrap().0, PcmFormat { rate: 48_000, channels: 3, bits, little_endian: false });
        }

        assert_eq!(fragments.tracks[0].aac(), Ok(None));
        assert_eq!(fragments.tracks[0].pcm(), Ok(None));
        let scale = HNS_PER_SECOND as u32;
        assert_eq!(fragments.video_origin(), Ok((scale, 100)));
        fragments.tracks[0].samples[0].cts = -120;
        assert_eq!(fragments.video_origin(), Ok((scale, -20)));
        fragments.tracks[0].samples[0].cts = DURATION as i32 + 1;
        assert_eq!(fragments.video_origin(), Ok((scale, 100 + i64::from(DURATION))));
        assert_eq!(fragments.video_index().unwrap().samples[0].pts_100ns, 1);
    }

    #[test]
    fn a_fragmented_file_indexes_every_fragment() {
        let (bytes, first) = movie(3);
        let mut fragments = Fragments::new(&init(), first as u64).unwrap();
        assert_eq!(extend(&mut fragments, &bytes, bytes.len()), Ok(3));
        let index = fragments.video_index().unwrap();
        assert_eq!(index.samples.len(), 12);
        assert_eq!((index.width, index.height), (640, 360));
        let video = &fragments.tracks[0];
        let sound = &fragments.tracks[1];
        assert!(video.enabled && !sound.enabled);
        assert_eq!(sound.runs.len(), 3);
        assert!(sound.samples.is_empty());
        assert_eq!(sound.end_time, u64::from(3 * FRAMES));
        let mut pos = first;
        for n in 0..3 {
            assert_eq!(fragments.moofs[n], (pos as u64, (n * 4) as u64 * u64::from(DURATION)));
            let mdat = pos + be_u32(&bytes, pos) as usize;
            assert_eq!(&bytes[mdat + 4..mdat + 8], b"mdat");
            let mut offset = (mdat + 8) as u64;
            for (nth, size) in PICTURE_SIZES.into_iter().enumerate() {
                let i = 4 * n + nth;
                let sample = index.samples[i];
                let ticks = i as i64 * i64::from(DURATION);
                assert_eq!((sample.offset, sample.size), (offset, size));
                assert_eq!((sample.dts_100ns, sample.pts_100ns, sample.sync), (ticks, ticks, true));
                offset += u64::from(size);
            }
            assert_eq!(sound.runs[n].offset, offset);
            pos = mdat + be_u32(&bytes, mdat) as usize;
            assert_eq!(offset + u64::from(FRAMES * 4), pos as u64);
        }
        let at = video.sample_at(u64::from(5 * DURATION)).unwrap();
        assert_eq!((at.run, at.nth), (1, 1));
        assert_eq!(video.next(&at), video.sample_at(u64::from(6 * DURATION)));
        let last = video.sample_at(u64::from(8 * DURATION - 1)).unwrap();
        assert_eq!(video.next(&last), video.sample_at(u64::from(8 * DURATION)));
        assert_eq!(video.sample_at(video.end_time), None);
        assert_eq!(sound.uniform_at(4_801), Some((sound.runs[1].offset + 4, 4_799, 4, true)));
        assert_eq!(video.uniform_at(0), None);
    }

    #[test]
    fn a_growing_file_is_read_to_its_limit_only() {
        let (mut bytes, first) = movie(3);
        let first_end = first + fragment(0).len();
        let mut parts = Fragments::new(&init(), first as u64).unwrap();
        assert_eq!(extend(&mut parts, &bytes, first_end), Ok(1));
        assert_eq!(parts.end(), first_end as u64);
        let tracks = parts.tracks.clone();
        assert_eq!(extend(&mut parts, &bytes, first_end + fragment(1).len() / 2), Ok(0));
        assert_eq!(parts.tracks, tracks, "no track from a partial moof is adopted");
        assert_eq!(parts.end(), first_end as u64);
        let tail = bytes.len();
        bytes.extend([&1u32.to_be_bytes()[..], b"free", &16u64.to_be_bytes()].concat());
        assert_eq!(extend(&mut parts, &bytes, tail + 12), Ok(2));
        assert_eq!(parts.end(), tail as u64, "partial extended-size header");
        assert_eq!(extend(&mut parts, &bytes, bytes.len()), Ok(0));
        let mut whole = Fragments::new(&init(), first as u64).unwrap();
        assert_eq!(extend(&mut whole, &bytes, bytes.len()), Ok(3));
        assert_eq!(parts, whole);
        assert_eq!(whole.end(), bytes.len() as u64);
        assert!(extend(&mut whole, &bytes, first).is_err(), "a limit behind the index cannot be honored");
    }

    #[test]
    fn the_duration_of_a_fragmented_file() {
        let (bytes, _) = movie(3);
        let index = crate::parse_file(&bytes).unwrap();
        assert_eq!(index.duration_100ns, i64::from(3 * 4 * DURATION));
        assert_eq!(crate::duration_100ns(&bytes), Ok(index.duration_100ns));
        for first in [0u64, 3_000_000] {
            let mut fragments = Fragments::new(&init(), 0).unwrap();
            let moof = |offset| bx(b"moof", &bx(b"traf", &[
                flagged(b"tfhd", 0x020018, &u32s(&[1, 400_000, 1])),
                full(b"tfdt", 1, &first.to_be_bytes()),
                flagged(b"trun", 1, &u32s(&[80, offset])),
            ].concat()));
            let offset = moof(0).len() as u32 + 8;
            let file = [moof(offset), bx(b"mdat", &[0; 80])].concat();
            assert_eq!(extend(&mut fragments, &file, file.len()), Ok(1));
            let index = fragments.video_index().unwrap();
            assert_eq!((index.samples.len(), index.samples[0].pts_100ns, index.duration_100ns),
                (80, 0, 32_000_000), "the first picture at {first} starts a 3200 ms presentation");
        }
    }

    #[test]
    fn tfhd_defaults_and_bases_resolve() {
        let (prefix, first) = movie(0);
        // Pad the moof to 256 bytes so all three encodings point into the same mdat.
        let data = 256 + 8u32;
        for base_flag in [1, 0x020000, 0] {
            let mut moof = Vec::new();
            for (id, relative) in [(1u32, 0), (2u32, 6)] {
                let mut header = u32s(&[id]);
                let mut run = u32s(&[2]);
                let mut flags = 1;
                if base_flag == 1 {
                    header.extend((first as u64 + u64::from(data + relative) + 1).to_be_bytes());
                    run.extend((-1i32).to_be_bytes());
                } else if base_flag == 0 && id == 2 {
                    flags = 0; // the first traf's data ends at the second one's start
                } else {
                    run.extend((data + relative).to_be_bytes());
                }
                moof.extend(bx(b"traf", &[flagged(b"tfhd", base_flag, &header), flagged(b"trun", flags, &run)].concat()));
            }
            moof.extend(bx(b"free", &vec![0; 256 - 16 - moof.len()]));
            let bytes = [prefix.clone(), bx(b"moof", &moof), bx(b"mdat", &[0; 14])].concat();
            let mut frags = Fragments::new(&init(), first as u64).unwrap();
            assert_eq!(extend(&mut frags, &bytes, bytes.len()), Ok(1));
            assert_eq!(frags.tracks[0].uniform_at(0), Some((first as u64 + u64::from(data), 2, 3, true)));
            assert_eq!(frags.tracks[1].uniform_at(0), Some((first as u64 + u64::from(data) + 6, 2, 4, false)));
        }

        // A second traf of the same track inherits the first one's byte and time ends.
        let moof = |offset| bx(b"moof", &[
            bx(b"traf", &[
                flagged(b"tfhd", 0x020020, &u32s(&[1, 0x10000])),
                full(b"tfdt", 1, &5u64.to_be_bytes()),
                flagged(b"trun", 5, &u32s(&[2, offset, 0])), // only the first picture is sync
            ].concat()),
            bx(b"traf", &[
                full(b"tfhd", 0, &u32s(&[1])),
                flagged(b"trun", 0x01000800, &u32s(&[2, (-(DURATION as i32) / 2) as u32, DURATION / 2])),
            ].concat()),
        ].concat());
        let offset = moof(0).len() as u32 + 8;
        let bytes = [prefix, moof(offset), bx(b"mdat", &[0; 12])].concat();
        let mut frags = Fragments::new(&init(), first as u64).unwrap();
        assert_eq!(extend(&mut frags, &bytes, bytes.len()), Ok(1));
        let track = &frags.tracks[0];
        assert_eq!(track.sample_at(4), None);
        assert_eq!(track.runs[1].listed, Some(2));
        assert_eq!(track.runs[1].offset, first as u64 + u64::from(offset + 6));
        assert_eq!(track.runs[1].time, u64::from(5 + 2 * DURATION));
        assert!(track.runs.iter().all(|r| r.listed.is_some() && !r.sync));
        let samples = frags.video_index().unwrap().samples;
        assert_eq!(samples.iter().map(|s| s.sync).collect::<Vec<_>>(), [true, false, true, true]);
        let d = i64::from(DURATION);
        assert_eq!(samples.iter().map(|s| s.pts_100ns).collect::<Vec<_>>(), [0, d, 3 * d / 2, 7 * d / 2]);
    }

    #[test]
    fn uniform_runs_keep_their_default_sync_bit() {
        for default_flags in [0, 0x10000] {
            let (mut bytes, first) = movie(0);
            let moof = |offset| bx(b"moof", &bx(b"traf", &[
                flagged(b"tfhd", 0x020020, &u32s(&[1, default_flags])),
                flagged(b"trun", 1, &u32s(&[2, offset])),
            ].concat()));
            let offset = moof(0).len() as u32 + 8;
            bytes.extend(moof(offset));
            bytes.extend(bx(b"mdat", &[0; 6]));
            let mut fragments = Fragments::new(&init(), first as u64).unwrap();
            assert_eq!(extend(&mut fragments, &bytes, bytes.len()), Ok(1));
            let track = &fragments.tracks[0];
            let sync = default_flags == 0;
            assert!(track.samples.is_empty());
            let sample = track.sample_at(0).unwrap();
            assert_eq!(sample.sync, sync);
            assert_eq!(track.next(&sample).unwrap().sync, sync);
            assert_eq!(track.uniform_at(0), Some((first as u64 + u64::from(offset), 2, 3, sync)));
            assert!(fragments.video_index().unwrap().samples.iter().all(|s| s.sync == sync));
        }
    }

    #[test]
    fn hostile_fragments_are_errors() {
        let (bytes, first) = movie(2);
        let trun = first + bytes[first..].windows(4).position(|b| b == b"trun").unwrap();
        let second = first + fragment(0).len();
        let tfdt = second + bytes[second..].windows(4).position(|b| b == b"tfdt").unwrap();
        for (at, replacement, error) in [
            (trun + 8, u32::MAX.to_be_bytes().to_vec(), "trun entries"),
            (trun + 12, i32::MIN.to_be_bytes().to_vec(), "trun data offset"),
            (tfdt + 8, 0u64.to_be_bytes().to_vec(), "fragment time went back"),
        ] {
            let mut broken = bytes.clone();
            broken[at..at + replacement.len()].copy_from_slice(&replacement);
            let mut fragments = Fragments::new(&init(), first as u64).unwrap();
            assert_eq!(extend(&mut fragments, &broken, broken.len()), Err(Mp4Error::Malformed(error)));
            assert_eq!(fragments.end(), if at >= second { second } else { first } as u64);
        }
        // With no per-sample entry bytes, a forged count still cannot expand without bound.
        let tiny = bx(b"moof", &bx(b"traf", &[
            flagged(b"tfhd", 0x020010, &u32s(&[1, 0])),
            flagged(b"trun", 4, &u32s(&[u32::MAX, 0])),
        ].concat()));
        let mut fragments = Fragments::new(&init(), 0).unwrap();
        assert_eq!(extend(&mut fragments, &tiny, tiny.len()), Err(Mp4Error::TooLarge));
        assert!(fragments.tracks[0].runs.is_empty());

        let size = MAX_MOOF_BYTES + 1;
        assert_eq!(fragments.extend(size, &mut |_, len| {
            assert_eq!(len, 16, "reject oversized moof before fetching its payload");
            Ok([&1u32.to_be_bytes()[..], b"moof", &size.to_be_bytes()].concat())
        }), Err(Mp4Error::TooLarge));
    }
}
