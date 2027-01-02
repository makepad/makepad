//! Finds the adapter, starts it with the user's files and runs a [`Station`] on it. Everything
//! that waits for USB waits on this one thread. Without an adapter, and with an idle one, it
//! sleeps until a request or a change of the USB devices.
use super::port::Port;
use super::profiles::Profiles;
use super::station::{Radio, Request, Station, Traffic};
use super::status::{Adapter, State, Status};
use super::{EAGAIN, ENODEV};
use makepad_os_core::abi::{crc32_ieee, UsbDeviceSummary};
use makepad_os_core::drv::{Clock, UsbDeviceCap, UsbError};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, Thread};
use usb_wifi_rtl8822bu::{
    supports, usb_wifi_rtl8822bu_probe, Channel, Error, FirmwareError, PhyError, Revision, Rtl8822bu, RxItem,
};

/// Both files are the user's own: no image carries them.
const FW_PATH: &str = "/firmware/rtw88/rtw8822b_fw.bin";
const PHY_PATH: &str = "/firmware/rtw88/rtw8822b_phy.bin";
const PROFILES_PATH: &str = "/etc/wifi/profiles.conf";
const POLL_MS: u64 = 1_000;
const FILE_POLL_MS: u64 = 5_000;
const RESTART_MS: u64 = 5_000;
const PUBLISH_MS: u64 = 500;

/// The USB devices this image reaches.
pub trait UsbHost {
    type Device: UsbDeviceCap;
    fn devices(&self) -> Vec<UsbDeviceSummary>;
    fn open(&self, dev_id: u32) -> Result<Self::Device, i32>;
    /// Unparks `waiter` whenever `devices` changed after this call. False when it cannot: the
    /// caller looks at the list on a timer.
    fn watch(&self, _waiter: Thread) -> bool { false }
}

/// The files of this device, and the rest of the thread that calls.
pub trait System {
    fn read(&self, path: &str) -> Option<Vec<u8>>;
    fn write(&self, path: &str, bytes: &[u8]) -> Result<(), i32>;
    /// Ends early when the thread is unparked.
    fn sleep(&self, ms: u64);
    /// Sleeps until the thread is unparked.
    fn park(&self) { thread::park() }
}

/// What the callers of the host symbols share with the thread. No lock is held but to swap or
/// copy one pointer.
pub struct Host {
    status: Mutex<Arc<Status>>,
    requests: SyncSender<Request>,
    receiver: Mutex<Option<Receiver<Request>>>,
    worker: OnceLock<Thread>,
    /// The adapter in use, 0 for none: kernel IDs start at 1.
    active: AtomicU32,
}

