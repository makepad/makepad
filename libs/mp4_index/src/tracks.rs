use crate::{
    be_i32, be_u16, be_u32, be_u64, child, children, codecs, first_sample_entry, full_box, need,
    sample_table, take, whole_box, Mp4Error, MAX_MOOV_BYTES,
};

/// Ceiling on edit-list entries: a real list holds one or two.
pub(crate) const MAX_EDITS: usize = 4096;

/// One sample of any track, in the track's own timescale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrackSample {
    pub offset: u64,
    pub size: u32,
    /// Decode duration.
    pub duration: u32,
    /// Composition offset (signed).
    pub cts: i32,
    pub sync: bool,
}

/// One track of a file, whatever its kind: the sample table in its own
/// timescale, with the boxes a writer needs to carry the track over
/// unchanged (what a lossless join does).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Track {
    /// `vide`, `soun`, ...
    pub handler: [u8; 4],
    pub timescale: u32,
    /// The whole `stsd` box, header included, as found.
    pub stsd: Vec<u8>,
    /// `tkhd` width and height, 16.16 fixed point.
    pub width: u32,
    pub height: u32,
    /// Edit list: (segment duration in movie units, media time).
    pub edits: Vec<(u64, i64)>,
    pub movie_timescale: u32,
    pub samples: Vec<TrackSample>,
    /// The sample-group boxes (`sgpd`, `sbgp`: an AAC track's pre-roll),
    /// whole, as found; they index this track's own samples.
    pub groups: Vec<u8>,
}

/// Every track of the unfragmented file whose `moov` payload this is.
pub fn tracks(moov: &[u8]) -> Result<Vec<Track>, Mp4Error> {
    if moov.len() as u64 > MAX_MOOV_BYTES {
        return Err(Mp4Error::TooLarge);
    }
    let kids = children(moov)?;
    if kids.iter().any(|(k, _)| k == b"mvex") {
        return Err(Mp4Error::Fragmented);
    }
    let mvhd = child(&kids, b"mvhd").ok_or(Mp4Error::Missing("mvhd"))?;
    let (version, mvhd) = full_box(mvhd, "mvhd")?;
    let movie_timescale = if version == 1 {
        need(mvhd, 0, 20, "mvhd v1")?;
        be_u32(mvhd, 16)
    } else {
        need(mvhd, 0, 12, "mvhd v0")?;
        be_u32(mvhd, 8)
    };
    let mut out = Vec::new();
    for (kind, trak) in &kids {
        if kind != b"trak" {
            continue;
        }
        let trak_kids = children(trak)?;
        let tkhd = child(&trak_kids, b"tkhd").ok_or(Mp4Error::Missing("tkhd"))?;
        let (version, tkhd) = full_box(tkhd, "tkhd")?;
        let at = if version == 1 { 32 } else { 20 } + 8 + 2 + 2 + 2 + 2 + 36;
        need(tkhd, at, 8, "tkhd size")?;
        let (width, height) = (be_u32(tkhd, at), be_u32(tkhd, at + 4));
        let mut edits = Vec::new();
        if let Some(edts) = child(&trak_kids, b"edts") {
            if let Some(elst) = child(&children(edts)?, b"elst") {
                let (version, elst) = full_box(elst, "elst")?;
                need(elst, 0, 4, "elst count")?;
                let count = be_u32(elst, 0) as usize;
                if count > MAX_EDITS {
                    return Err(Mp4Error::Malformed("elst count"));
                }
                let entry_len = if version == 1 { 20 } else { 12 };
                need(elst, 4, count * entry_len, "elst entry")?;
                for i in 0..count {
                    let at = 4 + i * entry_len;
                    edits.push(if version == 1 {
                        (be_u64(elst, at), be_u64(elst, at + 8) as i64)
                    } else {
                        (be_u32(elst, at) as u64, be_i32(elst, at + 4) as i64)
                    });
                }
            }
        }
        let mdia = child(&trak_kids, b"mdia").ok_or(Mp4Error::Missing("mdia"))?;
        let mdia_kids = children(mdia)?;
        let mdhd = child(&mdia_kids, b"mdhd").ok_or(Mp4Error::Missing("mdhd"))?;
        let (version, mdhd) = full_box(mdhd, "mdhd")?;
        let timescale = if version == 1 {
            need(mdhd, 0, 28, "mdhd v1")?;
            be_u32(mdhd, 16)
        } else {
            need(mdhd, 0, 16, "mdhd v0")?;
            be_u32(mdhd, 8)
        };
        let hdlr = child(&mdia_kids, b"hdlr").ok_or(Mp4Error::Missing("hdlr"))?;
        let (_, hdlr) = full_box(hdlr, "hdlr")?;
        need(hdlr, 4, 4, "hdlr handler")?;
        let handler = [hdlr[4], hdlr[5], hdlr[6], hdlr[7]];
        let minf = child(&mdia_kids, b"minf").ok_or(Mp4Error::Missing("minf"))?;
        let minf_kids = children(minf)?;
        let stbl = child(&minf_kids, b"stbl").ok_or(Mp4Error::Missing("stbl"))?;
        let stbl_kids = children(stbl)?;
        let stsd = whole_box(b"stsd", child(&stbl_kids, b"stsd").ok_or(Mp4Error::Missing("stsd"))?);
        let table = sample_table(&stbl_kids)?;
        let samples = (0..table.sizes.len())
            .map(|i| TrackSample {
                offset: table.offsets[i],
                size: table.sizes[i],
                duration: table.durations[i],
                cts: table.cts_offsets.get(i).copied().unwrap_or(0) as i32,
                sync: table.sync[i],
            })
            .collect();
        let mut groups = Vec::new();
        for (kind, payload) in &stbl_kids {
            if kind == b"sgpd" || kind == b"sbgp" {
                groups.extend(whole_box(kind, payload));
            }
        }
        out.push(Track {
            handler,
            timescale,
            stsd,
            width,
            height,
            edits,
            movie_timescale,
            samples,
            groups,
        });
    }
    Ok(out)
}

