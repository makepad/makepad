//! Runtime PM. A reference is a request to wake, not permission to touch registers.
//! Callers may use the adapter only while a reference reports ready.
#![forbid(unsafe_code)]

use crate::KernelPalTable;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Phase {
    D0Active, D0Idle, Quiescing, D3Hot, D3Cold, Waking, Faulted,
    /// Firmware state. No host register or power writes have occurred.
    Unopened,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Demand {
    Session, Monitor, AiResident, Encoder, Bridge, GuestVm,
}

/// Worker-owned driver. A false quiesce vetoes suspend without losing the device.
/// True transfers exclusive ownership and guarantees all engines and mappings retired.
pub trait PowerDriver: Send + 'static {
    fn can_suspend(&self) -> bool { true }
    fn quiesce(&mut self) -> bool;
    /// False parks the worker. The current owner must unpark it when
    /// the device becomes available or permanently unavailable.
    fn poll_wake(&mut self) -> Result<bool, String> { Ok(true) }
    fn set_power_state(&mut self, state: u8) -> Result<(), String>;
    fn restore(&mut self) -> Result<(), String>;
    /// Only boards with a separately controllable rail may enter D3cold.
    fn rail_off(&mut self) -> bool { false }
    fn rail_on(&mut self) -> Result<(), String> { Ok(()) }
}

pub struct PciPower {
    pub pal: &'static KernelPalTable,
    pub index: u32,
}

impl PciPower {
    pub fn set(&self, state: u8) -> Result<(), String> {
        if self.pal.version < 18 { return Err("PCI power control unavailable".into()) }
        // PAL v18 stops the function (IRQs and bus mastering) under the same lock as
        // the D3hot write. D0 waits for config space and restores the BARs.
        let rc = (self.pal.pci_set_power_state)(self.index, state);
        if rc != 0 { return Err(format!("PCI {} D{state} failed ({rc})", self.index)) }
        Ok(())
    }
}

// One compare-exchange arbitrates the last idle reference against quiescing.
const REF: u64 = 1 << 8;
const STOP: u64 = 1 << 63;

struct Shared {
    word: AtomicU64,
    worker: OnceLock<Thread>,
    exiting: AtomicBool,
    battery: AtomicBool,
}

impl Shared {
    fn new(on_battery: bool) -> Self {
        Self { word: AtomicU64::new(Phase::D0Active as u64), worker: OnceLock::new(),
            exiting: AtomicBool::new(false), battery: AtomicBool::new(on_battery) }
    }

    fn phase(&self) -> Phase {
        match self.word.load(Ordering::Acquire) as u8 {
            0 => Phase::D0Active,
            1 => Phase::D0Idle,
            2 => Phase::Quiescing,
            3 => Phase::D3Hot,
            4 => Phase::D3Cold,
            5 => Phase::Waking,
            7 => Phase::Unopened,
            _ => Phase::Faulted,
        }
    }

    fn signal(&self) {
        if let Some(worker) = self.worker.get() { worker.unpark() }
    }

    fn publish(&self, phase: Phase) {
        let mut word = self.word.load(Ordering::Acquire);
        loop {
            let new = word & !(REF - 1) | phase as u64;
            match self.word.compare_exchange_weak(word, new, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return,
                Err(actual) => word = actual,
            }
        }
    }

    fn refs(&self) -> u64 { (self.word.load(Ordering::Acquire) & !STOP) / REF }
}

pub struct GpuRuntimePm {
    state: Arc<Shared>,
    join: Mutex<Option<thread::JoinHandle<()>>>,
}

impl GpuRuntimePm {
    pub fn start(driver: impl PowerDriver, on_battery: bool) -> Result<Self, String> {
        Self::start_at(driver, on_battery, Phase::D0Active)
    }

    /// The first demand opens the adapter on the PM worker, without a
    /// preceding D3 transition or a synchronous open on the UI thread.
    pub fn start_deferred(driver: impl PowerDriver, on_battery: bool) -> Result<Self, String> {
        Self::start_at(driver, on_battery, Phase::Unopened)
    }

    fn start_at(driver: impl PowerDriver, on_battery: bool, phase: Phase) -> Result<Self, String> {
        let shared = Arc::new(Shared::new(on_battery));
        shared.publish(phase);
        let state = shared.clone();
        let join = thread::Builder::new().name("gpu-pm".into()).spawn(move || {
            state.worker.set(thread::current()).expect("one PM worker per device");
            let mut worker = Worker { driver, idle_since: None };
            let start = Instant::now();
            loop {
                let stopping = state.word.load(Ordering::Acquire) & STOP != 0;
                if state.exiting.load(Ordering::Acquire) || (stopping && state.refs() == 0) { break }
                match worker.advance(&state, start.elapsed()) {
                    Ok(Some(left)) if left.is_zero() => continue,
                    Ok(Some(left)) => thread::park_timeout(left),
                    Ok(None) => thread::park(),
                    Err(error) => {
                        state.publish(Phase::Faulted);
                        eprintln!("[gpu-pm] {error}");
                        break;
                    }
                }
            }
        }).map_err(|e| e.to_string())?;
        Ok(Self { state: shared, join: Mutex::new(Some(join)) })
    }