impl Host {
    pub fn new() -> Self {
        let (requests, receiver) = sync_channel(16);
        Self {
            status: Mutex::new(Arc::new(Status { fw_path: FW_PATH, phy_path: PHY_PATH, ..Default::default() })),
            requests,
            receiver: Mutex::new(Some(receiver)),
            worker: OnceLock::new(),
            active: AtomicU32::new(0),
        }
    }
    /// Whether `dev_id` is the adapter in use, or one that could be while none is.
    pub fn needs(&self, dev_id: u32, vendor: u16, product: u16) -> bool {
        match self.active.load(Ordering::Acquire) {
            0 => supports(vendor, product),
            active => active == dev_id,
        }
    }
    pub fn status(&self) -> Arc<Status> {
        self.status.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    fn publish(&self, status: Status) {
        *self.status.lock().unwrap_or_else(|e| e.into_inner()) = Arc::new(status);
    }
    /// 0, `-ENODEV` without a working radio for it, or `-EAGAIN` with too many waiting.
    pub fn post(&self, request: Request) -> i32 {
        if !matches!(request, Request::Forget(_)) && !self.status().state.is_operational() { return -ENODEV; }
        let posted = self.requests.try_send(request).is_ok();
        if let Some(worker) = self.worker.get() { worker.unpark(); }
        if posted { 0 } else { -EAGAIN }
    }
}

struct Live<D, C> {
    wifi: Rtl8822bu<D, C>,
    clock: C,
    sent: u64,
}

impl<D: UsbDeviceCap, C: Clock> Radio for Live<D, C> {
    fn now_ms(&self) -> u64 { self.clock.now_ns() / 1_000_000 }
    fn mac(&self) -> [u8; 6] { self.wifi.mac_address() }
    fn traffic(&self) -> Traffic { Traffic { sent: self.sent, crc_errors: self.wifi.counters().crc_errors } }
    fn tune(&mut self, channel: u8) -> Result<(), Error> {
        self.wifi.tune(Channel::twenty(channel).ok_or(Error::Phy(PhyError::NoChannelData))?)
    }
    fn calibrate(&mut self) -> Result<(), Error> { self.wifi.calibrate() }
    fn enter_scan(&mut self) -> Result<(), Error> { self.wifi.enter_scan() }
    fn enter_join(&mut self, bssid: [u8; 6]) -> Result<(), Error> { self.wifi.enter_join(bssid) }
    fn enter_connected(&mut self, aid: u16) -> Result<(), Error> { self.wifi.enter_connected(aid) }
    fn resume_connected(&mut self) -> Result<(), Error> { self.wifi.resume_connected() }
    fn enter_idle(&mut self) -> Result<(), Error> { self.wifi.enter_idle() }
    fn transmit(&mut self, mpdu: &[u8]) -> Result<(), Error> {
        self.wifi.transmit(mpdu)?;
        self.sent += 1;
        Ok(())
    }
    fn receive(&mut self, timeout_ms: u32, frame: &mut dyn FnMut(&[u8], Option<i8>)) -> Result<(), Error> {
        self.wifi.receive(timeout_ms, |item| if let RxItem::Frame { mpdu, rssi_dbm, .. } = item { frame(mpdu, rssi_dbm); })
    }
}

/// Why the adapter cannot work, in the words a settings page shows.
pub(super) fn explain(error: Error) -> String {
    match error {
        Error::Usb(UsbError::Disconnected) => "the adapter was unplugged".into(),
        Error::Usb(e) => format!("USB error {e:?}"),
        Error::Unsupported(Revision { bcd_device, chip, .. }) => {
            format!("this revision is not supported: bcdDevice {bcd_device:04x}, identity {:08x}", chip.word)
        }
        Error::Firmware(FirmwareError::Malformed) => "the firmware file is not an RTL8822B image".into(),
        Error::Firmware(FirmwareError::Checksum) => "the firmware did not arrive intact".into(),
        Error::Firmware(FirmwareError::KeyRejected) => "the chip refuses this firmware".into(),
        Error::Phy(PhyError::Missing) => "the PHY profile file is missing".into(),
        Error::Phy(PhyError::UnknownFrontEnd) => "the adapter does not say which front end it has".into(),
        Error::Phy(PhyError::NoMatch) => "the PHY profile is for another board".into(),
        Error::Phy(PhyError::NoChannelData) => "the PHY profile lacks this channel".into(),
        Error::Phy(PhyError::Malformed | PhyError::Checksum | PhyError::ForbiddenAddress) => "the PHY profile is not valid".into(),
        Error::Timeout(what) => format!("the chip does not answer: {what}"),
        Error::Radio(what) => format!("the radio does not work: {what}"),
        Error::Mailbox => "the command queue is not empty after its start".into(),
        Error::NotCandidate | Error::NotTuned | Error::PassiveChannel | Error::Frame => format!("{error:?}"),
    }
}

pub struct Manager<'a, U: UsbHost, S, C> {
    host: &'a Host,
    port: &'a Port,
    usb: U,
    /// A change of `usb`'s devices unparks this thread.
    watched: bool,
    system: S,
    clock: C,
    requests: Receiver<Request>,
    adapter: Option<Adapter>,
    /// Present, and not this driver's kind. Kernel IDs are never used twice.
    unsupported: Vec<u32>,
    profiles: Profiles,
    /// The port's queue and the random source, while no station has them.
    parts: Option<(Receiver<Vec<u8>>, Box<dyn FnMut(&mut [u8; 32]) + Send>)>,
}

