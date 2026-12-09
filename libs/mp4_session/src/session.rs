use super::{Demux, Mp4SessionError, PacketKind, SoundIndex, SoundSetup, SOUND_CHUNK_FRAMES};
use makepad_mp4_index::{
    audio_edit, locate_moov, parameter_sets_annex_b, sample_to_annex_b, AudioEdit, PcmFormat,
    Mp4Error, VideoCodec, MAX_MOOV_BYTES,
};
use makepad_platform::{
    thread::{TaskHandle, ThreadOptions, ThreadSpawner},
    video_decode::yuv::{YuvColorMatrix, YuvLayout, YuvPlaneData},
    MediaPlaybackSession, PlaybackPrepared,
};
use makepad_video::stream_decoder::FileTrack;
use makepad_video::{
    AudioStreamDecoder, CloseRequest, DecodedFrame, StreamVideoCodec, VideoFileError, VideoMatrix, VideoRange, VideoStreamDecoder,
    VideoTransfer,
};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    fs::File,
    io::{Read, Seek, SeekFrom},
    ops::Range,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError},
        Arc, OnceLock, Weak,
    },
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Default)]
pub struct Mp4SessionOptions {
    pub autoplay: bool,
    pub looping: bool,
}

/// A block of a movie's decoded sound.
pub struct SoundChunk {
    /// Interleaved left and right samples at the decoder's output rate.
    pub pcm: Vec<f32>,
    pub rate: u32,
    /// Frame index from movie time zero, after the audio edit.
    pub start: u64,
    pub generation: u64,
    pub last: bool,
}

#[derive(Default)]
struct SoundTime {
    enabled: AtomicBool,
    generation: AtomicU64,
    reported_generation: AtomicU64,
    played_pts: AtomicI64,
    end_generation: AtomicU64,
    end_pts: AtomicI64,
    level: AtomicU32,
    closed_at: OnceLock<Instant>,
    close: CloseRequest,
    #[cfg(test)]
    worker_rounds: AtomicU64,
    #[cfg(test)]
    paused_sound_frames: AtomicU64,
}

impl SoundTime {
    fn active(&self) -> bool {
        self.enabled.load(Ordering::Acquire) && !self.close.is_closed()
    }

    fn close(&self) {
        self.closed_at.get_or_init(Instant::now);
        self.close.close();
    }
}

/// The session's sound for the app's voice. Use off the audio callback.
pub struct Mp4Audio {
    chunks: Receiver<SoundChunk>,
    buffers: SyncSender<Vec<f32>>,
    time: Arc<SoundTime>,
    // The voice can outlive the session. Only Controls keeps the command channel open.
    wake: Weak<SyncSender<Command>>,
}

impl Mp4Audio {
    /// No sound will come because the movie has no playable sound, decoding failed, or the session closed.
    pub fn closed(&self) -> bool { self.time.close.is_closed() }

    /// The session's current gain from zero to one, including mute.
    pub fn level(&self) -> f32 { f32::from_bits(self.time.level.load(Ordering::Relaxed)) }

    /// The session's seek generation. A seek or a loop changes it at once, before any chunk of
    /// the new generation exists; chunks of any other are no longer given.
    pub fn generation(&self) -> u64 { self.time.generation.load(Ordering::Acquire) }

    fn wake_worker(&self) {
        if let Some(tx) = self.wake.upgrade() {
            // A full channel already has a command that will wake the worker.
            let _ = tx.try_send(Command::Wake);
        }
    }

    /// Take a current-generation chunk without waiting.
    pub fn try_next(&mut self) -> Option<SoundChunk> {
        while let Ok(chunk) = self.chunks.try_recv() {
            if self.time.active() && chunk.generation == self.time.generation.load(Ordering::Acquire) {
                self.wake_worker();
                return Some(chunk);
            }
            self.recycle(chunk.pcm);
        }
        None
    }

    /// Offer the worker a spare buffer without waiting.
    pub fn recycle(&mut self, pcm: Vec<f32>) {
        let _ = self.buffers.try_send(pcm);
        self.wake_worker();
    }

    /// Report the voice's absolute position in frames at the given rate.
    pub fn played(&self, generation: u64, frame: u64, rate: u32) {
        if rate != 0 && self.time.active() && self.time.generation.load(Ordering::Acquire) == generation {
            // The handle is the sole writer. Publishing a generation admits its first position.
            self.time.played_pts.store(sound_pts(frame, rate), Ordering::Release);
            self.time.reported_generation.store(generation, Ordering::Release);
        }
    }
}

impl Drop for Mp4Audio {
    fn drop(&mut self) {
        self.time.close();
        self.wake_worker();
    }
}

struct SoundOutput {
    chunks: SyncSender<SoundChunk>,
    buffers: Receiver<Vec<f32>>,
    time: Arc<SoundTime>,
}

fn sound_channel(wake: Weak<SyncSender<Command>>) -> (SoundOutput, Mp4Audio) {
    let (out, chunks) = mpsc::sync_channel(8);
    let (buffers, spare) = mpsc::sync_channel(8);
    let time = Arc::new(SoundTime {
        reported_generation: AtomicU64::new(u64::MAX),
        end_generation: AtomicU64::new(u64::MAX),
        level: AtomicU32::new(1f32.to_bits()),
        ..Default::default()
    });
    (SoundOutput { chunks: out, buffers: spare, time: time.clone() }, Mp4Audio { chunks, buffers, time, wake })
}

fn sound_frame(pts: i64, rate: u32) -> u64 {
    (u128::from(pts.max(0) as u64) * u128::from(rate) / 10_000_000) as u64
}

fn sound_pts(frame: u64, rate: u32) -> i64 {
    (u128::from(frame) * 10_000_000 / u128::from(rate)).min(i64::MAX as u128) as i64
}

#[derive(Default)]
struct PcmChunks {
    rate: u32,
    channels: usize,
    skip: u64,
    remaining: u64,
    start: u64,
    decoded: Vec<f32>,
    at: usize,
    chunk: Vec<f32>,
    eof: bool,
    logged_full: bool,
}

enum SoundStep { Input, Sent, Full, End }

impl PcmChunks {
    fn set_format(&mut self, rate: u32, channels: u8, edit: Option<AudioEdit>, origin: i64, target: i64) {
        let (skip, length) = edit.map_or((0, u64::MAX), |edit| edit.in_samples(rate));
        self.rate = rate;
        self.channels = usize::from(channels);
        self.start = sound_frame(target, rate);
        // Packet DTS was truncated to 100 ns by the index. Round back to its sample boundary.
        let first = (i128::from(origin) * i128::from(rate) + 5_000_000).div_euclid(10_000_000);
        let skip = i128::from(skip) + i128::from(self.start) - first;
        self.skip = skip.clamp(0, i128::from(u64::MAX)) as u64;
        self.remaining = length.saturating_sub(self.start);
    }

    fn trim(&mut self) {
        let frames = (self.decoded.len() / self.channels) as u64;
        let skip = frames.min(self.skip);
        self.skip -= skip;
        let keep = (frames - skip).min(self.remaining);
        self.remaining -= keep;
        self.at = skip as usize * self.channels;
        self.decoded.truncate(self.at + keep as usize * self.channels);
        self.eof |= self.remaining == 0;
    }

    fn forward(&mut self, out: &SoundOutput, generation: u64) -> SoundStep {
        if self.rate == 0 { return if self.eof { SoundStep::End } else { SoundStep::Input }; }
        if self.chunk.capacity() == 0 {
            self.chunk = out.buffers.try_recv().unwrap_or_default();
            self.chunk.clear();
            self.chunk.reserve_exact(SOUND_CHUNK_FRAMES * 2);
        }
        let frames = ((self.decoded.len() - self.at) / self.channels)
            .min(SOUND_CHUNK_FRAMES - self.chunk.len() / 2);
        let next = self.at + frames * self.channels;
        let samples = &self.decoded[self.at..next];
        if self.channels == 1 {
            self.chunk.extend(samples.iter().flat_map(|&v| [v, v]));
        } else {
            self.chunk.extend_from_slice(samples);
        }
        self.at = next;
        let consumed = next == self.decoded.len();
        // Keep even an exactly-full chunk until another frame or EOS settles its last flag.
        if consumed && !self.eof { return SoundStep::Input; }
        let last = consumed && self.eof;
        let chunk = SoundChunk { pcm: std::mem::take(&mut self.chunk), rate: self.rate,
            start: self.start, generation, last };
        let count = chunk.pcm.len() / 2;
        match out.chunks.try_send(chunk) {
            Ok(()) => {
                self.start += count as u64;
                if last {
                    out.time.end_pts.store(sound_pts(self.start, self.rate), Ordering::Relaxed);
                    out.time.end_generation.store(generation, Ordering::Release);
                    SoundStep::End
                } else {
                    SoundStep::Sent
                }
            }
            Err(TrySendError::Full(chunk)) => {
                if !self.logged_full {
                    eprintln!("MP4 sound queue full; retaining PCM until the voice drains it");
                    self.logged_full = true;
                }
                self.chunk = chunk.pcm;
                SoundStep::Full
            }
            Err(TrySendError::Disconnected(_)) => SoundStep::End,
        }
    }
}

struct SoundTrack {
    name: &'static str,
    edit: Option<AudioEdit>,
}

enum SoundSource { Aac(AudioStreamDecoder), Pcm(PcmFormat) }

struct SoundDecoder {
    source: SoundSource,
    pcm: PcmChunks,
    origin: i64,
    target: i64,
}

fn pcm_to_f32(bytes: &[u8], format: PcmFormat, out: &mut Vec<f32>) {
    let width = usize::from(format.bits / 8);
    // Align the sign bit at bit 31 for all three integer widths.
    out.extend(bytes.chunks_exact(width).map(|sample| {
        let mut word = [0; 4];
        let value = if format.little_endian {
            word[4 - width..].copy_from_slice(sample);
            i32::from_le_bytes(word)
        } else {
            word[..width].copy_from_slice(sample);
            i32::from_be_bytes(word)
        };
        value as f32 / 2147483648.
    }));
}

impl From<VideoFileError> for Mp4SessionError {
    fn from(e: VideoFileError) -> Self { Self::Decoder(e.to_string()) }
}

impl From<std::io::Error> for Mp4SessionError {
    fn from(e: std::io::Error) -> Self { Self::Io(e.to_string()) }
}

fn read_range(file: &mut File, extent: Range<u64>, length: u64, out: &mut Vec<u8>) -> Result<(), Mp4SessionError> {
    let size = extent.end.checked_sub(extent.start).filter(|_| extent.end <= length)
        .and_then(|n| usize::try_from(n).ok()).ok_or(Mp4Error::Malformed("file range"))?;
    file.seek(SeekFrom::Start(extent.start))?;
    out.clear();
    out.try_reserve(size).map_err(|e| Mp4SessionError::Io(e.to_string()))?;
    out.resize(size, 0);
    file.read_exact(out)?;
    Ok(())
}

struct Movie {
    file: File,
    length: u64,
    demux: Demux,
    track: FileTrack,
    prefix_size: u8,
    sets: Vec<u8>,
    sample: Vec<u8>,
    annex_b: Vec<u8>,
    ended: bool,
    sound: Option<SoundTrack>,
}

