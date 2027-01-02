//! Isochronous endpoints, the sound card and the PCM taps.
use super::*;
use crate::{audio_monitor::*, audio_tap::*};
use usb_audio::{
    clock::{UAC1_GET_CUR, UAC1_GET_MIN, UAC_SET_CUR},
    desc::{parse_audio_function, UacVersion},
};

const MS: u64 = 1_000_000;

fn format(channels: u8, subslot: u8, rate: u32) -> StreamFormat {
    StreamFormat { uac: 1, endpoint: 1, channels, bit_depth: subslot * 8, subslot, sample_rate: rate, rate_known: true, ..Default::default() }
}
/// A packet of 24-bit stereo frames: `n` counts up on the left, down on the right.
fn pcm24(first: i32, frames: i32) -> Vec<u8> {
    (first..first + frames).flat_map(|n| [n, -n]).flat_map(|v| v.to_le_bytes()[..3].to_vec()).collect()
}

#[test]
fn a_tap_serves_every_reader_whole_packets_and_counts_what_went_wrong() {
    let mut taps = AudioTaps::default();
    taps.device_id = 9;
    let tap = taps.open(StreamSource::PassthroughOut, &format(2, 3, 48_000), MS as u32).unwrap();
    let other = taps.open(StreamSource::PassthroughIn, &format(1, 2, 16_000), MS as u32).unwrap();
    assert!(taps.sweep() && !taps.sweep());
    let stream = tap.stream().clone();
    for ms in 0..4 {
        tap.packet(IsoStatus::Ok, &pcm24(ms * 48, 48), 100 * MS + ms as u64 * MS);
        other.packet(IsoStatus::Ok, &[1, 0].repeat(16), 100 * MS);
    }
    // Two readers, at their own pace: neither takes frames from the other.
    let (mut a, mut b, mut out) = (0, 100, vec![0; 400]);
    assert_eq!(stream.read(&mut a, &mut out), TapRead { start: 0, frames: 192, skipped: 0 });
    assert_eq!((out[0], out[2], out[382], out[383]), (0, 1 << 8, 191 << 8, -191 << 8));
    assert_eq!(stream.read(&mut b, &mut out[..4]), TapRead { start: 100, frames: 2, skipped: 0 });
    assert_eq!((a, b, &out[..4]), (192, 102, &[100 << 8, -100 << 8, 101 << 8, -101 << 8][..]));
    assert_eq!((stream.time_of(192), stream.time_of(144), stream.time_of(0)), (103 * MS, 102 * MS, 99 * MS));

    // 400 us late, twice: the times lean towards it, the jitter shows it.
    tap.packet(IsoStatus::Ok, &pcm24(0, 48), 104 * MS + 400_000);
    let info = stream.info();
    assert_eq!((info.t_ns, info.jitter_ns, info.jitter_max_ns), (104 * MS + 25_000, 25_000, 400_000));
    tap.packet(IsoStatus::Missed, &[], 0);
    tap.packet(IsoStatus::Error, &[], 0);
    tap.packet(IsoStatus::Ok, &[0; 7], 105 * MS);
    tap.dropped(2);
    tap.underrun(3);
    // After a gap the times start over instead of drifting there.
    tap.packet(IsoStatus::Ok, &pcm24(0, 48), 900 * MS);
    let info = stream.info();
    assert_eq!((info.packets, info.missed, info.errors, info.dropped, info.underruns), (7, 1, 2, 2, 3));
    assert_eq!((info.tail, info.t_ns), (4 * 48 + 48 + 1 + 48, 900 * MS));
    assert_eq!((info.id, info.device_id, info.source.dir()), (1, 9, StreamDir::Out));
    let named = StreamInfo { format: StreamFormat { volume_q8: Some(-300), muted: true, ..info.format }, closed: true, feedback_q16: 7, ..info };
    assert_eq!(StreamInfo::parse(&named.bytes()), Some(named));

    // A reader that slept through the ring gets the newest frames and the size of the gap.
    for _ in 0..RING_FRAMES / 48 + 10 {
        tap.packet(IsoStatus::Ok, &pcm24(5, 48), 900 * MS);
    }
    let lost = stream.tail() - RING_FRAMES as u64 - a;
    assert_eq!(stream.read(&mut a, &mut out).skipped, lost);
    drop(tap);
    assert!(stream.closed() && taps.sweep() && taps.get(1).is_none() && taps.get(2).is_some());
}
#[test]
fn a_reader_on_another_thread_never_sees_a_torn_frame() {
    let tap = TapWriter::new(1, 0, StreamSource::GadgetPlayback, &format(2, 4, 48_000), MS as u32).unwrap();
    let stream = tap.stream().clone();
    let reader = std::thread::spawn(move || {
        let (mut cursor, mut out, mut seen) = (0, vec![0; 1024], 0);
        while !stream.closed() || cursor < stream.tail() {
            let read = stream.read(&mut cursor, &mut out);
            for (i, frame) in out[..read.frames * 2].chunks(2).enumerate() {
                assert_eq!(frame, [(read.start + i as u64) as i32, !(read.start + i as u64) as i32]);
            }
            seen += read.frames;
        }
        seen
    });
    for packet in 0..4000 {
        let samples: Vec<i32> = (packet * 48..packet * 48 + 48).flat_map(|n| [n, !n]).collect();
        tap.samples(&samples, packet as u64 * MS);
    }
    drop(tap);
    assert!(reader.join().unwrap() >= RING_FRAMES);
}

