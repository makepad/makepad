//! Resident USB game input. The USB worker owns the device handles and all
//! synchronous PAL transfers, including discovery and descriptor reads.
#![forbid(unsafe_code)]

use crate::usb_bridge::{usb_devices, wait_topology, PalUsbCap};
use makepad_hal::{
    game_host::{self, GameWorker},
    media::{game::{force_status, GameDevice, GameState, JoystickState, WheelState}, game_output},
};
use makepad_os_core::drv::UsbError;
use std::time::{Duration, Instant};
use usb_hid::{fanatec, moza_ab9::{self, AuxAxis, FfbCommand, FlightStick, FlightStickState}};

// How often a controller that did not open is tried again, a second one is looked
// for beside the first, and a kernel that does not tell of new devices is asked.
// Wheel and stick input have a 1 ms interrupt interval.
const DISCOVERY: Duration = Duration::from_millis(500);
const INPUT: Duration = Duration::from_millis(1);

pub(super) fn init() {
    let worker = game_host::register();
    // The x86 live driver image has no window to subscribe on its behalf.
    #[cfg(all(feature = "selftest", target_arch = "x86_64"))]
    let calibrate = std::path::Path::new(crate::driver_mgr::LIVE_MARKER).exists();
    #[cfg(not(all(feature = "selftest", target_arch = "x86_64")))]
    let calibrate = false;
    if let Err(e) = std::thread::Builder::new().name("usb-game".into()).spawn(move || run(worker, calibrate)) {
        eprintln!("usb-game: cannot start controller input: {e}");
    }
}

enum Driver {
    Wheel(fanatec::Wheel),
    Stick(FlightStick),
}

struct Connection {
    cap: PalUsbCap,
    driver: Driver,
    #[cfg(feature = "selftest")]
    previous: Option<fanatec::PedalAxes>,
}

// However the worker lets go of a base (unplugged, failed, no session left), its motors stop.
impl Drop for Connection {
    fn drop(&mut self) {
        if let Driver::Stick(stick) = &mut self.driver {
            match stick.shutdown(&mut self.cap) {
                Ok(()) | Err(UsbError::Disconnected) => {}
                Err(e) => eprintln!("usb-game: cannot stop the flight stick's motors: {e}"),
            }
        }
    }
}

/// The platform's stick state. A lever rests at its high end, so pushed forward is 1.
fn joystick(stick: &FlightStick, s: &FlightStickState) -> JoystickState {
    let lever = if stick.has_aux(AuxAxis::Slider) {
        Some(AuxAxis::Slider)
    } else {
        Some(AuxAxis::Z).filter(|&z| stick.has_aux(z))
    };
    let p = s.pid_state;
    let flags = [
        (p.actuators_enabled, force_status::ACTUATORS_ENABLED),
        (p.safety_switch, force_status::SAFETY_SWITCH),
        (p.actuator_power, force_status::ACTUATOR_POWER),
        (p.actuator_override, force_status::OVERRIDE_SWITCH),
        (p.paused, force_status::PAUSED),
        (p.effect_playing, force_status::EFFECT_PLAYING),
    ];
    JoystickState {
        x: s.roll,
        y: s.pitch,
        twist: s.twist_z,
        throttle: lever.map_or(0.0, |axis| (1.0 - s.aux[axis as usize]) / 2.0),
        hat: if s.hat == moza_ab9::HAT_CENTERED { 0xf } else { s.hat },
        buttons: s.buttons_lo as u32,
        more_buttons: [(s.buttons_lo >> 32) as u32, s.buttons_hi as u32, (s.buttons_hi >> 32) as u32],
        aux: s.aux,
        force_status: flags.iter().filter(|(on, _)| *on).fold(0, |all, (_, bit)| all | bit),
    }
}