impl Movie {
    fn open(path: &Path) -> Result<Self, Mp4SessionError> {
        let mut file = File::open(path)?;
        let length = file.metadata()?.len();
        let mut read = |pos: u64, n: usize| {
            let end = pos.saturating_add(n as u64).min(length);
            let mut bytes = Vec::new();
            read_range(&mut file, pos..end, length, &mut bytes)?;
            Ok::<_, Mp4SessionError>(bytes)
        };
        let mut io_error = None;
        let mut index_read = |pos, n| read(pos, n).map_err(|e| {
            let message = e.to_string();
            io_error = Some(e);
            message
        });
        let header = locate_moov(length, &mut index_read);
        let header = match header {
            Ok(header) => header,
            Err(e) => return Err(io_error.unwrap_or_else(|| e.into())),
        };
        let start = header.offset.checked_add(header.header_len).ok_or(Mp4Error::Malformed("moov offset"))?;
        let end = match header.size {
            Some(size) => header.offset.checked_add(size).ok_or(Mp4Error::Malformed("moov size"))?,
            None => length,
        };
        let size = end.checked_sub(start).filter(|_| end <= length).ok_or(Mp4Error::Malformed("moov extent"))?;
        if size > MAX_MOOV_BYTES { return Err(Mp4Error::TooLarge.into()); }
        let moov = match index_read(start, size as usize) {
            Ok(bytes) => bytes,
            Err(_) => return Err(io_error.unwrap()),
        };
        let demux = match Demux::new(&moov, length) {
            Err(Mp4SessionError::Index(Mp4Error::Fragmented)) => {
                Demux::fragmented(&moov, end, length, &mut index_read)
                    .map_err(|e| io_error.unwrap_or(e))?
            }
            result => result?,
        };
        let sound = match (demux.sound(), &demux.audio) {
            (_, SoundIndex::Unplayable(e)) => { eprintln!("MP4 plays without sound: {e}"); None }
            (Some(SoundSetup::Aac(aac)), SoundIndex::Packets(samples)) if !samples.is_empty() => {
                if aac.channels > 2 {
                    eprintln!("MP4 plays without sound: AAC has {} channels", aac.channels);
                    None
                } else if !AudioStreamDecoder::decodes_aac() {
                    eprintln!("MP4 plays without sound: AAC decoder unavailable");
                    None
                } else {
                    match audio_edit(&moov) {
                        Ok(edit) => Some(SoundTrack { name: "AAC", edit }),
                        Err(e) => { eprintln!("MP4 plays without sound: {e}"); None }
                    }
                }
            }
            (Some(SoundSetup::Pcm(format)), SoundIndex::Pcm { runs, .. }) if !runs.is_empty() => {
                if format.channels > 2 {
                    eprintln!("MP4 plays without sound: PCM has {} channels", format.channels);
                    None
                } else {
                    Some(SoundTrack { name: "PCM", edit: None })
                }
            }
            _ => { eprintln!("MP4 has no playable AAC or PCM track"); None }
        };
        if sound.is_some() {
            let first_ms = match &demux.audio {
                SoundIndex::Packets(samples) => i128::from(samples[0].dts_100ns) / 10_000,
                SoundIndex::Pcm { format, runs } => i128::from(runs[0].first) * 1000 / i128::from(format.rate),
                _ => 0,
            };
            if first_ms < 0 { eprintln!("MP4 sound before the first picture is skipped: {} ms", -first_ms); }
        }
        let (codec, prefix_size) = match &demux.video.codec {
            VideoCodec::H264 { nal_length_size, .. } => (StreamVideoCodec::H264, *nal_length_size),
            VideoCodec::Hevc { nal_length_size, .. } => (StreamVideoCodec::Hevc, *nal_length_size),
            VideoCodec::Other(_) => return Err(Mp4SessionError::Unsupported("unsupported video codec")),
        };
        let sets = parameter_sets_annex_b(&demux.video.codec);
        let track = FileTrack {
            codec, width: demux.video.width, height: demux.video.height,
            pictures: demux.video.samples.len().try_into().map_err(|_| Mp4Error::TooLarge)?,
            duration_100ns: demux.video.duration_100ns,
        };
        Ok(Self { file, length, demux, track, prefix_size, sets,
            sample: Vec::new(), annex_b: Vec::new(), ended: false, sound })
    }

    fn open_sound(&mut self, target: i64, close: CloseRequest) -> Result<SoundDecoder, Mp4SessionError> {
        let origin = self.demux.seek_sound(target);
        let mut pcm = PcmChunks::default();
        let source = match self.demux.sound().unwrap() {
            SoundSetup::Aac(aac) => SoundSource::Aac(AudioStreamDecoder::new_aac(&aac.config, aac.sample_rate, aac.channels, close)?),
            SoundSetup::Pcm(format) => {
                pcm.set_format(format.rate, format.channels as u8, None, origin, target);
                SoundSource::Pcm(*format)
            }
        };
        Ok(SoundDecoder { source, pcm, origin, target })
    }

    fn sound_step(&mut self, sound: &mut SoundDecoder, out: &SoundOutput, generation: u64)
        -> Result<SoundStep, Mp4SessionError>
    {
        let pcm = &mut sound.pcm;
        match pcm.forward(out, generation) {
            SoundStep::Input => {}
            step => return Ok(step),
        }
        pcm.decoded.clear();
        let packet = self.demux.next_packet(PacketKind::Audio);
        if let Some(p) = &packet {
            if p.range.is_empty() {
                self.sample.clear();
            } else {
                read_range(&mut self.file, p.range.clone(), self.length, &mut self.sample)?;
            }
        } else {
            pcm.eof = true;
        }
        match &mut sound.source {
            SoundSource::Aac(decoder) => {
                if let Some(p) = packet {
                    decoder.push_packet_into(&self.sample, p.pts_100ns, &mut pcm.decoded)?;
                } else {
                    decoder.flush_into(&mut pcm.decoded)?;
                }
                if pcm.rate == 0 {
                    let Some((rate, channels)) = decoder.output_format() else {
                        if pcm.eof { return Err(Mp4SessionError::Decoder("AAC ended without decoded sound".into())); }
                        return Ok(SoundStep::Input);
                    };
                    if !(1..=2).contains(&channels) {
                        return Err(Mp4SessionError::Decoder(format!("AAC decoded to {channels} channels")));
                    }
                    pcm.set_format(rate, channels, self.sound.as_ref().unwrap().edit, sound.origin, sound.target);
                }
            }
            SoundSource::Pcm(format) => if let Some(p) = packet {
                if p.range.is_empty() {
                    pcm.decoded.resize(p.pcm_frames as usize * pcm.channels, 0.);
                } else {
                    pcm_to_f32(&self.sample, *format, &mut pcm.decoded);
                }
            },
        }
        pcm.trim();
        Ok(SoundStep::Input)
    }

    fn feed(&mut self, decoder: &mut VideoStreamDecoder, out: &mut Vec<DecodedFrame>) -> Result<(), Mp4SessionError> {
        match self.demux.next_packet(PacketKind::Video) {
            Some(p) => {
                read_range(&mut self.file, p.range, self.length, &mut self.sample)?;
                self.annex_b.clear();
                if p.sync { self.annex_b.extend_from_slice(&self.sets); }
                sample_to_annex_b(&self.sample, self.prefix_size, &mut self.annex_b)?;
                decoder.push_packet_into(&self.annex_b, p.pts_100ns, out)?;
            }
            None => {
                decoder.end_input()?;
                self.ended = true;
            }
        }
        Ok(())
    }
}

pub struct FirstPicture {
    pub frame: DecodedFrame,
    pub duration_ms: u64,
}

/// Decode the first picture in presentation order on the caller's thread.
pub fn first_picture(path: &Path, close: &CloseRequest) -> Result<FirstPicture, Mp4SessionError> {
    let check_open = || {
        if close.is_closed() { Err(Mp4SessionError::Decoder("closed".into())) } else { Ok(()) }
    };
    check_open()?;
    let mut movie = Movie::open(path)?;
    let mut decoder = VideoStreamDecoder::new_file(&movie.track)?;
    let start = movie.demux.video_at;
    let mut frames = Vec::new();
    loop {
        check_open()?;
        if frames.is_empty() { decoder.ready_into(&mut frames)?; }
        if decoder.take_restart() {
            movie.demux.video_at = start;
            movie.ended = false;
        }
        if let Some(frame) = frames.drain(..).next() {
            return Ok(FirstPicture { frame, duration_ms: (movie.demux.video.duration_100ns.max(0) / 10_000) as u64 });
        }
        if !movie.ended && decoder.wants_input() {
            movie.feed(&mut decoder, &mut frames)?;
        } else if decoder.finished() {
            return Err(Mp4SessionError::Decoder("movie ended without a decoded picture".into()));
        } else {
            std::thread::park_timeout(Duration::from_millis(1));
        }
    }
}

enum Command {
    Wake,
    Play(bool),
    TakeSound(i64),
    Seek(u64, i64),
    Rate(f64),
    Loop(bool),
    Recycle(Vec<u8>),
}

enum Output {
    Frame(u64, DecodedFrame),
    End(u64, bool),
}

struct Worker {
    commands: Receiver<Command>,
    output: SyncSender<Output>,
    sound: SoundOutput,
    sound_target: Option<i64>,
    status: SyncSender<Result<PlaybackPrepared, String>>,
    generation: u64,
    target: i64,
    playing: bool,
    rate: f64,
    looping: bool,
    preview: bool,
    prepared: bool,
    reported_hdr: bool,
    at_end: bool,
    seek_pending: bool,
    #[cfg(test)]
    on_end_input: Option<Box<dyn FnOnce() + Send>>,
    batch: Vec<DecodedFrame>,
}

impl Worker {
    fn command(&mut self, cmd: Command, decoder: &mut VideoStreamDecoder) {
        match cmd {
            Command::Wake => {}
            Command::TakeSound(target) => self.sound_target = Some(target),
            Command::Play(playing) => self.playing = playing,
            Command::Rate(rate) => self.rate = rate,
            Command::Loop(looping) => self.looping = looping,
            Command::Recycle(buffer) => decoder.recycle(buffer),
            Command::Seek(generation, target) => {
                self.at_end = false;
                self.generation = generation;
                self.target = target;
                self.sound_target = Some(target);
                self.preview = true;
                self.batch.clear();
                self.seek_pending = true;
            }
        }
    }