fn host_plays(host: &mut VirtualHostSim, e: &mut GadgetEngine, packet: &[u8]) {
    host.send_iso(AUDIO_OUT, &[packet]).unwrap();
    host.drain(e).unwrap();
}
#[test]
fn the_sound_card_enumerates_takes_its_controls_and_taps_what_the_host_plays() {
    for speed in [Speed::High, Speed::Full] {
        let f = parse_audio_function(&configuration(GadgetProfile::UsbAudio, speed)).unwrap();
        assert_eq!((f.version, f.ac_interface, f.alts.len()), (UacVersion::Uac1, 0, 2));
        for (alt, bits) in f.alts.iter().zip([16, 24]) {
            assert_eq!((alt.interface, alt.channels, alt.bit_resolution, alt.data_ep.address), (AUDIO_STREAMING, 2, bits, AUDIO_OUT));
            assert!(AUDIO_RATES.iter().all(|&r| alt.rates.supports(r)) && alt.freq_control && alt.is_playback());
            assert!(alt.max_esit() >= 48 * alt.frame_bytes());
            assert_eq!(iso_interval_ns(&alt.data_ep, speed), MS as u32);
            assert!(f.feature_unit_for(alt).is_some_and(|u| u.has_mute(0) && u.has_volume(0)));
        }
    }
    let (mut e, mut h) = (GadgetEngine::new(GadgetProfile::UsbAudio), VirtualHostSim::default());
    e.connect(&mut h).unwrap();
    h.enumerate(&mut e).unwrap();
    assert!(h.endpoints.is_empty() && e.telemetry.taps.iter().next().is_none(), "setting 0 takes no bandwidth");
    let set = |request_type, value, index, length| SetupPacket::new(request_type, UAC_SET_CUR, value, index, length);
    let get = |request, value, length| SetupPacket::class_interface_in(request, value, AUDIO_UNIT_INDEX, length);
    let setting = SetupPacket::new(0x81, GET_INTERFACE, 0, 1, 1);
    let volume = (-20i16 * 256).to_le_bytes();
    h.control(&mut e, set(0x21, AUDIO_VOLUME, AUDIO_UNIT_INDEX, 2), &volume).unwrap();
    h.control(&mut e, SetupPacket::set_interface(1, 2), &[]).unwrap();
    assert_eq!((h.control(&mut e, setting, &[]).unwrap(), h.endpoints.len()), (vec![2], 1));
    h.control(&mut e, set(0x22, AUDIO_RATE, 1, 3), &44_100u32.to_le_bytes()[..3]).unwrap();
    assert_eq!(h.control(&mut e, SetupPacket::class_endpoint_in(UAC1_GET_CUR, AUDIO_RATE, 1, 3), &[]).unwrap(), [0x44, 0xac, 0]);
    assert_eq!(h.control(&mut e, set(0x22, AUDIO_RATE, 1, 3), &[1, 0, 0]), Err(Error::Stalled), "no such rate");
    h.control(&mut e, set(0x22, AUDIO_RATE, 1, 3), &48_000u32.to_le_bytes()[..3]).unwrap();
    h.control(&mut e, set(0x21, AUDIO_MUTE, AUDIO_UNIT_INDEX, 1), &[1]).unwrap();
    assert_eq!(h.control(&mut e, get(UAC1_GET_CUR, AUDIO_MUTE, 1), &[]).unwrap(), [1]);
    assert_eq!(h.control(&mut e, get(UAC1_GET_CUR, AUDIO_VOLUME, 2), &[]).unwrap(), volume);
    assert_eq!(h.control(&mut e, get(UAC1_GET_MIN, AUDIO_VOLUME, 2), &[]).unwrap(), AUDIO_VOLUME_MIN.to_le_bytes());

    let stream = e.telemetry.taps.iter().next().unwrap().clone();
    let f = stream.info().format;
    assert_eq!((f.sample_rate, f.rate_known, f.muted, f.volume_q8, f.bit_depth), (48_000, true, true, Some(-20 * 256), 24));
    let entries = e.telemetry.sequence();
    for ms in 0..3 {
        host_plays(&mut h, &mut e, &pcm24(ms * 48, 48));
    }
    assert_eq!(e.telemetry.sequence(), entries, "1000 packets a second stay out of the log");
    let (mut cursor, mut out) = (0, vec![0; 288]);
    assert_eq!(stream.read(&mut cursor, &mut out).frames, 144);
    assert_eq!(out[286..], [143 << 8, -143 << 8]);

    // Another sample size is another stream; setting 0 ends it.
    h.control(&mut e, SetupPacket::set_interface(1, 1), &[]).unwrap();
    assert!(stream.closed());
    host_plays(&mut h, &mut e, &[0, 0x40, 0, 0xc0].repeat(48));
    e.telemetry.taps.sweep();
    let next = e.telemetry.taps.iter().next().unwrap().clone();
    assert_eq!((next.id, next.bit_depth, next.sample_rate(), next.tail()), (stream.id + 1, 16, 48_000, 48));
    h.control(&mut e, SetupPacket::set_interface(1, 0), &[]).unwrap();
    assert!(next.closed() && h.endpoints.is_empty());
    assert_eq!(h.control(&mut e, SetupPacket::set_interface(1, 3), &[]), Err(Error::Stalled));
}
#[test]
fn an_app_reads_the_simulated_host_s_music_through_the_port() {
    let mut sim = Simulator::default();
    sim.connect(GadgetProfile::UsbAudio);
    for _ in 0..12 {
        sim.tick(2).unwrap()
    }
    let mut streams = [StreamInfo::default(); STREAMS];
    assert_eq!(sim.audio_streams(&mut streams), 1);
    let info = streams[0];
    assert_eq!((info.format.sample_rate, info.format.bit_depth, info.device_id), (48_000, 24, 0));
    // One call has room for 508 frames, so the rest comes with the next.
    let (mut cursor, mut out, mut seen) = (0, vec![0; 2 * 600], Vec::new());
    loop {
        let head = sim.read_audio(info.id, &mut cursor, &mut out).unwrap();
        if head.frames == 0 { break }
        assert_eq!((head.channels, head.start, head.skipped), (2, seen.len() as u64 / 2, 0));
        seen.extend_from_slice(&out[..head.frames as usize * 2]);
    }
    assert_eq!((seen.len() as u64 / 2, cursor), (info.tail, info.tail));
    let crossings = |ch: usize| seen.chunks(2).map(|f| f[ch]).collect::<Vec<_>>().windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count();
    assert!(crossings(0) >= 10 && crossings(1) >= 2 * crossings(0) - 1);
    assert_eq!(sim.read_audio(info.id + 1, &mut cursor, &mut out), None);
    assert_eq!(sim.call(OP_AUDIO_READ, audio_cursor(info.id, 0), &mut [0; 31]), EINVAL);
    sim.disconnect();
    sim.tick(1).unwrap();
    assert_eq!(sim.audio_streams(&mut streams), 0);
}

