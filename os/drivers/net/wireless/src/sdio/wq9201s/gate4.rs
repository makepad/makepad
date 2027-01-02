//! Gate 4: from a station interface to a WPA2 network, and frames of Ethernet both ways.
//!
//! The firmware associates by itself. The key handshake is the host's: its frames come and go as
//! Ethernet, and this module only carries them. In order, after [`Operational::start_sta`]:
//!
//! 1. [`Operational::connect_wpa2`], which may already bring the first message of the handshake;
//! 2. [`Operational::send_eapol`] and [`Operational::poll_rx`] until the handshake is complete;
//! 3. [`Operational::add_key_ccmp`] for the group key, then the pairwise one, then
//!    [`Operational::set_control_port`];
//! 4. [`Operational::send_ethernet`] and [`Operational::poll_rx`], and [`Operational::set_ip`] once the
//!    station has an address.
//!
//! Every layout comes from `os/docs/hw/rk3566/wq9201s-sdio-protocol.md`, section 5. Every wait is
//! bounded, and a [`Gate4Error`] names the step that failed. Names, addresses, keys and the contents of
//! frames stay out of `Debug`.
//!
//! A message of step 3 or 4 waits for its answer and drops what else comes with it. Call
//! [`Operational::poll_rx`] until it brings nothing before one.
#![forbid(unsafe_code)]

use super::super::SdioHost;
use super::boot::{BootFault, Incoming, Loader, WqScratch, MM_TASK, STEP_TIMEOUT_MS};
use super::gate3::{Band, ChanDef, RxDescriptor, CHANNELS, ME_TASK, SSID_BYTES};
use super::wire::{control_frame_len, kind, le16, le32, put_ethernet, start_control, FrameError, IoFn, Subframes, CONTROL_STREAM, DATA_STREAM, EAPOL, ETH_FRAME_MAX, ETH_HEADER};
use super::Operational;
use core::fmt;

const SM_TASK: u16 = 6;

/// The messages of this gate.
pub(in crate::sdio) mod msg {
    pub const MM_KEY_ADD_REQ: u16 = 0x0024;
    pub const MM_KEY_ADD_CFM: u16 = 0x0025;
    /// Only acknowledged.
    pub const MM_CFG_RSSI_REQ: u16 = 0x0056;
    pub const MM_SET_IP_REQ: u16 = 0x006D;
    pub const MM_SET_IP_CFM: u16 = 0x006E;
    pub const ME_SET_CONTROL_PORT_REQ: u16 = 0x1404;
    pub const ME_SET_CONTROL_PORT_CFM: u16 = 0x1405;
    pub const ME_TX_CREDITS_UPDATE_IND: u16 = 0x140B;
    /// Only acknowledged.
    pub const ME_SET_SECURE_PARAM_REQ: u16 = 0x1421;
    pub const SM_CONNECT_REQ: u16 = 0x1800;
    pub const SM_CONNECT_CFM: u16 = 0x1801;
    pub const SM_CONNECT_IND: u16 = 0x1802;
    pub const SM_DISCONNECT_REQ: u16 = 0x1803;
}
use msg::*;

/// An association was seen to take 612 ms. A busy channel makes this run up to twice as fast as a
/// clock, because a burst that comes at once costs as much of it as a millisecond of silence.
const ASSOCIATE_TIMEOUT_MS: u32 = 10_000;

/// The station of a group key.
pub const GROUP_STATION: u8 = 0xFF;

/// The security element of a station that takes WPA2 with a pre-shared key and CCMP. The second message
/// of the handshake has to repeat the one that [`ConnectConfig::ies`] holds.
pub const RSN_WPA2_PSK_CCMP: [u8; 22] = [0x30, 0x14, 1, 0, 0, 0x0F, 0xAC, 4, 1, 0, 0, 0x0F, 0xAC, 4, 1, 0, 0, 0x0F, 0xAC, 2, 0x8C, 0];

/// The parameters of a connection, without its elements.
const CONNECT_PARAM: usize = 64;
/// The most elements of a connection: what one frame of 4096 bytes holds.
pub const CONNECT_IE_BYTES: usize = 4096 - control_frame_len(CONNECT_PARAM);

/// The network to join. It has no `Debug`, because it names the owner's.
#[derive(Clone, Copy)]
pub struct ConnectConfig<'a> {
    pub vif_idx: u8,
    /// 1 to 32 bytes.
    pub ssid: &'a [u8],
    /// The access point, or [`ConnectConfig::ANY_BSSID`].
    pub bssid: [u8; 6],
    /// The centre of its first 20 MHz, in MHz: one of [`CHANNELS`].
    pub freq: u16,
    pub band: Band,
    /// The elements of the association request, [`RSN_WPA2_PSK_CCMP`] or one like it among them.
    pub ies: &'a [u8],
}

/// A network that cannot be joined as given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectConfigError {
    SsidLength(usize),
    /// All zero, or a group address.
    Bssid,
    /// Nothing in [`CHANNELS`] has this frequency and band.
    Channel(u16),
    /// More than [`CONNECT_IE_BYTES`].
    IeLength(usize),
}

impl<'a> ConnectConfig<'a> {
    pub const ANY_BSSID: [u8; 6] = [0xFF; 6];

    pub const fn new(vif_idx: u8, ssid: &'a [u8], bssid: [u8; 6], freq: u16, band: Band) -> Self {
        ConnectConfig { vif_idx, ssid, bssid, freq, band, ies: &RSN_WPA2_PSK_CCMP }
    }

    fn check(&self) -> Result<(), ConnectConfigError> {
        if !(1..=SSID_BYTES).contains(&self.ssid.len()) {
            return Err(ConnectConfigError::SsidLength(self.ssid.len()));
        }
        if self.bssid != Self::ANY_BSSID && (self.bssid == [0; 6] || self.bssid[0] & 1 != 0) {
            return Err(ConnectConfigError::Bssid);
        }
        if !CHANNELS.iter().any(|c| (c.freq, c.band) == (self.freq, self.band)) {
            return Err(ConnectConfigError::Channel(self.freq));
        }
        if self.ies.len() > CONNECT_IE_BYTES {
            return Err(ConnectConfigError::IeLength(self.ies.len()));
        }
        Ok(())
    }

    const fn param_len(&self) -> usize {
        CONNECT_PARAM + self.ies.len()
    }

    /// Fills in the parameters, which are zero. They have to pass [`ConnectConfig::check`].
    fn write(&self, param: &mut [u8]) {
        param[0x00] = self.ssid.len() as u8;
        param[0x01..][..self.ssid.len()].copy_from_slice(self.ssid);
        param[0x21..0x27].copy_from_slice(&self.bssid);
        // Without flags or a power, as recorded: the firmware has both from its table of channels.
        param[0x28..0x2E].copy_from_slice(&ChanDef { freq: self.freq, band: self.band, flags: 0, tx_power: 0 }.to_bytes());
        // The host runs the handshake (bit 0), for WPA or WPA2 (bit 3), in frames of this type.
        param[0x30] = 0x09;
        param[0x34..0x36].copy_from_slice(&EAPOL);
        param[0x3A] = 1;
        param[0x3B] = self.vif_idx;
        param[0x3C..0x3E].copy_from_slice(&(self.ies.len() as u16).to_le_bytes());
        param[CONNECT_PARAM..].copy_from_slice(self.ies);
    }
}

