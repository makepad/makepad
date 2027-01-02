//! Game controllers owned by a MakepadOS device worker. Each side publishes its
//! latest complete snapshot. Only the worker waits, and the HAL never calls a driver.
#![forbid(unsafe_code)]

use crate::{media::{game::{self, GameDevice, GameState}, game_op, game_output}, session::Session, Hal, HalCmd};
use makepad_lock_free::{triple_buffer, Reader, Writer};
use std::sync::{mpsc::{sync_channel, Receiver, SyncSender}, Arc};
use std::time::{Duration, Instant};

/// The platform force protocol requires a refresh at least this often.
const HOLD: Duration = Duration::from_millis(100);

/// A currently valid target. A positive constant pushes right.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Force {
    pub session: u32,
    pub constant: f32,
    /// The constant on a flight stick's y axis, positive toward the user.
    pub constant_y: f32,
    pub spring: f32,
    pub damper: f32,
}

#[derive(Clone, Copy)]
struct Drive {
    device: u64,
    list: u64,
    until: Instant,
    target: Force,
}

#[derive(Clone, Default)]
struct Requests {
    clients: Arc<Vec<u32>>,
    drives: Vec<Drive>,
}

#[derive(Default)]
struct List {
    revision: u64,
    devices: Vec<GameDevice>,
    packed: Vec<u8>,
}

#[derive(Clone, Default)]
struct Input {
    revision: u64,
    list: Arc<List>,
    // The revision of the last change to each device, parallel to the list.
    states: Vec<(u64, GameState)>,
}

/// Owned by the session table, accessed only under the existing HAL lock.
pub(crate) struct GameHost {
    input: Reader<Input>,
    seen: crate::FastMap<u32, Option<u64>>,
    requests: Requests,
    output: Writer<Requests>,
    wake: SyncSender<()>,
}

/// The single device-thread endpoint. Publish removal before reusing a device
/// identity. On shutdown or loss of a target, release any active effects.
pub struct GameWorker {
    input: Input,
    publish: Writer<Input>,
    requests: Reader<Requests>,
    wake: Receiver<()>,
    signal: Arc<crate::Sig>,
    last_wait: Instant,
}

/// Register once before opening sessions. Move the result to the device thread.
pub fn register() -> GameWorker {
    install(Hal::global())
}

fn install(hal: &Hal) -> GameWorker {
    let (publish, input) = triple_buffer(Input::default());
    let (output, requests) = triple_buffer(Requests::default());
    // The notification carries no payload. A full slot already covers the latest change.
    let (wake, receiver) = sync_channel(1);
    hal.with_world(|world| {
        assert!(world.game_host.is_none(), "an OS game host is already registered");
        world.game_host = Some(Box::new(GameHost {
            input, seen: Default::default(), requests: Requests::default(), output, wake,
        }));
    });
    GameWorker {
        input: Input::default(), publish, requests, wake: receiver,
        signal: hal.sig.clone(), last_wait: Instant::now(),
    }
}

impl GameWorker {
    pub fn enabled(&mut self) -> bool {
        !self.requests.latest().clients.is_empty()
    }

    /// Sleep without polling the bus while no sessions have enabled controllers.
    pub fn wait_enabled(&mut self) {
        while !self.enabled() {
            if self.wake.recv().is_err() { return; }
        }
    }

    /// Wait for a subscription, force change, target expiry or the worker's own deadline.
    pub fn wait(&mut self, timeout: Option<Duration>) {
        let now = Instant::now();
        let expiry = self.requests.latest().drives.iter()
            .filter(|d| d.list == self.input.list.revision && d.until > self.last_wait)
            .map(|d| d.until.saturating_duration_since(now)).min();
        match timeout.into_iter().chain(expiry).min() {
            Some(delay) => { let _ = self.wake.recv_timeout(delay); }
            None => { let _ = self.wake.recv(); }
        }
        self.last_wait = Instant::now();
    }

