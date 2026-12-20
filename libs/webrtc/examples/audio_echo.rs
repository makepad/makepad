//! Echo one browser's Opus stream over the same ICE/DTLS connection as its
//! negotiated binary channel (stream zero). Run from the workspace root.
//! `--bind IP:PORT` selects the UDP socket; `--candidate IP:PORT` advertises
//! a mapped endpoint. `--full-band` omits maxplaybackrate for codec recordings.
//! The printed directory contains invite.json, the received offers, and
//! packets.bin: repeated big-endian sequence (u16), timestamp (u32), marker
//! (one byte), payload length (u32), then the original Opus payload.

use makepad_network::tls::os_random;
use makepad_webrtc::{
    data::{DataEvent, DataPeer},
    dtls12::ServerIdentity,
    media::AudioStats,
    sctp::SendError,
    sdp::{answer_session, parse_offer, Accept, Local},
};
use std::{
    collections::VecDeque,
    env, fs,
    io::{self, BufWriter, Write},
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

struct Options {
    bind: SocketAddr,
    candidate: Option<SocketAddr>,
    full_band: bool,
}

impl Options {
    fn read() -> io::Result<Self> {
        let mut options = Self { bind: (Ipv4Addr::LOCALHOST, 0).into(), candidate: None, full_band: false };
        let mut args = env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--bind" | "--candidate" => {
                    let addr = args.next().and_then(|s| s.parse().ok()).ok_or_else(|| invalid(format!("{arg} needs IP:PORT")))?;
                    if arg == "--bind" { options.bind = addr } else { options.candidate = Some(addr) }
                }
                "--full-band" => options.full_band = true,
                _ => return Err(invalid(format!("unknown argument {arg}"))),
            }
        }
        Ok(options)
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

struct Recording {
    dir: PathBuf,
    offers: u64,
    packets: BufWriter<fs::File>,
    toc: [u64; 256],
}

impl Recording {
    fn new(name: &str) -> io::Result<Self> {
        let root = Path::new("local/agent_state/townweb/voice/audio-echo");
        fs::create_dir_all(root)?;
        let dir = root.join(name);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(0o700).create(&dir)?;
        }
        #[cfg(not(unix))]
        fs::create_dir(&dir)?;
        let packets = BufWriter::new(fs::File::create(dir.join("packets.bin"))?);
        Ok(Self { dir, offers: 0, packets, toc: [0; 256] })
    }

    fn offer(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.offers += 1;
        fs::write(self.dir.join(format!("offer-{}.sdp", self.offers)), bytes)
    }

    fn packet(&mut self, packet: &makepad_webrtc::media::AudioIn) -> io::Result<()> {
        self.packets.write_all(&packet.seq.to_be_bytes())?;
        self.packets.write_all(&packet.timestamp.to_be_bytes())?;
        self.packets.write_all(&[u8::from(packet.marker)])?;
        self.packets.write_all(&(packet.payload.len() as u32).to_be_bytes())?;
        self.packets.write_all(&packet.payload)?;
        if let Some(&toc) = packet.payload.first() { self.toc[usize::from(toc)] += 1; }
        Ok(())
    }

    fn tally(&mut self, stats: AudioStats) -> io::Result<()> {
        self.packets.flush()?;
        let entries: Vec<_> = self.toc.iter().enumerate().filter(|(_, n)| **n != 0)
            .map(|(toc, n)| format!("{toc:02x}={n}")).collect();
        println!("received={} sent={} bad_auth={} TOC {}", stats.received, stats.sent, stats.bad_auth, entries.join(" "));
        Ok(())
    }
}

fn negotiate(peer: &mut DataPeer, local: &Local, offer: &[u8], ssrc: u32, full_band: bool) -> io::Result<Vec<u8>> {
    let text = std::str::from_utf8(offer).map_err(|_| invalid("offer is not UTF-8"))?;
    let accept = Accept { data: true, audio: true, video: false };
    let mut answer = answer_session(&parse_offer(text), local, accept, (ssrc, 0))
        .map_err(|error| invalid(format!("offer refused: {error:?}")))?;
    let params = answer.audio.ok_or_else(|| invalid("answer lacks audio"))?;
    peer.open_audio(params, answer.mid).map_err(|reason| invalid(format!("audio refused: {reason:?}")))?;
    if full_band {
        let prefix = format!("a=fmtp:{} minptime=20;", params.payload_type);
        answer.sdp = answer.sdp.replacen(&format!("\r\n{prefix}maxplaybackrate=16000;"), &format!("\r\n{prefix}"), 1);
    }
    let mut frame = Vec::with_capacity(1 + answer.sdp.len());
    frame.push(b'A');
    frame.extend_from_slice(answer.sdp.as_bytes());
    Ok(frame)
}