#[cfg(feature = "selftest")]
fn calibrate(previous: &mut Option<fanatec::PedalAxes>, id: u64, sample: fanatec::WheelState) {
    let p = sample.pedal_axes;
    if let Some(last) = previous.replace(p) {
        for (name, old, new) in [("Y", last.y, p.y), ("Z", last.z, p.z), ("Rz", last.rz, p.rz)] {
            if (old >= 0.5) != (new >= 0.5) {
                println!("usb-game: wheel {id} {name} crossed midpoint to {new:.3}");
            }
        }
    } else {
        println!("usb-game: wheel {id} initial input {sample:?}");
    }
}

// Keep the HAL's ordered snapshot alongside the matching handles. Only
// attachment allocates names. Polling edits the state in place.
#[derive(Default)]
struct Controllers {
    connections: Vec<Connection>,
    snapshot: Vec<(GameDevice, GameState)>,
}

impl Controllers {
    /// False when a controller is there that did not open.
    fn discover(&mut self) -> bool {
        let mut complete = true;
        for dev in usb_devices() {
            let is_stick = moza_ab9::supports(dev.vendor, dev.product);
            let is_wheel = dev.interfaces == 1 && fanatec::supports(dev.vendor, dev.product);
            if dev.bound != 0 || !is_stick && !is_wheel {
                continue;
            }
            let kind = if is_stick { "flight stick" } else { "wheel" };
            // PAL ids are retired at unplug, even if a new device takes the same port.
            let id = u64::from(dev.dev_id);
            if self.snapshot.iter().any(|(d, _)| d.id == id) {
                continue;
            }
            let mut cap = match PalUsbCap::open(dev.dev_id) {
                Ok(cap) => cap,
                Err(e) => {
                    eprintln!("usb-game: cannot open {kind} {id}: {e}");
                    complete = false;
                    continue;
                }
            };
            let attached = if is_stick {
                FlightStick::attach(&mut cap).map(Driver::Stick)
            } else {
                fanatec::Wheel::attach(&mut cap).map(Driver::Wheel)
            };
            let mut driver = match attached {
                Ok(driver) => driver,
                Err(e) => {
                    eprintln!("usb-game: cannot attach {kind} {id}: {e}");
                    complete = false;
                    continue;
                }
            };
            let (name, state, force) = match &mut driver {
                Driver::Wheel(wheel) => {
                    // Match the Apple HAL's three raw slots in HID usage order. The
                    // game's pedal calibration assigns them to physical controls.
                    wheel.set_pedal_map(fanatec::PedalMap {
                        throttle: fanatec::PedalAxis::Y,
                        brake: fanatec::PedalAxis::Z,
                        clutch: fanatec::PedalAxis::Rz,
                    });
                    ("Fanatec Wheel", GameState::Wheel(WheelState::default()), false)
                }
                Driver::Stick(stick) => {
                    if let Some(e) = stick.force_error() {
                        eprintln!("usb-game: no force feedback on flight stick {id}: {e:?}");
                    }
                    let state = joystick(stick, &FlightStickState::default());
                    ("MOZA AB9 Flight Base", GameState::Joystick(state), stick.supports_force())
                }
            };
            let device = GameDevice {
                id,
                name: name.into(),
                announce: true,
                haptics: Default::default(),
                vendor: u32::from(dev.vendor),
                product: u32::from(dev.product),
                output: if force { game_output::FORCE } else { game_output::NONE },
            };
            self.connections.push(Connection {
                cap,
                driver,
                #[cfg(feature = "selftest")]
                previous: None,
            });
            self.snapshot.push((device, state));
            let output = if force { "force feedback" } else { "input only" };
            println!("usb-game: {kind} {id} attached {:04x}:{:04x} ({output})", dev.vendor, dev.product);
        }
        complete
    }