    fn run(&mut self, path: &Path) -> Result<(), Mp4SessionError> {
        let mut movie = Movie::open(path)?;
        if movie.sound.is_none() { self.sound.time.close(); }
        let mut decoder = VideoStreamDecoder::new_file(&movie.track)?;
        let mut start = movie.demux.video_at;
        let mut sound = None;
        let duration_ms = (movie.demux.video.duration_100ns.max(0) / 10_000) as u128;
        loop {
            #[cfg(test)]
            self.sound.time.worker_rounds.fetch_add(1, Ordering::Relaxed);
            loop {
                match self.commands.try_recv() {
                    Ok(cmd) => self.command(cmd, &mut decoder),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                }
            }
            if self.seek_pending {
                drop(decoder);
                movie.demux.seek(self.target);
                start = movie.demux.video_at;
                if self.sound.time.active() {
                    // A paused voice can remain at a time between pictures indefinitely.
                    // Decode the picture covering that time for its preview.
                    // An open GOP can have a leading picture beyond the next sync sample in
                    // decode order. Missing it can give an earlier preview, never a later one.
                    let gop = &movie.demux.video.samples[start..];
                    self.target = gop.iter().enumerate().take_while(|(i, s)| *i == 0 || !s.sync)
                        .map(|(_, s)| s.pts_100ns).filter(|&pts| pts <= self.target).max().unwrap_or(self.target);
                }
                movie.ended = false;
                decoder = VideoStreamDecoder::new_file(&movie.track)?;
                self.seek_pending = false;
            }
            let mut progressed = self.advance_sound(&mut movie, &mut sound);
            if self.at_end || (!self.playing && !self.preview && self.prepared) {
                if progressed { continue; }
                #[cfg(test)]
                if let Some(sound) = &sound {
                    self.sound.time.paused_sound_frames.store(sound.pcm.start, Ordering::Release);
                }
                match self.commands.recv() {
                    Ok(cmd) => self.command(cmd, &mut decoder),
                    Err(_) => return Ok(()),
                }
                continue;
            }
            if self.batch.is_empty() {
                decoder.ready_into(&mut self.batch)?;
                // Pop from the end so forwarding a batch preserves presentation order.
                self.batch.reverse();
            }
            if decoder.take_restart() {
                // Only the refused video input is replayed. AAC keeps its decoder and cursor.
                movie.demux.video_at = start;
                movie.ended = false;
            }
            while let Some(frame) = self.batch.pop() {
                if !self.prepared {
                    let info = PlaybackPrepared::new(frame.width, frame.height, duration_ms, true,
                        vec![format!("{:?}", movie.track.codec)], movie.sound.iter().map(|s| s.name.into()).collect());
                    if self.status.try_send(Ok(info)).is_err() { return Ok(()); }
                    self.prepared = true;
                }
                if frame.color.transfer != VideoTransfer::Sdr && !self.reported_hdr {
                    eprintln!("MP4 displays {:?} without tone mapping", frame.color.transfer);
                    self.reported_hdr = true;
                }
                if frame.pts_100ns < self.target {
                    decoder.recycle(frame.nv12);
                    progressed = true;
                    continue;
                }
                match self.output.try_send(Output::Frame(self.generation, frame)) {
                    Ok(()) => {
                        progressed = true;
                        self.preview = false;
                        if !self.playing { break; }
                    }
                    Err(TrySendError::Full(Output::Frame(_, frame))) => {
                        self.batch.push(frame);
                        break;
                    }
                    Err(TrySendError::Disconnected(_)) => return Ok(()),
                    _ => unreachable!(),
                }
            }
            if self.batch.is_empty() && !movie.ended && decoder.wants_input() {
                movie.feed(&mut decoder, &mut self.batch)?;
                #[cfg(test)]
                if movie.ended {
                    if let Some(observe) = self.on_end_input.take() { observe(); }
                }
                self.batch.reverse();
                progressed = true;
            } else if self.batch.is_empty() && decoder.finished() && sound.is_none() {
                if !self.prepared { return Err(Mp4SessionError::Decoder("movie ended without a decoded picture".into())); }
                match self.output.try_send(Output::End(self.generation, self.looping)) {
                    Ok(()) => self.at_end = true,
                    Err(TrySendError::Full(_)) => {}
                    Err(TrySendError::Disconnected(_)) => return Ok(()),
                }
            }
            if progressed { continue; }
            if !self.wait(&mut decoder) { return Ok(()); }
        }
    }

    fn advance_sound(&mut self, movie: &mut Movie, decoder: &mut Option<SoundDecoder>) -> bool {
        let target = self.sound_target.take();
        if self.rate != 1. || !self.sound.time.active()
            || self.generation != self.sound.time.generation.load(Ordering::Acquire) {
            *decoder = None;
            return false;
        }
        let result = match target {
            Some(target) => movie.open_sound(target, self.sound.time.close.clone())
                .map(|new| { *decoder = Some(new); SoundStep::Input }),
            None => match decoder {
                Some(decoder) => movie.sound_step(decoder, &self.sound, self.generation),
                None => return false,
            },
        };
        match result {
            Ok(SoundStep::Input | SoundStep::Sent) => true,
            Ok(SoundStep::Full) => false,
            Ok(SoundStep::End) => { *decoder = None; false }
            Err(e) => {
                if !self.sound.time.close.is_closed() { eprintln!("MP4 plays without sound: {e}"); }
                self.sound.time.close();
                *decoder = None;
                false
            }
        }
    }

    fn wait(&mut self, decoder: &mut VideoStreamDecoder) -> bool {
        // Video decoder progress has no control message.
        let wait = Duration::from_secs_f64((0.01 / self.rate).clamp(0.001, 0.1));
        match self.commands.recv_timeout(wait) {
            Ok(cmd) => { self.command(cmd, decoder); true }
            Err(RecvTimeoutError::Timeout) => true,
            Err(RecvTimeoutError::Disconnected) => false,
        }
    }
}

struct Controls {
    tx: Arc<SyncSender<Command>>,
    pending: VecDeque<Command>,
    recycle: Option<Vec<u8>>,
    logged_full: bool,
}

impl Controls {
    fn retry(&mut self) {
        if let Some(buffer) = self.recycle.take() {
            if let Err(TrySendError::Full(Command::Recycle(buffer))) = self.tx.try_send(Command::Recycle(buffer)) {
                self.recycle = Some(buffer);
                return;
            }
        }
        while let Some(command) = self.pending.pop_front() {
            if let Err(TrySendError::Full(command)) = self.tx.try_send(command) {
                self.pending.push_front(command);
                return;
            }
        }
    }

    fn send(&mut self, command: Command) {
        // A seek supersedes an unsent seek, and each playback setting supersedes itself.
        self.pending.retain(|old| std::mem::discriminant(old) != std::mem::discriminant(&command));
        self.pending.push_back(command);
        self.retry();
    }

    fn recycle(&mut self, buffer: Vec<u8>) {
        self.retry();
        if self.recycle.is_some() {
            if !self.logged_full {
                eprintln!("MP4 recycle queue full twice; releasing the older picture on the UI thread");
                self.logged_full = true;
            }
            self.recycle = Some(buffer);
        } else if let Err(TrySendError::Full(Command::Recycle(buffer))) = self.tx.try_send(Command::Recycle(buffer)) {
            self.recycle = Some(buffer);
        }
    }
}

// On close, transfer ownership of the receiving end and its queued pictures before dropping
// the command sender. The worker disposes of them after its decode loop exits.
struct ReturnOnClose {
    _output: Receiver<Output>,
    _future: Option<DecodedFrame>,
    _shown: Option<(i64, YuvPlaneData)>,
    _recycle: Option<Vec<u8>>,
}

struct Clock {
    sound: Arc<SoundTime>,
    sound_target: Option<i64>,
    pts: i64,
    since: Option<Instant>,
    rate: f64,
    #[cfg(test)]
    now: Option<Instant>,
}

impl Clock {
    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = self.now { return now; }
        Instant::now()
    }

    fn position(&mut self) -> i64 {
        if let Some(target) = self.sound_target {
            let generation = self.sound.generation.load(Ordering::Acquire);
            let reported = self.sound.reported_generation.load(Ordering::Acquire) == generation;
            let position = if reported {
                self.sound.played_pts.load(Ordering::Acquire)
            } else {
                target
            };
            if !self.sound.close.is_closed() {
                if reported && self.sound.end_generation.load(Ordering::Acquire) == generation
                    && position >= self.sound.end_pts.load(Ordering::Relaxed) {
                    // The voice has played its last sample. Wall time carries the remaining pictures.
                    self.reset(position, self.since.is_some());
                    self.sound_target = None;
                }
                return position;
            }
            // The voice may disappear between UI frames. Resume from its final report at drop.
            self.pts = position;
            if let Some(since) = &mut self.since {
                *since = (*since).max(*self.sound.closed_at.get().unwrap());
            }
            self.sound_target = None;
        }
        let Some(start) = self.since else { return self.pts };
        let nanos = self.now().saturating_duration_since(start).as_nanos();
        let elapsed = if self.rate == 1.0 {
            (nanos / 100).min(i64::MAX as u128) as i64
        } else {
            (nanos as f64 * self.rate / 100.0) as i64
        };
        self.pts.saturating_add(elapsed)
    }

    fn reset(&mut self, pts: i64, running: bool) {
        self.pts = pts;
        self.since = running.then(|| self.now());
    }

    fn preview(&mut self, picture: i64, running: bool) {
        // A voice can play to its end before a seek's preview arrives. The clock never goes back.
        let position = self.position().max(picture);
        self.reset(position, running);
    }
}

pub struct Mp4Session {
    controls: Option<RefCell<Controls>>,
    status: Receiver<Result<PlaybackPrepared, String>>,
    output: Option<Receiver<Output>>,
    close: SyncSender<ReturnOnClose>,
    thread: Option<TaskHandle<()>>,
    error: Option<String>,
    prepared: bool,
    duration_ms: u128,
    clock: RefCell<Clock>,
    playing: bool,
    loop_override: Option<bool>,
    audio: Option<Mp4Audio>,
    generation: Cell<u64>,
    clear_pictures: Cell<bool>,
    volume: Cell<f32>,
    muted: Cell<bool>,
    preview: bool,
    take_pending: Cell<bool>, // A voice was taken while a preview picture was still due.
    future: Option<DecodedFrame>,
    shown: Option<(i64, YuvPlaneData)>,
    end_pending: Option<bool>,
    eos: bool,
    completed: bool,
}