impl<'a, U: UsbHost, S: System, C: Clock, M: Fn() -> C> Manager<'a, U, S, M> {
    /// `None` when another manager has the port or the requests already.
    pub fn new(host: &'a Host, port: &'a Port, usb: U, system: S, clock: M, random: Box<dyn FnMut(&mut [u8; 32]) + Send>) -> Option<Self> {
        let requests = host.receiver.lock().unwrap_or_else(|e| e.into_inner()).take()?;
        let stack = port.radio_end()?;
        let (profiles, bad) = Profiles::parse(&system.read(PROFILES_PATH).unwrap_or_default());
        if !bad.is_empty() { println!("[wifi] {PROFILES_PATH}: ignoring lines {bad:?}"); }
        Some(Self {
            host,
            port,
            usb,
            watched: false,
            system,
            clock,
            requests,
            adapter: None,
            unsupported: Vec::new(),
            profiles,
            parts: Some((stack, random)),
        })
    }

    pub fn run(mut self) {
        let _ = self.host.worker.set(thread::current());
        self.watched = self.usb.watch(thread::current());
        self.publish(State::NoAdapter, None);
        loop {
            self.look();
            // An adapter that is still there and could work gets another try.
            let again = !self.watched || self.usb.devices().iter().any(|d| self.fits(d));
            self.pause(again.then_some(POLL_MS));
        }
    }

    fn publish(&self, state: State, error: Option<String>) {
        if self.host.status().state != state || error.is_some() {
            println!("[wifi] {state:?}{}", error.as_ref().map_or(String::new(), |e| format!(": {e}")));
        }
        self.host.publish(Status {
            state,
            adapter: self.adapter,
            fw_path: FW_PATH,
            phy_path: PHY_PATH,
            error,
            saved_ssids: self.profiles.iter().map(|p| String::from_utf8_lossy(&p.ssid).into_owned()).collect(),
            ..Default::default()
        });
    }

    /// Sleeps until a request or `ms` (`None`: no limit), or a change of the devices where they
    /// are watched. Without a radio the only request with an effect is one to forget a network.
    fn pause(&mut self, ms: Option<u64>) {
        match ms {
            Some(ms) => self.system.sleep(ms),
            None => self.system.park(),
        }
        let mut changed = false;
        while let Ok(request) = self.requests.try_recv() {
            if let Request::Forget(ssid) = request { changed |= self.profiles.forget(&ssid); }
        }
        if changed {
            let error = self.store(&self.profiles).or(self.host.status().error.clone());
            self.publish(self.host.status().state, error);
        }
    }

    fn store(&self, profiles: &Profiles) -> Option<String> {
        let failed = self.system.write(PROFILES_PATH, profiles.file().as_bytes()).err()?;
        Some(format!("the saved networks cannot be stored (error {failed})"))
    }

    fn present(&self, dev_id: u32) -> bool {
        self.usb.devices().iter().any(|d| d.dev_id == dev_id)
    }

    /// An adapter this driver may try.
    fn fits(&self, d: &UsbDeviceSummary) -> bool {
        d.bound == 0 && supports(d.vendor, d.product) && !self.unsupported.contains(&d.dev_id)
    }

