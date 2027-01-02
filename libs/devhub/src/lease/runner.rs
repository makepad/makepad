//! A lease's run identity is local to its backend. A domain or guest id is never a host pid.

#![forbid(unsafe_code)]

use crate::os;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RunLane {
    #[default]
    Process,
    Domain,
    Vm,
}

impl RunLane {
    pub fn as_str(self) -> &'static str {
        match self { Self::Process => "process", Self::Domain => "domain", Self::Vm => "vm" }
    }

    pub(super) fn parse(s: &str) -> Option<Self> {
        match s { "process" => Some(Self::Process), "domain" => Some(Self::Domain), "vm" => Some(Self::Vm), _ => None }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VmGpu {
    #[default]
    None,
    Venus,
    Exclusive,
}

thread_local! {
    static LEASE_GPU: std::cell::Cell<VmGpu> = const { std::cell::Cell::new(VmGpu::None) };
}

/// The master's VM GPU grant during the synchronous chain of
/// [`Runner::lease_start`] callbacks. Runs cannot change it via argv or env.
pub fn lease_vm_gpu() -> VmGpu { LEASE_GPU.get() }

pub fn lease_gpu() -> bool { lease_vm_gpu() != VmGpu::None }

pub(super) fn start_grant(backend: &dyn Runner, lease: &str, gpu: VmGpu) -> Result<(), String> {
    struct Restore(VmGpu);
    impl Drop for Restore {
        fn drop(&mut self) { LEASE_GPU.set(self.0); }
    }
    let _restore = Restore(LEASE_GPU.replace(gpu));
    backend.lease_start(lease)
}

pub struct RunSpec {
    pub lease: String,
    pub run: u32,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
    pub log: PathBuf,
    pub lane: RunLane,
    /// The devhub lane its lease was granted to. The executor's word: unlike `env`, no command changes it.
    pub owner: String,
    /// A shell inherits the same parking policy as the direct command.
    pub unattended: bool,
}

impl RunSpec {
    /// Embedded runners receive the cwd relative to the lease's virtual root.
    pub fn repo_rel(&self) -> &str { self.cwd.to_str().unwrap_or(".") }

    /// Reserved by the executor. A run cannot select another lease's view via `env`.
    pub fn source_id(&self) -> &str {
        self.env.iter().find(|(k, _)| k == "DEVHUB_SOURCE_ID").map_or("", |(_, v)| v)
    }
}

/// One object store for all embedded runners. Only a sealed source may be run.
/// A positive git-have must keep the entire subtree available until lease_end.
pub trait LeaseSourceSink: Send + Sync {
    fn lease_start(&self, lease: &str) -> Result<(), String>;
    fn git_have(&self, lease: &str, repo: &str, oids: &[[u8; 20]]) -> Result<Vec<[u8; 20]>, String>;
    fn git_put_pack(&self, lease: &str, repo: &str, pack: &[u8]) -> Result<(), String>;
    fn ship_blob(&self, lease: &str, path: &str, offset: u64, data: &[u8], total: u64, exec: bool) -> Result<(), String>;
    fn ship_commit(&self, lease: &str, pin: &super::Pin, shipped: &[String], deleted: &[String], live: bool) -> Result<String, String>;
    fn lease_end(&self, lease: &str);
}

static SOURCE: OnceLock<Arc<dyn LeaseSourceSink>> = OnceLock::new();

pub fn set_source_sink(sink: Arc<dyn LeaseSourceSink>) {
    assert!(SOURCE.set(sink).is_ok(), "lease source sink already installed");
}

pub(super) fn source_sink() -> Option<&'static dyn LeaseSourceSink> {
    SOURCE.get().map(Arc::as_ref)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct RunId {
    pub id: u32,
    pub start: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunPoll { Running, Exited(i32) }

/// How a runner's refusal opens when it is one of this moment.
pub const BUSY: &str = "busy: ";

pub trait Runner: Send + Sync {
    fn lanes(&self) -> &[RunLane];
    /// A granted lease may still be preparing its execution environment.
    /// The client retries the same request without reserving a run number.
    fn pending(&self, _lease: &str) -> Option<&'static str> { None }
    fn start(&self, spec: &RunSpec) -> Result<RunId, String>;
    fn poll(&self, run: RunId) -> RunPoll;
    fn end(&self, run: RunId, hard: bool);
    fn activity(&self, run: RunId) -> Option<os::Activity>;
    fn alive(&self, run: RunId) -> bool;
    fn memory_bytes(&self, _run: RunId) -> Option<u64> { None }
    fn tell(&self, _run: RunId, _line: &str) -> Result<(), String> {
        Err("runner does not support lease-tell".into())
    }

    /// A process with a preconfigured wrapper, stdio and wait owner. Other lanes only
    /// receive RunSpecs and must never fall back to spawning on the host.
    fn spawn(&self, _cmd: &mut Command, _exit: Option<&Path>) -> std::io::Result<(Child, os::Hold)> {
        Err(std::io::ErrorKind::Unsupported.into())
    }

    /// Whether the run received a graceful stop request. A Windows job may instead
    /// be waiting for its apps to answer through their individual control endpoints.
    fn request_stop(&self, run: RunId) -> bool {
        self.end(run, false);
        true
    }

    /// Idempotent across ledger recovery. A lease can have several runs or none. An error that
    /// starts with [`BUSY`] passes: the lease waits for the box or takes another.
    fn lease_start(&self, _lease: &str) -> Result<(), String> { Ok(()) }
    fn lease_end(&self, _lease: &str) {}
}

/// A prepared lease command already has a waiter that records its exit and rusage.
/// Its run owns the process group or Windows job, including after ledger adoption.
/// Direct RunSpec callers instead transfer ownership here until poll reaps the child.
pub struct ProcessRunner<'a> {
    owner: Owner<'a>,
}

enum Owner<'a> {
    Direct(Mutex<BTreeMap<RunId, (Child, os::Hold)>>),
    Lease { hold: &'a os::Hold, unit: Option<&'a str>, exit: &'a Path, detachable: bool },
}

impl Default for ProcessRunner<'_> {
    fn default() -> Self { Self { owner: Owner::Direct(Mutex::default()) } }
}

