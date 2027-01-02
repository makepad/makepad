//! What a JIT host that embeds the node hands devhub besides its source store: its hardware
//! and the switch and state of its Desk Link endpoint (the deskhost
//! engine, `makepad_desk_link::host`, serving the host's own render). The node reports the state
//! in its caps (`desk_link`), so the master lists the endpoint (`devhub nodes`, the viewer's
//! `~/.makepad/devhub/desk-links`), and serves `desk on|off|state` to the master
//! (`makepad devhub desk <node> on|off`).

use std::sync::{Arc, Mutex, OnceLock};
pub use makepad_remote::{conn::CLOSE_REFUSED, endpoint::Factory as EmbeddedService};

/// A point-in-time reading from a host that supplies its own hardware and runs its own
/// domains. Its Rust target can be Linux even when the machine has no Linux processes.
#[derive(Clone, Debug, Default)]
pub struct Hardware {
    pub os: String,
    pub arch: String,
    pub cpu: String,
    pub cores: u32,
    pub ram_gb: f64,
    pub ram_avail_gb: f64,
    pub ram_resident_gb: f64,
    /// Busy CPU cores over the last sampling interval.
    pub load1: f64,
    pub uptime_s: u64,
    pub cpu_temp_c: Option<f64>,
    pub gpu_busy_pct: Option<f64>,
    pub display: Option<String>,
    pub disk_free_gb: f64,
    pub disk_total_gb: f64,
    pub disk_floor_gb: f64,
    pub input_idle_ms: Option<u64>,
    pub watched: bool,
    pub hub_rev: String,
    /// Booted source packs, in the same full Pin::key format as a desktop deployment.
    pub deploy_rev: String,
    pub gpus: Vec<(String, f64)>,
    pub shared_gpu: String,
    pub vm: Vec<String>,
    /// Why `vm` is empty.
    pub no_vm: String,
    pub vm_cores: u32,
    pub vm_ram_gb: f64,
    /// Swap available to each guest, outside its host RAM reservation.
    pub vm_swap_gb: f64,
    /// The guest toolchain's release, empty when unknown.
    pub rustc: String,
    /// The targets the guest's toolchain holds a std for, empty when unknown.
    pub rust_targets: Vec<String>,
    pub vm_pool: Option<crate::lease::VmPool>,
    pub vulkan: String,
}

/// The memory part of a [`Hardware`] reading, for the watch that looks every second.
#[derive(Clone, Copy, Debug)]
pub struct Memory {
    pub ram_gb: f64,
    pub ram_avail_gb: f64,
}

/// The disk part of a [`Hardware`] reading, for the disk guard.
#[derive(Clone, Copy, Debug)]
pub struct Disk {
    pub free_gb: f64,
    pub total_gb: f64,
    pub floor_gb: f64,
}

/// How the host reads itself: all of it, and the parts watched often, which must cost it nothing
/// more than those numbers.
pub struct HardwareSource {
    pub hardware: Box<dyn Fn() -> Hardware + Send + Sync>,
    pub memory: Box<dyn Fn() -> Memory + Send + Sync>,
    pub disk: Box<dyn Fn() -> Disk + Send + Sync>,
}

static HARDWARE: OnceLock<HardwareSource> = OnceLock::new();

/// Install once, before starting the node. Each caps request takes a fresh reading.
pub fn set_hardware_source(source: HardwareSource) {
    let _ = HARDWARE.set(source);
}

pub(crate) fn has_hardware_source() -> bool {
    #[cfg(test)]
    if TEST_HARDWARE.with(|h| h.borrow().is_some()) { return true; }
    HARDWARE.get().is_some()
}

pub(crate) fn hardware() -> Option<Hardware> {
    #[cfg(test)]
    if let Some(h) = TEST_HARDWARE.with(|h| h.borrow().clone()) { return Some(h); }
    HARDWARE.get().map(|source| (source.hardware)())
}

#[cfg(target_os = "linux")]
pub(crate) fn memory() -> Option<Memory> {
    #[cfg(test)]
    if let Some(h) = TEST_HARDWARE.with(|h| h.borrow().clone()) {
        return Some(Memory { ram_gb: h.ram_gb, ram_avail_gb: h.ram_avail_gb });
    }
    HARDWARE.get().map(|source| (source.memory)())
}