/// AAC setup and samples from the container. Implicit SBR can change the output
/// rate, so playback uses the decoder's output format after its first frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AacTrack {
    /// AudioSpecificConfig as stored in DecoderSpecificInfo.
    pub config: Vec<u8>,
    /// The initially signalled audio object type, including explicit SBR or PS.
    pub object_type: u8,
    pub sample_rate: u32,
    pub channels: u8,
    pub timescale: u32,
    pub samples: Vec<TrackSample>,
}

/// The first descriptor tagged `wanted` among `siblings`. Descriptor sizes use one to four
/// big-endian groups of seven bits. What follows it is not read.
fn descriptor(mut siblings: &[u8], wanted: u8) -> Result<&[u8], Mp4Error> {
    while !siblings.is_empty() {
        let tag = take(&mut siblings, 1, "esds tag")?[0];
        let mut size = 0usize;
        for i in 0..4 {
            let byte = take(&mut siblings, 1, "esds descriptor size")?[0];
            size = (size << 7) | usize::from(byte & 0x7f);
            if byte & 0x80 == 0 {
                break;
            }
            if i == 3 {
                return Err(Mp4Error::Malformed("esds descriptor size"));
            }
        }
        let body = take(&mut siblings, size, "esds descriptor")?;
        if tag == wanted {
            return Ok(body);
        }
    }
    Err(Mp4Error::Malformed("missing esds descriptor"))
}

fn aac_config(esds: &[u8]) -> Result<Option<&[u8]>, Mp4Error> {
    let (_, esds) = full_box(esds, "esds")?;
    let mut es = descriptor(esds, 3)?; // ES_Descriptor
    let flags = take(&mut es, 3, "esds ES header")?[2];
    if flags & 0x80 != 0 {
        take(&mut es, 2, "esds dependsOn_ES_ID")?;
    }
    if flags & 0x40 != 0 {
        let len = take(&mut es, 1, "esds URL length")?[0];
        take(&mut es, usize::from(len), "esds URL")?;
    }
    if flags & 0x20 != 0 {
        take(&mut es, 2, "esds OCR_ES_Id")?;
    }
    let mut decoder = descriptor(es, 4)?; // DecoderConfigDescriptor
    let header = take(&mut decoder, 13, "esds decoder config")?;
    if !matches!(header[0], 0x40 | 0x66..=0x68) {
        return Ok(None);
    }
    Ok(Some(descriptor(decoder, 5)?)) // DecoderSpecificInfo
}

