//! The installer worker: one long-lived thread fed by a bounded command
//! channel. It runs every host scan, resize-limit read, payload check,
//! install and uninstall of `makepad-os-apple-installer` off the UI thread
//! and reports back through an event channel plus `SignalToUI`, so the UI
//! only ever `try_recv`s.
//!
//! Simulation is carried by the commands themselves (`Scan { simulated }`,
//! `InstallPlan::simulated`, `UninstallRequest::simulated`,
//! `DedicatedInstall::host.simulated`); payload discovery follows the mode of the
//! last scan. A simulated dedicated stub lives on one `sim::DedicatedDisk` that the
//! worker keeps for the session, so a dry-run install shows on the next scan
//! and its uninstall gives the space back.

use makepad_os_apple_installer::{
    execute_dedicated_stage1_update, inspect_blessed_dedicated_stub, plan_dedicated_stage1_update,
    DedicatedStage1UpdateRequest, ExistingBlessedStub, discover_payloads, execute_dedicated_phase1, execute_install_with_ipsw_confirmation, execute_uninstall,
    execute_uninstall_stub_container, inspect_any_existing_empty_stub, inspect_host, inspect_resize_limits,
    local_firmware_source, plan_dedicated_stub, plan_uninstall_stub_container, sim, verify_payload_file, ActivationSummary,
    DedicatedStubRequest, CancelFlag, DiscoveredPayloads, ExistingEmptyStub, HostInfo, InstallPlan, InstallerError,
    PayloadKind, ProgressEvent, ResizeLimits, Result, UninstallRequest, VerifiedPayload, DEFAULT_STUB_CONTAINER_GIB,
};
use makepad_widgets::SignalToUI;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};

/// Bytes wiped (volatile writes) when dropped: the Mac password on its way
/// to `bless --stdinpass`. The core wipes the slice it is lent as well.
#[derive(Default)]
pub struct Secret(pub Vec<u8>);