    /// Supply the complete ordered set, including an initial state for each device.
    /// No change means no copy, wake or event. An empty slice removes all devices.
    pub fn publish(&mut self, devices: &[(GameDevice, GameState)]) {
        let input = &mut self.input;
        let revision = input.revision + 1;
        if !input.list.devices.iter().eq(devices.iter().map(|(d, _)| d)) {
            let devices: Vec<_> = devices.iter().map(|(d, _)| d.clone()).collect();
            let packed = game::pack_devices(&devices);
            input.list = Arc::new(List { revision, devices, packed });
            input.states.clear();
        } else if input.states.iter().map(|(_, s)| s).eq(devices.iter().map(|(_, s)| s)) {
            return;
        }
        for (i, (_, state)) in devices.iter().enumerate() {
            if let Some(slot) = input.states.get_mut(i) {
                if slot.1 != *state { *slot = (revision, state.clone()); }
            } else {
                input.states.push((revision, state.clone()));
            }
        }
        input.revision = revision;
        self.publish.update(|slot| {
            slot.revision = revision;
            slot.list = input.list.clone();
            slot.states.clone_from(&input.states);
        });
        let clients = &self.requests.latest().clients;
        if !clients.is_empty() { self.signal.notify(clients); }
    }

    /// None means release immediately. A changed device list invalidates all old targets.
    pub fn force(&mut self, id: u64) -> Option<Force> {
        let now = Instant::now();
        self.requests.latest().drives.iter()
            .find(|d| d.device == id && d.list == self.input.list.revision && now < d.until)
            .map(|d| d.target)
    }
}

impl Drop for GameWorker {
    fn drop(&mut self) {
        self.publish(&[]);
    }
}

impl GameHost {
    fn notify(&mut self) {
        self.output.update(|slot| {
            slot.clients.clone_from(&self.requests.clients);
            slot.drives.clone_from(&self.requests.drives);
        });
        let _ = self.wake.try_send(());
    }

    pub(crate) fn session_closed(&mut self, sid: u32) {
        if self.seen.remove(&sid).is_some() {
            Arc::make_mut(&mut self.requests.clients).retain(|&id| id != sid);
            self.requests.drives.retain(|d| d.target.session != sid);
            self.notify();
        }
    }

    pub(crate) fn release(&mut self, sid: u32) {
        let before = self.requests.drives.len();
        self.requests.drives.retain(|d| d.target.session != sid);
        if self.requests.drives.len() != before { self.notify(); }
    }

    pub(crate) fn dispatch(&mut self, s: &mut Session, cmd: &HalCmd) {
        let HalCmd::GameOut { id, op, a, b, c, d, data } = *cmd else { return };
        if s.auxiliary || s.closing || !s.attached {
            s.stats.denied += 1;
            return;
        }
        if op == game_op::ENABLE {
            if !self.seen.contains_key(&s.id) {
                self.seen.insert(s.id, None);
                Arc::make_mut(&mut self.requests.clients).push(s.id);
                self.notify();
            }
            return;
        }
        if op != game_op::FORCE {
            s.stats.media_unsupported += 1;
            return;
        }
        if !self.seen.contains_key(&s.id) || s.parent != 0 && !s.focused {
            s.stats.denied += 1;
            return;
        }
        let input = self.input.latest();
        let list = input.list.revision;
        if !self.seen[&s.id].is_some_and(|last| last >= list) {
            s.stale();
            return;
        }
        let Some(at) = input.list.devices.iter().position(|v| v.id == id) else {
            s.stale();
            return;
        };
        let device = &input.list.devices[at];
        let stick = matches!(input.states.get(at), Some((_, GameState::Joystick(_))));
        if device.output != game_output::FORCE {
            s.stats.media_unsupported += 1;
            return;
        }
        let [constant, spring, damper, constant_y] = [a, b, c, d].map(f32::from_bits);
        if !(-1.0..=1.0).contains(&constant) || !(0.0..=1.0).contains(&spring)
            || !(0.0..=1.0).contains(&damper) || !(-1.0..=1.0).contains(&constant_y)
            || !stick && d != 0 || !data.is_empty() {
            s.bad();
            return;
        }
        let now = Instant::now();
        let drives = &mut self.requests.drives;
        drives.retain(|drive| drive.list == list && now < drive.until);
        if drives.iter().any(|d| d.device == id && d.target.session != s.id) {
            s.stats.denied += 1;
            return;
        }
        drives.retain(|d| d.device != id);
        // A stop releases ownership so another session can take over at once.
        if constant != 0.0 || constant_y != 0.0 || spring != 0.0 || damper != 0.0 {
            let target = Force { session: s.id, constant, constant_y, spring, damper };
            drives.push(Drive { device: id, list, until: now + HOLD, target });
        }
        self.notify();
    }

