//! Program output for an open remote audio channel. The device callback owns the producer.
//! Only its reader thread assembles records, sends them and reports discontinuities.

use crate::audio::{AudioBuffer, AudioInfo};
use crate::audio_output_tap::{add_audio_output_tap, remove_audio_output_tap};
use makepad_lock_free::spsc::{ring, Consumer, Producer};
use makepad_remote::audio::{encode_audio_record, AudioRecord, MAX_RECORD_FRAMES, SERVICE};
use makepad_remote::program::ServiceSink;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const BLOCK_FRAMES: usize = 512;
const RING_BLOCKS: usize = 128; // about 1.4 s at 48 kHz

#[derive(Clone, Copy)]
struct Block {
    first_frame: u64,
    t_ns: u64,
    rate: u32,
    gen: u32,
    frames: u16,
    pcm: [i16; BLOCK_FRAMES * 2],
}

struct TapState {
    ring: Producer<Block>,
    next_frame: u64,
    gen: u32,
    rate: u32,
    gap: bool,
    scratch: Block,
    clock: fn() -> u64,
}

impl TapState {
    fn new(ring: Producer<Block>, clock: fn() -> u64) -> Self {
        Self {
            ring, next_frame: 0, gen: 0, rate: 0, gap: false, clock,
            scratch: Block {
                first_frame: 0, t_ns: 0, rate: 0, gen: 0, frames: 0, pcm: [0; BLOCK_FRAMES * 2],
            },
        }
    }

    fn feed(&mut self, info: AudioInfo, buffer: &AudioBuffer) {
        let t = (self.clock)();
        let rate = info.sample_rate.round() as u32;
        let frames = buffer.frame_count();
        if !(8_000..=192_000).contains(&rate) || buffer.channel_count() == 0 {
            self.next_frame = self.next_frame.wrapping_add(frames as u64);
            self.gap |= frames != 0;
            return;
        }
        if self.rate != 0 && self.rate != rate {
            self.gen = self.gen.wrapping_add(1);
        }
        self.rate = rate;
        let left = buffer.channel(0);
        let right = buffer.channel(if buffer.channel_count() == 1 { 0 } else { 1 });
        for offset in (0..frames).step_by(BLOCK_FRAMES) {
            let count = (frames - offset).min(BLOCK_FRAMES);
            let block = &mut self.scratch;
            block.first_frame = self.next_frame;
            block.t_ns = t + (offset as u128 * 1_000_000_000 / u128::from(rate)) as u64;
            block.rate = rate;
            block.gen = self.gen.wrapping_add(u32::from(self.gap));
            block.frames = count as u16;
            for i in 0..count {
                // The float-to-integer cast saturates at both i16 limits.
                block.pcm[2 * i] = (left[offset + i] * 32767.0).round() as i16;
                block.pcm[2 * i + 1] = (right[offset + i] * 32767.0).round() as i16;
            }
            self.next_frame = self.next_frame.wrapping_add(count as u64);
            if self.ring.push(*block).is_ok() {
                // Only commit the gap's new generation once it reaches the reader.
                self.gen = block.gen;
                self.gap = false;
            } else {
                self.gap = true;
            }
        }
    }
}

fn drain(consumer: &mut Consumer<Block>, out: &mut Vec<AudioRecord>) {
    out.clear();
    while let Some(block) = consumer.pop() {
        let pcm = &block.pcm[..usize::from(block.frames) * 2];
        if let Some(last) = out.last_mut() {
            let frames = last.pcm.len() / 2;
            if last.first_frame.wrapping_add(frames as u64) == block.first_frame
                && last.gen == block.gen && last.rate == block.rate
                && frames + usize::from(block.frames) <= MAX_RECORD_FRAMES
            {
                last.pcm.extend_from_slice(pcm);
                continue;
            }
        }
        out.push(AudioRecord {
            first_frame: block.first_frame, t_ns: block.t_ns, rate: block.rate, gen: block.gen,
            pcm: pcm.to_vec(),
        });
    }
}