impl<'a> ProcessRunner<'a> {
    pub(super) fn leased(hold: &'a os::Hold, unit: Option<&'a str>, exit: &'a Path, detachable: bool) -> Self {
        Self { owner: Owner::Lease { hold, unit, exit, detachable } }
    }
}

impl Runner for ProcessRunner<'_> {
    fn spawn(&self, cmd: &mut Command, exit: Option<&Path>) -> std::io::Result<(Child, os::Hold)> {
        os::lease_spawn(cmd, exit)
    }

    fn lanes(&self) -> &[RunLane] { &[RunLane::Process] }

    fn start(&self, spec: &RunSpec) -> Result<RunId, String> {
        if spec.lane != RunLane::Process { return Err("expected a process run".into()); }
        let Owner::Direct(children) = &self.owner else { return Err("this process has a lease waiter".into()) };
        let (program, args) = spec.argv.split_first().ok_or("empty command")?;
        let out = std::fs::File::create(&spec.log).map_err(|e| e.to_string())?;
        let mut cmd = Command::new(program);
        cmd.args(args).current_dir(&spec.cwd).env_clear().envs(spec.env.iter().cloned())
            .stdin(Stdio::null()).stderr(out.try_clone().map_err(|e| e.to_string())?).stdout(out);
        let (child, hold) = self.spawn(&mut cmd, None).map_err(|e| e.to_string())?;
        let id = child.id();
        let run = RunId { id, start: os::proc_start(id).unwrap_or(0) };
        children.lock().unwrap().insert(run, (child, hold));
        Ok(run)
    }

    fn poll(&self, run: RunId) -> RunPoll {
        let children = match &self.owner {
            Owner::Direct(children) => children,
            Owner::Lease { detachable: true, .. } => return if run.start != 0 && os::same(run.id, run.start) { RunPoll::Running } else { RunPoll::Exited(-2) },
            Owner::Lease { .. } => return if run.id != 0 && self.alive(run) { RunPoll::Running } else { RunPoll::Exited(-1) },
        };
        let mut children = children.lock().unwrap();
        let Some((child, _)) = children.get_mut(&run) else { return RunPoll::Exited(-1) };
        let code = match os::try_wait_usage(child) {
            Ok(None) => return RunPoll::Running,
            Ok(Some((status, _, _))) => os::exit_code(status),
            Err(_) => -1,
        };
        children.remove(&run);
        RunPoll::Exited(code)
    }

    fn end(&self, run: RunId, hard: bool) {
        match &self.owner {
            Owner::Lease { hold, .. } => os::signal_group(run.id, hard, hold),
            Owner::Direct(children) => {
                if let Some((_, hold)) = children.lock().unwrap().get(&run) { os::signal_group(run.id, hard, hold); }
            }
        }
    }

    fn request_stop(&self, run: RunId) -> bool {
        match &self.owner {
            Owner::Lease { hold, .. } => os::term_group(run.id, hold),
            Owner::Direct(children) => children.lock().unwrap().get(&run).is_some_and(|(_, hold)| os::term_group(run.id, hold)),
        }
    }

    fn activity(&self, run: RunId) -> Option<os::Activity> {
        match &self.owner {
            Owner::Lease { hold, unit, exit, .. } => os::activity(run.id, run.start, *unit, &exit.with_extension("usage"), hold),
            Owner::Direct(children) => {
                let children = children.lock().unwrap();
                let (_, hold) = children.get(&run)?;
                os::activity(run.id, run.start, None, Path::new(""), hold)
            }
        }
    }

    fn alive(&self, run: RunId) -> bool {
        match &self.owner {
            Owner::Lease { hold, .. } => os::group_alive(run.id, run.start, hold),
            Owner::Direct(children) => {
                let children = children.lock().unwrap();
                let hold = os::Hold::none();
                os::group_alive(run.id, run.start, children.get(&run).map_or(&hold, |(_, h)| h))
            }
        }
    }
}

static DOMAIN: OnceLock<Arc<dyn Runner>> = OnceLock::new();
static VM: OnceLock<Arc<dyn Runner>> = OnceLock::new();
static PROCESS: OnceLock<Arc<dyn Runner>> = OnceLock::new();

/// Install before node startup. An adopted id must keep referring to the original owner.
pub fn set_runner(lane: RunLane, backend: Arc<dyn Runner>) {
    assert!(backend.lanes().contains(&lane));
    let slot = match lane { RunLane::Domain => &DOMAIN, RunLane::Vm => &VM, RunLane::Process => &PROCESS };
    assert!(slot.set(backend).is_ok(), "runner already installed for {}", lane.as_str());
}

pub(super) fn process() -> &'static Arc<dyn Runner> {
    PROCESS.get_or_init(|| Arc::new(ProcessRunner::default()))
}

pub fn runner(lane: RunLane) -> Option<Arc<dyn Runner>> {
    match lane {
        RunLane::Process => Some(process().clone()),
        RunLane::Domain => DOMAIN.get().cloned(),
        RunLane::Vm => VM.get().cloned(),
    }
}