/// WPA2, the key management PSK, and CCMP for both kinds of key.
const fn secure_param(vif_idx: u8) -> [u8; 16] {
    [vif_idx, 2, 0, 0, 2, 0xAC, 0x0F, 0, 4, 0xAC, 0x0F, 0, 4, 0xAC, 0x0F, 0]
}

/// The association that [`Operational::connect_wpa2`] made.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ConnectReport {
    pub bssid: [u8; 6],
    pub vif_idx: u8,
    /// The firmware's number for the access point: the station of the pairwise key and of the port.
    pub ap_idx: u8,
    pub band: Band,
    /// 0 for 20 MHz, 1 for 40, 2 for 80.
    pub width: u8,
    /// Of the first 20 MHz, in MHz.
    pub prim20_freq: u16,
    /// Of the whole channel, in MHz.
    pub center1_freq: u16,
    pub aid: u16,
    /// The bytes at the start of the caller's buffer: a first message of the handshake that came with
    /// the association, or none.
    pub pending_eapol_len: usize,
}

const _: () = assert!(core::mem::size_of::<ConnectReport>() <= 32 && !core::mem::needs_drop::<ConnectReport>());

impl ConnectReport {
    /// Reads the parameters of a connection's indication.
    fn parse(param: &[u8]) -> Result<ConnectReport, Gate4Fault> {
        let Some(b) = param.first_chunk::<32>() else { return Err(FrameError::Length.into()) };
        match le16(b, 0x00) {
            0 => {}
            status => return Err(Gate4Fault::NotAssociated(status)),
        }
        Ok(ConnectReport {
            bssid: [b[2], b[3], b[4], b[5], b[6], b[7]],
            vif_idx: b[0x09],
            ap_idx: b[0x0A],
            band: Band::from_raw(b[0x14]).ok_or(FrameError::Marker)?,
            width: b[0x15],
            prim20_freq: le16(b, 0x16),
            center1_freq: le16(b, 0x18),
            aid: le16(b, 0x1C),
            pending_eapol_len: 0,
        })
    }
}

impl fmt::Debug for ConnectReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectReport")
            .field("bssid", &"<redacted>")
            .field("vif_idx", &self.vif_idx)
            .field("ap_idx", &self.ap_idx)
            .field("band", &self.band)
            .field("width", &self.width)
            .field("prim20_freq", &self.prim20_freq)
            .field("center1_freq", &self.center1_freq)
            .field("aid", &self.aid)
            .field("pending_eapol_len", &self.pending_eapol_len)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate4Step {
    /// What the caller gave is checked. Nothing has been sent.
    CheckInput,
    SecureParam,
    Connect,
    /// The firmware finds the access point and associates.
    Associate,
    Send,
    Receive,
    AddKey,
    ControlPort,
    SetIp,
    Rssi,
    Disconnect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate4Fault {
    /// The bus, the framing, or no answer in time.
    Link(BootFault),
    Config(ConnectConfigError),
    /// The firmware answered with this status.
    Refused(u8),
    /// The association failed with this status of 802.11.
    NotAssociated(u16),
    /// The association is with another access point or interface than asked for.
    WrongNetwork,
    /// The caller's buffer has no room for a message of the handshake with this many bytes.
    NoRoom(usize),
    /// An Ethernet frame is shorter than its header or longer than [`ETH_FRAME_MAX`].
    EthernetLength(usize),
    /// A frame of the handshake given as data, or data as a frame of the handshake.
    EtherType,
}

impl From<BootFault> for Gate4Fault {
    fn from(e: BootFault) -> Self {
        Gate4Fault::Link(e)
    }
}

impl From<FrameError> for Gate4Fault {
    fn from(e: FrameError) -> Self {
        Gate4Fault::Link(e.into())
    }
}

/// A failed step. After one of [`Operational::connect_wpa2`] the firmware may still be joining:
/// [`Operational::reset_mac`] ends that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gate4Error {
    pub step: Gate4Step,
    pub fault: Gate4Fault,
}

fn at<F: Into<Gate4Fault>>(step: Gate4Step) -> impl Fn(F) -> Gate4Error {
    move |fault| Gate4Error { step, fault: fault.into() }
}

/// What the chip brought.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RxEvent<'a> {
    /// A whole Ethernet frame: data, or a message of the key handshake.
    Ethernet(&'a [u8]),
    /// An 802.11 management frame without its checksum, such as a beacon.
    Mgmt(&'a [u8]),
    /// What became of a frame that [`Operational::send_eapol`] sent. 1 was seen after one that arrived.
    TxStatus(u8),
    /// The firmware takes this many more frames for a station and traffic class.
    TxCredits { sta_idx: u8, tid: u8, credits: i8 },
    /// Any other message of the firmware. Which of them ends a connection is not known yet.
    Message { id: u16, param: &'a [u8] },
}

impl<'a> RxEvent<'a> {
    /// `None` for what says nothing to the host.
    fn parse(incoming: Incoming<'a>) -> Result<Option<RxEvent<'a>>, FrameError> {
        let frame = match incoming {
            Incoming::Message(ME_TX_CREDITS_UPDATE_IND, param) => {
                let &[sta_idx, tid, credits] = param else { return Err(FrameError::Length) };
                return Ok(Some(RxEvent::TxCredits { sta_idx, tid, credits: credits as i8 }));
            }
            Incoming::Message(id, param) => return Ok(Some(RxEvent::Message { id, param })),
            Incoming::Other(frame) => frame,
        };
        match (frame.is_control, frame.stream, frame.kind) {
            (false, DATA_STREAM, kind::RX_FRAME) => match RxDescriptor::split(frame.body)? {
                (desc, eth) if desc.is_ethernet() && eth.len() >= ETH_HEADER => Ok(Some(RxEvent::Ethernet(eth))),
                (desc, _) if desc.is_ethernet() => Err(FrameError::Length),
                (desc, mpdu) if desc.is_management() => Ok(Some(RxEvent::Mgmt(mpdu))),
                _ => Err(FrameError::Marker),
            },
            (true, CONTROL_STREAM, kind::TX_STATUS) => match frame.body {
                [status, ..] => Ok(Some(RxEvent::TxStatus(*status))),
                [] => Err(FrameError::Length),
            },
            // The late acknowledgement of a message that timed out is one.
            (true, CONTROL_STREAM, kind::TX_DONE | kind::COMMAND_ACK) => Ok(None),
            _ => Err(FrameError::Marker),
        }
    }
}

impl fmt::Debug for RxEvent<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RxEvent::Ethernet(eth) => write!(f, "Ethernet({} bytes)", eth.len()),
            RxEvent::Mgmt(mpdu) => write!(f, "Mgmt({} bytes)", mpdu.len()),
            RxEvent::TxStatus(status) => write!(f, "TxStatus({status})"),
            RxEvent::TxCredits { sta_idx, tid, credits } => write!(f, "TxCredits {{ sta_idx: {sta_idx}, tid: {tid}, credits: {credits} }}"),
            RxEvent::Message { id, param } => write!(f, "Message({id:#06x}, {} bytes)", param.len()),
        }
    }
}