    /// Serves the first adapter there is until it leaves or cannot be served.
    fn look(&mut self) {
        let devices = self.usb.devices();
        self.unsupported.retain(|id| devices.iter().any(|d| d.dev_id == *id));
        let Some(device) = devices.iter().find(|d| self.fits(d)) else {
            if self.unsupported.is_empty() && self.host.status().state != State::NoAdapter {
                self.adapter = None;
                self.publish(State::NoAdapter, None);
            }
            return;
        };
        self.adapter = Some(Adapter { vendor: device.vendor, product: device.product, cut: None, rfe_type: None });
        let probed = self.usb.open(device.dev_id).map_err(|_| Error::Usb(UsbError::Io)).and_then(|cap| usb_wifi_rtl8822bu_probe(cap, (self.clock)()));
        match probed {
            Ok(wifi) => {
                let (chip, function) = (wifi.revision(), wifi.function());
                let outputs: Vec<_> = function.outputs.iter().map(|ep| format!("{:02x}", ep.address)).collect();
                println!(
                    "[wifi] adapter {:04x}:{:04x} on USB speed {}, root port {}: bcdDevice {:04x}, identity {:08x} (cut {}, 2T2R), interface {} endpoints {:02x} in, {} out",
                    device.vendor, device.product, device.speed, device.root_port, chip.bcd_device, chip.chip.word,
                    char::from(b'A' + chip.chip.cut().min(25)), function.interface, function.input.address, outputs.join(" "),
                );
                self.adapter = Some(Adapter { cut: Some(wifi.revision().chip.cut()), vendor: device.vendor, product: device.product, rfe_type: None });
                self.host.active.store(device.dev_id, Ordering::Release);
                self.serve(device.dev_id, wifi);
                self.host.active.store(0, Ordering::Release);
            }
            Err(e @ Error::Unsupported(_)) => {
                self.unsupported.push(device.dev_id);
                self.publish(State::UnsupportedHw, Some(explain(e)));
            }
            Err(Error::Usb(UsbError::Disconnected)) => {}
            Err(e) => {
                self.publish(State::Error, Some(explain(e)));
                self.pause(Some(RESTART_MS));
            }
        }
    }

    fn files(&self) -> [Option<Vec<u8>>; 2] {
        [FW_PATH, PHY_PATH].map(|path| self.system.read(path))
    }

    /// Waits until the user changed a file. `false` when the adapter left first.
    fn files_changed(&mut self, dev_id: u32, old: &[Option<Vec<u8>>; 2]) -> bool {
        let sum = |files: &[Option<Vec<u8>>; 2]| [0, 1].map(|i| files[i].as_ref().map(|f| (f.len(), crc32_ieee(f))));
        let old = sum(old);
        loop {
            // Nothing tells of a new file. An adapter that leaves ends a watched sleep.
            let step = if self.watched { FILE_POLL_MS } else { POLL_MS };
            for _ in 0..FILE_POLL_MS / step {
                self.pause(Some(step));
                if !self.present(dev_id) { return false; }
            }
            if sum(&self.files()) != old { return true; }
        }
    }

    fn serve<D: UsbDeviceCap>(&mut self, dev_id: u32, mut wifi: Rtl8822bu<D, C>) {
        let mut named = None;
        loop {
            let files = self.files();
            let sizes = [0, 1].map(|i| files[i].as_ref().map(Vec::len));
            if named.replace(sizes) != Some(sizes) {
                for (path, size) in [FW_PATH, PHY_PATH].into_iter().zip(sizes) {
                    println!("[wifi] {path}: {}", size.map_or("not there".into(), |n| format!("{n} bytes")));
                }
            }
            let Some(firmware) = &files[0] else {
                match wifi.read_board() {
                    Ok(()) => {}
                    Err(Error::Usb(UsbError::Disconnected)) => return,
                    Err(e) => println!("[wifi] the board's own data cannot be read: {}", explain(e)),
                }
                self.note_board(&wifi);
                self.publish(State::MissingFirmware, None);
                if self.files_changed(dev_id, &files) { continue } else { return }
            };
            let started = wifi.bring_up(firmware, files[1].as_deref(), self.fallback_mac());
            self.note_board(&wifi);
            let error = match (started, wifi.radio()) {
                (Ok(()), Ok(())) => {
                    println!("[wifi] adapter ready");
                    let mut live = Live { wifi, clock: (self.clock)(), sent: 0 };
                    let ended = self.operate(dev_id, &mut live);
                    wifi = live.wifi;
                    self.port.set_down();
                    if ended == Error::Usb(UsbError::Disconnected) { return; }
                    let _ = wifi.power_off();
                    ended
                }
                (Ok(()), Err(e)) => {
                    // Nothing to receive or send with: the chip needs no power meanwhile.
                    let _ = wifi.power_off();
                    self.publish(State::MissingPhyProfile, Some(explain(Error::Phy(e))));
                    if self.files_changed(dev_id, &files) { continue } else { return }
                }
                (Err(e @ Error::Firmware(FirmwareError::Malformed | FirmwareError::KeyRejected)), _) => {
                    self.publish(State::MissingFirmware, Some(explain(e)));
                    if self.files_changed(dev_id, &files) { continue } else { return }
                }
                (Err(e), _) => e,
            };
            if error == Error::Usb(UsbError::Disconnected) { return; }
            self.publish(State::Error, Some(explain(error)));
            self.pause(Some(RESTART_MS));
            if !self.present(dev_id) { return; }
        }
    }