/// The generator's registers and lines as the monitor leaves them.
#[derive(Default)]
struct Generator {
    /// The wave table, and where the next sample goes.
    table: Vec<i16>,
    at: usize,
    ctrl: Vec<u32>,
    path: bool,
}
struct Wires(Rc<RefCell<Generator>>);
impl dho900_fpga::bus::FpgaBus for Wires {
    fn rd(&mut self, _: u32) -> u32 { 0 }
    fn wr(&mut self, reg: u32, v: u32) {
        use dho900_fpga::periph_blocks::afg;
        let mut g = self.0.borrow_mut();
        match reg {
            afg::WAVE_START => g.at = v as usize,
            afg::WAVE_DATA => {
                let at = g.at;
                g.table.resize(afg::WAVE_LEN, 0);
                g.table[at] = v as i16;
                g.at += 1;
            }
            afg::CTRL => g.ctrl.push(v),
            _ => {}
        }
    }
}
impl dho900_fpga::bus::GpioBus for Wires {
    fn set(&mut self, pin: dho900_fpga::bus::Pin, high: bool) {
        if pin == dho900_fpga::bus::pins::FG_M2C {
            self.0.borrow_mut().path = high;
        }
    }
    fn get(&mut self, _: dho900_fpga::bus::Pin) -> bool { false }
}
#[test]
fn what_the_host_plays_comes_out_of_the_generator_mixed_and_ends_muted() {
    use dho900_fpga::{bus::Fpga, periph_blocks::{AfgStream, AfgStreamLevel, AfgStreamMode, AFG_HALF}};
    let (mut e, mut h) = (GadgetEngine::new(GadgetProfile::UsbAudio), VirtualHostSim::default());
    e.connect(&mut h).unwrap();
    h.enumerate(&mut e).unwrap();
    h.control(&mut e, SetupPacket::set_interface(1, 2), &[]).unwrap();
    let mut feed = MonitorFeed::new(e.telemetry.taps.iter().next().unwrap().clone(), Mix::Difference);
    let level = AfgStreamLevel { relay: 0x10, amp: 100, offset_zero: 0x8000, offset_peak: 1 };
    let mut afg = AfgStream::new(AfgStreamMode::PingPong, feed.stream().sample_rate(), level).unwrap();
    let g = Rc::new(RefCell::new(Generator::default()));
    let (mut f, mut gpio, clock) = (Fpga::new(Wires(g.clone())), Wires(g.clone()), FakeClock::default());
    // A ramp on the left and its mirror image on the right: their difference is the ramp again.
    let mut sent = 0;
    let mut play = |e: &mut GadgetEngine, h: &mut VirtualHostSim, until: i32| while sent < until {
        host_plays(h, e, &pcm24(sent, 48));
        sent += 48;
    };
    play(&mut e, &mut h, RESERVE as i32 + AFG_HALF as i32 + 48);
    let mut first = true;
    afg.start(&mut f, &mut gpio, &clock, &mut |out| if std::mem::take(&mut first) { out.fill(0) } else { feed.fill(out); });
    assert!(g.borrow().path && g.borrow().ctrl.ends_with(&[0, 1]));
    let started = clock.now_ns();
    for half in 1..12 {
        play(&mut e, &mut h, RESERVE as i32 + (half + 2) * AFG_HALF as i32);
        let due = afg.next_ns();
        clock.0.set(due);
        assert!(afg.service(&mut f, &clock, &mut |out| { feed.fill(out); }));
        assert!((due - started).abs_diff(half as u64 * 85_333_333) < 2_000);
    }
    assert_eq!((g.borrow().ctrl.last(), feed.underruns(), afg.late), (Some(&1), 0, 0), "one start for the whole second");
    let table = g.borrow().table.clone();
    // 24-bit counts are 1/256 of the generator's 16-bit ones.
    let half = &table[table.len() / 2..];
    assert!(half.windows(2).all(|w| (0..=1).contains(&(w[1] - w[0]))) && half[AFG_HALF - 1] - half[0] >= 15);

    // The host stops: the rest plays, then silence, and nothing at all once the monitor stops.
    h.control(&mut e, SetupPacket::set_interface(1, 0), &[]).unwrap();
    let mut out = [1; AFG_HALF];
    while feed.fill(&mut out) {}
    assert_eq!((out, feed.stream().closed()), ([0; AFG_HALF], true));
    afg.stop(&mut f, &mut gpio, &clock);
    assert!(!g.borrow().path && g.borrow().ctrl.last() == Some(&0));
}
#[test]
fn feeds_mix_follow_the_volume_keep_their_reserve_and_fade() {
    let tap = TapWriter::new(1, 0, StreamSource::GadgetPlayback, &format(2, 4, 48_000), MS as u32).unwrap();
    let frame = |l: i32, r: i32| [l << 16, r << 16];
    let send = |n: usize, l: i32, r: i32| tap.samples(&frame(l, r).repeat(n), 0);
    send(RESERVE as usize + 128, 10_000, 4_000);
    for (mix, v) in [(Mix::Left, 10_000), (Mix::Right, 4_000), (Mix::Sum, 7_000), (Mix::Difference, 3_000)] {
        let mut feed = MonitorFeed::new(tap.stream().clone(), mix);
        let mut out = [0; 128];
        assert!(!feed.fill(&mut out), "a new feed waits for its reserve");
        send(RESERVE as usize + 128, 10_000, 4_000);
        assert!(feed.fill(&mut out));
        assert_eq!((out[127], feed.backlog(), feed.ppm()), (v, RESERVE as u32, 0));
        assert!(out[0] < v / 32 && out[..64].is_sorted(), "it fades in");
    }
    // -6.02 dB halves, mute silences, and a forwarded device's own volume is not applied twice.
    let mut feed = MonitorFeed::new(tap.stream().clone(), Mix::Left);
    let mut out = [0; 128];
    let loud = format(2, 4, 48_000);
    for (muted, volume, v) in [(false, Some(-1541), 5_000), (false, Some(-20 * 256), 1_000), (true, None, 0), (false, None, 10_000)] {
        tap.describe(&StreamFormat { muted, volume_q8: volume, ..loud });
        feed = MonitorFeed::new(tap.stream().clone(), Mix::Left);
        send(RESERVE as usize + 128, 10_000, 0);
        feed.fill(&mut out);
        assert!(out[127].abs_diff(v) <= 10 , "{volume:?}: {}", out[127]);
    }
    // A host whose clock runs fast fills the reserve: play faster. One that stops: fade out, once.
    send(200, 10_000, 0);
    assert_eq!(feed.ppm(), 100);
    let mut played = Vec::new();
    while feed.fill(&mut out) { played.extend(out) }
    assert_eq!((played.last(), feed.underruns()), (Some(&0), 1));
    assert!(played.windows(2).all(|w| w[0] - w[1] <= 10_000 / 32), "no click");

    // 48 kHz on a 44.1 kHz card: a slow ramp stays one, 48/44.1 as steep.
    let mut card = CardFeed::new(tap.stream().clone(), None, 44_100);
    let ramp: Vec<i32> = (0..RESERVE as i32 + 1000).flat_map(|n| [n << 16, -n << 16]).collect();
    tap.samples(&ramp, 0);
    let mut out = [[0; 2]; 600];
    assert!(card.fill(&mut out));
    let slope = (out[599][0] - out[199][0]) as f64 / 65536.0 / 400.0;
    assert!((slope - 48.0 / 44.1).abs() < 1e-3, "{slope}");
    assert!(out[100..].iter().all(|f| (f[0] + f[1]).abs() <= 2));
}
#[test]
fn monitor_records_cross_the_boundary_whole() {
    let request = MonitorRequest { stream: 9, vpp_mv: 2000, mix: Mix::Sum, direct: true, shared_core: false, card: 4, card_stereo: true };
    let output = OutputStatus { playing: true, error: -61, rate: 48_000, ppm: -20, backlog: 1500, underruns: 2 };
    let status = MonitorStatus { request, generator: output, card: OutputStatus { playing: false, error: 0, ..output }, pinned: true, probing: true, probe: 3, late: 5, anchors: 6 };
    assert_eq!(MonitorStatus::parse(&status.bytes()), Some(status));
    let mut raw = request.bytes();
    raw[12] = 4;
    assert_eq!(MonitorRequest::parse(&raw), None);
    let mut device = AudioDevice { dev_id: 3, vendor: 1, product: 2, uac: 2, playback_channels: 2, playback_bits: 24, capture_channels: 1, capture_bits: 16, capturing: true, rates: 0x1ff, name: [0; 32] };
    device.name[..3].copy_from_slice(b"DAC");
    assert_eq!((AudioDevice::parse(&device.bytes()), device.name()), (device, "DAC"));
}