    pub fn phase(&self) -> Phase { self.state.phase() }

    pub fn set_on_battery(&self, on_battery: bool) {
        if self.state.battery.swap(on_battery, Ordering::AcqRel) != on_battery {
            self.state.signal();
        }
    }

    /// Only after HAL removal, outside its state lock. No new sessions can run.
    pub fn before_exit(&self) {
        self.state.exiting.store(true, Ordering::Release);
        self.state.signal();
        if let Some(worker) = self.join.lock().unwrap_or_else(|e| e.into_inner()).take() {
            if worker.join().is_err() { eprintln!("[gpu-pm] worker failed at shutdown") }
        }
    }

    pub fn acquire(&self, demand: Demand) -> PowerRef {
        let old = self.state.word.fetch_add(REF, Ordering::AcqRel);
        if old / REF == 0 { self.state.signal() }
        PowerRef { state: self.state.clone(), demand }
    }
}

impl Drop for GpuRuntimePm {
    fn drop(&mut self) {
        self.state.word.fetch_or(STOP, Ordering::Release);
        self.state.signal();
    }
}

#[must_use]
pub struct PowerRef {
    state: Arc<Shared>,
    pub demand: Demand,
}

impl PowerRef {
    pub fn ready(&self) -> bool {
        !self.state.exiting.load(Ordering::Acquire)
            && matches!(self.state.phase(), Phase::D0Active | Phase::D0Idle)
    }
}

impl Drop for PowerRef {
    fn drop(&mut self) {
        if self.state.word.fetch_sub(REF, Ordering::AcqRel) & !STOP < 2 * REF {
            self.state.signal();
        }
    }
}

struct Worker<D> {
    driver: D,
    idle_since: Option<Duration>,
}