struct AudioConfigBits<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl AudioConfigBits<'_> {
    fn read(&mut self, count: u8) -> Result<u32, Mp4Error> {
        let mut value = 0;
        for _ in 0..count {
            let byte = self
                .bytes
                .get(self.pos / 8)
                .ok_or(Mp4Error::Malformed("AudioSpecificConfig"))?;
            value = (value << 1) | u32::from((byte >> (7 - self.pos % 8)) & 1);
            self.pos += 1;
        }
        Ok(value)
    }

    fn object_type(&mut self) -> Result<u8, Mp4Error> {
        match self.read(5)? {
            31 => Ok(32 + self.read(6)? as u8),
            n => Ok(n as u8),
        }
    }

    fn frequency(&mut self) -> Result<u32, Mp4Error> {
        const RATES: [u32; 13] = [
            96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000,
            7350,
        ];
        match self.read(4)? {
            15 => self.read(24),
            i => RATES
                .get(i as usize)
                .copied()
                .ok_or(Mp4Error::Malformed("AAC frequency index")),
        }
    }
}

/// AAC from the first `soun` track only. An unsupported first audio track
/// gives `None` even if a later track contains AAC.
pub fn aac_track(moov: &[u8]) -> Result<Option<AacTrack>, Mp4Error> {
    let Some(track) = tracks(moov)?.into_iter().find(|t| &t.handler == b"soun") else {
        return Ok(None);
    };
    let Some(mut aac) = aac_setup(&track.stsd, track.timescale)? else {
        return Ok(None);
    };
    aac.samples = track.samples;
    Ok(Some(aac))
}

pub(crate) fn aac_setup(stsd: &[u8], timescale: u32) -> Result<Option<AacTrack>, Mp4Error> {
    // Both indexes wrap the stsd payload in a new eight-byte box header.
    let (kind, entry) = first_sample_entry(stsd.get(8..).ok_or(Mp4Error::Malformed("stsd"))?)?;
    if &kind == b"enca" {
        return Err(Mp4Error::Encrypted);
    }
    if &kind != b"mp4a" {
        return Ok(None);
    }
    aac_setup_entry(entry, timescale)
}

pub(crate) fn aac_setup_entry(entry: &[u8], timescale: u32) -> Result<Option<AacTrack>, Mp4Error> {
    need(entry, 0, 28, "mp4a")?;
    // QuickTime versions 1 and 2 extend the fixed audio sample entry.
    let (fixed, entry_channels) = match be_u16(entry, 8) {
        0 => (28, u32::from(be_u16(entry, 16))),
        1 => (44, u32::from(be_u16(entry, 16))),
        2 => {
            need(entry, 0, 64, "mp4a v2")?;
            (64, be_u32(entry, 40))
        }
        _ => return Ok(None),
    };
    let ext = children(entry.get(fixed..).ok_or(Mp4Error::Malformed("mp4a"))?)?;
    if codecs::has_encryption_child(&ext) {
        return Err(Mp4Error::Encrypted);
    }
    let Some(esds) = child(&ext, b"esds") else {
        return Ok(None);
    };
    let Some(config) = aac_config(esds)? else {
        return Ok(None);
    };
    let mut bits = AudioConfigBits {
        bytes: config,
        pos: 0,
    };
    let object_type = bits.object_type()?;
    let mut sample_rate = bits.frequency()?;
    let channels = match bits.read(4)? {
        n @ 1..=6 => n as u8,
        7 | 12 | 14 => 8,
        11 => 7,
        _ => u8::try_from(entry_channels).map_err(|_| Mp4Error::Malformed("mp4a channel count"))?,
    };
    if matches!(object_type, 5 | 29) {
        sample_rate = bits.frequency()?;
        let core_type = bits.object_type()?;
        if core_type == 22 {
            bits.read(4)?; // extensionChannelConfiguration
        }
    }
    Ok(Some(AacTrack {
        config: config.to_vec(),
        object_type,
        sample_rate,
        channels,
        timescale,
        samples: Vec::new(),
    }))
}