/// UAC1 headset: 24-bit playback, 16-bit mono capture, one feature unit on the playback path.
#[rustfmt::skip]
const HEADSET: &[u8] = &[
    9, 2, 187, 0, 3, 1, 0, 0x80, 50,
    9, 4, 0, 0, 0, 1, 1, 0, 0,
    10, 0x24, 1, 0, 1, 61, 0, 2, 1, 2,
    12, 0x24, 2, 1, 1, 1, 0, 2, 3, 0, 0, 0,
    10, 0x24, 6, 2, 1, 1, 3, 0, 0, 0,
    9, 0x24, 3, 3, 1, 3, 0, 2, 0,
    12, 0x24, 2, 4, 1, 2, 0, 1, 0, 0, 0, 0,
    9, 0x24, 3, 5, 1, 1, 0, 4, 0,
    9, 4, 1, 0, 0, 1, 2, 0, 0,
    9, 4, 1, 1, 1, 1, 2, 0, 0,
    7, 0x24, 1, 1, 1, 1, 0,
    14, 0x24, 2, 1, 2, 3, 24, 2, 0x44, 0xac, 0, 0x80, 0xbb, 0,
    9, 5, 0x01, 9, 0x26, 1, 1, 0, 0,
    7, 0x25, 1, 1, 0, 0, 0,
    9, 4, 2, 0, 0, 1, 2, 0, 0,
    9, 4, 2, 1, 1, 1, 2, 0, 0,
    7, 0x24, 1, 5, 1, 1, 0,
    11, 0x24, 2, 1, 1, 2, 16, 1, 0x80, 0x3e, 0,
    9, 5, 0x82, 5, 34, 0, 1, 0, 0,
    7, 0x25, 1, 0, 0, 0, 0,
];
/// UAC2 converter: 32-bit playback paced by feedback, 32-bit capture, one clock.
#[rustfmt::skip]
const CONVERTER: &[u8] = &[
    9, 2, 236, 0, 3, 1, 0, 0x80, 50,
    8, 11, 0, 3, 1, 0, 0x20, 0,
    9, 4, 0, 0, 0, 1, 1, 0x20, 0,
    9, 0x24, 1, 0, 2, 8, 93, 0, 0,
    8, 0x24, 10, 9, 3, 7, 0, 0,
    17, 0x24, 2, 1, 1, 1, 0, 9, 2, 3, 0, 0, 0, 0, 0, 0, 0,
    18, 0x24, 6, 2, 1, 15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    12, 0x24, 3, 3, 1, 3, 0, 2, 9, 0, 0, 0,
    17, 0x24, 2, 4, 1, 2, 0, 9, 2, 3, 0, 0, 0, 0, 0, 0, 0,
    12, 0x24, 3, 5, 1, 1, 0, 4, 9, 0, 0, 0,
    9, 4, 1, 0, 0, 1, 2, 0x20, 0,
    9, 4, 1, 1, 2, 1, 2, 0x20, 0,
    16, 0x24, 1, 1, 0, 1, 1, 0, 0, 0, 2, 3, 0, 0, 0, 0,
    6, 0x24, 2, 1, 4, 32,
    7, 5, 0x01, 5, 0, 4, 4,
    8, 0x25, 1, 0, 0, 0, 0, 0,
    7, 5, 0x81, 0x11, 4, 0, 4,
    9, 4, 2, 0, 0, 1, 2, 0x20, 0,
    9, 4, 2, 1, 1, 1, 2, 0x20, 0,
    16, 0x24, 1, 5, 0, 1, 1, 0, 0, 0, 2, 3, 0, 0, 0, 0,
    6, 0x24, 2, 1, 4, 32,
    7, 5, 0x82, 5, 0, 4, 4,
    8, 0x25, 1, 0, 0, 0, 0, 0,
];
#[test]
fn requests_and_settings_tell_each_stream_s_format_for_both_audio_classes() {
    for config in [HEADSET, CONVERTER] {
        assert_eq!(usize::from(u16::from_le_bytes([config[2], config[3]])), config.len());
    }
    let mut s = UacSniffer::new(HEADSET);
    assert_eq!(s.stream(1), None, "setting 0");
    s.set_interface(1, 1);
    let f = s.stream(1).unwrap();
    assert_eq!((f.uac, f.channels, f.subslot, f.bit_depth, f.sample_rate, f.rate_known), (1, 2, 3, 24, 44_100, false));
    s.set_interface(2, 1);
    assert_eq!(s.stream(0x82).map(|f| (f.channels, f.sample_rate, f.rate_known)), Some((1, 16_000, true)), "its only rate");
    // SET_CUR to the endpoint; then GET_CUR of it, in case the host only asks.
    assert!(s.control(SetupPacket::class_endpoint_out(1, 0x100, 1, 3), &[0x80, 0xbb, 0]));
    assert_eq!(s.stream(1).map(|f| (f.sample_rate, f.rate_known)), Some((48_000, true)));
    assert!(s.control(SetupPacket::class_endpoint_in(0x81, 0x100, 1, 3), &[0x44, 0xac, 0]));
    assert!(s.control(SetupPacket::class_interface_out(1, 0x200, 0x200, 2), &(-1280i16).to_le_bytes()));
    assert!(s.control(SetupPacket::class_interface_out(1, 0x100, 0x200, 1), &[1]));
    assert!(!s.control(SetupPacket::class_interface_in(0x82, 0x200, 0x200, 2), &[0, 0x80]), "a limit is no setting");
    let f = s.stream(1).unwrap();
    assert_eq!((f.sample_rate, f.muted, f.volume_q8), (44_100, true, Some(-1280)));
    assert_eq!(s.stream(0x82).map(|f| f.muted), Some(false));

    let mut s = UacSniffer::new(CONVERTER);
    s.set_interface(1, 1);
    s.set_interface(2, 1);
    assert!(!s.control(SetupPacket::class_interface_out(2, 0x100, 0x900, 4), &96_000u32.to_le_bytes()), "RANGE");
    assert!(s.control(SetupPacket::class_interface_out(1, 0x100, 0x900, 4), &96_000u32.to_le_bytes()));
    for ep in [1, 0x82] {
        let f = s.stream(ep).unwrap();
        assert_eq!((f.uac, f.channels, f.subslot, f.sample_rate, f.muted), (2, 2, 4, 96_000, false), "one clock for both");
    }
    assert!(s.control(SetupPacket::class_interface_out(1, 0x100, 0x200, 1), &[1]));
    assert_eq!((s.stream(1).unwrap().muted, s.stream(0x82).unwrap().muted), (true, false));
    assert_eq!((s.paced_by(0x81), s.paced_by(0x82)), (Some(1), None));
    assert_eq!((feedback_q16(&[0, 0, 12]), feedback_q16(&[0, 0, 6, 0]), feedback_q16(&[])), (Some(48 << 16), Some(6 << 16), None));
    s.set_interface(1, 0);
    assert_eq!(s.stream(1), None);
    assert!(UacSniffer::new(&SCRIPTED).function().is_none());
}