impl Mp4Session {
    pub fn open(path: &Path, options: Mp4SessionOptions, spawner: &ThreadSpawner) -> Self {
        Self::start(path, options, spawner, #[cfg(test)] None)
    }

    fn start(path: &Path, options: Mp4SessionOptions, spawner: &ThreadSpawner,
        #[cfg(test)] on_end_input: Option<Box<dyn FnOnce() + Send>>) -> Self {
        let path = path.to_owned();
        // One slot per control kind plus room for the four pictures handed back from the channel.
        let (tx, commands) = mpsc::sync_channel(8);
        let (output, pictures) = mpsc::sync_channel(4);
        // Prepared once, followed by at most one terminal decode error.
        let (status, prepared) = mpsc::sync_channel(2);
        let (close, returned) = mpsc::sync_channel(1);
        let tx = Arc::new(tx);
        let (sound, audio) = sound_channel(Arc::downgrade(&tx));
        let time = audio.time.clone();
        let result = spawner.spawn_worker(ThreadOptions { name: Some("MP4 playback".into()), ..Default::default() }, move || {
            let mut worker = Worker {
                commands, output, sound, sound_target: None, status, generation: 0, target: 0,
                playing: options.autoplay, rate: 1., looping: options.looping, preview: true,
                prepared: false, reported_hdr: false, at_end: false, seek_pending: false, #[cfg(test)] on_end_input, batch: Vec::new(),
            };
            if let Err(error) = worker.run(&path) {
                eprintln!("MP4 playback stopped: {error}");
                worker.sound.time.close();
                let _ = worker.status.try_send(Err(error.to_string()));
                // Keep the receiver alive so cleanup can give back outstanding allocations.
            }
            let _ = returned.recv();
        });
        let (thread, error) = match result {
            Ok(t) => (Some(t), None),
            Err(e) => (None, Some(e.to_string())),
        };
        Self {
            controls: Some(RefCell::new(Controls { tx, pending: VecDeque::new(), recycle: None, logged_full: false })),
            status: prepared, output: Some(pictures), close, thread, error, prepared: false, duration_ms: 0,
            clock: RefCell::new(Clock { sound: time, sound_target: None, pts: 0, since: None, rate: 1., #[cfg(test)] now: None }),
            audio: Some(audio), generation: Cell::new(0),
            clear_pictures: Cell::new(false), volume: Cell::new(1.), muted: Cell::new(false),
            playing: options.autoplay, loop_override: None, preview: true, take_pending: Cell::new(false),
            future: None, shown: None, end_pending: None, eos: false, completed: false,
        }
    }

    /// Take the movie's voice once, at any time after open. A movie without playable sound
    /// gives a voice that is closed by the time it is prepared. Dropping it resumes silent playback.
    /// If a preview picture is pending, sound starts once that picture has been polled.
    pub fn take_audio(&mut self) -> Option<Mp4Audio> {
        let audio = self.audio.take()?;
        let mut clock = self.clock.borrow_mut();
        if clock.rate == 1. {
            if self.preview {
                self.take_pending.set(true);
            } else {
                let target = clock.position();
                self.start_sound(&mut clock, target);
            }
        }
        Some(audio)
    }

    /// Start the taken voice at the target and hold the clock there until its first report.
    fn start_sound(&self, clock: &mut Clock, target: i64) {
        if clock.sound.close.is_closed() { return; }
        clock.sound_target = Some(target);
        clock.sound.enabled.store(true, Ordering::Release);
        self.send(Command::TakeSound(target));
    }

    /// Gain for the app's voice, including the session mute setting.
    pub fn sound_level(&self) -> f32 {
        if self.muted.get() { 0. } else { self.volume.get() }
    }

    fn publish_sound_level(&self) {
        self.clock.borrow().sound.level.store(self.sound_level().to_bits(), Ordering::Relaxed);
    }

    pub fn set_looping(&mut self, looping: bool) {
        self.loop_override = Some(looping);
        self.send(Command::Loop(looping));
    }

    fn send(&self, command: Command) {
        if let Some(controls) = &self.controls { controls.borrow_mut().send(command); }
    }

    fn recycle(&self, buffer: Vec<u8>) {
        if let Some(controls) = &self.controls { controls.borrow_mut().recycle(buffer); }
    }

    fn schedule_seek(&self, clock: &mut Clock, pts: i64) {
        self.take_pending.set(false);
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        clock.sound.generation.store(generation, Ordering::Release);
        let audible = self.audio.is_none() && clock.rate == 1. && !clock.sound.close.is_closed();
        clock.sound.enabled.store(audible, Ordering::Release);
        clock.sound_target = audible.then_some(pts);
        clock.reset(pts, false);
        self.clear_pictures.set(true);
        self.send(Command::Seek(generation, pts));
    }

    fn clear_for_seek(&mut self) {
        self.clear_pictures.set(false);
        self.preview = true;
        self.eos = false;
        self.completed = false;
        self.end_pending = None;
        if let Some(frame) = self.future.take() { self.recycle(frame.nv12); }
        if let Some((_, planes)) = self.shown.take() { self.recycle(planes.y); }
    }

    fn restart(&mut self, pts: i64) {
        self.schedule_seek(&mut self.clock.borrow_mut(), pts);
        self.clear_for_seek();
    }

    fn deliver(&mut self, frame: DecodedFrame) {
        if self.preview {
            self.preview = false;
            let mut clock = self.clock.borrow_mut();
            clock.preview(frame.pts_100ns, self.playing);
            if self.take_pending.take() && clock.rate == 1. {
                self.start_sound(&mut clock, frame.pts_100ns);
            }
        }
        let matrix = match frame.color.matrix {
            VideoMatrix::Bt709 => YuvColorMatrix::BT709,
            VideoMatrix::Bt601 => YuvColorMatrix::BT601,
            VideoMatrix::Bt2020 => YuvColorMatrix::BT2020,
        };
        let planes = YuvPlaneData {
            width: frame.width, height: frame.height, layout: YuvLayout::Nv12,
            matrix, full_range: frame.color.range == VideoRange::Full,
            y: frame.nv12, u: Vec::new(), v: Vec::new(),
            y_stride: 0, u_stride: 0, v_stride: 0,
        };
        if let Some((_, replaced)) = self.shown.replace((frame.pts_100ns, planes)) { self.recycle(replaced.y); }
    }
}

impl MediaPlaybackSession for Mp4Session {
    fn check_prepared(&mut self) -> Option<Result<PlaybackPrepared, String>> {
        if let Some(error) = self.error.take() { return Some(Err(error)); }
        let result = self.status.try_recv().ok()?;
        match &result {
            Ok(info) => {
                self.prepared = true;
                self.duration_ms = info.duration_ms;
            }
            Err(_) => { self.prepared = false; self.playing = false; }
        }
        Some(result)
    }

    fn poll_frame(&mut self) -> bool {
        if self.clear_pictures.get() { self.clear_for_seek(); }
        if let Some(controls) = &self.controls { controls.borrow_mut().retry(); }
        if !self.prepared { return false; }
        if let Some(loop_at_end) = self.end_pending {
            if self.shown.is_some() { return true; }
            let duration = (self.duration_ms.saturating_mul(10_000)).min(i64::MAX as u128) as i64;
            if self.clock.borrow_mut().position() >= duration || self.preview {
                if self.loop_override.unwrap_or(loop_at_end) && self.playing {
                    self.restart(0);
                } else {
                    self.end_pending = None;
                    self.eos = true;
                    self.completed = true;
                    self.preview = false;
                    self.playing = false;
                    self.send(Command::Play(false));
                    self.clock.borrow_mut().reset(duration, false);
                }
            }
            return false;
        }
        // At most the four outstanding channel slots per poll, stopping at the first future PTS.
        for _ in 0..4 {
            let frame = if let Some(frame) = self.future.take() {
                frame
            } else {
                match self.output.as_ref().and_then(|out| out.try_recv().ok()) {
                    Some(Output::Frame(epoch, frame)) if epoch == self.generation.get() => frame,
                    Some(Output::Frame(_, frame)) => { self.recycle(frame.nv12); continue; }
                    Some(Output::End(epoch, looping)) => {
                        if epoch == self.generation.get() { self.end_pending = Some(looping); break; }
                        continue;
                    }
                    None => break,
                }
            };
            let due = {
                let mut clock = self.clock.borrow_mut();
                let position = clock.position();
                if self.preview && clock.sound_target.is_none() { true }
                else { (self.playing || self.preview) && frame.pts_100ns <= position }
            };
            if !due {
                self.future = Some(frame);
                break;
            }
            self.deliver(frame);
        }
        self.shown.is_some()
    }

    fn take_yuv_frame(&mut self) -> Option<YuvPlaneData> { self.shown.take().map(|(_, planes)| planes) }
    fn recycle_yuv_frame(&mut self, planes: YuvPlaneData) { self.recycle(planes.y); }
    fn check_eos(&mut self) -> bool { std::mem::take(&mut self.eos) }

    fn play(&mut self) {
        if !self.playing {
            self.playing = true;
            if self.completed { self.restart(0); }
            if self.prepared && !self.preview {
                let position = self.clock.borrow_mut().position();
                self.clock.borrow_mut().reset(position, true);
            }
            self.send(Command::Play(true));
        }
    }

    fn pause(&mut self) {
        if self.playing {
            let position = self.clock.borrow_mut().position();
            self.clock.borrow_mut().reset(position, false);
            self.playing = false;
            self.send(Command::Play(false));
        }
    }

    fn resume(&mut self) { self.play(); }
    fn is_playing(&self) -> bool { self.playing && self.controls.is_some() }

    fn seek_to(&mut self, position_ms: u64) {
        self.restart(position_ms.saturating_mul(10_000).min(i64::MAX as u64) as i64);
    }

    fn set_volume(&self, volume: f64) {
        self.volume.set(volume.clamp(0., 1.) as f32);
        self.publish_sound_level();
    }
    fn mute(&self) {
        self.muted.set(true);
        self.publish_sound_level();
    }
    fn unmute(&self) {
        self.muted.set(false);
        self.publish_sound_level();
    }

    fn current_position_ms(&self) -> u128 {
        let position = (self.clock.borrow_mut().position().max(0) / 10_000) as u128;
        if self.prepared { position.min(self.duration_ms) } else { position }
    }

    fn set_playback_rate(&self, rate: f64) {
        if rate.is_finite() && rate > 0.0 {
            let mut clock = self.clock.borrow_mut();
            if clock.rate == rate { return; }
            let position = clock.position();
            let running = clock.since.is_some();
            clock.reset(position, running);
            clock.rate = rate;
            self.send(Command::Rate(rate));
            if self.audio.is_none() && !clock.sound.close.is_closed() {
                clock.sound_target = None;
                if rate == 1. {
                    self.schedule_seek(&mut clock, position);
                } else {
                    clock.sound.enabled.store(false, Ordering::Release);
                }
            }
        }
    }

    fn seekable_ranges(&self) -> Vec<(f64, f64)> {
        if self.prepared { vec![(0., self.duration_ms as f64 / 1000.)] } else { Vec::new() }
    }
    fn buffered_ranges(&self) -> Vec<(f64, f64)> { self.seekable_ranges() }
    fn is_active(&self) -> bool {
        self.controls.is_some() && self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    fn cleanup(&mut self) {
        self.clock.borrow().sound.close();
        if let (Some(controls), Some(output)) = (self.controls.take(), self.output.take()) {
            let mut controls = controls.into_inner();
            let returned = ReturnOnClose { _output: output, _future: self.future.take(),
                _shown: self.shown.take(), _recycle: controls.recycle.take() };
            let _ = self.close.try_send(returned);
            // Disconnect the command channel even if the app still holds the voice.
            drop(controls);
        }
        self.playing = false;
        self.prepared = false;
    }
}

impl Drop for Mp4Session {
    fn drop(&mut self) { self.cleanup(); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_platform::Cx;
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    use makepad_video::{PcmAudioTrackOptions, VideoFileCodec, VideoFileEncoder, VideoFileEncoderOptions};

    const HANG: Duration = Duration::from_secs(60);

    fn poll_until<T>(what: &str, mut poll: impl FnMut() -> Option<T>) -> T {
        let start = Instant::now();
        loop {
            if let Some(value) = poll() { return value; }
            let elapsed = start.elapsed();
            if elapsed >= HANG {
                panic!("no result after {elapsed:?} waiting for {what}");
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_refused_movie_reports_a_preparation_error() {
        use makepad_mp4_write::{FragmentWriter, TrackSpec, TrackKind};
        let path = std::env::temp_dir().join(format!("makepad-session-refused-{}.mp4", std::process::id()));
        let track = TrackSpec { kind: TrackKind::Avc { width: 96, height: 64,
            avcc: vec![1, 66, 0, 30, 255, 225, 0, 2, 103, 1, 1, 0, 2, 104, 1] },
            timescale: 10_000_000, enabled: true, alternate_group: 0 };
        let mut writer = FragmentWriter::new(vec![track]).unwrap();
        let mut file = Vec::new();
        writer.init(&mut file);
        let first = file.len();
        writer.push(0, &[1], 0).unwrap();
        writer.finish_fragment(first as u64, &[400_000], &mut file).unwrap();
        let torn = file[..first + 12].to_vec();
        let entry = file[..first].windows(4).rposition(|kind| kind == b"avc1").unwrap();
        file[entry..entry + 4].copy_from_slice(b"vp09");
        let cx = Cx::new(Box::new(|_, _| {}));
        for (bytes, expected) in [(torn, "movie has no pictures"), (file, "video codec is not H.264 or HEVC")] {
            std::fs::write(&path, &bytes).unwrap();
            let mut session = Mp4Session::open(&path, Mp4SessionOptions::default(), &cx.thread_spawner());
            let voice = session.take_audio().expect("voice at open");
            assert!(session.take_audio().is_none(), "the voice can be taken only once");
            assert_eq!(poll_until("movie refusal", || session.check_prepared()).unwrap_err(), expected);
            assert!(voice.closed(), "a preparation error closes the voice");
            assert_eq!(first_picture(&path, &CloseRequest::default()).err().unwrap().to_string(), expected);
            assert!(!session.poll_frame());
            session.cleanup();
            poll_until("worker exit after refusal", || session.thread.as_ref().unwrap().is_finished().then_some(()));
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn sound_leads_the_picture_clock() {
        let (out, mut voice) = sound_channel(Weak::new());
        let now = Instant::now();
        let mut clock = Clock { sound: out.time.clone(), sound_target: Some(0), pts: 0,
            since: Some(now), rate: 1., now: Some(now + Duration::from_secs(1)) };
        out.time.enabled.store(true, Ordering::Release);

        const RATE: u32 = 48_000;
        let frames = 9 * SOUND_CHUNK_FRAMES + 11;
        let edit = AudioEdit { media_time: 7, segment_duration: frames as i64,
            media_timescale: RATE, movie_timescale: RATE };
        // A fake mono decoder emits the source frame number, including both edit margins.
        let decode = |target| {
            let mut pcm = PcmChunks::default();
            pcm.set_format(RATE, 1, Some(edit), 0, target);
            pcm.decoded = (0..frames + 19).map(|i| i as f32).collect();
            pcm.trim();
            pcm
        };
        let mut pcm = decode(0);
        for _ in 0..8 {
            assert!(matches!(pcm.forward(&out, 0), SoundStep::Sent), "each free slot accepts a chunk");
        }
        for _ in 0..2 {
            assert!(matches!(pcm.forward(&out, 0), SoundStep::Full), "an undrained voice holds the ninth chunk");
        }
        assert_eq!(clock.position(), 0, "decoding and wall time cannot advance a taken voice");
        let mut next = 0;
        loop {
            let chunk = voice.try_next().expect("a queued chunk survives back-pressure");
            let count = chunk.pcm.len() / 2;
            assert_eq!((chunk.rate, chunk.start), (RATE, next), "chunks keep their rate and contiguous start");
            assert!((1..=SOUND_CHUNK_FRAMES).contains(&count), "chunk has a bounded number of frames");
            for (i, stereo) in chunk.pcm.chunks_exact(2).enumerate() {
                let expected = (next + i as u64 + 7) as f32;
                assert_eq!(stereo, [expected, expected], "both channels contain the edited mono sample");
            }
            next += count as u64;
            if chunk.last {
                let before = clock.position();
                clock.now = Some(clock.now() + Duration::from_millis(10));
                assert_eq!(clock.position(), before, "sending the final chunk keeps the clock on the voice");
            }
            voice.played(chunk.generation, next, RATE);
            assert_eq!(clock.position(), (next * 10_000_000 / u64::from(RATE)) as i64,
                "picture time equals the reported sample time");
            voice.recycle(chunk.pcm);
            if chunk.last { break; }
            if pcm.start < frames as u64 { pcm.forward(&out, 0); }
        }
        assert_eq!(next, frames as u64, "last ends exactly at the edit boundary");
        let at_end = clock.position();
        clock.now = Some(clock.now() + Duration::from_millis(10));
        let after = clock.position();
        eprintln!("short sound end at {at_end}, 10 ms later at {after} (100 ns)");
        assert_eq!(after, at_end + 100_000, "wall time advances the picture after the final sample plays");

        clock.preview(at_end - 400_000, true);
        let after_earlier_picture = clock.position();
        assert_eq!(after_earlier_picture, at_end + 100_000, "an earlier preview preserves elapsed wall time");
        let later_picture = at_end + 400_000;
        clock.preview(later_picture, true);
        let after_later_picture = clock.position();
        assert_eq!(after_later_picture, later_picture, "a later preview advances the clock to its picture");
        eprintln!("preview positions after hand-over: earlier picture {after_earlier_picture}, later picture {after_later_picture} (100 ns)");

        let mut stale = decode(0);
        stale.forward(&out, 0);
        let target = 100_000;
        clock.now = None;
        clock.reset(target, true);
        clock.sound_target = Some(target);
        out.time.generation.store(1, Ordering::Release);
        let mut sought = decode(target);
        sought.forward(&out, 1);
        let chunk = voice.try_next().expect("seek supplies a new chunk behind stale output");
        assert_eq!((chunk.generation, chunk.start, chunk.pcm[0]), (1, 480, 487.),
            "seek changes generation and trims to the exact edited frame");
        voice.played(0, next, RATE);
        assert_eq!(clock.position(), target, "seek holds its target through stale reports");
        voice.played(1, 960, RATE);
        voice.played(0, 0, RATE);
        assert_eq!(clock.position(), 200_000, "stale reports cannot overwrite a current report");
        drop(voice);
        clock.now = Some(*out.time.closed_at.get().unwrap() + Duration::from_millis(10));
        assert_eq!(clock.position(), 300_000, "dropping the voice resumes wall time from its last report");
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    fn take_picture(session: &mut Mp4Session) -> Option<i64> {
        inspect_picture(session, |_| {})
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    fn inspect_picture(session: &mut Mp4Session, inspect: impl FnOnce(&YuvPlaneData)) -> Option<i64> {
        if !session.poll_frame() { return None; }
        let pts = session.shown.as_ref().unwrap().0;
        let frame = session.take_yuv_frame().expect("advertised picture");
        assert_eq!((frame.width, frame.height, frame.layout), (96, 64, YuvLayout::Nv12));
        assert_eq!(frame.y.len(), 96 * 64 * 3 / 2);
        assert!(frame.u.is_empty() && frame.v.is_empty());
        inspect(&frame);
        session.recycle_yuv_frame(frame);
        Some(pts)
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn a_paused_voice_costs_no_wakeups() {
        if !AudioStreamDecoder::decodes_aac() { return; }

        const RATE: u32 = 48_000;
        let path = std::env::temp_dir().join(format!("makepad-session-paused-{}.mp4", std::process::id()));
        let mut encoder = VideoFileEncoder::new(path.to_str().unwrap(), VideoFileEncoderOptions {
            codec: VideoFileCodec::H264, width: 64, height: 48, fps_num: 8, fps_den: 1,
            audio: Some(PcmAudioTrackOptions { sample_rate: RATE, channels: 2, aac_bitrate_bps: 128_000 }),
            ..Default::default()
        }).expect("open the paused movie encoder");
        // After a seek, the pictures beyond the preview cannot all fit in the output channel.
        for _ in 0..8 {
            encoder.push_frame_nv12(&[128; 64 * 48 * 3 / 2], None).expect("encode a picture");
        }
        encoder.push_audio_i16(&vec![0; RATE as usize * 2]).expect("encode more than nine chunks of AAC");
        encoder.finish().expect("finish the paused movie");

        let cx = Cx::new(Box::new(|_, _| {}));
        let mut session = Mp4Session::open(&path, Mp4SessionOptions::default(), &cx.thread_spawner());
        poll_until("paused movie preparation", || session.check_prepared()).unwrap();
        assert!(!session.is_playing(), "the movie starts paused");
        let mut voice = session.take_audio().expect("the paused movie has a live AAC voice");
        // Sound starts once the pending preview picture has been polled.
        poll_until("paused movie preview", || session.poll_frame().then_some(()));
        let time = voice.time.clone();
        let rounds_when_full = |chunks| poll_until("paused worker at a full PCM channel", || {
            (time.paused_sound_frames.load(Ordering::Acquire) == chunks * SOUND_CHUNK_FRAMES as u64)
                .then(|| time.worker_rounds.load(Ordering::Relaxed))
        });
        let before = rounds_when_full(8);
        std::thread::sleep(Duration::from_millis(200));
        let paused = time.worker_rounds.load(Ordering::Relaxed);
        assert_eq!(paused, before, "undrained PCM causes no worker rounds during a 200 ms pause");

        let first = voice.try_next().expect("one queued chunk can be taken without recycling");
        assert_eq!(first.start, 0, "the first chunk starts at movie time zero");
        let refilled = rounds_when_full(9);
        assert!(refilled > paused, "taking a chunk wakes the worker to refill the eighth slot");
        eprintln!("paused AAC worker rounds: {before} -> {paused} over 200 ms, {refilled} after one chunk was taken");
        let next = voice.try_next().expect("the refilled channel supplies the next chunk");
        assert_eq!(next.start, SOUND_CHUNK_FRAMES as u64, "queued sound stays contiguous after refill");

        let wakeups_after_eos = |session: &mut Mp4Session, mut audio: Option<&mut Mp4Audio>| {
            session.play();
            if audio.is_none() {
                let duration = Duration::from_millis(session.duration_ms as u64);
                session.clock.borrow_mut().now = Some(Instant::now() + duration);
            }
            poll_until("presentation EOS before the paused seek", || {
                if let Some(voice) = &mut audio {
                    while let Some(chunk) = voice.try_next() {
                        voice.played(chunk.generation, chunk.start + chunk.pcm.len() as u64 / 2, chunk.rate);
                        voice.recycle(chunk.pcm);
                    }
                }
                if session.poll_frame() {
                    let picture = session.take_yuv_frame().unwrap();
                    session.recycle_yuv_frame(picture);
                }
                session.check_eos().then_some(())
            });
            assert!(!session.is_playing(), "presentation EOS leaves the session paused");
            session.seek_to(0);
            poll_until("seek preview after EOS", || session.poll_frame().then_some(()));

            // Allow the seek's in-flight decoding and PCM refill to settle, then count an idle interval.
            let time = session.clock.borrow().sound.clone();
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                let before = time.worker_rounds.load(Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(200));
                let after = time.worker_rounds.load(Ordering::Relaxed);
                if after == before || Instant::now() >= deadline {
                    let with_voice = audio.is_some();
                    eprintln!("paused seek after EOS, voice={with_voice}: {before} -> {after} rounds over 200 ms");
                    break after - before;
                }
            }
        };
        let with_voice = wakeups_after_eos(&mut session, Some(&mut voice));
        session.cleanup();
        poll_until("paused worker exits with the voice still held", || session.thread.as_ref().unwrap().is_finished().then_some(()));

        let mut silent = Mp4Session::open(&path, Mp4SessionOptions::default(), &cx.thread_spawner());
        poll_until("movie prepared without taking a voice", || silent.check_prepared()).unwrap();
        poll_until("opening preview without a voice", || silent.poll_frame().then_some(()));
        let without_voice = wakeups_after_eos(&mut silent, None);
        silent.cleanup();
        poll_until("worker exits without a voice", || silent.thread.as_ref().unwrap().is_finished().then_some(()));
        std::fs::remove_file(path).unwrap();
        assert_eq!((with_voice, without_voice), (0, 0), "worker wakeups during a paused seek after EOS");
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn a_movie_without_sound_closes_its_voice() {
        let path = std::env::temp_dir().join(format!("makepad-session-no-sound-{}.mp4", std::process::id()));
        let mut encoder = VideoFileEncoder::new(path.to_str().unwrap(), VideoFileEncoderOptions {
            codec: VideoFileCodec::H264, width: 96, height: 64, fps_num: 25, fps_den: 1,
            audio: None, ..Default::default()
        }).unwrap();
        let picture = vec![128; 96 * 64 * 3 / 2];
        encoder.push_frame_nv12(&picture, None).unwrap();
        encoder.push_frame_nv12(&picture, None).unwrap();
        encoder.finish().unwrap();

        let cx = Cx::new(Box::new(|_, _| {}));
        let spawner = cx.thread_spawner();
        for seek_before_prepare in [false, true] {
            let mut session = Mp4Session::open(&path, Mp4SessionOptions::default(), &spawner);
            let voice = session.take_audio().expect("silent movie gives a voice at open");
            if seek_before_prepare { session.seek_to(0); }
            let info = poll_until("silent movie prepared", || session.check_prepared()).unwrap();
            assert!(info.audio_tracks.is_empty());
            assert!(voice.closed(), "the silent movie closes its voice before preparation");
            let first = poll_until("silent movie preview", || take_picture(&mut session));
            assert_eq!(first, 0, "the opening picture is at zero");
            assert_eq!(session.current_position_ms(), (first / 10_000) as u128,
                "a voice taken before preparation leaves the clock at the first picture");
            session.cleanup();
            poll_until("silent worker exit", || session.thread.as_ref().unwrap().is_finished().then_some(()));
        }

        let mut late = Mp4Session::open(&path, Mp4SessionOptions::default(), &spawner);
        poll_until("silent movie prepared before take", || late.check_prepared()).unwrap();
        let start = Instant::now();
        late.clock.borrow_mut().now = Some(start);
        late.play();
        assert_eq!(poll_until("first silent picture", || take_picture(&mut late)), 0);
        late.clock.borrow_mut().now = Some(start + Duration::from_millis(40));
        assert_eq!(poll_until("second silent picture", || take_picture(&mut late)), 400_000);
        let before = late.current_position_ms();
        assert!(late.take_audio().expect("silent movie keeps its voice until taken").closed());
        let after = late.current_position_ms();
        eprintln!("silent movie position before late take {before} ms, after {after} ms");
        assert_eq!(before, 40, "the clock reached the second picture");
        assert_eq!(after, before, "taking a closed voice preserves the running picture clock");
        assert!(late.take_audio().is_none());
        late.cleanup();
        poll_until("late silent worker exit", || late.thread.as_ref().unwrap().is_finished().then_some(()));
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn a_recorded_movie_plays_seeks_and_ends() {
        let h264 = check_recorded_movie(StreamVideoCodec::H264).expect("H.264 playback");
        fragmented::stage_recording();
        if let Some(hevc) = check_recorded_movie(StreamVideoCodec::Hevc) {
            assert_eq!(hevc, h264, "HEVC and H.264 must play the same number of AAC frames");
        }
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    const RATE: u32 = 48_000;
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    const FRAMES_PER_PICTURE: u64 = RATE as u64 / 25;
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    const TONE_PICTURE: u64 = 12;

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    fn record_movie(path: &Path, codec: StreamVideoCodec, keyframe_only: bool) -> Option<Vec<i16>> {
        let file_codec = match codec {
            StreamVideoCodec::H264 => VideoFileCodec::H264,
            StreamVideoCodec::Hevc => VideoFileCodec::H265,
            StreamVideoCodec::Vp9 | StreamVideoCodec::Av1 => return None,
        };
        let opened = VideoFileEncoder::new(path.to_str().unwrap(), VideoFileEncoderOptions {
            codec: file_codec, width: 96, height: 64, fps_num: 25, fps_den: 1, keyframe_only,
            audio: Some(PcmAudioTrackOptions { sample_rate: RATE, channels: 2, aac_bitrate_bps: 128_000 }),
            ..Default::default()
        });
        let mut encoder = match opened {
            Ok(encoder) => encoder,
            Err(e) if codec == StreamVideoCodec::Hevc => {
                eprintln!("HEVC session not covered: recorder open failed: {e}");
                return None;
            }
            Err(e) => panic!("open H.264 recorder: {e}"),
        };
        // 80 pictures at 25 fps hold two key frames on each encoder this test records with:
        // Linux keys every 60 pictures, Windows's software encoder every 3 s (75 pictures).
        let count = 80;
        let mut frame = vec![128; 96 * 64 * 3 / 2];
        for i in 0..count {
            for (at, y) in frame[..96 * 64].iter_mut().enumerate() {
                let (x, row) = (at % 96, at / 96);
                *y = if (24..32).contains(&row) && (i..i + 8).contains(&x) {
                    225
                } else {
                    24 + ((x * 3 + row * 5) % 176) as u8
                };
            }
            if let Err(e) = encoder.push_frame_nv12(&frame, None) {
                // The Windows recorder opens lazily on the first picture.
                if cfg!(target_os = "windows") && i == 0 && codec == StreamVideoCodec::Hevc {
                    drop(encoder);
                    if path.exists() { std::fs::remove_file(&path).unwrap(); }
                    eprintln!("HEVC session not covered: recorder failed on the first picture: {e}");
                    return None;
                }
                panic!("record {codec:?} picture {i}: {e}");
            }
        }
        let samples = count as u64 * FRAMES_PER_PICTURE;
        let tone: Vec<_> = (0..samples).flat_map(|i| {
            let phase = i.saturating_sub(TONE_PICTURE * FRAMES_PER_PICTURE) as f64
                * std::f64::consts::TAU * 440. / f64::from(RATE);
            let value = (phase.sin() * 12_000.) as i16;
            // A quiet right-channel marker distinguishes leading PCM frames even before the tone.
            [value, if keyframe_only { (i % 251) as i16 - 125 } else { value }]
        }).collect();
        encoder.push_audio_i16(&tone).expect("encode the tone with the moving picture");
        encoder.finish().unwrap();
        Some(tone)
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    mod fragmented {
        use super::*;
        use makepad_mp4_index::{aac_track, parse_file};
        use makepad_mp4_write::{FragmentWriter, TrackKind, TrackSpec};

        const LEAD: usize = 14_400;
        const FRAMES: usize = 153_600;
        const PICTURE_TICKS: u64 = 400_000;
        const GAP: Range<usize> = 48_000..72_000;

        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Case { Stage, Torn, Gap, Aac, EarlyPcm, EarlyAac, LatePcm }

        fn source() -> &'static (Vec<u8>, Vec<i16>) {
            static RECORDING: OnceLock<(Vec<u8>, Vec<i16>)> = OnceLock::new();
            RECORDING.get_or_init(|| {
                let path = std::env::temp_dir().join(format!("makepad-stage-source-{}.mp4", std::process::id()));
                let tone = record_movie(&path, StreamVideoCodec::H264, true).unwrap();
                let bytes = std::fs::read(&path).unwrap();
                std::fs::remove_file(path).unwrap();
                (bytes, tone)
            })
        }

        struct Fixture {
            path: std::path::PathBuf,
            priming: usize,
            packets: usize,
        }

        impl Drop for Fixture {
            fn drop(&mut self) { let _ = std::fs::remove_file(&self.path); }
        }

        fn fixture(case: Case) -> Fixture {
            let (flat, tone) = source();
            let index = parse_file(flat).unwrap();
            let VideoCodec::H264 { sps, pps, nal_length_size } = &index.codec else { unreachable!() };
            fn refs(sets: &[Vec<u8>]) -> Vec<&[u8]> { sets.iter().map(Vec::as_slice).collect() }
            let mut avcc = makepad_video::annex_b::avc_decoder_config(&refs(sps), &refs(pps)).unwrap();
            avcc[4] = 0xfc | (*nal_length_size - 1);
            let video = TrackSpec { kind: TrackKind::Avc { width: 96, height: 64, avcc },
                timescale: 10_000_000, enabled: true, alternate_group: 0 };
            let header = locate_moov(flat.len() as u64, &mut |offset, n| {
                let tail = &flat[offset as usize..];
                Ok(tail[..n.min(tail.len())].to_vec())
            }).unwrap();
            let moov = &flat[(header.offset + header.header_len) as usize..(header.offset + header.size.unwrap()) as usize];
            let aac = aac_track(moov).unwrap().unwrap();
            let priming = audio_edit(moov).unwrap().map_or(0, |edit| edit.in_samples(RATE).0) as usize;
            let is_aac = matches!(case, Case::Aac | Case::EarlyAac);
            let kind = if is_aac {
                TrackKind::Aac { channels: 2, config: aac.config, bitrate_bps: 128_000, priming: priming as u32 }
            } else {
                TrackKind::Pcm { channels: 2, bits: 16 }
            };
            let sound = TrackSpec { kind, timescale: RATE, enabled: true, alternate_group: 0 };
            let mut writer = FragmentWriter::new(vec![video, sound]).unwrap();
            let mut file = Vec::new();
            writer.init(&mut file);
            let first_moof = file.len();
            let video_delay = if matches!(case, Case::EarlyPcm | Case::EarlyAac) { 3_000_000 } else { 0 };
            let mut picture = 0;
            let mut packet = 0;
            let mut start = 0;
            // At 25 fps a half-second boundary can fall inside a picture. Its
            // duration extends to the next picture, independently of the sound clock.
            while start < FRAMES {
                let mut end = ((start / 24_000 + 1) * 24_000).min(FRAMES);
                if case == Case::LatePcm && start == 0 { end = LEAD; }
                let video_limit = (end as u64 * 10_000_000 / u64::from(RATE)).min(32_000_000);
                while picture < index.samples.len() && picture as u64 * PICTURE_TICKS < video_limit {
                    let s = index.samples[picture];
                    let at = s.offset as usize;
                    writer.push(0, &flat[at..at + s.size as usize], video_delay + picture as u64 * PICTURE_TICKS).unwrap();
                    picture += 1;
                }
                let sound_end = if is_aac {
                    while packet < aac.samples.len() && (end == FRAMES || (packet + 1) * 1024 <= end) {
                        let s = &aac.samples[packet];
                        let at = s.offset as usize;
                        writer.push(1, &flat[at..at + s.size as usize], (packet * 1024) as u64).unwrap();
                        packet += 1;
                    }
                    packet * 1024
                } else {
                    if !(case == Case::Gap && start == GAP.start || case == Case::LatePcm && start == 0) {
                        let delay = if case == Case::LatePcm { LEAD } else { 0 };
                        let bytes: Vec<_> = tone[2 * (start - delay)..2 * (end - delay)].iter()
                            .flat_map(|s| s.to_le_bytes()).collect();
                        writer.push_uniform(1, &bytes, (end - start) as u32).unwrap();
                    }
                    end
                };
                writer.finish_fragment(file.len() as u64, &[video_delay + picture as u64 * PICTURE_TICKS,
                    sound_end as u64], &mut file).unwrap();
                start = end;
            }
            let sealed_at = file.len();
            writer.random_access(sealed_at as u64, &mut file);
            if case == Case::Torn {
                let size = u32::from_be_bytes(file[first_moof..first_moof + 4].try_into().unwrap()) as usize;
                file.truncate(sealed_at);
                file.extend_from_within(first_moof..first_moof + size / 2);
            }
            let path = std::env::temp_dir().join(format!("makepad-session-{case:?}-{}.mp4", std::process::id()));
            std::fs::write(&path, file).unwrap();
            Fixture { path, priming, packets: packet }
        }

        fn check(case: Case) {
            let fixture = fixture(case);
            let cx = Cx::new(Box::new(|_, _| {}));
            let open = Instant::now();
            let mut session = Mp4Session::open(&fixture.path, Mp4SessionOptions::default(), &cx.thread_spawner());
            let info = poll_until("prepared fragmented recording", || session.check_prepared()).unwrap();
            eprintln!("fragmented {case:?}: open to prepared {:?}", open.elapsed());
            assert_eq!((info.width, info.height, info.duration_ms), (96, 64, 3200));
            let mut voice = session.take_audio().expect("prepared voice");
            assert!(!voice.closed());
            assert_eq!(poll_until("opening fragmented picture", || take_picture(&mut session)), 0);

            let mut pcm = Vec::new();
            loop {
                let chunk = poll_until("fragmented sound", || voice.try_next());
                assert_eq!((chunk.start, chunk.rate), ((pcm.len() / 2) as u64, RATE), "contiguous {case:?}");
                assert!(chunk.pcm.len() <= 2 * SOUND_CHUNK_FRAMES);
                pcm.extend_from_slice(&chunk.pcm);
                voice.recycle(chunk.pcm);
                if chunk.last { break; }
            }
            let early = matches!(case, Case::EarlyAac | Case::EarlyPcm);
            let lead = if early { LEAD } else { 0 };
            let delay = if case == Case::LatePcm { LEAD } else { 0 };
            let expected_onset = (TONE_PICTURE * FRAMES_PER_PICTURE) as usize + delay - lead;
            let crossing = pcm.chunks_exact(2).position(|p| p[0].abs() > 0.1).expect("tone onset");
            let frames = pcm.len() / 2;
            eprintln!("fragmented {case:?}: first crossing {crossing}, expected {expected_onset}, {frames} frames");
            if matches!(case, Case::Aac | Case::EarlyAac) {
                assert!(crossing.abs_diff(expected_onset) <= 64,
                    "{case:?} AAC crossing at frame {crossing}, expected {expected_onset} within 64 frames of threshold detection");
                assert_eq!(frames, fixture.packets * 1024 - fixture.priming - lead, "through the last AAC frame");
            } else {
                assert_eq!(frames, FRAMES - lead, "PCM frame count");
                let tone = &source().1;
                for (i, pair) in pcm.chunks_exact(2).enumerate() {
                    let expected = if i < delay || case == Case::Gap && GAP.contains(&i) { [0.; 2] }
                    else {
                        let at = 2 * (i + lead - delay);
                        [f32::from(tone[at]) / 32768., f32::from(tone[at + 1]) / 32768.]
                    };
                    assert_eq!(pair, expected, "{case:?} source samples at output frame {i}");
                }
                assert_eq!(crossing / FRAMES_PER_PICTURE as usize, expected_onset / FRAMES_PER_PICTURE as usize);
            }
            if matches!(case, Case::Stage | Case::Torn | Case::Gap | Case::EarlyPcm) {
                let start = Instant::now();
                session.clock.borrow_mut().now = Some(start);
                session.play();
                for i in 1..80u64 {
                    let played = (i * FRAMES_PER_PICTURE).min(frames as u64);
                    voice.played(voice.generation(), played, RATE);
                    // After an early track ends the session's wall clock carries the picture.
                    let tail = (i * FRAMES_PER_PICTURE).saturating_sub(frames as u64);
                    if tail != 0 && session.clock.borrow().sound_target.is_some() {
                        session.clock.borrow_mut().position();
                    }
                    session.clock.borrow_mut().now = Some(start + Duration::from_nanos(tail * 1_000_000_000 / u64::from(RATE)));
                    let pts = poll_until("fragmented picture", || inspect_picture(&mut session, |frame| {
                        if i == (crossing / FRAMES_PER_PICTURE as usize) as u64 {
                            let marker = (0..=96 - 8).max_by_key(|&x| (24..32).flat_map(|y| &frame.y[y*96+x..y*96+x+8])
                                .map(|&v| u32::from(v)).sum::<u32>()).unwrap();
                            assert_eq!(marker, expected_onset / FRAMES_PER_PICTURE as usize, "tone onset picture");
                        }
                    }));
                    assert_eq!(pts, (i * PICTURE_TICKS) as i64, "{case:?} picture {i}");
                }
                voice.played(voice.generation(), frames as u64, RATE);
                session.clock.borrow_mut().now = Some(start + Duration::from_millis(3200));
                poll_until("fragmented presentation EOS", || { take_picture(&mut session); session.check_eos().then_some(()) });
            }
            if matches!(case, Case::Stage | Case::EarlyPcm) {
                session.pause();
                let target = if early { 0 } else { 1220 };
                session.seek_to(target);
                let chunk = poll_until("fragmented seek sound", || voice.try_next());
                let start = sound_frame(target as i64 * 10_000, RATE);
                assert_eq!(chunk.start, start);
                let at = 2 * (start as usize + lead);
                assert_eq!(chunk.pcm[..2], [f32::from(source().1[at]) / 32768., f32::from(source().1[at + 1]) / 32768.], "first samples after seeking");
                voice.recycle(chunk.pcm);
                assert_eq!(poll_until("fragmented seek preview", || take_picture(&mut session)), (target / 40 * PICTURE_TICKS) as i64);
            }
            session.cleanup();
            poll_until("fragmented worker exit", || session.thread.as_ref().unwrap().is_finished().then_some(()));
            if case == Case::Stage {
                let poster = first_picture(&fixture.path, &CloseRequest::default()).unwrap();
                assert_eq!((poster.frame.width, poster.frame.height, poster.frame.pts_100ns, poster.duration_ms), (96, 64, 0, 3200));
                let start = Instant::now();
                let movie = Movie::open(&fixture.path).unwrap();
                eprintln!("Stage recording Movie::open {:?}, {} bytes, {} pictures", start.elapsed(), movie.length, movie.track.pictures);
            }
        }

        #[test]
        fn a_torn_recording_plays_its_whole_fragments() { check(Case::Torn); }
        #[test]
        fn a_missing_pcm_fragment_is_exact_silence() { check(Case::Gap); }
        #[test]
        fn fragmented_aac_plays_to_the_end_of_the_edit() { check(Case::Aac); }
        #[test]
        fn pcm_before_the_first_picture_is_skipped() { check(Case::EarlyPcm); }
        #[test]
        fn aac_before_the_first_picture_is_skipped() { check(Case::EarlyAac); }
        #[test]
        fn pcm_after_the_first_picture_starts_with_silence() { check(Case::LatePcm); }
        pub(super) fn stage_recording() { check(Case::Stage); }
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    fn check_recorded_movie(codec: StreamVideoCodec) -> Option<u64> {
        let path = std::env::temp_dir().join(format!("makepad-session-{codec:?}-{}.mp4", std::process::id()));
        let tone = record_movie(&path, codec, false)?;
        let samples = tone.len() as u64 / 2;
        let count = (samples / FRAMES_PER_PICTURE) as usize;
        let duration_ms = count as u64 * 40;
        let bytes = std::fs::read(&path).unwrap();
        eprintln!("session recording: {} bytes", bytes.len());
        let index = makepad_mp4_index::parse_file(&bytes).unwrap();
        let keys: Vec<_> = index.samples.iter().filter(|s| s.sync).map(|s| s.pts_100ns).collect();
        eprintln!("{codec:?} session recording: sync PTS {keys:?} (100 ns)");
        if codec == StreamVideoCodec::H264 {
            assert_eq!(keys.len(), 2, "H.264 recording must contain two sync samples: {keys:?}");
        }
        let mut pts: Vec<_> = index.samples.iter().map(|s| s.pts_100ns).collect();
        pts.sort_unstable();
        assert_eq!(pts.len(), count);

        let close = CloseRequest::default();
        if codec == StreamVideoCodec::Hevc && !VideoStreamDecoder::decodes_file(codec) {
            let track = Movie::open(&path).unwrap().track;
            let missing = VideoStreamDecoder::new_file(&track).err().expect("unavailable HEVC decoder").to_string();
            assert!(matches!(first_picture(&path, &close), Err(Mp4SessionError::Decoder(e)) if e == missing));
            let cx = Cx::new(Box::new(|_, _| {}));
            let mut session = Mp4Session::open(&path, Mp4SessionOptions::default(), &cx.thread_spawner());
            assert_eq!(poll_until("HEVC preparation error", || session.check_prepared()).unwrap_err(), missing);
            session.cleanup();
            poll_until("worker exit after failed preparation", || session.thread.as_ref().unwrap().is_finished().then_some(()));
            std::fs::remove_file(path).unwrap();
            eprintln!("HEVC session playback not covered on this node: {missing}");
            return None;
        }
        if keys.len() < 2 {
            std::fs::remove_file(path).unwrap();
            panic!("{codec:?} recording needs two sync samples for seeking; got PTS {keys:?} (100 ns)");
        }
        let poster = first_picture(&path, &close).expect("first picture for the poster");
        eprintln!("{codec:?} first_picture PTS {} (100 ns), duration {} ms", poster.frame.pts_100ns, poster.duration_ms);
        assert_eq!((poster.frame.width, poster.frame.height, poster.frame.pts_100ns, poster.duration_ms),
            (96, 64, pts[0], 3200), "poster uses the first presentation picture and the movie duration");
        close.close();
        assert!(matches!(first_picture(&path, &close), Err(Mp4SessionError::Decoder(e)) if e == "closed"));

        let cx = Cx::new(Box::new(|_, _| {}));
        let spawner = cx.thread_spawner();
        let mut session = Mp4Session::open(&path, Mp4SessionOptions::default(), &spawner);
        let start = Instant::now();
        session.clock.borrow_mut().now = Some(start);
        let info = poll_until("prepared", || session.check_prepared()).unwrap();
        assert_eq!((info.width, info.height, info.duration_ms), (96, 64, duration_ms as u128));
        assert_eq!(info.video_tracks, [format!("{codec:?}")]);
        let voice = session.take_audio().expect("a prepared movie still gives its voice");
        assert_eq!(voice.closed(), !AudioStreamDecoder::decodes_aac(), "the voice reflects negotiated AAC support");
        assert!(session.take_audio().is_none(), "a session gives out at most one voice");
        assert_eq!(voice.level(), 1., "the voice starts at full gain");
        session.set_volume(0.25);
        assert_eq!(voice.level(), 0.25, "volume reaches the voice");
        session.mute();
        assert_eq!(voice.level(), 0., "mute reaches the voice");
        assert_eq!(session.sound_level(), 0., "mute silences the voice");
        session.unmute();
        assert_eq!(voice.level(), 0.25, "unmute restores the voice gain");
        assert_eq!(session.sound_level(), 0.25, "unmute restores the requested gain");
        let mut audio = (!voice.closed()).then_some(voice);
        assert_eq!(poll_until("paused first picture", || take_picture(&mut session)), pts[0]);
        session.play();
        let mut received = 0;
        let mut last = false;
        let mut onset = None;
        let mut tone_picture = None;
        let mut tone_cycles = 0;
        let mut previous = 0.;
        for (i, &expected) in pts.iter().enumerate().skip(1) {
            let end = (i as u64 + 1) * FRAMES_PER_PICTURE;
            let report = if let Some(voice) = &mut audio {
                while received < end && !last {
                    let chunk = poll_until("recorded AAC", || voice.try_next());
                    assert_eq!((chunk.start, chunk.rate), (received, RATE), "recorded sound has no gaps or repeats");
                    for (n, pair) in chunk.pcm.chunks_exact(2).enumerate() {
                        let sample = pair[0];
                        let at = received + n as u64;
                        if onset.is_none() && sample.abs() > 0.1 { onset = Some(at); }
                        if (RATE as u64..2 * RATE as u64).contains(&at) && previous <= 0. && sample > 0. {
                            tone_cycles += 1;
                        }
                        previous = sample;
                    }
                    received += chunk.pcm.len() as u64 / 2;
                    last = chunk.last;
                    voice.recycle(chunk.pcm);
                }
                let onset_here = onset.filter(|n| (end - FRAMES_PER_PICTURE..end).contains(n));
                let played = onset_here.unwrap_or(end - FRAMES_PER_PICTURE);
                assert!(played <= received, "only decoded samples may be reported played");
                voice.played(session.generation.get(), played, RATE);
                onset_here
            } else {
                None
            };
            if audio.is_none() {
                session.clock.borrow_mut().now = Some(start + Duration::from_nanos(expected as u64 * 100));
            }
            let shown = poll_until(&format!("picture {} of {count} at {expected}", i + 1), || {
                inspect_picture(&mut session, |frame| {
                    if report.is_some() {
                        // The 8x8 light patch moves one column per recorded picture.
                        tone_picture = (0..=96 - 8).max_by_key(|&x| {
                            (24..32).flat_map(|y| &frame.y[y * 96 + x..y * 96 + x + 8])
                                .map(|&luma| u32::from(luma)).sum::<u32>()
                        });
                    }
                })
            });
            assert_eq!(shown, expected, "scheduled picture at the voice or monotonic time");
            if let Some(onset) = report {
                let picture = tone_picture.expect("the onset picture has a luma marker") as u64;
                let difference = picture.abs_diff(TONE_PICTURE);
                eprintln!("{codec:?} AAC onset played at frame {onset}/{RATE}, picture {picture} at {shown} x 100 ns, recorded picture {TONE_PICTURE}, difference {difference} pictures");
                if codec == StreamVideoCodec::Hevc { assert_eq!(difference, 0, "HEVC tone onset picture"); }
                assert!(difference <= 1, "the onset presents its recorded picture within one frame");
            }
            assert!(!session.check_eos(), "EOS before all {count} pictures arrived");
        }
        if let Some(voice) = &audio {
            let movie = Movie::open(&path).expect("read the recorded audio edit");
            let edit = movie.sound.unwrap().edit.map(|edit| edit.in_samples(RATE));
            let heard = onset.expect("the flat recording contains the tone");
            let expected_onset = TONE_PICTURE * FRAMES_PER_PICTURE;
            assert!(heard.abs_diff(expected_onset) <= 64,
                "{codec:?} flat AAC onset at frame {heard}, expected {expected_onset} within 64 frames of threshold detection, edit {edit:?}");
            let SoundIndex::Packets(packets) = movie.demux.audio else { panic!("expected indexed AAC packets") };
            let packets = packets.len() as u64;
            let expected = edit.map_or(packets * 1024, |(_, presentation)| presentation);
            eprintln!("{codec:?} AAC at {RATE} Hz: edit {edit:?}, {packets} packets, {received}/{expected} frames, {tone_cycles} cycles in the second second");
            assert_eq!(received, expected, "decoder supplies the entire presentation without padding");
            assert!(last, "the final sound chunk marks the end");
            assert!(tone_picture.is_some(), "the recorded onset was heard and reported");
            assert!((438..=442).contains(&tone_cycles), "decoded tone is 440 Hz, measured {tone_cycles} cycles");
            voice.played(session.generation.get(), received, RATE);
        }
        session.clock.borrow_mut().now = Some(start + Duration::from_millis(duration_ms));
        poll_until("presentation EOS", || {
            assert!(take_picture(&mut session).is_none(), "duplicate final picture");
            session.check_eos().then_some(())
        });

        eprintln!("{codec:?} session: every PTS arrived once in display order ({count} pictures)");
        let target = keys[1] + 200_000;
        session.pause();
        let before = audio.as_ref().map(Mp4Audio::generation);
        session.seek_to((target / 10_000) as u64);
        if let Some(voice) = &mut audio {
            assert!(Some(voice.generation()) != before && voice.generation() == session.generation.get(), "the seek changes the voice's generation before any chunk is taken");
            let chunk = poll_until("sought sound", || voice.try_next());
            assert_eq!(chunk.generation, voice.generation(), "the next chunk carries the generation the voice was told");
            assert_eq!((chunk.generation, chunk.start), (session.generation.get(), sound_frame(target, RATE)),
                "the new generation starts at the sought movie frame");
            assert_eq!(session.clock.borrow_mut().position(), target, "position holds until a seek generation is played");
            voice.recycle(chunk.pcm);
        }
        let first = poll_until("paused seek preview", || take_picture(&mut session));
        eprintln!("{codec:?} paused seek to {target}, preview PTS {first} (100 ns)");
        let paused_position = if audio.is_some() {
            assert_eq!(first, *pts.iter().rev().find(|&&p| p <= target).unwrap(),
                "a parked voice previews the picture covering the seek target");
            target
        } else {
            assert_eq!(first, *pts.iter().find(|&&p| p >= target).unwrap(), "silent playback previews its first decoded picture");
            first
        };
        assert!(!session.is_playing(), "seeking a paused movie preserves pause");
        assert_eq!(session.current_position_ms(), (paused_position / 10_000) as u128,
            "paused position follows the active clock");

        session.set_looping(true);
        session.set_playback_rate(2.0);
        if let Some(voice) = &mut audio {
            assert!(voice.try_next().is_none(), "a non-unit rate silences queued sound");
        }
        session.resume();
        let resumed = session.clock.borrow().now();
        for &expected in pts.iter().filter(|&&p| p > first) {
            session.clock.borrow_mut().now = Some(resumed + Duration::from_nanos(((expected - paused_position) * 50) as u64));
            assert_eq!(poll_until("seek tail", || take_picture(&mut session)), expected);
        }
        session.clock.borrow_mut().now = Some(resumed + Duration::from_millis(duration_ms));
        assert_eq!(poll_until("first picture of loop", || take_picture(&mut session)), pts[0]);
        assert!(!session.check_eos(), "looping must continue playback");
        if let Some(voice) = &mut audio {
            session.set_playback_rate(1.);
            let chunk = poll_until("sound after normal rate resumes", || voice.try_next());
            assert_eq!((chunk.generation, chunk.start), (session.generation.get(), 0),
                "returning to normal rate primes sound from the current movie position");
            voice.recycle(chunk.pcm);
            session.seek_to(duration_ms - 20);
            let tail = poll_until("last sound before loop", || voice.try_next());
            assert!(tail.last, "the final twenty milliseconds fit in one chunk");
            let generation = tail.generation;
            voice.played(generation, tail.start + tail.pcm.len() as u64 / 2, tail.rate);
            voice.recycle(tail.pcm);
            poll_until("voice-driven loop", || {
                take_picture(&mut session);
                (session.generation.get() != generation).then_some(())
            });
            let head = poll_until("looped sound", || voice.try_next());
            assert_eq!((head.generation, head.start), (session.generation.get(), 0),
                "looping starts a fresh sound generation at movie time zero");
            voice.played(generation, samples, RATE);
            assert_eq!(session.current_position_ms(), 0, "pre-loop reports cannot advance the loop");
        }
        session.cleanup();
        poll_until("worker exit", || session.thread.as_ref().unwrap().is_finished().then_some(()));

        let mut opened = Mp4Session::open(&path, Mp4SessionOptions::default(), &spawner);
        opened.seek_to((target / 10_000) as u64);
        let mut voice = opened.take_audio().expect("voice before check_prepared");
        assert!(opened.take_audio().is_none());
        poll_until("preparation after opening at a position", || opened.check_prepared()).unwrap();
        assert_eq!(voice.closed(), !AudioStreamDecoder::decodes_aac());
        assert!(voice.try_next().is_none(), "opening sound is deferred until the preview is polled");
        let expected = *pts.iter().find(|&&p| p >= target).unwrap();
        let preview = poll_until(&format!("paused opening preview at {expected} after seek to {target}"), || {
            take_picture(&mut opened)
        });
        assert_eq!(preview, expected, "opening at a position previews the first picture at or after the target");
        assert!(!opened.is_playing(), "the opening preview arrives while paused");
        assert_eq!(opened.current_position_ms(), (preview / 10_000) as u128, "the paused clock holds the opening picture");
        eprintln!("paused opening seek to {target} shows picture at {preview} (100 ns)");
        if !voice.closed() {
            let chunk = poll_until("sound at the opening preview", || voice.try_next());
            let expected_start = sound_frame(preview, RATE);
            let generation = opened.generation.get();
            eprintln!("opening sound generation {} (expected {generation}), start {} (expected {expected_start})", chunk.generation, chunk.start);
            assert_eq!((chunk.generation, chunk.start), (generation, expected_start), "sound starts at the opening picture");
            voice.recycle(chunk.pcm);
        }
        opened.cleanup();
        poll_until("opening preview worker exit", || opened.thread.as_ref().unwrap().is_finished().then_some(()));

        // A voice taken once no preview is due starts at once, with no picture polled after it.
        let mut late = Mp4Session::open(&path, Mp4SessionOptions::default(), &spawner);
        poll_until("preparation before a late voice", || late.check_prepared()).unwrap();
        assert_eq!(poll_until("paused first picture before the voice", || take_picture(&mut late)), pts[0]);
        let mut voice = late.take_audio().expect("voice after the first picture");
        assert_eq!(voice.closed(), !AudioStreamDecoder::decodes_aac());
        if !voice.closed() {
            assert!(!late.take_pending.get(), "a voice taken with no preview due is not deferred");
            assert_eq!(late.clock.borrow().sound_target, Some(pts[0]), "a voice taken with no preview due starts at once");
            let chunk = poll_until("sound with no picture polled after the take", || voice.try_next());
            assert_eq!((chunk.generation, chunk.start), (late.generation.get(), sound_frame(pts[0], RATE)), "the late voice starts at the shown picture");
            voice.recycle(chunk.pcm);
        }
        late.cleanup();
        poll_until("late voice worker exit", || late.thread.as_ref().unwrap().is_finished().then_some(()));

        if codec == StreamVideoCodec::Hevc {
            std::fs::remove_file(path).unwrap();
            return Some(received);
        }

        // Rendezvous after the actual end_input call. Cleanup occurs before the next drain
        // round, independent of the codec's reorder depth or the two threads' scheduling.
        let (draining, reached) = mpsc::sync_channel(1);
        let (resume, released) = mpsc::sync_channel(1);
        let mut closing = Mp4Session::start(&path, Mp4SessionOptions { autoplay: true, looping: false },
            &spawner, Some(Box::new(move || {
                draining.send(()).unwrap();
                released.recv().expect("cleanup before releasing the drain round");
            })));
        closing.clock.borrow_mut().now = Some(start);
        poll_until("prepared for close", || closing.check_prepared()).unwrap();
        let mut draining = false;
        for expected in pts {
            closing.clock.borrow_mut().now = Some(start + Duration::from_nanos(expected as u64 * 100));
            draining = poll_until("next picture or end_input", || {
                if reached.try_recv().is_ok() { return Some(true); }
                let actual = take_picture(&mut closing)?;
                assert_eq!(actual, expected, "picture before closing the drain");
                Some(false)
            });
            if draining { break; }
        }
        if !draining {
            poll_until("end_input after final picture", || reached.try_recv().ok());
        }
        closing.cleanup();
        resume.send(()).unwrap();
        poll_until("close during drain", || closing.thread.as_ref().unwrap().is_finished().then_some(()));
        std::fs::remove_file(path).unwrap();
        Some(received)
    }
}