// ------------------------------------------------------------ audio edit

/// What the container says about where its sound starts and how long it
/// is: the first real entry of the sound track's edit list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioEdit {
    pub media_time: i64,
    pub segment_duration: i64,
    pub media_timescale: u32,
    pub movie_timescale: u32,
}

impl AudioEdit {
    pub fn in_samples(&self, sample_rate: u32) -> (u64, u64) {
        let scale = |value: i64, timescale: u32| -> u64 {
            if value <= 0 || timescale == 0 {
                return 0;
            }
            ((value as i128 * sample_rate as i128) / timescale as i128) as u64
        };
        (
            scale(self.media_time, self.media_timescale),
            if self.segment_duration == 0 {
                u64::MAX
            } else {
                scale(self.segment_duration, self.movie_timescale)
            },
        )
    }
}

/// The first real edit of the first sound track in a `moov` payload.
pub fn audio_edit(moov: &[u8]) -> Result<Option<AudioEdit>, Mp4Error> {
    if moov.len() as u64 > MAX_MOOV_BYTES {
        return Err(Mp4Error::TooLarge);
    }
    let kids = children(moov)?;
    let mvhd = child(&kids, b"mvhd").ok_or(Mp4Error::Missing("mvhd"))?;
    let (version, mvhd) = full_box(mvhd, "mvhd")?;
    let movie_timescale = if version == 1 {
        need(mvhd, 0, 20, "mvhd v1")?;
        be_u32(mvhd, 16)
    } else {
        need(mvhd, 0, 12, "mvhd v0")?;
        be_u32(mvhd, 8)
    };
    if movie_timescale == 0 {
        return Err(Mp4Error::Malformed("mvhd timescale"));
    }
    for (kind, trak) in &kids {
        if kind != b"trak" {
            continue;
        }
        let trak_kids = children(trak)?;
        let mdia = child(&trak_kids, b"mdia").ok_or(Mp4Error::Missing("mdia"))?;
        let mdia_kids = children(mdia)?;
        let hdlr = child(&mdia_kids, b"hdlr").ok_or(Mp4Error::Missing("hdlr"))?;
        let (_, hdlr) = full_box(hdlr, "hdlr")?;
        need(hdlr, 4, 4, "hdlr handler")?;
        if &hdlr[4..8] != b"soun" {
            continue;
        }
        let mdhd = child(&mdia_kids, b"mdhd").ok_or(Mp4Error::Missing("mdhd"))?;
        let (version, mdhd) = full_box(mdhd, "mdhd")?;
        let media_timescale = if version == 1 {
            need(mdhd, 0, 28, "mdhd v1")?;
            be_u32(mdhd, 16)
        } else {
            need(mdhd, 0, 16, "mdhd v0")?;
            be_u32(mdhd, 8)
        };
        if media_timescale == 0 {
            return Err(Mp4Error::Malformed("mdhd timescale"));
        }
        let Some(edts) = child(&trak_kids, b"edts") else {
            return Ok(None);
        };
        let Some(elst) = child(&children(edts)?, b"elst") else {
            return Ok(None);
        };
        let (version, elst) = full_box(elst, "elst")?;
        need(elst, 0, 4, "elst count")?;
        let count = be_u32(elst, 0) as usize;
        if count > MAX_EDITS {
            return Err(Mp4Error::Malformed("elst count"));
        }
        let entry_len = if version == 1 { 20 } else { 12 };
        need(elst, 4, count * entry_len, "elst entry")?;
        let mut at = 4;
        for _ in 0..count {
            let (segment_duration, media_time) = if version == 1 {
                (be_u64(elst, at) as i64, be_u64(elst, at + 8) as i64)
            } else {
                (be_u32(elst, at) as i64, be_i32(elst, at + 4) as i64)
            };
            at += entry_len;
            if media_time < 0 {
                continue;
            }
            return Ok(Some(AudioEdit {
                media_time,
                segment_duration,
                media_timescale,
                movie_timescale,
            }));
        }
        return Ok(None);
    }
    Ok(None)
}