impl<D: PowerDriver> Worker<D> {
    /// Returns the next deadline, or None to sleep until a demand edge.
    fn advance(&mut self, state: &Shared, now: Duration) -> Result<Option<Duration>, String> {
        use Phase::*;
        let immediate = Ok(Some(Duration::ZERO));
        match state.phase() {
            D0Active | D0Idle if state.refs() != 0 => {
                self.idle_since = None;
                state.publish(D0Active);
                Ok(None)
            }
            D0Active | D0Idle => {
                state.publish(D0Idle);
                if !self.driver.can_suspend() { return Ok(None) }
                let since = *self.idle_since.get_or_insert(now);
                let grace = Duration::from_secs(if state.battery.load(Ordering::Acquire) { 5 } else { 30 });
                if since + grace > now { return Ok(Some(since + grace - now)) }
                self.idle_since = None;
                if state.word.compare_exchange(D0Idle as u64, Quiescing as u64,
                    Ordering::AcqRel, Ordering::Acquire).is_err() { return immediate }
                if state.refs() != 0 || !self.driver.quiesce() {
                    state.publish(D0Active);
                    return immediate;
                }
                if state.refs() != 0 {
                    state.publish(Waking);
                    self.driver.restore()?;
                    state.publish(D0Active);
                    return immediate;
                }
                self.driver.set_power_state(3)?;
                state.publish(D3Hot);
                if state.refs() == 0 && self.driver.rail_off() { state.publish(D3Cold) }
                immediate
            }
            phase @ (Unopened | D3Hot | D3Cold) if state.refs() != 0 => {
                if !self.driver.poll_wake()? { return Ok(None); }
                state.publish(Waking);
                if phase == D3Cold { self.driver.rail_on()? }
                if phase != Unopened { self.driver.set_power_state(0)? }
                self.driver.restore()?;
                state.publish(D0Active);
                immediate
            }
            _ => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Mock {
        events: Vec<&'static str>,
        rail: bool,
        assigned: bool,
        no_pm: bool,
    }

    impl PowerDriver for Mock {
        fn can_suspend(&self) -> bool { !self.no_pm }
        fn poll_wake(&mut self) -> Result<bool, String> { Ok(!self.assigned) }
        fn quiesce(&mut self) -> bool {
            self.events.push("drain");
            true
        }
        fn set_power_state(&mut self, state: u8) -> Result<(), String> {
            self.events.push(if state == 3 { "stop+D3" } else { "D0" });
            Ok(())
        }
        fn restore(&mut self) -> Result<(), String> { self.events.push("init"); Ok(()) }
        fn rail_off(&mut self) -> bool { self.rail }
        fn rail_on(&mut self) -> Result<(), String> { self.events.push("power"); Ok(()) }
    }

    fn setup() -> (GpuRuntimePm, Worker<Mock>) {
        (GpuRuntimePm { state: Arc::new(Shared::new(true)), join: Mutex::new(None) }, Worker {
            driver: Mock::default(), idle_since: None,
        })
    }

    #[test]
    fn unopened_spare_waits_for_demand_and_skips_unsupported_power_writes() {
        let (pm, mut worker) = setup();
        pm.state.publish(Phase::Unopened);
        worker.driver.no_pm = true;
        let now = Duration::from_secs(60);
        assert_eq!(worker.advance(&pm.state, now).unwrap(), None);
        assert_eq!(pm.phase(), Phase::Unopened);
        worker.driver.assigned = true;
        let user = pm.acquire(Demand::Session);
        assert_eq!(worker.advance(&pm.state, now).unwrap(), None);
        assert!(!user.ready());
        assert!(worker.driver.events.is_empty());
        worker.driver.assigned = false;
        assert_eq!(worker.advance(&pm.state, now).unwrap(), Some(Duration::ZERO));
        assert!(user.ready());
        drop(user);
        assert_eq!(worker.advance(&pm.state, now).unwrap(), None);
        assert_eq!(pm.phase(), Phase::D0Idle);
        assert_eq!(worker.driver.events, ["init"]);
    }

    #[test]
    fn deferred_wake_neither_polls_nor_touches_power_until_assignment_ends() {
        let (pm, mut worker) = setup();
        worker.driver.rail = true;
        worker.advance(&pm.state, Duration::ZERO).unwrap();
        let now = Duration::from_secs(5);
        worker.advance(&pm.state, now).unwrap();
        assert_eq!(pm.phase(), Phase::D3Cold);
        worker.driver.assigned = true;
        let user = pm.acquire(Demand::Encoder);
        assert_eq!(worker.advance(&pm.state, now).unwrap(), None);
        assert_eq!(worker.driver.events, ["drain", "stop+D3"]);
        assert_eq!(pm.phase(), Phase::D3Cold);
        assert!(!user.ready());
        worker.driver.assigned = false;
        assert_eq!(worker.advance(&pm.state, now).unwrap(), Some(Duration::ZERO));
        assert_eq!(worker.driver.events, ["drain", "stop+D3", "power", "D0", "init"]);
        assert!(user.ready());
    }

    #[test]
    fn switching_to_battery_rechecks_the_existing_idle_deadline() {
        let (pm, mut worker) = setup();
        pm.set_on_battery(false);
        assert_eq!(worker.advance(&pm.state, Duration::ZERO).unwrap(), Some(Duration::from_secs(30)));
        pm.set_on_battery(true);
        worker.advance(&pm.state, Duration::from_secs(7)).unwrap();
        assert_eq!(pm.phase(), Phase::D3Hot);
    }

    #[test]
    fn shutdown_with_a_live_user_revokes_access_and_joins_the_worker() {
        let pm = GpuRuntimePm::start(Mock::default(), false).unwrap();
        let session = pm.acquire(Demand::Session);
        assert!(session.ready());
        pm.before_exit();
        assert!(!session.ready());
        assert!(pm.join.lock().unwrap().is_none());
    }

    #[test]
    fn idle_dgpu_quiesces_to_d3hot_and_wakes_on_demand_ref() {
        let (pm, mut worker) = setup();
        let grace = Duration::from_secs(5);
        assert_eq!(worker.advance(&pm.state, Duration::ZERO).unwrap(), Some(grace));
        assert_eq!(pm.phase(), Phase::D0Idle);
        worker.advance(&pm.state, grace).unwrap();
        assert_eq!(pm.phase(), Phase::D3Hot);
        let session = pm.acquire(Demand::Session);
        assert!(!session.ready());
        worker.advance(&pm.state, grace).unwrap();
        assert!(session.ready());
        assert_eq!(worker.driver.events, ["drain", "stop+D3", "D0", "init"]);
    }

    #[test]
    fn connected_monitor_or_ai_resident_vetoes_d3_suspend() {
        let (pm, mut worker) = setup();
        let monitor = pm.acquire(Demand::Monitor);
        let resident = pm.acquire(Demand::AiResident);
        let tick = Duration::from_secs(5);
        worker.advance(&pm.state, tick).unwrap();
        drop(monitor);
        worker.advance(&pm.state, tick * 3).unwrap();
        assert_eq!(pm.phase(), Phase::D0Active);
        drop(resident);
        worker.advance(&pm.state, tick * 4).unwrap();
        let monitor = pm.acquire(Demand::Monitor);
        worker.advance(&pm.state, tick * 5).unwrap();
        assert!(monitor.ready());
        assert!(worker.driver.events.is_empty());
        drop(monitor);
        worker.driver.rail = true;
        worker.advance(&pm.state, tick * 6).unwrap();
        worker.advance(&pm.state, tick * 7).unwrap();
        assert_eq!(pm.phase(), Phase::D3Cold);
        let bridge = pm.acquire(Demand::Bridge);
        worker.advance(&pm.state, tick * 8).unwrap();
        assert!(bridge.ready());
        assert_eq!(worker.driver.events, ["drain", "stop+D3", "power", "D0", "init"]);
    }
}
