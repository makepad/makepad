//! The USB-C companion worker: one long-lived thread that owns the
//! `UsbSession`. It looks for ports once a second, reads the stage-1
//! console every 100 ms while connected, and runs the UI's commands in
//! between. Everything reaches the UI through an event channel plus
//! `SignalToUI`.
//!
//! In simulation the port is `sim://MAKEPAD1`; files the session needs on
//! disk (the pulled `.adt`, the fixture kernel `Image`) go to the app's own
//! scratch folder in the temp directory, never to a volume.

use makepad_os_apple_installer::{
    discover_usb_ports, sim, InstallerError, Result, Stage1PingInfo, UsbPortInfo, UsbSession,
};
use makepad_os_apple_core::apple_adt::AdtHardwareSummary;
use makepad_widgets::SignalToUI;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::time::{Duration, Instant};

pub enum UsbCmd {
    SetSimulated(bool),
    Connect(UsbPortInfo),
    Disconnect,
    Ping,
    PullAdt(PathBuf),
    ExportFdt { adt: Vec<u8>, dest: PathBuf },
    Hotload { image: PathBuf, dtb: Option<PathBuf> },
    Reboot,
}

pub enum UsbEvent {
    PortsChanged(Vec<UsbPortInfo>),
    Connected(UsbPortInfo),
    Disconnected(String),
    ConsoleChunk(String),
    PingResult(Result<Stage1PingInfo>),
    AdtPulled(Result<(Vec<u8>, AdtHardwareSummary, PathBuf)>),
    FdtExported(Result<PathBuf>),
    HotloadProgress(u8, String),
    HotloadDone(Result<usize>),
}

const QUEUE: usize = 16;
const SCAN_EVERY: Duration = Duration::from_secs(1);
const CONSOLE_EVERY: Duration = Duration::from_millis(100);

pub struct UsbWorker {
    commands: SyncSender<UsbCmd>,
    events: Receiver<UsbEvent>,
}

impl UsbWorker {
    pub fn start(simulated: bool) -> std::io::Result<Self> {
        let (commands, jobs) = mpsc::sync_channel::<UsbCmd>(QUEUE);
        let (results, events) = mpsc::channel();
        std::thread::Builder::new()
            .name("makepados-usb-companion".into())
            .spawn(move || Companion { simulated, session: None, ports: None, results }.run(jobs))?;
        Ok(Self { commands, events })
    }

    /// Queues a command without blocking; a full queue hands it back.
    pub fn send(&self, cmd: UsbCmd) -> std::result::Result<(), UsbCmd> {
        self.commands.try_send(cmd).map_err(|e| match e {
            TrySendError::Full(c) | TrySendError::Disconnected(c) => c,
        })
    }

    pub fn try_recv(&self) -> Option<UsbEvent> {
        match self.events.try_recv() {
            Ok(e) => Some(e),
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => None,
        }
    }
}

/// The app's scratch folder for simulated files (temp dir, created on use).
pub fn sim_scratch(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("makepados-installer-sim-{}", std::process::id())).join(name)
}

struct Companion {
    simulated: bool,
    session: Option<(UsbPortInfo, UsbSession)>,
    /// The last port list sent; `None` until the first scan.
    ports: Option<Vec<UsbPortInfo>>,
    results: mpsc::Sender<UsbEvent>,
}

impl Companion {
    fn send(&self, e: UsbEvent) -> bool {
        let ok = self.results.send(e).is_ok();
        SignalToUI::set_ui_signal();
        ok
    }