/// What one [`Operational::poll_rx`] went through.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RxBatch {
    /// The parts of the burst. 0 if nothing waited.
    pub frames: u32,
    /// Those of an unknown kind or length, which gave no event.
    pub malformed: u32,
    /// The first of those.
    pub odd: Option<OddFrame>,
}

/// The shape of a part that did not parse, without a byte of what it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OddFrame {
    pub is_control: bool,
    pub stream: u16,
    pub kind: u32,
    /// The descriptor's flags, if the part is long enough to have them.
    pub flags: Option<u8>,
    /// Raw 32-bit length/flags word at descriptor offset `0x10`, if present.
    pub raw_len: Option<u32>,
    /// Descriptor band byte at offset `0x40`, if present.
    pub band: Option<u8>,
    pub len: usize,
}

/// What comes between a request to connect and its outcome.
struct Joining<'a> {
    confirmed: Result<u8, FrameError>,
    outcome: Option<Result<ConnectReport, Gate4Fault>>,
    eapol: &'a mut [u8],
    eapol_len: Result<usize, Gate4Fault>,
}

impl Joining<'_> {
    fn take(&mut self, incoming: Incoming<'_>) {
        match incoming {
            Incoming::Message(SM_CONNECT_CFM, param) => self.confirmed = <[u8; 1]>::try_from(param).map(|[status]| status).map_err(|_| FrameError::Length),
            Incoming::Message(SM_CONNECT_IND, param) => self.outcome = Some(ConnectReport::parse(param)),
            Incoming::Message(..) => {}
            other => match RxEvent::parse(other) {
                // Of a repeated first message the last one counts.
                Ok(Some(RxEvent::Ethernet(eth))) if eth[12..ETH_HEADER] == EAPOL => {
                    self.eapol_len = match self.eapol.get_mut(..eth.len()) {
                        Some(room) => {
                            room.copy_from_slice(eth);
                            Ok(eth.len())
                        }
                        None => Err(Gate4Fault::NoRoom(eth.len())),
                    };
                }
                _ => {}
            },
        }
    }
}