/// A front device with isochronous endpoints: what it was sent, and what it sends.
#[derive(Default)]
struct Device {
    out: Vec<(u8, Vec<u8>)>,
    input: BTreeMap<u8, Vec<(IsoStatus, Vec<u8>)>>,
    /// OUT packets it still has room for.
    room: usize,
    /// It cannot carry isochronous endpoints.
    plain: bool,
}
struct Front {
    config: &'static [u8],
    device: Rc<RefCell<Device>>,
}
impl FrontUsbHost for Front {
    fn speed(&self) -> Speed { Speed::High }
    fn is_connected(&self) -> bool { true }
    fn control_transfer(&mut self, s: SetupPacket, data: &mut [u8]) -> std::result::Result<usize, UsbError> {
        let answer = match (s.request_type, s.request, s.value) {
            (0x80, GET_DESCRIPTOR, 0x100) => vec![18, 1, 0, 2, 0, 0, 0, 64, 0x34, 0x12, 0x78, 0x56, 0, 1, 0, 0, 0, 1],
            (0x80, GET_DESCRIPTOR, _) => self.config.to_vec(),
            _ => return Ok(data.len()),
        };
        let n = answer.len().min(data.len());
        data[..n].copy_from_slice(&answer[..n]);
        Ok(n)
    }
    fn configure_endpoints(&mut self, _: &[u8]) -> std::result::Result<(), UsbError> { Ok(()) }
    fn set_interface(&mut self, _: u8, _: u8) -> std::result::Result<(), UsbError> { Ok(()) }
    fn reset_endpoint(&mut self, _: u8) -> std::result::Result<(), UsbError> { Ok(()) }
    fn poll_in(&mut self, _: u8, _: &mut [u8]) -> std::result::Result<Option<usize>, UsbError> { Ok(None) }
    fn poll_out(&mut self, _: u8, _: &[u8]) -> std::result::Result<Option<usize>, UsbError> { Ok(None) }
    fn carries_iso(&self) -> bool { !self.device.borrow().plain }
    fn iso_in(&mut self, address: u8, buf: &mut [u8]) -> std::result::Result<Option<IsoPacket>, UsbError> {
        let mut device = self.device.borrow_mut();
        let Some(queue) = device.input.get_mut(&address).filter(|q| !q.is_empty()) else { return Ok(None) };
        let (status, data) = queue.remove(0);
        buf[..data.len()].copy_from_slice(&data);
        Ok(Some(IsoPacket { len: data.len(), status, behind: queue.len() as u32 }))
    }
    fn iso_out(&mut self, address: u8, data: &[u8]) -> std::result::Result<bool, UsbError> {
        let mut device = self.device.borrow_mut();
        if device.room == 0 {
            return Ok(false);
        }
        device.room -= 1;
        device.out.push((address, data.to_vec()));
        Ok(true)
    }
}
struct Bus {
    device: Rc<RefCell<Device>>,
    engine: PassthroughEngine,
    ring: BusTelemetryRing,
    host: VirtualHostSim,
}
impl Bus {
    /// Configured, with both streaming interfaces at setting 1.
    fn new(config: &'static [u8], device: Device) -> Self {
        let device = Rc::new(RefCell::new(device));
        let engine = PassthroughEngine::new(Box::new(Front { config, device: device.clone() })).unwrap();
        let mut bus = Self { device, engine, ring: Default::default(), host: Default::default() };
        bus.ring.taps.device_id = 4;
        bus.engine.connect(&mut bus.host, &mut bus.ring).unwrap();
        bus.host.bus_reset();
        bus.control(SetupPacket::new(0, SET_ADDRESS, 7, 0, 0), &[]);
        bus.control(SetupPacket::set_configuration(1), &[]);
        assert!(bus.host.endpoints.is_empty());
        bus.control(SetupPacket::set_interface(1, 1), &[]);
        bus.control(SetupPacket::set_interface(2, 1), &[]);
        bus
    }
    fn control(&mut self, s: SetupPacket, data: &[u8]) -> Vec<u8> {
        self.host.control(&mut Forwarded { engine: &mut self.engine, ring: &mut self.ring }, s, data).unwrap()
    }
    fn drain(&mut self) {
        self.host.drain(&mut Forwarded { engine: &mut self.engine, ring: &mut self.ring }).unwrap()
    }
    fn stream(&self, endpoint: u8) -> Arc<AudioMonitorStream> {
        self.ring.taps.iter().find(|s| s.endpoint == endpoint && !s.closed()).unwrap().clone()
    }
}
use std::sync::Arc;

