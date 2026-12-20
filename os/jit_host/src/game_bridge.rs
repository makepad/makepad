//! Resident USB game input. The USB worker owns the device handles and all
//! synchronous PAL transfers, including discovery and descriptor reads.
#![forbid(unsafe_code)]

use crate::usb_bridge::{usb_devices, PalUsbCap};
use makepad_hal::{
    game_host::{self, GameWorker},
    media::{game::{GameDevice, GameState, WheelState}, game_output},
};
use makepad_os_core::drv::UsbError;
use std::time::{Duration, Instant};
use usb_hid::fanatec;

// The PAL has a device list but no hotplug notification. Check it only
// while subscribed. Wheel input has a 1 ms interrupt interval.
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

struct Connection {
    cap: PalUsbCap,
    wheel: fanatec::Wheel,
    #[cfg(feature = "selftest")]
    previous: Option<fanatec::PedalAxes>,
}

impl Connection {
    #[cfg(feature = "selftest")]
    fn calibrate(&mut self, id: u64, sample: fanatec::WheelState) {
        let p = sample.pedal_axes;
        if let Some(last) = self.previous.replace(p) {
            for (name, old, new) in [("Y", last.y, p.y), ("Z", last.z, p.z), ("Rz", last.rz, p.rz)] {
                if (old >= 0.5) != (new >= 0.5) {
                    println!("usb-game: wheel {id} {name} crossed midpoint to {new:.3}");
                }
            }
        } else {
            println!("usb-game: wheel {id} initial input {sample:?}");
        }
    }
}

// Keep the HAL's ordered snapshot alongside the matching handles. Only
// attachment allocates names. Polling edits the state in place.
#[derive(Default)]
struct Wheels {
    connections: Vec<Connection>,
    snapshot: Vec<(GameDevice, GameState)>,
}

impl Wheels {
    fn discover(&mut self) {
        for dev in usb_devices() {
            if dev.bound != 0 || dev.interfaces != 1 || !fanatec::supports(dev.vendor, dev.product) {
                continue;
            }
            // PAL ids are retired at unplug, even if a new device takes the same port.
            let id = u64::from(dev.dev_id);
            if self.snapshot.iter().any(|(d, _)| d.id == id) {
                continue;
            }
            let mut cap = match PalUsbCap::open(dev.dev_id) {
                Ok(cap) => cap,
                Err(e) => {
                    eprintln!("usb-game: cannot open wheel {id}: {e}");
                    continue;
                }
            };
            let mut wheel = match fanatec::Wheel::attach(&mut cap) {
                Ok(wheel) => wheel,
                Err(e) => {
                    eprintln!("usb-game: cannot attach wheel {id}: {e}");
                    continue;
                }
            };
            // Match the Apple HAL's three raw slots in HID usage order. The
            // game's pedal calibration assigns them to physical controls.
            wheel.set_pedal_map(fanatec::PedalMap {
                throttle: fanatec::PedalAxis::Y,
                brake: fanatec::PedalAxis::Z,
                clutch: fanatec::PedalAxis::Rz,
            });
            let device = GameDevice {
                id,
                name: "Fanatec Wheel".into(),
                announce: true,
                haptics: Default::default(),
                vendor: u32::from(dev.vendor),
                product: u32::from(dev.product),
                output: game_output::NONE,
            };
            self.connections.push(Connection {
                cap,
                wheel,
                #[cfg(feature = "selftest")]
                previous: None,
            });
            self.snapshot.push((device, GameState::Wheel(WheelState::default())));
            println!("usb-game: wheel {id} attached {:04x}:{:04x} (input only)", dev.vendor, dev.product);
        }
    }

    fn poll(&mut self, now_ms: u64) -> bool {
        let mut changed = false;
        for i in (0..self.connections.len()).rev() {
            let connection = &mut self.connections[i];
            let (device, state) = &mut self.snapshot[i];
            match connection.wheel.poll(&mut connection.cap, now_ms) {
                Ok(Some(sample)) => {
                    #[cfg(feature = "selftest")]
                    connection.calibrate(device.id, sample);
                    let next = GameState::Wheel(WheelState {
                        steering: sample.steering,
                        throttle: sample.throttle,
                        brake: sample.brake,
                        clutch: sample.clutch,
                        steer_force: sample.steer_force,
                        buttons: sample.buttons,
                    });
                    if *state != next {
                        *state = next;
                        changed = true;
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    if e != UsbError::Disconnected {
                        eprintln!("usb-game: wheel {} input failed: {e}", device.id);
                    }
                    self.connections.remove(i);
                    self.snapshot.remove(i);
                    changed = true;
                }
            }
        }
        changed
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
        let mut wheels = Wheels::default();
        let mut discover_at = Instant::now();
        while calibrate || worker.enabled() {
            let now = Instant::now();
            let count = wheels.connections.len();
            if now >= discover_at {
                wheels.discover();
                discover_at = Instant::now() + DISCOVERY;
            }
            if wheels.poll(origin.elapsed().as_millis() as u64) || wheels.connections.len() != count {
                worker.publish(&wheels.snapshot);
            }
            let next = if wheels.connections.is_empty() { discover_at } else { now + INPUT };
            if let Some(timeout) = next.checked_duration_since(Instant::now()) {
                worker.wait(Some(timeout));
            }
        }
        worker.publish(&[]);
    }
}