impl Secret {
    /// Takes the text's bytes and wipes the `String` it came from.
    pub fn take(text: &mut String) -> Self {
        let bytes = text.as_bytes().to_vec();
        wipe_string(text);
        Self(bytes)
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

fn wipe(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: `b` is a valid, exclusive reference into the slice.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// Zeroes a `String`'s buffer before clearing it.
pub fn wipe_string(text: &mut String) {
    let mut bytes = std::mem::take(text).into_bytes();
    wipe(&mut bytes);
}

/// Short single-line summary for the inline error banner (keeps Back/Show details clickable).
pub fn short_error_summary(err: &InstallerError, full: &str) -> String {
    if matches!(err, InstallerError::Cancelled) {
        return "Cancelled — Macintosh HD was not modified.".into();
    }
    let clean = full.replace("\\n", " ").replace('\n', " ");
    let trimmed = clean.trim();
    if trimmed.chars().count() <= 160 {
        trimmed.to_owned()
    } else {
        let head: String = trimmed.chars().take(150).collect();
        format!("{head}… (click Show details for full log)")
    }
}

/// The Space preset splits into the 4 GiB boot stub and the Store: the
/// space taken from Macintosh HD is exactly the preset. `None`: stub only.
pub fn dedicated_store_gib(space_gib: u64) -> u64 {
    space_gib.saturating_sub(DEFAULT_STUB_CONTAINER_GIB)
}

/// A reviewed install of the dedicated dedicated boot stub. The worker
/// resolves the firmware source and builds the plan (both read the disk).
pub struct DedicatedInstall {
    pub host: HostInfo,
    pub limits: ResizeLimits,
    pub stub_name: String,
    pub store_gib: u64,
    /// Empty: the worker asks `id -un`.
    pub admin_user: String,
    pub raw: VerifiedPayload,
    pub macho: Option<VerifiedPayload>,
    pub kernel: Option<VerifiedPayload>,
    /// Empty in Dry Run; otherwise piped to `bless --stdinpass` and wiped.
    pub password: Secret,
}

/// Commands the UI may queue; at most `QUEUE` wait at once.
pub enum InstallerCmd {
    Scan { simulated: bool },
    RefreshDisk,
    DiscoverPayloads { extra_paths: Vec<PathBuf> },
    VerifySinglePayload { path: PathBuf, kind: PayloadKind },
    RunInstall(InstallPlan),
    RunDedicatedInstall(Box<DedicatedInstall>),
    RunDedicatedStage1Update { host: Box<HostInfo>, stub: ExistingBlessedStub, req: DedicatedStage1UpdateRequest },
    RunUninstall(UninstallRequest),
    /// Deletes a dedicated stub container and its Store and grows
    /// Macintosh HD back.
    RunUninstallStub { container_ref: String, name: String, simulated: bool },
}

pub enum InstallerEvent {
    HostScanned(Result<HostInfo>),
    /// The boot container's resize limits, read after each scan.
    LimitsRead { simulated: bool, limits: Result<ResizeLimits>, existing_stub: Option<ExistingEmptyStub>, blessed_stub: Option<ExistingBlessedStub> },
    /// Quiet background poll of disk usage & resize limits while on Setup.
    DiskRefreshed { host: Result<HostInfo>, limits: Result<ResizeLimits>, existing_stub: Option<ExistingEmptyStub>, blessed_stub: Option<ExistingBlessedStub> },
    PayloadsFound(DiscoveredPayloads),
    PayloadVerified(PayloadKind, Result<VerifiedPayload>),
    Progress(ProgressEvent),
    LogLine(String),
    InstallComplete(Result<ActivationSummary>),
    UninstallComplete(Result<String>),
}

const QUEUE: usize = 4;

pub struct InstallerWorker {
    commands: SyncSender<InstallerCmd>,
    events: Receiver<InstallerEvent>,
    /// The flag of the install in flight (a fresh one per install). Held only
    /// to swap or clone it, never across work.
    cancel: Arc<Mutex<CancelFlag>>,
}

impl InstallerWorker {
    pub fn start() -> std::io::Result<Self> {
        let (commands, jobs) = mpsc::sync_channel::<InstallerCmd>(QUEUE);
        let (results, events) = mpsc::channel();
        let cancel = Arc::new(Mutex::new(CancelFlag::default()));
        let worker_cancel = cancel.clone();
        std::thread::Builder::new()
            .name("makepados-installer".into())
            .spawn(move || run(jobs, results, worker_cancel))?;
        Ok(Self { commands, events, cancel })
    }

    /// Queues a command without blocking. A full queue hands the command
    /// back so the caller can keep it and retry on a later frame.
    pub fn send(&self, cmd: InstallerCmd) -> std::result::Result<(), InstallerCmd> {
        self.commands.try_send(cmd).map_err(|e| match e {
            TrySendError::Full(c) | TrySendError::Disconnected(c) => c,
        })
    }

    pub fn try_recv(&self) -> Option<InstallerEvent> {
        match self.events.try_recv() {
            Ok(e) => Some(e),
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => None,
        }
    }

    /// Cancels the install in flight; the worker stops at its next check.
    pub fn cancel(&self) {
        if let Ok(flag) = self.cancel.lock() {
            flag.cancel();
        }
    }
}

/// Where a copied release binary finds its payloads with no typing: the
/// `apple_stage1/` folder beside it or in its bundle's Resources, and the
/// checkout's `local/apple_stage1`.
pub fn default_payload_roots() -> Vec<PathBuf> {
    let mut roots = vec![PathBuf::from("local/apple_stage1")];
    if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(PathBuf::from)) {
        roots.push(dir.join("apple_stage1"));
        roots.push(dir.join("../Resources/apple_stage1"));
    }
    roots
}

/// The macOS account that authorizes the install: `$USER`, else `id -un`.
fn admin_user(given: &str) -> String {
    if !given.is_empty() {
        return given.into();
    }
    std::process::Command::new("/usr/bin/id")
        .arg("-un")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

fn run(jobs: Receiver<InstallerCmd>, results: mpsc::Sender<InstallerEvent>, cancel: Arc<Mutex<CancelFlag>>) {
    let send = |e: InstallerEvent| {
        let ok = results.send(e).is_ok();
        SignalToUI::set_ui_signal();
        ok
    };
    let fresh_flag = || {
        let flag = CancelFlag::default();
        if let Ok(mut current) = cancel.lock() {
            *current = flag.clone();
        }
        flag
    };
    let mut simulated = true;
    // The simulated Mac's disk, kept for the session.
    let mut sim_disk: Option<sim::DedicatedDisk> = None;
    while let Ok(cmd) = jobs.recv() {
        let alive = match cmd {
            InstallerCmd::Scan { simulated: sim_mode } => {
                simulated = sim_mode;
                send(InstallerEvent::LogLine(format!(
                    "Scanning {}",
                    if sim_mode { "the simulated Mac mini M4 (no tools run)" } else { "this Mac (read-only diskutil, bless, sysctl)" }
                )));
                let (host, limits, existing_stub) = if sim_mode {
                    if sim_disk.is_none() {
                        sim_disk = sim::DedicatedDisk::new().ok();
                    }
                    match &sim_disk {
                        Some(disk) => (Ok(disk.host.clone()), disk.limits(), None),
                        None => (inspect_host(true), Err(InstallerError::Io("no simulated disk".into())), None),
                    }
                } else {
                    let host = inspect_host(false);
                    let limits = match &host {
                        Ok(h) => inspect_resize_limits(h),
                        Err(e) => Err(InstallerError::Io(format!("no scan: {e}"))),
                    };
                    let existing_stub = host.as_ref().ok().and_then(inspect_any_existing_empty_stub);
                    (host, limits, existing_stub)
                };
                let blessed_stub = if sim_mode { sim_disk.as_ref().and_then(|d| d.inspect_blessed_stub()) }
                    else { host.as_ref().ok().and_then(inspect_blessed_dedicated_stub) };
                send(InstallerEvent::HostScanned(host))
                    && send(InstallerEvent::LimitsRead { simulated: sim_mode, limits, existing_stub, blessed_stub })
            }
            InstallerCmd::RefreshDisk => {
                let host = inspect_host(false);
                let limits = match &host {
                    Ok(h) => inspect_resize_limits(h),
                    Err(e) => Err(InstallerError::Io(format!("no scan: {e}"))),
                };
                let existing_stub = host.as_ref().ok().and_then(inspect_any_existing_empty_stub);
                let blessed_stub = host.as_ref().ok().and_then(inspect_blessed_dedicated_stub);
                send(InstallerEvent::DiskRefreshed { host, limits, existing_stub, blessed_stub })
            }
            InstallerCmd::DiscoverPayloads { mut extra_paths } => {
                let found = if simulated {
                    sim::payloads()
                } else {
                    extra_paths.extend(default_payload_roots());
                    discover_payloads(&extra_paths)
                };
                for note in &found.notes {
                    send(InstallerEvent::LogLine(note.clone()));
                }
                send(InstallerEvent::PayloadsFound(found))
            }
            InstallerCmd::VerifySinglePayload { path, kind } => {
                send(InstallerEvent::PayloadVerified(kind, verify_payload_file(&path, kind)))
            }
            InstallerCmd::RunInstall(plan) => {
                let flag = fresh_flag();
                send(InstallerEvent::LogLine(format!(
                    "{}install {:?} on {}",
                    if plan.simulated { "Simulation: " } else { "" },
                    plan.mode,
                    plan.volume_name
                )));
                // The plan's URL is the one the user reviewed when it was built.
                let url = plan.ipsw_url.clone();
                let result = execute_install_with_ipsw_confirmation(
                    &plan,
                    &flag,
                    |p| {
                        send(InstallerEvent::LogLine(format!("[{:>3}%] {}: {}", p.percent, p.phase, p.detail)));
                        send(InstallerEvent::Progress(p));
                    },
                    url.as_deref(),
                );
                if let Err(e) = &result {
                    send(InstallerEvent::LogLine(format!("Install stopped: {e}")));
                }
                send(InstallerEvent::InstallComplete(result))
            }
            InstallerCmd::RunDedicatedStage1Update { host, stub, req } => {
                let flag = fresh_flag();
                let result = (|| {
                    if flag.is_cancelled() { return Err(InstallerError::Cancelled); }
                    let changed = || InstallerError::ElevatedRejected("reviewed dedicated stub changed".into());
                    if host.simulated != simulated { return Err(changed()); }
                    if simulated {
                        let disk = sim_disk.as_mut().ok_or_else(changed)?;
                        if disk.inspect_blessed_stub().as_ref() != Some(&stub) { return Err(changed()); }
                        disk.plan_stage1_update(&req).and_then(|p| disk.update_stage1(&p))
                    } else {
                        let plan = plan_dedicated_stage1_update(&host, &req)?;
                        if plan.stub.stub_vg_uuid != stub.stub_vg_uuid || plan.stub.system_device != stub.system_device
                            || plan.stub.data_device != stub.data_device || plan.stub.container_ref != stub.container_ref {
                            return Err(changed());
                        }
                        execute_dedicated_stage1_update(&plan, &flag, |p| { send(InstallerEvent::Progress(p)); })
                    }
                })();
                send(InstallerEvent::InstallComplete(result))
            }
            InstallerCmd::RunDedicatedInstall(job) => {
                let flag = fresh_flag();
                let mut job = *job;
                let existing = (!job.host.simulated)
                    .then(|| inspect_any_existing_empty_stub(&job.host))
                    .flatten()
                    .filter(|s| s.stub_name == job.stub_name);
                if let Some(s) = &existing {
                    send(InstallerEvent::LogLine(format!(
                        "Finishing setup on existing {} ({}, {:.1} GiB stub + {:.1} GiB Store) — skipping disk resize",
                        s.stub_name,
                        s.container_ref,
                        s.stub_bytes as f64 / (1u64 << 30) as f64,
                        s.store_bytes as f64 / (1u64 << 30) as f64,
                    )));
                } else {
                    send(InstallerEvent::LogLine(format!(
                        "{}dedicated {} GiB boot stub {} + {} GiB {}",
                        if job.host.simulated { "Simulation: " } else { "" },
                        DEFAULT_STUB_CONTAINER_GIB,
                        job.stub_name,
                        job.store_gib,
                        makepad_os_apple_installer::STORE_NAME
                    )));
                }
                let progress = |p: ProgressEvent| {
                    send(InstallerEvent::LogLine(format!("[{:>3}%] {}: {}", p.percent, p.phase, p.detail)));
                    send(InstallerEvent::Progress(p));
                };
                let result = (|| {
                    let req = DedicatedStubRequest {
                        stub_name: job.stub_name.clone(),
                        stub_gib: DEFAULT_STUB_CONTAINER_GIB,
                        store_gib: job.store_gib,
                        firmware_source: local_firmware_source(&job.host)?,
                        admin_user: admin_user(&job.admin_user),
                        raw: job.raw.clone(),
                        macho: job.macho.clone(),
                        kernel: job.kernel.clone(),
                    };
                    let plan = plan_dedicated_stub(&job.host, &job.limits, &req)?;
                    match (&mut sim_disk, plan.simulated) {
                        (Some(disk), true) => disk.install(&plan, &flag, progress),
                        _ => {
                            let pipe = (!job.password.0.is_empty()).then_some(&mut job.password.0[..]);
                            execute_dedicated_phase1(&plan, pipe, &flag, progress)
                        }
                    }
                })();
                drop(job);
                if let Err(e) = &result {
                    send(InstallerEvent::LogLine(format!("Install stopped: {e}")));
                }
                send(InstallerEvent::InstallComplete(result))
            }
            InstallerCmd::RunUninstall(req) => {
                send(InstallerEvent::LogLine(format!(
                    "{}remove {}",
                    if req.simulated { "Simulation: " } else { "" },
                    req.volume_name
                )));
                send(InstallerEvent::UninstallComplete(execute_uninstall(&req)))
            }
            InstallerCmd::RunUninstallStub { container_ref, name, simulated } => {
                send(InstallerEvent::LogLine(format!(
                    "{}remove boot stub {name} ({container_ref}) and its Store",
                    if simulated { "Simulation: " } else { "" }
                )));
                let result = if simulated {
                    match &mut sim_disk {
                        Some(disk) => disk.plan_uninstall(&container_ref).and_then(|plan| disk.uninstall(&plan)),
                        None => Err(InstallerError::Io("no simulated disk".into())),
                    }
                } else {
                    // The macOS administrator sheet authorizes the removal.
                    inspect_host(false)
                        .and_then(|h| plan_uninstall_stub_container(&h, &container_ref))
                        .and_then(|plan| execute_uninstall_stub_container(&plan, None))
                };
                let result = result.map(|()| {
                    format!(
                        "{}Removed {name} and its Store: the space is back in Macintosh HD.",
                        if simulated { "Simulation: " } else { "" }
                    )
                });
                send(InstallerEvent::UninstallComplete(result))
            }
        };
        if !alive {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_apple_installer::{build_install_plan, InstallRequest, StubMode, DEFAULT_VOLUME};
    use std::time::Duration;

    fn next(w: &InstallerWorker) -> InstallerEvent {
        w.events.recv_timeout(Duration::from_secs(20)).expect("installer worker stopped answering")
    }

    #[test]
    fn simulation_mode_completes_full_install_and_never_invokes_diskutil() {
        let w = InstallerWorker::start().unwrap();
        assert!(w.send(InstallerCmd::Scan { simulated: true }).is_ok());
        let host = loop {
            match next(&w) {
                InstallerEvent::HostScanned(h) => break h.expect("simulated scan"),
                InstallerEvent::LogLine(_) => {}
                _ => panic!("unexpected event before the scan"),
            }
        };
        assert!(host.simulated, "a simulated scan must report a simulated host");
        assert_eq!((host.model.as_str(), host.target.as_str()), ("Mac16,10", "J773gAP"));

        assert!(w.send(InstallerCmd::DiscoverPayloads { extra_paths: vec![] }).is_ok());
        let found = loop {
            if let InstallerEvent::PayloadsFound(f) = next(&w) {
                break f;
            }
        };
        let raw = found.raw.expect("simulated stage-1 raw payload");
        assert!(raw.path.starts_with("sim://"), "simulation must use fixture payloads, not files");

        let plan = build_install_plan(
            &host,
            InstallRequest {
                mode: StubMode::ExistingStub,
                volume_name: DEFAULT_VOLUME.into(),
                min_free_gib: 0,
                raw,
                macho: found.macho,
                kernel: found.kernel,
                ipsw_url: None,
            },
        )
        .expect("plan for the simulated existing stub");
        assert!(plan.simulated, "a plan built on a simulated host is simulated");
        assert!(w.send(InstallerCmd::RunInstall(plan)).is_ok());
        let mut percents = vec![];
        let summary = loop {
            match next(&w) {
                InstallerEvent::Progress(p) => {
                    assert!(p.simulated, "every progress step reports simulation: {}", p.phase);
                    percents.push(p.percent);
                }
                InstallerEvent::InstallComplete(r) => break r.expect("simulated install"),
                _ => {}
            }
        };
        assert_eq!(percents.first(), Some(&0), "progress starts at 0");
        assert_eq!(percents.last(), Some(&100), "progress ends at 100");
        assert!(percents.windows(2).all(|w| w[0] <= w[1]), "progress is ordered: {percents:?}");
        assert!(summary.simulated, "the activation summary is simulated");
        assert_eq!(summary.volume_name, DEFAULT_VOLUME);
        assert!(summary.short_1tr_cmd_raw.starts_with("sh /Volumes/"), "{}", summary.short_1tr_cmd_raw);
        assert!(summary.qr_payload_raw.len() <= 213 && summary.qr_payload_macho.len() <= 213);

        let target = &host.candidates[0];
        let group = if target.group_uuid.is_empty() { &target.system_uuid } else { &target.group_uuid };
        assert!(w
            .send(InstallerCmd::RunUninstall(UninstallRequest {
                volume_name: DEFAULT_VOLUME.into(),
                confirmed_name: DEFAULT_VOLUME.into(),
                target_uuid_or_group: group.clone(),
                container_fingerprint: host.container_fingerprint,
                simulated: true,
            }))
            .is_ok());
        let removed = loop {
            if let InstallerEvent::UninstallComplete(r) = next(&w) {
                break r.expect("simulated uninstall");
            }
        };
        // `execute_uninstall` only reaches `diskutil` through `elevated::invoke`
        // on a live host; the "Simulation:" answer proves that branch was skipped.
        assert!(removed.starts_with("Simulation: "), "{removed}");
    }

    fn scan(w: &InstallerWorker) -> (HostInfo, ResizeLimits) {
        assert!(w.send(InstallerCmd::Scan { simulated: true }).is_ok());
        let host = loop {
            if let InstallerEvent::HostScanned(h) = next(w) {
                break h.expect("simulated scan");
            }
        };
        loop {
            if let InstallerEvent::LimitsRead { simulated, limits, .. } = next(w) {
                assert!(simulated, "limits answer the simulated scan");
                break (host, limits.expect("simulated resize limits"));
            }
        }
    }

    fn boot_ceiling(h: &HostInfo) -> u64 {
        h.containers.iter().find(|c| c.reference == h.boot_volume.container).unwrap().ceiling
    }

    #[test]
    fn dedicated_stub_dry_run_takes_64_gib_then_uninstall_gives_it_back() {
        use makepad_os_apple_installer::{classify_container, ContainerKind};
        let w = InstallerWorker::start().unwrap();
        let (host, limits) = scan(&w);
        let before = boot_ceiling(&host);
        assert!(w.send(InstallerCmd::DiscoverPayloads { extra_paths: vec![] }).is_ok());
        let found = loop {
            if let InstallerEvent::PayloadsFound(f) = next(&w) {
                break f;
            }
        };
        let store_gib = dedicated_store_gib(64);
        assert_eq!(store_gib, 60, "the 64 GiB preset is the 4 GiB stub plus a 60 GiB Store");
        let job = DedicatedInstall {
            host,
            limits,
            stub_name: "MakepadOS".into(),
            store_gib,
            admin_user: "owner".into(),
            raw: found.raw.expect("simulated stage-1"),
            macho: found.macho,
            kernel: found.kernel,
            password: Secret::default(),
        };
        assert!(w.send(InstallerCmd::RunDedicatedInstall(Box::new(job))).is_ok());
        let mut last = 0;
        let summary = loop {
            match next(&w) {
                InstallerEvent::Progress(p) => {
                    assert!(p.simulated && p.percent >= last, "ordered simulated progress: {}", p.phase);
                    last = p.percent;
                }
                InstallerEvent::InstallComplete(r) => break r.expect("simulated Dedicated install"),
                _ => {}
            }
        };
        assert_eq!(last, 100, "progress ends at 100");
        assert!(summary.simulated, "the activation summary is simulated");
        assert_eq!(summary.short_1tr_cmd_raw, "sh /Volumes/MakepadOS/go.sh", "exact, quote-free Recovery command");
        assert!(summary.qr_payload_raw.len() <= 213 && summary.qr_payload_macho.len() <= 213);

        // The session disk keeps the install: a rescan shows the stub, and Macintosh HD gave 64 GiB.
        let (after, _) = scan(&w);
        let given = before - boot_ceiling(&after);
        assert!(given >= 64 << 30 && given < 65 << 30, "Macintosh HD gave {given} bytes");
        let stub = after
            .containers
            .iter()
            .find(|c| classify_container(c, &after.boot_volume, "Apple_APFS") == ContainerKind::MakepadStub)
            .expect("the dedicated stub container is listed");
        assert_eq!(stub.ceiling, 4 << 30, "the stub container is 4 GiB");

        assert!(w
            .send(InstallerCmd::RunUninstallStub {
                container_ref: stub.reference.clone(),
                name: "MakepadOS".into(),
                simulated: true,
            })
            .is_ok());
        let removed = loop {
            if let InstallerEvent::UninstallComplete(r) = next(&w) {
                break r.expect("simulated stub uninstall");
            }
        };
        assert!(removed.starts_with("Simulation: "), "{removed}");
        let (reclaimed, _) = scan(&w);
        assert_eq!(boot_ceiling(&reclaimed), before, "Macintosh HD has all its space back");
        assert!(
            !reclaimed.containers.iter().any(|c| classify_container(c, &reclaimed.boot_volume, "Apple_APFS") == ContainerKind::MakepadStub),
            "no stub container is left"
        );
    }

    #[test]
    fn secret_take_wipes_the_source_and_payload_roots_cover_a_copied_binary() {
        let mut text = String::from("hunter2");
        let secret = Secret::take(&mut text);
        assert!(text.is_empty() && secret.0 == b"hunter2");
        let roots = default_payload_roots();
        assert!(roots.contains(&PathBuf::from("local/apple_stage1")));
        let exe_dir = std::env::current_exe().unwrap().parent().unwrap().to_path_buf();
        assert!(roots.contains(&exe_dir.join("apple_stage1")), "beside the binary: {roots:?}");
        assert!(roots.contains(&exe_dir.join("../Resources/apple_stage1")), "in the bundle: {roots:?}");
    }
}