    fn poll(&mut self, now_ms: u64) -> bool {
        let mut changed = false;
        for i in (0..self.connections.len()).rev() {
            let connection = &mut self.connections[i];
            let (device, state) = &mut self.snapshot[i];
            let polled = match &mut connection.driver {
                Driver::Wheel(wheel) => wheel.poll(&mut connection.cap, now_ms).map(|sample| sample.map(|sample| {
                    #[cfg(feature = "selftest")]
                    calibrate(&mut connection.previous, device.id, sample);
                    GameState::Wheel(WheelState {
                        steering: sample.steering,
                        throttle: sample.throttle,
                        brake: sample.brake,
                        clutch: sample.clutch,
                        steer_force: sample.steer_force,
                        buttons: sample.buttons,
                    })
                })),
                Driver::Stick(stick) => stick.poll(&mut connection.cap, now_ms)
                    .map(|sample| sample.map(|sample| GameState::Joystick(joystick(stick, &sample)))),
            };
            match polled {
                Ok(Some(next)) => {
                    if *state != next {
                        *state = next;
                        changed = true;
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    if e != UsbError::Disconnected {
                        eprintln!("usb-game: {} {} failed: {e}", device.name, device.id);
                    }
                    self.connections.remove(i);
                    self.snapshot.remove(i);
                    changed = true;
                }
            }
        }
        changed
    }

    /// Passes each stick the force its session holds, or none: that stops a running one. True
    /// when a stick failed and left the list.
    fn drive(&mut self, worker: &mut GameWorker, now_ms: u64) -> bool {
        let count = self.connections.len();
        for i in (0..count).rev() {
            let Connection { cap, driver: Driver::Stick(stick), .. } = &mut self.connections[i] else { continue };
            if !stick.supports_force() {
                continue;
            }
            let device = &self.snapshot[i].0;
            let command = worker.force(device.id).map_or(FfbCommand::default(), |f| FfbCommand {
                roll: f.constant,
                pitch: f.constant_y,
                spring: f.spring,
                damper: f.damper,
            });
            if let Err(e) = stick.command(cap, command, now_ms) {
                if e != UsbError::Disconnected {
                    eprintln!("usb-game: {} {} force failed: {e}", device.name, device.id);
                }
                self.connections.remove(i);
                self.snapshot.remove(i);
            }
        }
        self.connections.len() != count
    }
}

fn run(mut worker: GameWorker, calibrate: bool) {
    let origin = Instant::now();
    if calibrate {
        println!("usb-game: live driver calibration subscribed (input only)");
    }
    loop {
        if !calibrate {
            worker.wait_enabled();
        }
        let mut controllers = Controllers::default();
        let mut discover_at = Instant::now();
        // The devices the last complete discovery saw; none yet.
        let mut known = None;
        while calibrate || worker.enabled() {
            let now = Instant::now();
            let count = controllers.connections.len();
            if now >= discover_at {
                let devices = wait_topology(0, 0);
                if devices.is_none() || known != devices {
                    let complete = controllers.discover();
                    known = devices.filter(|_| complete);
                }
                discover_at = Instant::now() + DISCOVERY;
            }
            let now_ms = origin.elapsed().as_millis() as u64;
            if controllers.poll(now_ms) || controllers.connections.len() != count {
                worker.publish(&controllers.snapshot);
            }
            if controllers.drive(&mut worker, now_ms) {
                worker.publish(&controllers.snapshot);
            }
            if controllers.connections.len() < count {
                // A controller that failed may still be there.
                known = None;
            }
            if controllers.connections.is_empty() {
                if let Some(seen) = known {
                    // Only a new device gives this thread work. A session that unsubscribes
                    // meanwhile has nothing published to it.
                    wait_topology(seen, u32::MAX);
                    discover_at = Instant::now();
                    continue;
                }
            }
            let next = if controllers.connections.is_empty() { discover_at } else { now + INPUT };
            if let Some(timeout) = next.checked_duration_since(Instant::now()) {
                worker.wait(Some(timeout));
            }
        }
        worker.publish(&[]);
    }
}