fn main() -> io::Result<()> {
    let options = Options::read()?;
    let socket = UdpSocket::bind(options.bind)?;
    let candidate = options.candidate.unwrap_or(socket.local_addr()?);
    if candidate.ip().is_unspecified() || candidate.port() == 0 {
        return Err(invalid("supply --candidate IP:PORT for the mapped or wildcard listener"));
    }
    let identity = ServerIdentity::generate()?;
    let fingerprint = identity.fingerprint();
    let mut random = [0; 36];
    os_random(&mut random)?;
    let ufrag = hex(&random[..4]);
    let pwd = hex(&random[4..20]);
    let ssrc = u32::from_be_bytes(random[20..24].try_into().unwrap());
    let mut recording = Recording::new(&hex(&random[24..]))?;
    let local = Local { ice_ufrag: &ufrag, ice_pwd: &pwd, fingerprint: &fingerprint, candidates: &[candidate], session_id: 1 };
    let invite = format!(r#"{{"ufrag":"{ufrag}","pwd":"{pwd}","fingerprint":"{}","candidates":["{candidate}"],"ssrc":{ssrc}}}"#, hex(&fingerprint));
    fs::write(recording.dir.join("invite.json"), invite)?;
    println!("recording={}", recording.dir.display());
    io::stdout().flush()?;

    // A person can open the invite at leisure; start ICE's connect clock on first input.
    let mut buffer = [0u8; 65536];
    let (mut length, mut source) = socket.recv_from(&mut buffer)?;
    let start = Instant::now();
    let millis = || start.elapsed().as_millis() as u64;
    let mut peer = DataPeer::new(&ufrag, &pwd, &identity, 0)?;
    let mut answers = VecDeque::new();
    let mut next_tally = 1000;
    loop {
        peer.receive(source, &buffer[..length], millis());
        loop {
            while let Some(event) = peer.poll() {
                match event {
                    DataEvent::Open => println!("data channel open; audio={:?}", peer.can_audio()),
                    DataEvent::Message(bytes) => {
                        if let Some(offer) = bytes.strip_prefix(b"O") {
                            recording.offer(offer)?;
                            match negotiate(&mut peer, &local, offer, ssrc, options.full_band) {
                                Ok(answer) => answers.push_back(answer),
                                Err(error) => { eprintln!("{error}"); peer.close("offer refused"); }
                            }
                        }
                    }
                    DataEvent::StreamMessage { .. } => {}
                    DataEvent::Closed(reason) => println!("closed: {reason}"),
                }
            }
            while let Some(answer) = answers.front() {
                match peer.send(answer) {
                    Ok(()) => { answers.pop_front(); }
                    Err(SendError::Full) => break,
                    Err(error) => return Err(invalid(format!("cannot send SDP answer: {error:?}"))),
                }
            }
            while let Some(audio) = peer.poll_audio() {
                recording.packet(&audio)?;
                if !peer.send_audio(audio.timestamp, audio.marker, &audio.payload) {
                    return Err(io::Error::other("could not echo Opus packet"));
                }
            }
            while let Some((to, bytes)) = peer.transmit(millis()) { socket.send_to(&bytes, to)?; }
            let now = millis();
            if peer.is_closed() { return recording.tally(peer.audio_stats()); }
            if now >= next_tally && peer.audio_stats().received > 0 {
                recording.tally(peer.audio_stats())?;
                next_tally = now + 1000;
            }
            let wait = peer.next_timeout().map(|at| Duration::from_millis(at.saturating_sub(now)));
            if wait == Some(Duration::ZERO) { continue }
            socket.set_read_timeout(wait)?;
            match socket.recv_from(&mut buffer) {
                Ok(datagram) => { (length, source) = datagram; break; }
                Err(error) if matches!(error.kind(), io::ErrorKind::Interrupted | io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => {}
                Err(error) => return Err(error),
            }
        }
    }
}