    fn run(mut self, jobs: Receiver<UsbCmd>) {
        let mut next_scan = Instant::now();
        loop {
            let now = Instant::now();
            if now >= next_scan {
                if !self.scan() {
                    return;
                }
                next_scan = now + SCAN_EVERY;
            }
            let wait = if self.session.is_some() { CONSOLE_EVERY } else { next_scan.saturating_duration_since(now) };
            match jobs.recv_timeout(wait) {
                Ok(cmd) => {
                    if !self.command(cmd) {
                        return;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            if !self.poll_console() {
                return;
            }
        }
    }

    fn scan(&mut self) -> bool {
        let ports = discover_usb_ports(self.simulated);
        if self.ports.as_ref() == Some(&ports) {
            return true;
        }
        if let Some((open, _)) = &self.session {
            if !ports.iter().any(|p| p.path == open.path) {
                let label = open.label.clone();
                self.session = None;
                if !self.send(UsbEvent::Disconnected(format!("{label} went away"))) {
                    return false;
                }
            }
        }
        self.ports = Some(ports.clone());
        self.send(UsbEvent::PortsChanged(ports))
    }

    fn poll_console(&mut self) -> bool {
        let Some((_, session)) = &mut self.session else { return true };
        let mut bytes = vec![];
        match session.poll_console(&mut bytes) {
            Ok(0) => true,
            Ok(_) => self.send(UsbEvent::ConsoleChunk(String::from_utf8_lossy(&bytes).into_owned())),
            Err(e) => {
                self.session = None;
                self.send(UsbEvent::Disconnected(format!("console read failed: {e}")))
            }
        }
    }

    fn session(&mut self) -> Result<&mut UsbSession> {
        self.session.as_mut().map(|(_, s)| s).ok_or_else(|| InstallerError::Usb("not connected".into()))
    }

    fn command(&mut self, cmd: UsbCmd) -> bool {
        match cmd {
            UsbCmd::SetSimulated(simulated) => {
                if simulated != self.simulated {
                    self.simulated = simulated;
                    if self.session.take().is_some() && !self.send(UsbEvent::Disconnected("mode changed".into())) {
                        return false;
                    }
                    self.ports = None;
                }
                self.scan()
            }
            UsbCmd::Connect(port) => {
                if port.simulated != self.simulated {
                    return self.send(UsbEvent::Disconnected("port belongs to the other mode".into()));
                }
                match UsbSession::open(&port) {
                    Ok(s) => {
                        self.session = Some((port.clone(), s));
                        self.send(UsbEvent::Connected(port))
                    }
                    Err(e) => self.send(UsbEvent::Disconnected(format!("{}: {e}", port.label))),
                }
            }
            UsbCmd::Disconnect => match self.session.take() {
                Some((port, _)) => self.send(UsbEvent::Disconnected(format!("{} closed", port.label))),
                None => true,
            },
            UsbCmd::Ping => {
                let r = self.session().and_then(|s| s.ping());
                self.send(UsbEvent::PingResult(r))
            }
            UsbCmd::PullAdt(dest) => {
                let r = prepare_parent(&dest)
                    .and_then(|_| self.session())
                    .and_then(|s| s.pull_adt(&dest))
                    .map(|(bytes, summary)| (bytes, summary, dest));
                self.send(UsbEvent::AdtPulled(r))
            }
            UsbCmd::ExportFdt { adt, dest } => {
                let r = prepare_parent(&dest).and_then(|_| UsbSession::export_fdt_from_adt(&adt, &dest)).map(|_| dest);
                self.send(UsbEvent::FdtExported(r))
            }
            UsbCmd::Hotload { image, dtb } => {
                let image = match self.hotload_image(image) {
                    Ok(p) => p,
                    Err(e) => return self.send(UsbEvent::HotloadDone(Err(e))),
                };
                let results = self.results.clone();
                let r = self.session().and_then(|s| {
                    s.hotload(&image, dtb.as_deref(), |percent, phase| {
                        let _ = results.send(UsbEvent::HotloadProgress(percent, phase.into()));
                        SignalToUI::set_ui_signal();
                    })
                });
                self.send(UsbEvent::HotloadDone(r))
            }
            UsbCmd::Reboot => {
                let r = self.session().and_then(|s| s.reboot());
                match r {
                    Ok(()) => self.send(UsbEvent::ConsoleChunk("[companion] reboot requested\n".into())),
                    Err(e) => self.send(UsbEvent::ConsoleChunk(format!("[companion] reboot failed: {e}\n"))),
                }
            }
        }
    }

    /// The simulated kernel (`sim://…`) is the fixture `Image`, written to the
    /// scratch folder because the session reads its input from a file.
    fn hotload_image(&self, image: PathBuf) -> Result<PathBuf> {
        if !image.to_string_lossy().starts_with("sim://") {
            return Ok(image);
        }
        if !self.simulated {
            return Err(InstallerError::InvalidPayload("simulated kernel outside Simulation Mode".into()));
        }
        let path = sim_scratch("makepad-m4-kernel.Image");
        prepare_parent(&path)?;
        std::fs::write(&path, sim::kernel_image())?;
        Ok(path)
    }
}

fn prepare_parent(path: &Path) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next(w: &UsbWorker) -> UsbEvent {
        w.events.recv_timeout(Duration::from_secs(20)).expect("USB worker stopped answering")
    }

    #[test]
    fn sim_companion_connects_pings_pulls_adt_and_hotloads() {
        let w = UsbWorker::start(true).unwrap();
        let ports = loop {
            if let UsbEvent::PortsChanged(p) = next(&w) {
                break p;
            }
        };
        let port = ports.iter().find(|p| p.path == Path::new("sim://MAKEPAD1")).expect("sim://MAKEPAD1 is listed");
        assert!(port.is_makepad && port.simulated);

        assert!(w.send(UsbCmd::Connect(port.clone())).is_ok());
        loop {
            match next(&w) {
                UsbEvent::Connected(p) => break assert_eq!(&p, port),
                UsbEvent::Disconnected(why) => panic!("connect failed: {why}"),
                _ => {}
            }
        }

        assert!(w.send(UsbCmd::Ping).is_ok());
        let ping = loop {
            if let UsbEvent::PingResult(r) = next(&w) {
                break r.expect("ping");
            }
        };
        assert_eq!((ping.current_el, ping.mmu_on, ping.hotload_ready), (2, false, true), "EL2, MMU off");

        assert!(ping.ap_wdt_ok, "the Stage-1 watchdog is disarmed");
        assert_eq!(ping.raw_detail, 0x8132_003a);

        let adt_path = sim_scratch("test-live.adt");
        assert!(w.send(UsbCmd::PullAdt(adt_path.clone())).is_ok());
        let (adt, summary, saved) = loop {
            if let UsbEvent::AdtPulled(r) = next(&w) {
                break r.expect("ADT pull");
            }
        };
        assert_eq!(summary.chip_id, 0x8132, "the ADT summarises a T8132");
        assert_eq!(saved, adt_path);
        assert!(!adt.is_empty() && adt_path.is_file());

        let dtb = sim_scratch("test-export.dtb");
        assert!(w.send(UsbCmd::ExportFdt { adt, dest: dtb.clone() }).is_ok());
        loop {
            if let UsbEvent::FdtExported(r) = next(&w) {
                break assert_eq!(r.expect("FDT export"), dtb);
            }
        }

        assert!(w.send(UsbCmd::Hotload { image: "sim://Image".into(), dtb: None }).is_ok());
        let mut last = 0;
        let sent = loop {
            match next(&w) {
                UsbEvent::HotloadProgress(p, _) => last = p,
                UsbEvent::HotloadDone(r) => break r.expect("hotload"),
                _ => {}
            }
        };
        assert_eq!(last, 100, "the hotload reports its acknowledgement");
        assert_eq!(sent, sim::kernel_image().len());
        drop(w);
        std::fs::remove_dir_all(sim_scratch("")).unwrap();
    }
}