impl<H: SdioHost> Operational<'_, H> {
    /// Joins a WPA2 network, up to where the key handshake begins: the port stays closed to data. Its
    /// first message may come with the association, and is then at the start of `pending_eapol_out`, for
    /// which 256 bytes are plenty. Waits for at least 5 seconds.
    pub fn connect_wpa2(&mut self, cfg: &ConnectConfig<'_>, pending_eapol_out: &mut [u8], scratch: &mut WqScratch<[u8]>) -> Result<ConnectReport, Gate4Error> {
        cfg.check().map_err(|e| Gate4Error { step: Gate4Step::CheckInput, fault: Gate4Fault::Config(e) })?;
        let mut link = Loader::booted(self, scratch);
        link.send_control_ack_only(ME_SET_SECURE_PARAM_REQ, ME_TASK, &secure_param(cfg.vif_idx), STEP_TIMEOUT_MS).map_err(at(Gate4Step::SecureParam))?;

        let mut joining = Joining { confirmed: Err(FrameError::Length), outcome: None, eapol: pending_eapol_out, eapol_len: Ok(0) };
        cfg.write(start_control(link.buf, link.chip.session.control_seq, SM_CONNECT_REQ, SM_TASK, cfg.param_len()));
        link.exchange(SM_CONNECT_REQ, control_frame_len(cfg.param_len()), Some(SM_CONNECT_CFM), STEP_TIMEOUT_MS, &mut |incoming| joining.take(incoming)).map_err(at(Gate4Step::Connect))?;
        match joining.confirmed.map_err(at(Gate4Step::Connect))? {
            0 => {}
            status => return Err(Gate4Error { step: Gate4Step::Connect, fault: Gate4Fault::Refused(status) }),
        }

        let mut left = ASSOCIATE_TIMEOUT_MS;
        let outcome = loop {
            if let Some(outcome) = joining.outcome.take() {
                break outcome;
            }
            link.receive_burst(&mut left, &mut |incoming| joining.take(incoming)).map_err(at(Gate4Step::Associate))?;
        };
        let mut report = outcome.map_err(at(Gate4Step::Associate))?;
        if report.vif_idx != cfg.vif_idx || cfg.bssid != ConnectConfig::ANY_BSSID && cfg.bssid != report.bssid {
            return Err(Gate4Error { step: Gate4Step::Associate, fault: Gate4Fault::WrongNetwork });
        }
        report.pending_eapol_len = joining.eapol_len.map_err(at(Gate4Step::Associate))?;
        Ok(report)
    }

    /// Sends a message of the key handshake, a whole Ethernet frame.
    pub fn send_eapol(&mut self, vif_idx: u8, eth_frame: &[u8], scratch: &mut WqScratch<[u8]>) -> Result<(), Gate4Error> {
        self.send_frame(vif_idx, eth_frame, true, scratch)
    }

    /// Sends any other Ethernet frame. The access point drops it while the port is closed.
    pub fn send_ethernet(&mut self, vif_idx: u8, eth_frame: &[u8], scratch: &mut WqScratch<[u8]>) -> Result<(), Gate4Error> {
        self.send_frame(vif_idx, eth_frame, false, scratch)
    }

    fn send_frame(&mut self, vif_idx: u8, eth: &[u8], is_eapol: bool, scratch: &mut WqScratch<[u8]>) -> Result<(), Gate4Error> {
        if !(ETH_HEADER..=ETH_FRAME_MAX).contains(&eth.len()) {
            return Err(Gate4Error { step: Gate4Step::CheckInput, fault: Gate4Fault::EthernetLength(eth.len()) });
        }
        if (eth[12..ETH_HEADER] == EAPOL) != is_eapol {
            return Err(Gate4Error { step: Gate4Step::CheckInput, fault: Gate4Fault::EtherType });
        }
        let mut link = Loader::booted(self, scratch);
        let frame_len = put_ethernet(link.buf, link.chip.session.data_seq, vif_idx, eth);
        link.send_data(frame_len).map_err(at(Gate4Step::Send))
    }

    /// Lets the chip sleep that [`Operational::send_ethernet`] keeps awake, once no more frames are about to
    /// follow. A message to the firmware and [`Operational::shut_down`] do so by themselves.
    pub fn release_tx(&mut self, scratch: &mut WqScratch<[u8]>) -> Result<(), Gate4Error> {
        Loader::booted(self, scratch).release_tx().map_err(at(Gate4Step::Send))
    }

    /// Looks once for what the chip has received, and gives every part of it to `on_event`, in order.
    /// Waits for nothing; while [`RxBatch::frames`] is not 0, more may have come.
    ///
    /// A part that does not parse is counted and the rest still delivered. If more waits than `scratch`
    /// holds, the fault is [`BootFault::TooLong`] and all of it stays in the chip, for a larger one:
    /// [`WqScratch::sized`].
    pub fn poll_rx(&mut self, scratch: &mut WqScratch<[u8]>, on_event: &mut dyn FnMut(RxEvent<'_>)) -> Result<RxBatch, Gate4Error> {
        let mut link = Loader::booted(self, scratch);
        let mut batch = RxBatch::default();
        let Some((len, _)) = link.try_receive(IoFn::Wlan).map_err(at(Gate4Step::Receive))? else { return Ok(batch) };
        for frame in Subframes::new(&link.buf[..len]) {
            let frame = frame.map_err(at(Gate4Step::Receive))?;
            batch.frames += 1;
            match Incoming::split(frame).and_then(RxEvent::parse) {
                Ok(Some(event)) => on_event(event),
                Ok(None) => {}
                Err(_) => {
                    batch.malformed += 1;
                    batch.odd.get_or_insert(OddFrame {
                        is_control: frame.is_control,
                        stream: frame.stream,
                        kind: frame.kind,
                        flags: frame.body.get(0x48).copied(),
                        raw_len: (frame.body.len() >= 0x14).then(|| le32(frame.body, 0x10)),
                        band: frame.body.get(0x40).copied(),
                        len: frame.body.len(),
                    });
                }
            }
        }
        Ok(batch)
    }

    /// Installs a key of CCMP-128 and returns the firmware's number for it. The pairwise key has the
    /// index 0 and the station [`ConnectReport::ap_idx`], a group key the index that came with it and
    /// [`GROUP_STATION`].
    ///
    /// Never install the same key twice: that starts its packet numbers again.
    pub fn add_key_ccmp(&mut self, vif_idx: u8, sta_idx: u8, key_idx: u8, pairwise: bool, key: &[u8; 16], scratch: &mut WqScratch<[u8]>) -> Result<u8, Gate4Error> {
        let mut param = [0; 44];
        param[0x00] = key_idx;
        param[0x01] = sta_idx;
        param[0x04] = key.len() as u8;
        param[0x08..0x18].copy_from_slice(key);
        // CCMP-128.
        param[0x28] = 2;
        param[0x29] = vif_idx;
        param[0x2B] = pairwise as u8;
        let mut added = [0; 2];
        Loader::booted(self, scratch).request(MM_KEY_ADD_REQ, MM_TASK, &param, MM_KEY_ADD_CFM, &mut added, STEP_TIMEOUT_MS).map_err(at(Gate4Step::AddKey))?;
        match added {
            [0, hw_key_idx] => Ok(hw_key_idx),
            [status, _] => Err(Gate4Error { step: Gate4Step::AddKey, fault: Gate4Fault::Refused(status) }),
        }
    }

    /// Lets data to and from the access point through, or stops it.
    pub fn set_control_port(&mut self, ap_idx: u8, open: bool, scratch: &mut WqScratch<[u8]>) -> Result<(), Gate4Error> {
        Loader::booted(self, scratch).request(ME_SET_CONTROL_PORT_REQ, ME_TASK, &[ap_idx, open as u8], ME_SET_CONTROL_PORT_CFM, &mut [], STEP_TIMEOUT_MS).map(|_| ()).map_err(at(Gate4Step::ControlPort))
    }

    /// Tells the firmware the station's address.
    pub fn set_ip(&mut self, vif_idx: u8, ipv4: [u8; 4], scratch: &mut WqScratch<[u8]>) -> Result<(), Gate4Error> {
        let [a, b, c, d] = ipv4;
        Loader::booted(self, scratch).request(MM_SET_IP_REQ, MM_TASK, &[vif_idx, a, b, c, d], MM_SET_IP_CFM, &mut [], STEP_TIMEOUT_MS).map(|_| ()).map_err(at(Gate4Step::SetIp))
    }

    /// Sets the signal strength in dBm, and the margin around it, at which the firmware speaks up. The
    /// stock system sets -70 and 4.
    pub fn configure_rssi(&mut self, vif_idx: u8, rssi_thold: i8, rssi_hyst: u8, scratch: &mut WqScratch<[u8]>) -> Result<(), Gate4Error> {
        Loader::booted(self, scratch).send_control_ack_only(MM_CFG_RSSI_REQ, MM_TASK, &[vif_idx, rssi_thold as u8, rssi_hyst], STEP_TIMEOUT_MS).map(|_| ()).map_err(at(Gate4Step::Rssi))
    }

    /// Asks the firmware to leave the network, for a `reason` of 802.11. Returns once it has taken the
    /// message, not once it has left. [`Operational::remove_if`] and [`Operational::reset_mac`] follow.
    ///
    /// Provisional: the specification has no layout for the parameters, nor says whether a confirmation
    /// comes. These are the interface, a byte of padding and the reason.
    pub fn disconnect(&mut self, vif_idx: u8, reason: u16, scratch: &mut WqScratch<[u8]>) -> Result<(), Gate4Error> {
        let [low, high] = reason.to_le_bytes();
        Loader::booted(self, scratch).send_control_ack_only(SM_DISCONNECT_REQ, SM_TASK, &[vif_idx, 0, low, high], STEP_TIMEOUT_MS).map(|_| ()).map_err(at(Gate4Step::Disconnect))
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::sim::{connected, ethernet, event, message, probe_request, SimSdioCard, WqFault};
    use super::super::boot::tests::sim;
    use super::super::gate3::tests::{ids, sim_mut, station};
    use super::super::tests::chip;
    use super::super::wire::IoFn;
    use super::super::Wq9201s;
    use super::*;
    use makepad_os_net::crypto::Aes128;
    use makepad_os_net::wifi_ccmp::{derive_ptk_sha1, hmac_sha1};
    use makepad_os_net::wifi_wpa::{FullMacWpa2Handshake, HandshakeStep};
    use std::format;
    use std::vec::Vec;

    const STA: [u8; 6] = [2, 0, 0, 0, 0, 1];
    const AP: [u8; 6] = [2, 0, 0, 0, 0, 2];
    const NET: ConnectConfig<'_> = ConnectConfig::new(0, b"example", AP, 5200, Band::Ghz5);
    const NO_ANSWER: Gate4Fault = Gate4Fault::Link(BootFault::NoAnswer(IoFn::Wlan));
    const LENGTH: Gate4Fault = Gate4Fault::Link(BootFault::Frame(FrameError::Length));
    /// What the firmware says while it associates: a change of channel, its survey, a beacon.
    fn chatter() -> Vec<u8> {
        [message(0x0044, &[0; 4]), message(0x004F, &[0; 12]), message(0x1004, &[0; 50]), probe_request(&[0x40; 46])].concat()
    }

    fn eth(to: [u8; 6], from: [u8; 6], kind: [u8; 2], payload: &[u8]) -> Vec<u8> {
        [&to[..], &from, &kind, payload].concat()
    }

    fn connect(wifi: &mut Wq9201s<SimSdioCard>, cfg: &ConnectConfig<'_>, eapol: &mut [u8]) -> Result<ConnectReport, Gate4Error> {
        chip(wifi).connect_wpa2(cfg, eapol, &mut WqScratch::new())
    }

    /// Everything the chip has, one line for each event.
    fn poll(wifi: &mut Wq9201s<SimSdioCard>, scratch: &mut WqScratch<[u8]>) -> Result<(Vec<Vec<u8>>, RxBatch), Gate4Error> {
        let mut events = Vec::new();
        let batch = chip(wifi).poll_rx(scratch, &mut |event| {
            events.push(match event {
                RxEvent::Ethernet(eth) => [b"E", eth].concat(),
                RxEvent::Mgmt(mpdu) => [b"M", mpdu].concat(),
                RxEvent::TxStatus(status) => Vec::from([b'S', status]),
                RxEvent::TxCredits { sta_idx, tid, credits } => Vec::from([b'C', sta_idx, tid, credits as u8]),
                RxEvent::Message { id, param } => [&id.to_be_bytes()[..], param].concat(),
            })
        })?;
        Ok((events, batch))
    }

    /// The access point's side of the handshake.
    struct Authenticator {
        kck: [u8; 16],
        kek: [u8; 16],
    }

    const ANONCE: [u8; 32] = [0x22; 32];
    const SNONCE: [u8; 32] = [0x11; 32];
    const PMK: [u8; 32] = [0x33; 32];
    const GTK: [u8; 16] = [0xA5; 16];

    impl Authenticator {
        fn mic(&self, packet: &[u8]) -> [u8; 16] {
            let mut clear = packet.to_vec();
            clear[81..97].fill(0);
            hmac_sha1(&self.kck, &[&clear])[..16].try_into().unwrap()
        }

        /// Message 1 or 3, which alone has a MIC and key data.
        fn message(&self, info: u16, replay: u8, data: &[u8]) -> Vec<u8> {
            let mut packet = std::vec![0; 99];
            packet[..2].copy_from_slice(&[2, 3]);
            packet[2..4].copy_from_slice(&((95 + data.len()) as u16).to_be_bytes());
            packet[4] = 2;
            packet[5..7].copy_from_slice(&info.to_be_bytes());
            (packet[8], packet[16]) = (16, replay);
            packet[17..49].copy_from_slice(&ANONCE);
            packet[97..99].copy_from_slice(&(data.len() as u16).to_be_bytes());
            packet.extend(data);
            if !data.is_empty() {
                let mic = self.mic(&packet);
                packet[81..97].copy_from_slice(&mic);
            }
            eth(STA, AP, EAPOL, &packet)
        }

        /// The key wrap of RFC 3394 over the security element and the group key with index 1.
        fn key_data(&self) -> Vec<u8> {
            let mut data = [&RSN_WPA2_PSK_CCMP[..], &[0xDD, 22, 0, 0x0F, 0xAC, 1, 1, 0], &GTK, &[0xDD, 0]].concat();
            let (aes, words) = (Aes128::new(&self.kek), data.len() / 8);
            let mut check = [0xA6; 8];
            for n in 0..6 * words {
                let word = &mut data[n % words * 8..][..8];
                let out = aes.encrypt_block(&[&check[..], word].concat().try_into().unwrap());
                check = (u64::from_be_bytes(out[..8].try_into().unwrap()) ^ (n as u64 + 1)).to_be_bytes();
                word.copy_from_slice(&out[8..]);
            }
            [&check[..], &data].concat()
        }

        /// Whether `frame` is the station's answer, and signed.
        fn accepts(&self, frame: &[u8], info: u16, replay: u8, nonce: [u8; 32], data: &[u8]) -> bool {
            let packet = &frame[14..];
            frame[..14] == eth(AP, STA, EAPOL, &[])
                && (packet[5..7] == info.to_be_bytes() && packet[16] == replay && packet[17..49] == nonce)
                && (packet[81..97] == self.mic(packet) && packet[99..] == *data)
        }
    }

    #[test]
    fn a_station_joins_shakes_hands_and_moves_data() {
        let mut wifi = station();
        let mut scratch = WqScratch::new();
        let ptk = derive_ptk_sha1(&PMK, AP, STA, &ANONCE, &SNONCE);
        let ap = Authenticator { kck: ptk.0, kek: ptk.1 };
        let mut handshake = FullMacWpa2Handshake::new(PMK, STA, AP, SNONCE, &RSN_WPA2_PSK_CCMP);

        // The first message comes in one burst with the end of the association.
        sim_mut(&mut wifi).joining = Vec::from([chatter(), [connected(0), ethernet(&ap.message(0x008A, 1, &[]))].concat()]);
        let (mut rx, mut tx) = ([0; 256], [0; 256]);
        let report = connect(&mut wifi, &NET, &mut rx).unwrap();
        let expected = ConnectReport { bssid: AP, vif_idx: 0, ap_idx: 0, band: Band::Ghz5, width: 2, prim20_freq: 5200, center1_freq: 5210, aid: 23, pending_eapol_len: 113 };
        assert_eq!(report, expected);

        assert_eq!(handshake.handle_eapol_eth(&rx[..report.pending_eapol_len], &mut tx), Ok(HandshakeStep::SendM2(135)));
        wifi.host.commands.clear();
        chip(&mut wifi).send_eapol(0, &tx[..135], &mut scratch).unwrap();
        // Mask, wake and its check, the frame, unmask. The chip had told its room with its last burst.
        let write = |address: u32, value: u32| (52, 1 << 31 | address << 9 | value);
        let awake = (52, 0xEA << 9);
        assert_eq!(wifi.host.commands, [write(0x04, 3), write(0xF7, 2), awake, (53, 0xA800_0002 | 264 << 9), write(0x04, 7)]);
        wifi.host.commands.clear();
        chip(&mut wifi).release_tx(&mut scratch).unwrap();
        assert_eq!(wifi.host.commands, [write(0x04, 3), write(0xF9, 2), awake, write(0x04, 7)]);
        chip(&mut wifi).release_tx(&mut scratch).unwrap();
        assert_eq!(wifi.host.commands.len(), 4, "once is enough");

        sim_mut(&mut wifi).receives(&[ethernet(&ap.message(0x13CA, 2, &ap.key_data()))]);
        let (events, batch) = poll(&mut wifi, &mut scratch).unwrap();
        assert_eq!((events.len(), batch), (1, RxBatch { frames: 1, ..RxBatch::default() }));
        let step = handshake.handle_eapol_eth(&events[0][1..], &mut tx).unwrap();
        assert_eq!(step, HandshakeStep::Complete { m4_len: 113, ptk: ptk.2, gtk_key_id: 1, gtk: GTK });
        chip(&mut wifi).send_eapol(0, &tx[..113], &mut scratch).unwrap();
        sim_mut(&mut wifi).receives(&[event(16, &[1])]);
        assert_eq!(poll(&mut wifi, &mut scratch).unwrap().0, [[b'S', 1]]);
        let [(1, m2), (2, m4)] = &sim(&wifi).sent[..] else { panic!("two frames") };
        assert!(ap.accepts(m2, 0x010A, 1, SNONCE, &RSN_WPA2_PSK_CCMP) && ap.accepts(m4, 0x030A, 2, [0; 32], &[]));

        let mut chip_ = chip(&mut wifi);
        assert_eq!(chip_.add_key_ccmp(0, GROUP_STATION, 1, false, &GTK, &mut scratch), Ok(1));
        assert_eq!(chip_.add_key_ccmp(0, report.ap_idx, 0, true, &ptk.2, &mut scratch), Ok(0x10));
        assert_eq!(chip_.configure_rssi(0, -70, 4, &mut scratch), Ok(()));
        assert_eq!(chip_.set_control_port(report.ap_idx, true, &mut scratch), Ok(()));
        let arp = eth([0xFF; 6], STA, [8, 6], &[1; 28]);
        chip_.send_ethernet(0, &arp, &mut scratch).unwrap();
        assert_eq!(chip_.set_ip(0, [192, 0, 2, 2], &mut scratch), Ok(()));
        assert_eq!(chip_.disconnect(0, 3, &mut scratch), Ok(()));
        assert_eq!(chip_.remove_if(0, &mut scratch), Ok(()));
        assert_eq!(ids(&wifi)[12..], [0x1421, 0x1800, 0x0024, 0x0024, 0x0056, 0x1404, 0x006D, 0x1803, 0x0008]);
        assert_eq!(sim(&wifi).sent[2], (3, arp), "data and messages are numbered apart");
        assert!(sim(&wifi).messages.iter().map(|m| m.0).eq(1..=21));
    }

    #[test]
    fn a_connection_has_its_documented_bytes() {
        let mut wifi = station();
        sim_mut(&mut wifi).joining = Vec::from([connected(0)]);
        let ies = [&RSN_WPA2_PSK_CCMP[..], &[0x7F, 1, 0]].concat();
        assert_eq!(connect(&mut wifi, &ConnectConfig { ies: &ies, ..NET }, &mut []).unwrap().pending_eapol_len, 0);
        let mut expected = std::vec![0; 64];
        expected[..8].copy_from_slice(b"\x07example");
        expected[0x21..0x27].copy_from_slice(&AP);
        expected[0x28..0x2B].copy_from_slice(&[0x50, 0x14, 1]);
        (expected[0x30], expected[0x34], expected[0x35], expected[0x3A], expected[0x3C]) = (9, 0x88, 0x8E, 1, 25);
        expected.extend([0x30, 0x14, 1, 0, 0, 0x0F, 0xAC, 4, 1, 0, 0, 0x0F, 0xAC, 4, 1, 0, 0, 0x0F, 0xAC, 2, 0x8C, 0, 0x7F, 1, 0]);
        assert_eq!(sim(&wifi).last_param, expected);
    }

    #[test]
    fn a_bad_network_or_frame_sends_nothing() {
        let mut wifi = station();
        wifi.host.commands.clear();
        use ConnectConfigError::*;
        let long = [0; CONNECT_IE_BYTES + 1];
        for (cfg, error) in [
            (ConnectConfig { ssid: b"", ..NET }, SsidLength(0)),
            (ConnectConfig { ssid: &[b'a'; 33], ..NET }, SsidLength(33)),
            (ConnectConfig { bssid: [0; 6], ..NET }, Bssid),
            (ConnectConfig { bssid: [3, 0, 0, 0, 0, 1], ..NET }, Bssid),
            (ConnectConfig { band: Band::Ghz2, ..NET }, Channel(5200)),
            (ConnectConfig { ies: &long, ..NET }, IeLength(3993)),
        ] {
            assert_eq!(connect(&mut wifi, &cfg, &mut []), Err(Gate4Error { step: Gate4Step::CheckInput, fault: Gate4Fault::Config(error) }));
        }
        let (mut scratch, mut chip) = (WqScratch::new(), chip(&mut wifi));
        let refused = |fault| Err(Gate4Error { step: Gate4Step::CheckInput, fault });
        for len in [0, 13, 1519] {
            assert_eq!(chip.send_ethernet(0, &std::vec![0; len], &mut scratch), refused(Gate4Fault::EthernetLength(len)));
        }
        assert_eq!(chip.send_ethernet(0, &eth(AP, STA, EAPOL, &[]), &mut scratch), refused(Gate4Fault::EtherType));
        assert_eq!(chip.send_eapol(0, &eth(AP, STA, [8, 0], &[]), &mut scratch), refused(Gate4Fault::EtherType));
        assert!(wifi.host.commands.is_empty());
    }

    #[test]
    fn a_failed_connection_names_its_step_and_ends_in_time() {
        use Gate4Step::*;
        let m1 = ethernet(&eth(STA, AP, EAPOL, &[7; 99]));
        let any = ConnectConfig { bssid: ConnectConfig::ANY_BSSID, ..NET };
        let other = ConnectConfig { bssid: STA, ..NET };
        let joined = [connected(0), m1.clone()].concat();
        for (fault, cfg, burst, room, expected) in [
            (WqFault::Unacked(0x1421), NET, connected(0), 256, Err((SecureParam, NO_ANSWER))),
            (WqFault::Unacked(0x1800), NET, Vec::new(), 256, Err((Connect, NO_ANSWER))),
            (WqFault::Unconfirmed(0x1800), NET, Vec::new(), 256, Err((Connect, NO_ANSWER))),
            (WqFault::LongConfirm(0x1800), NET, connected(0), 256, Err((Connect, LENGTH))),
            (WqFault::Refuses(0x1800), NET, connected(0), 256, Err((Connect, Gate4Fault::Refused(9)))),
            (WqFault::None, NET, chatter(), 256, Err((Associate, NO_ANSWER))),
            (WqFault::None, NET, connected(17), 256, Err((Associate, Gate4Fault::NotAssociated(17)))),
            (WqFault::None, NET, message(0x1802, &[0; 31]), 256, Err((Associate, LENGTH))),
            (WqFault::None, other, connected(0), 256, Err((Associate, Gate4Fault::WrongNetwork))),
            (WqFault::None, NET, joined.clone(), 112, Err((Associate, Gate4Fault::NoRoom(113)))),
            (WqFault::None, any, joined, 113, Ok(113)),
            // Ahead of it, and with a repeated one behind: no order loses it.
            (WqFault::None, NET, [m1.clone(), connected(0), m1].concat(), 113, Ok(113)),
        ] {
            let mut wifi = station();
            sim_mut(&mut wifi).fault = fault;
            sim_mut(&mut wifi).joining = Vec::from([burst]);
            let before = wifi.host.now_ms;
            let result = connect(&mut wifi, &cfg, &mut std::vec![0; room]).map(|r| r.pending_eapol_len);
            assert_eq!(result, expected.map_err(|(step, fault)| Gate4Error { step, fault }), "{fault:?}");
            let waited = wifi.host.now_ms - before;
            assert!(waited < 12_000 && (waited > 5000) == (expected == Err((Associate, NO_ANSWER))), "{fault:?}: {waited} ms");
            assert_eq!(sim(&wifi).int_enable(), 0x07);
        }
    }

    #[test]
    fn a_failed_request_names_its_step() {
        use Gate4Step::*;
        type Call = fn(&mut Operational<'_, SimSdioCard>, &mut WqScratch) -> Result<(), Gate4Error>;
        let calls: [(u16, Gate4Step, bool, Call); 5] = [
            (0x0024, AddKey, true, |c, s| c.add_key_ccmp(0, 0, 0, true, &[1; 16], s).map(|_| ())),
            (0x1404, ControlPort, true, |c, s| c.set_control_port(0, false, s)),
            (0x006D, SetIp, true, |c, s| c.set_ip(0, [192, 0, 2, 2], s)),
            (0x0056, Rssi, false, |c, s| c.configure_rssi(0, -70, 4, s)),
            (0x1803, Disconnect, false, |c, s| c.disconnect(0, 3, s)),
        ];
        for (id, step, is_confirmed, call) in calls {
            let mut cases = Vec::from([(WqFault::Unacked(id), NO_ANSWER)]);
            if is_confirmed {
                cases.extend([(WqFault::Unconfirmed(id), NO_ANSWER), (WqFault::LongConfirm(id), LENGTH)]);
            }
            if step == AddKey {
                cases.push((WqFault::Refuses(id), Gate4Fault::Refused(9)));
            }
            for (fault, expected) in cases {
                let mut wifi = station();
                sim_mut(&mut wifi).fault = fault;
                assert_eq!(call(&mut chip(&mut wifi), &mut WqScratch::new()), Err(Gate4Error { step, fault: expected }), "{fault:?}");
            }
        }
    }

    #[test]
    fn data_goes_out_only_to_a_chip_that_is_awake_and_has_room() {
        let frame = |len: usize| eth(AP, STA, [8, 0], &std::vec![len as u8; len - 14]);
        let mut wifi = station();
        let mut scratch = WqScratch::new();
        // Across the edges of a word, a block and the numbers of a byte; each is checked by the chip.
        for len in (14..=1518).step_by(5).chain([1518]) {
            chip(&mut wifi).send_ethernet(0, &frame(len), &mut scratch).unwrap();
        }
        assert!(sim(&wifi).sent.iter().map(|f| f.0).eq(1..=302));
        // Messages and data draw on the same credits.
        assert_eq!(chip(&mut wifi).set_control_port(0, true, &mut scratch), Ok(()));
        // The number of a frame wraps. Its low byte stays in step with the credits.
        wifi.session.as_mut().unwrap().data_seq += 0xFE00;
        for _ in 0..300 {
            chip(&mut wifi).send_ethernet(0, &frame(60), &mut scratch).unwrap();
        }
        assert!(sim(&wifi).sent[302..].iter().map(|f| f.0).eq((0..300).map(|n| 0xFF2Fu16.wrapping_add(n))));

        sim_mut(&mut wifi).sent.clear();
        sim_mut(&mut wifi).fault = WqFault::WlanStalls;
        let refused = loop {
            if let Err(e) = chip(&mut wifi).send_ethernet(0, &frame(60), &mut scratch) {
                break e;
            }
        };
        assert_eq!(refused, Gate4Error { step: Gate4Step::Send, fault: Gate4Fault::Link(BootFault::NoCredit(IoFn::Wlan)) });
        assert!((118..=119).contains(&sim(&wifi).sent.len()), "the 119 of the window");

        for (fault, expected, sent) in [(WqFault::NeverAwake, (2, 0), 0), (WqFault::NeverAsleep, (0, 2), 1)] {
            let mut wifi = station();
            sim_mut(&mut wifi).fault = fault;
            let result = chip(&mut wifi).send_ethernet(0, &frame(60), &mut scratch);
            assert_eq!(result.is_ok(), sent == 1);
            let error = result.and_then(|()| chip(&mut wifi).release_tx(&mut scratch)).unwrap_err();
            let register = BootFault::Register { address: 0xEA, expected: expected.0, read: expected.1 };
            assert_eq!(error, Gate4Error { step: Gate4Step::Send, fault: Gate4Fault::Link(register) });
            assert_eq!((sim(&wifi).sent.len(), sim(&wifi).int_enable()), (sent, 0x07), "it may ask for service again");
            assert_eq!(wifi.session.as_ref().unwrap().data_seq, 1 + sent as u16, "a number is used once");
        }
    }

    #[test]
    fn a_burst_of_data_costs_one_wake_and_no_looks_at_the_room() {
        let mut wifi = station();
        let mut scratch = WqScratch::new();
        let arp = eth([0xFF; 6], STA, [8, 6], &[1; 28]);
        let free = chip(&mut wifi).tx_free();
        assert!(free > 100, "the last answer told the room");
        wifi.host.commands.clear();
        let before = (wifi.host.now_ms, wifi.host.now_us);
        for n in 1..=32 {
            chip(&mut wifi).send_ethernet(0, &arp, &mut scratch).unwrap();
            assert_eq!((chip(&mut wifi).tx_free(), chip(&mut wifi).is_tx_awake()), (free - n, true));
        }
        let count = |wifi: &Wq9201s<SimSdioCard>, wanted: (u8, u32)| wifi.host.commands.iter().filter(|&&c| c == wanted).count();
        let (status, wake, sleep) = ((53, 0x0120_0100), (52, 1 << 31 | 0xF7 << 9 | 2), (52, 1 << 31 | 0xF9 << 9 | 2));
        assert_eq!((count(&wifi, status), count(&wifi, wake), count(&wifi, sleep)), (0, 1, 0));
        // The wake and its check once, and for each frame a mask, the frame and an unmask.
        assert_eq!(wifi.host.commands.len(), 2 + 3 * 32);
        assert_eq!((wifi.host.now_ms, wifi.host.now_us), before, "and no pause");

        // Once the room is used up the chip is asked again, and says how much there is since.
        for _ in 32..u32::from(free) + 1 { chip(&mut wifi).send_ethernet(0, &arp, &mut scratch).unwrap(); }
        assert_eq!((count(&wifi, status), count(&wifi, wake), chip(&mut wifi).tx_free()), (1, 1, 0x76 - 1), "one of the window stays unused");
        // What comes in tells it too.
        sim_mut(&mut wifi).receives(&[event(16, &[1])]);
        poll(&mut wifi, &mut scratch).unwrap();
        assert_eq!(chip(&mut wifi).tx_free(), 0x76);

        // A message finds the chip as the stock system leaves it.
        assert_eq!(chip(&mut wifi).set_ip(0, [192, 0, 2, 2], &mut scratch), Ok(()));
        assert_eq!((count(&wifi, sleep), chip(&mut wifi).is_tx_awake()), (1, false));
        chip(&mut wifi).send_ethernet(0, &arp, &mut scratch).unwrap();
        chip(&mut wifi).shut_down(&mut scratch).unwrap();
        assert_eq!((count(&wifi, wake), count(&wifi, sleep), chip(&mut wifi).is_tx_awake()), (2, 2, false));
    }

    #[test]
    fn every_part_of_a_burst_is_delivered_in_order() {
        let mut wifi = station();
        let mut scratch = WqScratch::new();
        assert_eq!(poll(&mut wifi, &mut scratch), Ok((Vec::new(), RxBatch::default())));
        let (arp, ip) = (eth(STA, AP, [8, 6], &[1; 28]), eth(STA, AP, [8, 0], &[2; 1501]));
        let mut unknown_flags = ethernet(&arp);
        unknown_flags[0x60] = 1;
        let unknown_band = unknown_flags[0x58];
        let unknown_len = 80 + arp.len();
        let mut wrong_length = ethernet(&arp);
        wrong_length[0x28] += 1;
        let burst = [
            ethernet(&arp),
            event(11, &[0, 0, 0, 0, 0x40, 0, 1, 0]),
            ethernet(&ip),
            unknown_flags,
            wrong_length,
            ethernet(&arp[..13]),
            event(16, &[]),
            event(99, &[0; 4]),
            message(0x140B, &[0; 2]),
            message(0x140B, &[0, 0, 0x3C]),
            probe_request(&[0x80; 46]),
            message(0x1234, &[5, 6]),
            ethernet(&arp),
        ];
        sim_mut(&mut wifi).receives(&burst);
        sim_mut(&mut wifi).receives(&[event(16, &[1])]);
        let (events, batch) = poll(&mut wifi, &mut scratch).unwrap();
        let odd = OddFrame { is_control: false, stream: DATA_STREAM, kind: kind::RX_FRAME, flags: Some(1), raw_len: Some(arp.len() as u32), band: Some(unknown_band), len: unknown_len };
        assert_eq!(batch, RxBatch { frames: 13, malformed: 6, odd: Some(odd) });
        let line = |kind: &[u8], rest: &[u8]| [kind, rest].concat();
        assert_eq!(events, [line(b"E", &arp), line(b"E", &ip), line(b"C", &[0, 0, 0x3C]), line(b"M", &[0x80; 46]), Vec::from([0x12, 0x34, 5, 6]), line(b"E", &arp)]);
        assert_eq!(poll(&mut wifi, &mut scratch).unwrap().0, [[b'S', 1]], "the next burst");

        // A burst cut short ends at the cut.
        let mut cut = ethernet(&arp);
        cut.truncate(100);
        sim_mut(&mut wifi).receives(&[ethernet(&arp), cut]);
        assert_eq!(poll(&mut wifi, &mut scratch), Err(Gate4Error { step: Gate4Step::Receive, fault: LENGTH }));
    }

    #[test]
    fn a_burst_waits_for_a_buffer_that_holds_it() {
        let mut wifi = station();
        let full = ethernet(&eth(STA, AP, [8, 0], &[3; 1500]));
        sim_mut(&mut wifi).receives(&std::vec![full; 10]);
        for _ in 0..2 {
            let error = poll(&mut wifi, &mut WqScratch::new()).unwrap_err();
            assert_eq!(error, Gate4Error { step: Gate4Step::Receive, fault: Gate4Fault::Link(BootFault::TooLong(IoFn::Wlan, 16_240)) });
        }
        let (events, batch) = poll(&mut wifi, &mut WqScratch::<[u8; 65 * 256]>::sized()).unwrap();
        assert_eq!((events.len(), batch), (10, RxBatch { frames: 10, ..RxBatch::default() }));
    }

    #[test]
    fn debug_tells_no_address_and_no_content() {
        let mut param = [0xAB; 32];
        (param[0], param[1], param[0x14]) = (0, 0, 1);
        let text = format!("{:?}", ConnectReport::parse(&param).unwrap());
        assert!(text.contains(r#"bssid: "<redacted>""#) && !text.contains("171, 171"), "{text}");
        assert_eq!(format!("{:?}", RxEvent::Ethernet(&[0xAB; 60])), "Ethernet(60 bytes)");
        assert_eq!(format!("{:?}", RxEvent::Mgmt(&[0xAB; 46])), "Mgmt(46 bytes)");
        assert_eq!(format!("{:?}", RxEvent::Message { id: 0x1802, param: &[0xAB; 32] }), "Message(0x1802, 32 bytes)");
    }
}

#[cfg(test)]
mod tid_flags_tests {
    use super::*;
    use crate::sdio::wq9201s::wire::Subframe;

    #[test]
    fn ethernet_accepts_qos_tid_in_upper_nibble_of_rx_flags() {
        let mut body = [0u8; RxDescriptor::BYTES + 18];
        body[0x10..0x14].copy_from_slice(&18u32.to_le_bytes());
        body[0x40] = Band::Ghz5 as u8;
        body[0x42..0x44].copy_from_slice(&5200u16.to_le_bytes());
        body[0x48] = 0x70; // QoS TID 7 as seen on real EAPOL M1/M3 & DHCP
        body[RxDescriptor::BYTES + 12..RxDescriptor::BYTES + 14].copy_from_slice(&EAPOL);
        let sf = Subframe { is_control: false, stream: DATA_STREAM, seq: 1, kind: kind::RX_FRAME, body: &body };
        match RxEvent::parse(Incoming::Other(sf)) {
            Ok(Some(RxEvent::Ethernet(eth))) => assert_eq!(&eth[12..14], &EAPOL),
            other => panic!("expected Ethernet for flags=0x70, got {other:?}"),
        }
        body[0x48] = 0x01; // low nibble non-zero must still be rejected
        let sf_bad = Subframe { is_control: false, stream: DATA_STREAM, seq: 2, kind: kind::RX_FRAME, body: &body };
        assert!(RxEvent::parse(Incoming::Other(sf_bad)).is_err());
    }
}