    fn note_board<D: UsbDeviceCap>(&mut self, wifi: &Rtl8822bu<D, C>) {
        let Some(adapter) = &mut self.adapter else { return };
        let rfe_type = wifi.efuse().rfe_type();
        if adapter.rfe_type != rfe_type { println!("[wifi] RFE type {}", rfe_type.map_or("unknown".into(), |t| t.to_string())); }
        adapter.rfe_type = rfe_type;
    }

    /// For an adapter without a usable address: random, locally administered and unicast.
    fn fallback_mac(&mut self) -> [u8; 6] {
        let mut bytes = [0; 32];
        if let Some((_, random)) = &mut self.parts { random(&mut bytes); }
        [bytes[0] & 0xfc | 2, bytes[1], bytes[2], bytes[3], bytes[4], bytes[5]]
    }

    /// Runs the station until the adapter fails. Returns why.
    fn operate(&mut self, dev_id: u32, radio: &mut impl Radio) -> Error {
        let Some((stack, random)) = self.parts.take() else { return Error::NotTuned };
        let mut station = Station::new(radio.mac(), radio.now_ms(), std::mem::take(&mut self.profiles), stack, random);
        let mut shown = (State::NoAdapter, 0);
        let error = loop {
            let stepped = self.requests.try_iter().take(8).try_for_each(|r| {
                shown.1 = 0;
                station.request(radio, self.port, r)
            });
            if let Err(e) = stepped.and_then(|()| station.step(radio, self.port)) { break e; }
            if std::mem::take(&mut station.unsaved) {
                if let Some(e) = self.store(&station.profiles) { station.error = Some(e); }
            }
            let now = radio.now_ms();
            let state = station.state();
            if let Some(end) = station.join_end.take() { println!("[wifi] {end}"); }
            let heard = station.heard.take();
            if let Some(heard) = heard { println!("[wifi] {state:?}: {} networks in range ({heard})", station.networks().len()); }
            let current = state != shown.0 || now >= shown.1;
            if current {
                if state != shown.0 {
                    let c = station.connection();
                    match (state, c.channel) {
                        (State::Connecting | State::Connected, Some(channel)) => println!("[wifi] {state:?} on channel {channel}, {} dBm", c.rssi_dbm.map_or("?".into(), |d| d.to_string())),
                        // The scan's own line named the state.
                        _ if heard.is_some() => {}
                        _ => println!("[wifi] {state:?}"),
                    }
                }
                shown = (state, now + PUBLISH_MS);
                self.host.publish(Status {
                    state,
                    adapter: self.adapter,
                    fw_path: FW_PATH,
                    phy_path: PHY_PATH,
                    connection: station.connection(),
                    error: station.error.clone(),
                    saved_ssids: station.saved_ssids(),
                    networks: station.networks(),
                });
            }
            if let Some(until) = station.idle_until() {
                let left = until.saturating_sub(now);
                if !current {
                    // What the last steps changed is shown before a long sleep.
                    self.system.sleep(left.min(shown.1 - now));
                } else if !self.watched {
                    self.system.sleep(left.min(POLL_MS));
                } else if until == u64::MAX {
                    self.system.park();
                } else {
                    self.system.sleep(left);
                }
                // An idle radio makes no transfers that would show an unplugged adapter.
                if !self.present(dev_id) { break Error::Usb(UsbError::Disconnected); }
            }
        };
        let (profiles, stack, random) = station.into_parts();
        self.profiles = profiles;
        self.parts = Some((stack, random));
        error
    }
}