pub(crate) fn disk() -> Option<Disk> {
    #[cfg(test)]
    if let Some(h) = TEST_HARDWARE.with(|h| h.borrow().clone()) {
        return Some(Disk { free_gb: h.disk_free_gb, total_gb: h.disk_total_gb, floor_gb: h.disk_floor_gb });
    }
    HARDWARE.get().map(|source| (source.disk)())
}

// A test must not install a process-lifetime source in a parallel or warm test runner.
#[cfg(test)]
thread_local! {
    static TEST_HARDWARE: std::cell::RefCell<Option<Hardware>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_hardware(h: Hardware, run: impl FnOnce()) {
    struct Restore(Option<Hardware>);
    impl Drop for Restore {
        fn drop(&mut self) { TEST_HARDWARE.with(|h| h.replace(self.0.take())); }
    }
    let _restore = Restore(TEST_HARDWARE.with(|slot| slot.replace(Some(h))));
    run();
}

/// A live domain. Its native id (including zero) occupies the wire's numeric target field.
#[derive(Clone, Debug, Default)]
pub struct EmbeddedApp {
    pub id: u32,
    pub app: String,
    pub uptime_ms: u64,
    pub state: String,
    pub lease: Option<String>,
    pub resident_bytes: u64,
    pub threads: u32,
    pub windows: usize,
}

/// One PNG for the remote client's `frames` service.
pub struct EmbeddedFrame {
    pub window: u32,
    pub width: u32,
    pub height: u32,
    pub png: Vec<u8>,
    /// Last completed frame and the patch known to have been drawn in it.
    pub frame: u64,
    pub patch: u64,
}

/// The host owns discovery, domain lifetime and command dispatch. Calls run on service
/// threads, never under the scanner's lock.
pub trait EmbeddedInspectHost: Send + Sync {
    fn list_apps(&self) -> Vec<EmbeddedApp>;
    fn call(&self, id: u32, service: &str, line: &str) -> Result<Vec<String>, String>;
    fn grab(&self, id: u32, window: Option<u32>, scale: f64) -> Result<EmbeddedFrame, String>;
    /// A program service pinned to this domain's current incarnation.
    fn service(&self, _id: u32, _name: &str) -> Option<EmbeddedService> { None }
    /// Active lease ids and their measured CPU use in cores.
    fn busy_leases(&self) -> Vec<(String, f64)> { Vec::new() }
}

static INSPECT: OnceLock<Arc<dyn EmbeddedInspectHost>> = OnceLock::new();

pub fn register_inspect_host(host: Arc<dyn EmbeddedInspectHost>) {
    let _ = INSPECT.set(host);
}

pub(crate) fn inspect_host() -> Option<&'static Arc<dyn EmbeddedInspectHost>> {
    INSPECT.get()
}

/// Relax's event ring is shared. Only the boot program sees host-wide events.
pub fn domain_event(id: u32, line: &str) -> bool {
    let Ok(v) = makepad_strict_json::parse(line.as_bytes()) else { return false };
    if v.get("measured").is_some() { return true; }
    match v.get("domain").or_else(|| v.get("restart")?.get("domain")) {
        Some(domain) => domain.as_u64() == Some(id as u64),
        None => id == 0,
    }
}