    /// Each pump reads its own latest changes. A stalled session cannot build
    /// up a queue of old positions or consume another session's updates.
    pub(crate) fn deliver(&mut self, s: &mut Session) {
        let Some(seen) = self.seen.get_mut(&s.id) else { return };
        let input = self.input.latest();
        if *seen == Some(input.revision) { return; }
        if seen.is_none_or(|rev| rev < input.list.revision) {
            s.events.game_devices(&input.list.packed);
        }
        for (device, (changed, state)) in input.list.devices.iter().zip(&input.states) {
            if seen.is_none_or(|rev| rev < *changed) {
                s.events.game_input(device.id, &game::pack_state(state));
            }
        }
        *seen = Some(input.revision);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{backend_id, CmdWriter, EventStore, HalEvent, OpenReq};

    const ID: u64 = 0x1_0000_0007;

    fn open(hal: &Hal) -> u32 {
        let session = hal.open(&OpenReq { backend: backend_id::HEADLESS, app_key: 0, flags: 0, dpi_hint: 1.0, parent: 0 }).session;
        assert_ne!(session, 0);
        session
    }

    fn send(hal: &Hal, sid: u32, op: u32, constant: f32) {
        send_xy(hal, sid, op, constant, 0.0);
    }

    fn send_xy(hal: &Hal, sid: u32, op: u32, x: f32, y: f32) {
        let mut w = CmdWriter::new(sid);
        w.game_out(ID, op, x.to_bits(), 0, 0, y.to_bits(), &[]);
        hal.submit(&w.buf());
    }

    fn wheel(output: u8, steering: f32) -> (GameDevice, GameState) {
        let device = GameDevice {
            id: ID, vendor: 1, product: 2, name: "Controller".into(), announce: true, output,
            haptics: Default::default(),
        };
        (device, GameState::Wheel(game::WheelState { steering, ..Default::default() }))
    }

    fn receive(hal: &Hal, sid: u32) -> (Option<Vec<GameDevice>>, Vec<GameState>) {
        let mut events = EventStore::new(sid, 16, 1024);
        let mut list = None;
        let mut states = Vec::new();
        events.pump_events(hal, 0, |_, event, _| match event {
            HalEvent::GameDevices { devices } => {
                assert!(states.is_empty() && list.is_none());
                list = Some(game::read_devices(devices));
            }
            HalEvent::GameInput { device, state } => {
                assert_eq!(device, ID);
                states.push(game::read_state(state).unwrap());
            }
            _ => {}
        });
        (list, states)
    }

    #[test]
    fn game_host_only_enabled_sessions_receive_the_latest_snapshot() {
        let hal = Hal::new();
        let mut worker = install(&hal);
        let (a, b) = (open(&hal), open(&hal));
        assert!(!worker.enabled());
        worker.publish(&[wheel(game_output::NONE, 0.0)]);
        assert_eq!(receive(&hal, a), (None, vec![]));
        send(&hal, a, game_op::ENABLE, 0.0);
        assert!(worker.enabled());
        worker.wait_enabled();
        worker.wait(Some(Duration::ZERO));
        assert!(worker.wake.try_recv().is_err());
        let (device, state) = wheel(game_output::NONE, 0.5);
        worker.publish(&[wheel(game_output::NONE, 0.25)]);
        worker.publish(&[(device.clone(), state.clone())]);
        assert_eq!(receive(&hal, a), (Some(vec![device.clone()]), vec![state.clone()]));
        assert_eq!(receive(&hal, b), (None, vec![]));
        send(&hal, a, game_op::ENABLE, 0.0);
        worker.publish(&[(device.clone(), state.clone())]);
        assert_eq!(receive(&hal, a), (None, vec![]));
        send(&hal, b, game_op::ENABLE, 0.0);
        assert_eq!(receive(&hal, b), (Some(vec![device]), vec![state]));
        send(&hal, a, game_op::FORCE, 0.5);
        assert_eq!(worker.force(ID), None);
        worker.publish(&[wheel(game_output::NONE, 1.0)]);
        for sid in [a, b] {
            assert_eq!(receive(&hal, sid), (None, vec![wheel(game_output::NONE, 1.0).1]));
        }
        worker.publish(&[]);
        assert_eq!(receive(&hal, b), (Some(vec![]), vec![]));
        assert!(hal.close(a));
        assert!(worker.enabled());
        assert!(hal.close(b));
        assert!(!worker.enabled());
    }

    #[test]
    fn game_host_flight_stick_has_128_buttons_and_a_second_force_axis() {
        let hal = Hal::new();
        let mut worker = install(&hal);
        let sid = open(&hal);
        send(&hal, sid, game_op::ENABLE, 0.0);
        // The y axis belongs to a stick: a wheel's target that names it is refused.
        worker.publish(&[wheel(game_output::FORCE, 0.0)]);
        receive(&hal, sid);
        send_xy(&hal, sid, game_op::FORCE, 0.5, 0.5);
        assert_eq!(worker.force(ID), None);
        worker.publish(&[]);

        let stick = GameState::Joystick(game::JoystickState {
            x: -0.5, y: 0.25, twist: 1.0, throttle: 0.75, hat: 3, buttons: 1 << 31, more_buttons: [1, 1 << 15, 1 << 31],
            aux: [0.1, 0.2, 0.3, 0.4, 0.5], force_status: game::force_status::SAFETY_SWITCH,
        });
        worker.publish(&[(wheel(game_output::FORCE, 0.0).0, stick.clone())]);
        assert_eq!(receive(&hal, sid).1, [stick]);
        send_xy(&hal, sid, game_op::FORCE, 0.0, -0.5);
        assert_eq!(worker.force(ID).unwrap().constant_y, -0.5);
        for bad in [f32::NAN, 1.5] {
            send_xy(&hal, sid, game_op::FORCE, 0.0, bad);
            assert_eq!(worker.force(ID).unwrap().constant_y, -0.5);
        }
        send_xy(&hal, sid, game_op::FORCE, 0.0, 0.0);
        assert_eq!(worker.force(ID), None);
    }

    #[test]
    fn game_host_releases_a_child_on_focus_loss() {
        let hal = Hal::new();
        let mut worker = install(&hal);
        let parent = open(&hal);
        let child = hal.with_world(|world| world.open_session(1, parent, false, 1.0));
        worker.publish(&[wheel(game_output::FORCE, 0.0)]);
        send(&hal, child, game_op::ENABLE, 0.0);
        receive(&hal, child);
        send(&hal, child, game_op::FORCE, 0.5);
        assert_eq!(worker.force(ID), None);
        hal.with_world(|world| world.focus_child(parent, child));
        send(&hal, child, game_op::FORCE, 0.5);
        assert_eq!(worker.force(ID).unwrap().session, child);
        worker.wait(Some(Duration::ZERO));
        hal.with_world(|world| world.focus_child(parent, 0));
        assert!(worker.wake.try_recv().is_ok(), "release wakes the device worker");
        assert_eq!(worker.force(ID), None);
        assert!(hal.close(parent));
        assert!(!worker.enabled(), "closing a parent disconnects its children");
    }

    #[test]
    fn game_host_force_ownership_expiry_and_unplug() {
        let hal = Hal::new();
        let mut worker = install(&hal);
        let (a, b) = (open(&hal), open(&hal));
        worker.publish(&[wheel(game_output::FORCE, 0.0)]);
        send(&hal, a, game_op::FORCE, 0.5);
        assert_eq!(worker.force(ID), None);
        for sid in [a, b] {
            send(&hal, sid, game_op::ENABLE, 0.0);
            receive(&hal, sid);
        }
        send(&hal, a, game_op::FORCE, f32::NAN);
        assert_eq!(worker.force(ID), None);
        send(&hal, a, game_op::FORCE, 0.5);
        send(&hal, b, game_op::FORCE, -1.0);
        assert_eq!(worker.force(ID), Some(Force { session: a, constant: 0.5, constant_y: 0.0, spring: 0.0, damper: 0.0 }));
        hal.with_world(|world| {
            let host = world.game_host.as_mut().unwrap();
            host.requests.drives[0].until = Instant::now();
            host.notify();
        });
        assert_eq!(worker.force(ID), None);
        send(&hal, b, game_op::FORCE, -1.0);
        assert_eq!(worker.force(ID).unwrap().session, b);
        assert!(hal.close(b));
        assert_eq!(worker.force(ID), None);
        send(&hal, a, game_op::FORCE, 1.0);
        assert_eq!(worker.force(ID).unwrap().session, a);
        worker.publish(&[]);
        worker.publish(&[wheel(game_output::FORCE, 0.0)]);
        assert_eq!(worker.force(ID), None);
        send(&hal, a, game_op::FORCE, 0.5);
        assert_eq!(worker.force(ID), None);
        receive(&hal, a);
        send(&hal, a, game_op::FORCE, 0.5);
        assert_eq!(worker.force(ID).unwrap().constant, 0.5);
        send(&hal, a, game_op::FORCE, 0.0);
        assert_eq!(worker.force(ID), None);
    }
}
