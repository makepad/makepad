//! The MicroDuck's runtime, from the USB cable to the servos, on two cores.
//!
//! - [`IoCore`], core 0: `DuckLinkV2` datagrams to and from whoever drives the duck, sound,
//!   pictures and a serial console.
//! - [`MotionCore`], core 1: the button, the temperature, the body IMU and the 50 Hz controller. It
//!   alone touches the servo bus, and it can stop the duck whether or not the other core lives. A
//!   quarter of a second without a drive command ends a walk, and the duck stands on.
//! - [`Bridge`]: atomics between them. Neither side can make the other wait, and a stop overtakes
//!   every command before it.
//! - [`face_reflex`]: the head turns by itself to whoever speaks. A third thread, which may be slow, looks at the
//!   camera's pictures. Any command that moves the duck takes the head back.
//!
//! The board gives the devices through the traits here and calls both cores' ends. What nobody has
//! proven on the robot is an absence, not a guess: no servo map means no motion core,
//! [`NoBodyImu`] means that it holds its pose and never balances, [`NoAudio`], [`NoCamera`] and
//! [`NoH264`] are answered with a refusal.
//!
//! DOD budget:
//! - Layout: flat words and fixed buffers. The state crosses as the very bytes that go on the wire.
//! - Alloc/lock: none once it runs. Only reading the face network's file allocates, on the thread that looks.
//! - Reuse: `net_proto` for frames, `duck_ctl::wire` for messages, `core::handoff` between cores.
//! - Forbid: copies of a picture, waits, queues that can keep a stop back.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod bridge;
pub mod console;
pub mod face_reflex;
pub mod fragment;
pub mod io;
pub mod media;
pub mod policy_loader;
pub mod runtime;
pub mod usb_net;

pub use bridge::{Bridge, Eyes, IoEnd, MotionEnd, Snapshot, Stopper};
pub use console::ConsolePort;
pub use face_reflex::{FaceFinder, FrameTap, MicTap, Network, Nv12, Watcher};
pub use io::{IoCore, IoCounters};
pub use media::{AudioStream, CameraStream, H264Meta, H264Stream, NoAudio, NoCamera, NoH264, RingAudio};
pub use policy_loader::{BlockReader, Extent, FileSlice, LoadError, PolicyStore};
pub use runtime::{BodyImu, BodyImuOn, MotionBoard, MotionCore, NoBodyImu, Senses};
pub use usb_net::{DuckTransport, EthernetPort, NetConfig, NetCounters, Reconnect, UdpLink, UdpPort, DATAGRAM};