#[test]
fn passthrough_moves_audio_both_ways_whole_while_the_control_pipe_works() {
    let mut bus = Bus::new(CONVERTER, Device { room: 3, ..Default::default() });
    assert_eq!(bus.host.endpoints.iter().map(|e| e.address).collect::<Vec<_>>(), [1, 0x81, 0x82]);
    bus.control(SetupPacket::class_interface_out(1, 0x100, 0x900, 4), &96_000u32.to_le_bytes());
    let (playing, recording) = (bus.stream(1), bus.stream(0x82));
    assert_eq!((playing.source, recording.source), (StreamSource::PassthroughOut, StreamSource::PassthroughIn));
    assert_eq!((playing.sample_rate(), recording.sample_rate(), playing.device_id, playing.interval_ns), (96_000, 96_000, 4, 1_000_000));
    // 1 ms at 96 kHz in 32 bits: 768 bytes. The device has room for three of the four packets.
    let packets: Vec<Vec<u8>> = (0..4).map(|n| (n * 192..n * 192 + 192).flat_map(i32::to_le_bytes).collect()).collect();
    bus.host.send_iso(1, &packets.iter().map(|p| &p[..]).collect::<Vec<_>>()).unwrap();
    let feedback = vec![(IsoStatus::Ok, (12u32 << 16).to_le_bytes().to_vec())];
    let recorded = vec![(IsoStatus::Ok, packets[2].clone()), (IsoStatus::Missed, vec![]), (IsoStatus::Ok, packets[3].clone())];
    bus.device.borrow_mut().input = BTreeMap::from([(0x81, feedback), (0x82, recorded)]);
    assert_eq!(bus.control(SetupPacket::get_descriptor(1, 0, 18), &[]).len(), 18, "the control pipe goes on");
    bus.drain();
    let sent = bus.device.borrow().out.clone();
    assert_eq!(sent, packets[..3].iter().map(|p| (1, p.clone())).collect::<Vec<_>>());
    let host: Vec<_> = bus.host.iso_received.drain(..).collect();
    assert_eq!(host.iter().filter(|p| p.0 == 0x81).count(), 1);
    assert_eq!(host.iter().filter(|p| p.0 == 0x82).map(|p| p.1.len()).collect::<Vec<_>>(), [768, 0, 768]);
    let (mut cursor, mut out) = (0, vec![0; 1000]);
    assert_eq!(playing.read(&mut cursor, &mut out).frames, 384);
    assert!(out[..768].iter().copied().eq(0..768), "the tap has the packet the device lost too");
    let info = playing.info();
    assert_eq!((info.packets, info.dropped, info.feedback_q16), (4, 1, 12 << 16));
    cursor = 0;
    assert_eq!(recording.read(&mut cursor, &mut out).frames, 192);
    assert_eq!((out[0], recording.info().missed), (384, 1));

    // A host that stops reading costs packets, never the other endpoints.
    bus.device.borrow_mut().input.insert(0x82, vec![(IsoStatus::Ok, packets[0].clone()); 40]);
    bus.drain();
    assert_eq!(recording.info().dropped, 40 - VirtualHostSim::ISO_ROOM as u32);
    // One interface stops, the other plays on; setting 1 again is a new stream.
    bus.control(SetupPacket::set_interface(2, 0), &[]);
    assert!(recording.closed() && !playing.closed());
    assert_eq!(bus.host.endpoints.len(), 2);
    bus.control(SetupPacket::set_interface(1, 1), &[]);
    assert!(playing.closed());
    assert_eq!(bus.stream(1).sample_rate(), 96_000, "the clock keeps its rate");
    bus.control(SetupPacket::set_configuration(0), &[]);
    assert!(bus.ring.taps.iter().all(|s| s.closed()));
}
#[test]
fn a_front_port_without_isochronous_support_leaves_the_stream_silent() {
    let mut bus = Bus::new(HEADSET, Device { plain: true, ..Default::default() });
    assert!(bus.host.endpoints.is_empty() && bus.ring.taps.iter().next().is_none());
    assert_eq!(bus.control(SetupPacket::get_descriptor(2, 0, 255), &[]), HEADSET);
    // Nor does one that would need its packets cut to a full-speed host's intervals.
    let mut bus = Bus::new(HEADSET, Device::default());
    assert_eq!((bus.host.endpoints.len(), bus.stream(0x82).channels), (2, 1));
    bus.host.speed = Speed::Full;
    bus.host.bus_reset();
    bus.control(SetupPacket::new(0, SET_ADDRESS, 7, 0, 0), &[]);
    bus.control(SetupPacket::set_configuration(1), &[]);
    bus.control(SetupPacket::set_interface(1, 1), &[]);
    assert!(bus.host.endpoints.is_empty());
}