fn read_audio(mut consumer: Consumer<Block>, stop: &AtomicBool, sink: ServiceSink, ctx: *mut c_void) {
    let mut records = Vec::new();
    let mut next_frame = 0;
    let mut rate = 0;
    let mut dropped = 0;
    let mut next_drop_report = Instant::now();
    'read: while !stop.load(Ordering::Acquire) {
        drain(&mut consumer, &mut records);
        for record in &records {
            if stop.load(Ordering::Acquire) {
                break 'read;
            }
            dropped += record.first_frame.saturating_sub(next_frame);
            next_frame = record.first_frame.wrapping_add((record.pcm.len() / 2) as u64);
            if rate != 0 && rate != record.rate {
                crate::log!("audio: the device rate changed to {} Hz", record.rate);
            }
            rate = record.rate;
            let msg = encode_audio_record(record);
            if !sink(ctx, 0, msg.as_ptr(), msg.len()) {
                break 'read;
            }
        }
        if dropped != 0 && Instant::now() >= next_drop_report {
            crate::log!("audio: {dropped} frames dropped (the reader fell behind)");
            dropped = 0;
            next_drop_report = Instant::now() + Duration::from_secs(1);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

struct Reader {
    handle: usize,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

static READERS: Mutex<Vec<Reader>> = Mutex::new(Vec::new());
static NEXT_HANDLE: AtomicUsize = AtomicUsize::new(1);

fn audio_time_ns() -> u64 {
    (crate::Cx::monotonic_now() * 1_000_000_000.0) as u64
}

extern "C" fn audio_open(_args: *const u8, _len: usize, sink: ServiceSink, ctx: *mut c_void) -> usize {
    let (producer, consumer) = ring::<Block>(RING_BLOCKS);
    // Initialize the app's monotonic clock before it is read on the realtime thread.
    audio_time_ns();
    let mut state = TapState::new(producer, audio_time_ns);
    let Some(id) = add_audio_output_tap(move |info, buffer| state.feed(info, buffer)) else {
        let reason = "the app's audio taps are all in use";
        sink(ctx, 2, reason.as_ptr(), reason.len());
        return 0;
    };
    let stop = Arc::new(AtomicBool::new(false));
    let reader_stop = stop.clone();
    // The service lends this context to the producer until its single final sink call.
    let ctx_addr = ctx as usize;
    let reader = thread::Builder::new().name("makepad-remote-audio".into()).spawn(move || {
        let ctx = ctx_addr as *mut c_void;
        read_audio(consumer, &reader_stop, sink, ctx);
        remove_audio_output_tap(id);
        sink(ctx, 1, std::ptr::null(), 0);
    });
    match reader {
        Ok(thread) => {
            let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
            READERS.lock().unwrap().push(Reader { handle, stop, thread });
            handle
        }
        Err(error) => {
            remove_audio_output_tap(id);
            let reason = error.to_string();
            sink(ctx, 2, reason.as_ptr(), reason.len());
            0
        }
    }
}

extern "C" fn audio_close(handle: usize) {
    let reader = {
        let mut readers = READERS.lock().unwrap();
        let Some(index) = readers.iter().position(|r| r.handle == handle) else { return };
        readers.swap_remove(index)
    };
    reader.stop.store(true, Ordering::Release);
    let _ = reader.thread.join();
}

pub(crate) fn register() {
    crate::remote::register_service(SERVICE, 1, audio_open, audio_close, None);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::AudioDeviceId;
    use crate::live_id::LiveId;

    fn info(rate: u32) -> AudioInfo {
        AudioInfo { device_id: AudioDeviceId(LiveId(1)), time: None, sample_rate: rate.into() }
    }

    fn ramp(first: usize, frames: usize) -> AudioBuffer {
        let mut buffer = AudioBuffer::new_with_size(frames, 2);
        let (left, right) = buffer.stereo_mut();
        for i in 0..frames {
            left[i] = (first + i) as f32 / 32767.0;
            right[i] = -left[i];
        }
        buffer
    }

    #[test]
    fn the_tap_body_splits_converts_and_never_allocates() {
        const T: u64 = 1_234_567_890;
        static CLOCK_READS: AtomicUsize = AtomicUsize::new(0);
        let (producer, mut consumer) = ring(16);
        let mut state = TapState::new(producer, || {
            CLOCK_READS.fetch_add(1, Ordering::Relaxed);
            T
        });
        let mut buffer = ramp(0, 1500);
        let (left, right) = buffer.stereo_mut();
        left[..2].copy_from_slice(&[1.0, 2.0]);
        right[..2].copy_from_slice(&[-1.0, -2.0]);
        CLOCK_READS.store(0, Ordering::Relaxed);
        let allocations = crate::test_alloc::measured(|| state.feed(info(48_000), &buffer));
        assert_eq!(allocations, 0, "no allocation while stamping, splitting or converting");
        assert_eq!(CLOCK_READS.load(Ordering::Relaxed), 1, "one clock read per callback");
        for (offset, count) in [(0, 512), (512, 512), (1024, 476)] {
            let b = consumer.pop().expect("one block per chunk");
            assert_eq!((b.first_frame, b.frames), (offset, count), "chunk position and length");
            assert_eq!(b.t_ns, T + offset * 1_000_000_000 / 48_000, "time of each chunk's first sample");
            if offset == 0 {
                assert_eq!(&b.pcm[..4], &[32767, -32767, 32767, -32768], "unit and clipped stereo samples");
            } else {
                assert_eq!(&b.pcm[..2], &[offset as i16, -(offset as i16)], "conversion resumes at chunk offset");
            }
        }
        assert!(consumer.is_empty(), "exactly three chunks for 1500 frames");
        state.feed(info(48_000), &AudioBuffer::from_data(vec![1.0, -1.0], 1));
        let mono = consumer.pop().expect("mono block");
        assert_eq!(&mono.pcm[..4], &[32767, 32767, -32767, -32767], "mono duplicated into L and R");
        state.feed(info(48_000), &AudioBuffer::from_data(vec![1.0, 0.0, -1.0, -1.0], 4));
        let quad = consumer.pop().expect("four-channel block");
        assert_eq!(&quad.pcm[..2], &[32767, 0], "only the first two channels are kept");

        state.feed(info(48_000), &ramp(0, MAX_RECORD_FRAMES + 1));
        let mut records = Vec::new();
        drain(&mut consumer, &mut records);
        assert_eq!(records.len(), 2, "a continuous run splits at the record ceiling");
        assert_eq!(records[0].pcm.len(), 2 * MAX_RECORD_FRAMES, "first record fills the ceiling");
        assert_eq!(records[1].pcm.len(), 2, "the final frame travels in the second record");
    }

    #[test]
    fn a_full_ring_drops_whole_blocks_and_a_rate_change_starts_a_new_gen() {
        let (producer, mut consumer) = ring(4);
        let mut state = TapState::new(producer, || 99);
        let mut records = Vec::new();
        state.feed(info(48_000), &ramp(0, 6 * BLOCK_FRAMES));
        drain(&mut consumer, &mut records);
        assert_eq!(records.len(), 1, "the four accepted blocks merge into one run");
        let before = &records[0];
        assert_eq!((before.first_frame, before.pcm.len() / 2, before.gen), (0, 2048, 0), "the run before the drop");
        assert_eq!(&before.pcm[4094..], &[2047, -2047], "last stereo sample before the gap");
        assert_eq!(before.t_ns, 99, "the merged run keeps its first timestamp");

        state.feed(info(48_000), &ramp(3072, BLOCK_FRAMES));
        drain(&mut consumer, &mut records);
        assert_eq!(records.len(), 1, "first block after the gap delivered");
        let after = &records[0];
        assert_eq!((after.first_frame, after.gen), (3072, 1), "two dropped blocks advance the frame count and make one gap");
        assert_eq!(&after.pcm[..2], &[3072, -3072], "first stereo sample after the gap");

        state.feed(info(48_000), &ramp(3584, 2 * BLOCK_FRAMES));
        state.feed(info(44_100), &ramp(4608, BLOCK_FRAMES));
        drain(&mut consumer, &mut records);
        assert_eq!(records.len(), 2, "the queued runs on either side of a rate switch stay separate");
        let (old, new) = (&records[0], &records[1]);
        assert_eq!((old.first_frame, old.rate, old.gen, old.pcm.len() / 2), (3584, 48_000, 1, 1024), "old blocks keep their rate");
        assert_eq!((new.first_frame, new.rate, new.gen), (4608, 44_100, old.gen + 1), "new device rate starts a generation");
    }

    #[cfg(unix)]
    fn connection() -> (makepad_remote::Conn, makepad_remote::Conn) {
        use makepad_remote::{carrier::Carrier, frame::FrameReader, Endpoint};
        use std::os::unix::net::UnixStream;

        fn carrier(stream: UnixStream) -> Carrier {
            Carrier {
                reader: FrameReader::new(Box::new(stream.try_clone().unwrap())),
                writer: Box::new(stream.try_clone().unwrap()),
                shutdown: Box::new(move || { let _ = stream.shutdown(std::net::Shutdown::Both); }),
            }
        }
        let ep = Endpoint::new("audio-test");
        ep.register_program(SERVICE, 1, audio_open, audio_close, None);
        let (a, b) = UnixStream::pair().unwrap();
        let server = thread::spawn(move || {
            let car = carrier(a);
            ep.serve_peer(car.reader, car.writer, car.shutdown, "", 0).unwrap()
        });
        let client = Endpoint::new("audio-client").connect(carrier(b), "test").unwrap();
        (client, server.join().unwrap())
    }

    #[cfg(unix)]
    fn close_and_wait(ch: makepad_remote::Channel) {
        ch.close(makepad_remote::conn::CLOSE_NORMAL, "");
        let deadline = Instant::now() + Duration::from_secs(1);
        while crate::audio_output_tap::audio_output_tap_active() {
            assert!(Instant::now() < deadline, "client close must uninstall the program tap");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    #[cfg(unix)]
    fn the_audio_service_streams_and_ends_on_close() {
        let _serial = crate::audio_output_tap::serial();
        use makepad_remote::audio::{decode_audio_record, MAX_MESSAGE};

        let (client, server) = connection();
        let ch = client.open_bounded(SERVICE, "", MAX_MESSAGE, Duration::from_secs(1)).expect("open audio");
        for i in 0..10 {
            crate::audio_output_tap::feed_audio_output_tap(0, info(48_000), &ramp(i * 480, 480));
        }
        let mut next = 0;
        let mut last_time = 0;
        while next < 4800 {
            let event = ch.recv_timeout(Duration::from_secs(1)).expect("audio DATA within the deadline");
            let makepad_remote::Event::Data(msg) = event else { panic!("expected audio DATA, got {event:?}") };
            let r = decode_audio_record(&msg).expect("well-formed audio DATA");
            assert_eq!(r.first_frame, next, "records are gapless from frame zero");
            assert_eq!((r.rate, r.gen), (48_000, 0), "single device rate and generation");
            assert!(r.t_ns >= last_time, "first-frame timestamps never decrease");
            last_time = r.t_ns;
            for frame in r.pcm.chunks_exact(2) {
                assert_eq!(frame, &[next as i16, -(next as i16)], "stereo ramp at frame {next}");
                next += 1;
            }
        }
        assert_eq!(next, 4800, "ten complete callbacks");
        close_and_wait(ch);
        client.close("done");
        server.close("done");

        // A client discards its channel on close. Observe the producer's end acknowledgement
        // at its ABI too, including its order with respect to removing the tap and returning.
        static ENDS: AtomicUsize = AtomicUsize::new(0);
        extern "C" fn count_end(_: *mut c_void, kind: u32, _: *const u8, _: usize) -> bool {
            if kind == 1 && !crate::audio_output_tap::audio_output_tap_active() {
                ENDS.fetch_add(1, Ordering::Relaxed);
            }
            true
        }
        ENDS.store(0, Ordering::Relaxed);
        let handle = audio_open(std::ptr::null(), 0, count_end, std::ptr::null_mut());
        assert_ne!(handle, 0, "reopen after the client's close");
        audio_close(handle);
        assert_eq!(ENDS.load(Ordering::Relaxed), 1, "exactly one end after tap removal and before close returns");
    }

    #[test]
    #[cfg(unix)]
    fn the_open_is_refused_when_every_tap_slot_is_taken() {
        let _serial = crate::audio_output_tap::serial();
        let (client, server) = connection();
        let ids: Vec<_> = (0..crate::audio_output_tap::MAX_TAPS)
            .map(|_| add_audio_output_tap(|_, _| {}).expect("free tap slot")).collect();
        let refused = client.open(SERVICE, "");
        for id in ids {
            remove_audio_output_tap(id);
        }
        let Err((code, reason)) = refused else { panic!("a full tap registry must refuse OPEN") };
        assert_eq!(code, makepad_remote::conn::CLOSE_REFUSED, "service supported but slots exhausted");
        assert!(reason.contains("audio taps are all in use"), "client receives the tap refusal reason: {reason}");
        let ch = client.open(SERVICE, "").expect("open succeeds after slots are freed");
        assert!(crate::audio_output_tap::audio_output_tap_active(), "reopened channel installed its tap");
        close_and_wait(ch);
        client.close("done");
        server.close("done");
    }
}