#[test]
fn shared_events_stay_with_their_domain() {
    let panic = r#"{"event":"panic","restart":{"domain":7}}"#;
    assert!(domain_event(7, panic));
    assert!(!domain_event(0, panic));
    assert!(domain_event(0, r#"{"event":"hang"}"#));
    assert!(!domain_event(7, r#"{"event":"hang"}"#));
    assert!(!domain_event(7, r#"{"event":"hang","domain":8}"#));
    assert!(!domain_event(0, "invalid"));
}

/// The endpoint as devhub sees it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeskLinkState {
    /// Switched on (it may still be waiting, see `note`).
    pub on: bool,
    /// The port it listens on (0: not listening).
    pub port: u16,
    /// One line: listening, waiting and why, off.
    pub note: String,
}

impl DeskLinkState {
    pub fn to_json(&self) -> String {
        format!("{{\"on\":{},\"port\":{},\"note\":{}}}", self.on, self.port, makepad_remote::json_str(&self.note))
    }

    pub fn parse(v: &makepad_strict_json::Value) -> Option<DeskLinkState> {
        let on = v.get("on")?.as_bool()?;
        let port = match v.get("port") {
            Some(makepad_strict_json::Value::Int(p)) => *p as u16,
            _ => 0,
        };
        let note = v.get("note").and_then(|x| x.as_str()).unwrap_or("").to_string();
        Some(DeskLinkState { on, port, note })
    }
}

/// The host's side of the endpoint.
pub struct DeskLinkControl {
    /// Switches the endpoint on or off; Ok: what it does now (one line).
    pub set: Box<dyn Fn(bool) -> Result<String, String> + Send + Sync>,
    /// Its state now.
    pub state: Box<dyn Fn() -> DeskLinkState + Send + Sync>,
}

static DESK_LINK: Mutex<Option<Arc<DeskLinkControl>>> = Mutex::new(None);

/// Installs the host's Desk Link endpoint (once, at the host's start, before or after the node).
pub fn set_desk_link_control(control: DeskLinkControl) {
    *DESK_LINK.lock().unwrap() = Some(Arc::new(control));
}

/// The endpoint's control, on a host that has one.
pub fn desk_link_control() -> Option<Arc<DeskLinkControl>> {
    DESK_LINK.lock().unwrap().clone()
}

/// The endpoint's state, on a host that has one.
pub fn desk_link_state() -> Option<DeskLinkState> {
    desk_link_control().map(|c| (c.state)())
}

/// The node's `desk` service: `desk on`, `desk off`, `desk` / `desk state`; one JSON line.
pub fn desk_service(line: &str) -> String {
    serve_desk(desk_link_control().as_deref(), line)
}

/// [`desk_service`] on `control`, the host's endpoint (None: no endpoint).
fn serve_desk(control: Option<&DeskLinkControl>, line: &str) -> String {
    let word = line.split_whitespace().find(|w| *w != "desk").unwrap_or("state");
    let Some(c) = control else {
        return "{\"err\":\"this node has no Desk Link endpoint (only Relax hosts that embed one)\"}".to_string();
    };
    let said = match word {
        "on" | "off" => match (c.set)(word == "on") {
            Ok(s) => s,
            Err(e) => return format!("{{\"err\":{}}}", makepad_remote::json_str(&e)),
        },
        "state" => String::new(),
        _ => return "{\"err\":\"desk on|off|state\"}".to_string(),
    };
    let state = (c.state)();
    format!("{{\"desk_link\":{},\"said\":{}}}", state.to_json(), makepad_remote::json_str(&said))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The service on an endpoint of the test's own: the process's one ([`set_desk_link_control`])
    /// outlives the test, and a rerun in the same warm test process found the last run's
    /// installed where it asserts there is none (11-13).
    #[test]
    fn the_endpoint_switches_through_the_service() {
        assert!(serve_desk(None, "desk on").contains("no Desk Link endpoint"));
        let on = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (a, b) = (on.clone(), on.clone());
        let c = DeskLinkControl {
            set: Box::new(move |v| {
                a.store(v, std::sync::atomic::Ordering::Release);
                Ok(format!("switched {}", if v { "on" } else { "off" }))
            }),
            state: Box::new(move || {
                let on = b.load(std::sync::atomic::Ordering::Acquire);
                DeskLinkState { on, port: if on { 8790 } else { 0 }, note: if on { "listens on 192.0.2.85:8790".into() } else { "off".into() } }
            }),
        };
        let desk_service = |line: &str| serve_desk(Some(&c), line);
        let line = desk_service("desk on");
        assert!(line.contains("\"on\":true") && line.contains("\"port\":8790") && line.contains("switched on"), "{line}");
        let v = makepad_strict_json::parse(line.as_bytes()).unwrap();
        assert_eq!(DeskLinkState::parse(v.get("desk_link").unwrap()).unwrap().port, 8790);
        assert!(desk_service("desk").contains("\"on\":true"));
        assert!(desk_service("desk off").contains("\"on\":false"));
        assert!(desk_service("desk sideways").contains("err"));
    }
}