/// Device-visible memory of several allocations at their own addresses.
#[derive(Clone, Default)]
struct Bank(Rc<RefCell<Vec<u8>>>);
struct Region {
    bank: Bank,
    at: usize,
    len: usize,
}
impl DmaMem for Region {
    fn bus(&self) -> u64 { 0x10000 + self.at as u64 }
    fn len(&self) -> usize { self.len }
    fn read(&self, o: usize, d: &mut [u8]) {
        assert!(o + d.len() <= self.len);
        d.copy_from_slice(&self.bank.0.borrow()[self.at + o..][..d.len()])
    }
    fn write(&self, o: usize, d: &[u8]) {
        assert!(o + d.len() <= self.len);
        self.bank.0.borrow_mut()[self.at + o..][..d.len()].copy_from_slice(d)
    }
    fn r32(&self, o: usize) -> u32 { self.bank.word(self.at + o) }
    fn w32(&self, o: usize, v: u32) { self.write(o, &v.to_le_bytes()) }
    fn r64(&self, o: usize) -> u64 { u64::from(self.r32(o)) | u64::from(self.r32(o + 4)) << 32 }
    fn w64(&self, o: usize, v: u64) { self.write(o, &v.to_le_bytes()) }
}
impl Bank {
    fn word(&self, at: usize) -> u32 {
        u32::from_le_bytes(self.0.borrow()[at..at + 4].try_into().unwrap())
    }
    fn set(&self, at: usize, data: &[u8]) {
        self.0.borrow_mut()[at..at + data.len()].copy_from_slice(data)
    }
}
struct Banker(Bank, Rc<Cell<isize>>);
impl Dwc3Dma for Banker {
    fn dsb_osh(&self) {}
}
impl DmaAlloc for Banker {
    type Buf = Region;
    fn alloc(&mut self, n: usize, _: bool) -> std::result::Result<Region, HalError> {
        let mut all = self.0 .0.borrow_mut();
        let at = all.len().next_multiple_of(64);
        all.resize(at + n, 0);
        self.1.set(self.1.get() + 1);
        Ok(Region { bank: self.0.clone(), at, len: n })
    }
    fn free(&mut self, _: Region) {
        self.1.set(self.1.get() - 1)
    }
}
/// The controller's side of one isochronous ring.
struct Core<'a> {
    r: &'a Regs,
    bank: Bank,
    cmd: u32,
    events: Cell<usize>,
}
impl Core<'_> {
    fn event(&self, raw: u32) {
        self.bank.set(self.events.get(), &raw.to_le_bytes());
        self.events.set(self.events.get() + 4);
        let left = self.r.r32(GEVNTCOUNT);
        self.r.words.borrow_mut().insert(GEVNTCOUNT, left + 4);
    }
    /// The host's first token, in microframe `at`.
    fn asked(&self, ep: u32, at: u32) {
        self.r.words.borrow_mut().insert(DSTS, at << 3);
        self.event(ep << 1 | 3 << 6 | at << 16);
    }
    /// The start of the ring, from the last Start Transfer.
    fn first(&self) -> usize {
        self.r.transfers.borrow()[&self.cmd] as usize - 0x10000
    }
    /// The bytes behind TRB `trb`.
    fn buffer(&self, trb: usize) -> usize {
        self.bank.word(trb) as usize - 0x10000
    }
    /// Finish TRB `trb` with `data` (OUT) and a status.
    fn finish(&self, trb: usize, data: &[u8], status: u32) {
        assert_eq!(self.bank.word(trb + 12) & HWO, HWO);
        self.bank.set(self.buffer(trb), data);
        let left = (self.bank.word(trb + 8) & 0xff_ffff) - data.len() as u32;
        self.bank.set(trb + 8, &(left | status << 28).to_le_bytes());
        self.bank.set(trb + 12, &(self.bank.word(trb + 12) & !HWO).to_le_bytes());
    }
    fn commands(&self, from: usize) -> Vec<u32> {
        self.r.commands.borrow()[from..].iter().filter(|c| c.0 == self.cmd).map(|c| c.1 & !(1 << 10)).collect()
    }
}
fn iso_config(address: u8, size: u16, interval: u8) -> Vec<u8> {
    let [lo, hi] = size.to_le_bytes();
    vec![9, 2, 16, 0, 1, 1, 0, 0x80, 50, 7, 5, address, 5, lo, hi, interval]
}
#[test]
fn an_isochronous_out_ring_starts_ahead_of_the_host_refills_and_recovers_from_running_dry() {
    let (r, bank, live) = (Regs::default(), Bank::default(), Rc::new(Cell::new(0)));
    r.w32(GSNPSID, 0x5533_310a);
    let mut t = Dwc3Device::new(&r, Banker(bank.clone(), live.clone()), FakeClock::default()).unwrap();
    t.soft_connect(Speed::High).unwrap();
    t.configure_endpoints(&iso_config(2, 294, 4)).unwrap();
    let core = Core { r: &r, bank, cmd: depcmd_regs(4)[3], events: Cell::new(0) };
    let [p0, p1] = r.configs.borrow()[&core.cmd];
    assert_eq!((p0 >> 1 & 3, p0 >> 3 & 0x7ff), (1, 294));
    assert_eq!((p1 >> 16 & 255, p1 >> 8 & 7), (3, 0b110), "progress and not-ready, no completion");
    let mut buf = [0; 294];
    let before = r.commands.borrow().len();
    core.asked(4, 0xfffb);
    assert!(matches!(t.poll(), Ok(Some(Event::Iso(2)))));
    // Aligned to the 8-microframe interval, ahead of the token and across the wrap.
    assert_eq!(core.commands(before), [DEPSTRTXFER]);
    let ring = core.first();
    assert_eq!(core.bank.word(ring + 12) & 0xfff, HWO | 6 << 4 | CSP | 1 << 10 | 1 << 11);
    assert_eq!((core.bank.word(ring + 32 * 16 + 12) >> 4 & 63, core.buffer(ring + 32 * 16)), (8, ring), "the link closes it");
    assert_eq!(t.iso_out(2, &mut buf), Ok(None));
    let packet = pcm24(7, 48);
    core.finish(ring, &packet, 0);
    core.finish(ring + 16, &[], 1);
    core.event(4 << 1 | 2 << 6);
    assert!(matches!(t.poll(), Ok(Some(Event::Iso(2)))));
    assert_eq!(t.iso_out(2, &mut buf), Ok(Some(IsoPacket { len: 288, status: IsoStatus::Ok, behind: 1 })));
    assert_eq!(buf[..288], packet);
    assert_eq!(t.iso_out(2, &mut buf), Ok(Some(IsoPacket { len: 0, status: IsoStatus::Missed, behind: 0 })));
    assert_eq!(core.bank.word(ring + 12) & HWO, HWO, "the buffer went back");
    assert!(matches!(t.poll(), Ok(None)));
    assert_eq!(core.commands(before)[1..], [DEPUPDXFER | 1 << 16], "one update for both");

    // The thread slept through the whole ring: everything received counts, then it starts over.
    for i in 0..32 {
        core.finish(ring + (i + 2) % 32 * 16, &packet, 0);
    }
    let taken = std::iter::from_fn(|| t.iso_out(2, &mut buf).unwrap()).count();
    assert_eq!(taken, 32);
    assert_eq!(core.commands(before)[2..], [DEPENDXFER | 1 << 11 | 1 << 16]);
    core.asked(4, 0x1000);
    t.poll().unwrap();
    assert_eq!(core.commands(before)[3..], [DEPSTRTXFER | 0x1008 << 16]);
    // A host that stopped playing: wait for its next token instead of counting for ever.
    let ring = core.first() - 2 * 16;
    for i in 0..8 {
        core.finish(ring + (i + 2) * 16, &[], 1);
        t.iso_out(2, &mut buf).unwrap();
    }
    assert_eq!(core.commands(before).last(), Some(&(DEPENDXFER | 1 << 11 | 1 << 16)));
    assert_eq!(live.get(), 2);
    t.switch_endpoints(&[2], &iso_config(3, 0, 4)[..9]).unwrap();
    assert_eq!((live.get(), t.iso_out(2, &mut buf)), (1, Err(Error::Invalid)));
    assert_eq!(t.switch_endpoints(&[], &iso_config(3, 1025, 4)), Err(Error::Invalid));
    drop(t);
    assert_eq!(live.get(), 0);
}
#[test]
fn an_isochronous_in_ring_gathers_packets_first_and_reports_when_it_ran_out() {
    let (r, bank) = (Regs::default(), Bank::default());
    r.w32(GSNPSID, 0x5533_310a);
    let mut t = Dwc3Device::new(&r, Banker(bank.clone(), Rc::default()), FakeClock::default()).unwrap();
    t.soft_connect(Speed::High).unwrap();
    // Two packets of 768 bytes a microframe.
    t.configure_endpoints(&iso_config(0x82, 768 | 1 << 11, 1)).unwrap();
    let core = Core { r: &r, bank, cmd: depcmd_regs(5)[3], events: Cell::new(0) };
    let before = r.commands.borrow().len();
    core.asked(5, 100);
    t.poll().unwrap();
    for n in 0..3 {
        assert_eq!(t.iso_in(0x82, &[n; 1536]), Ok(true));
    }
    assert!(core.commands(before).is_empty(), "three packets are no cushion");
    // The bus went on meanwhile: the start follows the bus, not the old token.
    r.words.borrow_mut().insert(DSTS, 164 << 3);
    t.iso_in(0x82, &[3; 700]).unwrap();
    assert_eq!(core.commands(before), [DEPSTRTXFER | 168 << 16]);
    let ring = core.first();
    let trb = |i: usize| core.bank.word(ring + i * 16 + 8);
    assert_eq!([trb(0), trb(3)], [1536 | 1 << 24, 700]);
    assert_eq!(core.bank.0.borrow()[core.buffer(ring + 16)..][..1536], [1; 1536]);
    let more = (4..40).filter(|_| t.iso_in(0x82, &[9; 8]) == Ok(true)).count();
    assert_eq!(more, 28, "32 intervals are waiting");
    t.poll().unwrap();
    assert_eq!(core.commands(before)[1..], [DEPUPDXFER | 1 << 16]);
    for i in 0..32 {
        core.finish(ring + i * 16, &[], u32::from(i == 5));
    }
    assert_eq!((t.iso_in(0x82, &[1; 8]), t.iso_underruns(0x82), t.iso_underruns(0x82)), (Ok(true), 2, 0));
    assert_eq!(core.commands(before)[2..], [DEPENDXFER | 1 << 11 | 1 << 16], "the host asks anew");
    assert_eq!(t.iso_in(0x82, &[0; 1537]), Err(Error::Invalid));
}
