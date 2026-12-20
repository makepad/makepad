//! MakepadOS's window manager, in pure Rust with no dependencies.
//!
//! - `font8x16`: the console's 8x16 ASCII font and a clipped text painter;
//! - `surface`: the C-ABI types shared with the image's surface host (`WmRect`,
//!   `WmSurfaceDesc`, `WmInputEvent`, `WmFrameSnapshot`), window geometry and clipped
//!   `0x00RRGGBB` fills and blits;
//! - `input`: evdev events (`EvdevEvent`, as virtio-input carries them) to `WmInputEvent`s with
//!   Makepad `KeyCode` ordinals, pointer scaling and modifier tracking;
//! - `compositor`: the `Compositor` state machine (top bar, auto-tiling, focus, `Alt+Tab`,
//!   titlebar drag, damage-rect composition into a cursor-free frame, the cursor overlay).
//!
//! On the device the same files are compiled by the resident JIT from the store as the
//! `makepad_wm` domain (`domain/main.rs` is that crate's root); `font8x16`, `surface` and `input`
//! also travel with the `makepados_host_api` crate the apps see. On a host they are this
//! library, tested here.
#![forbid(unsafe_code)]
#![cfg_attr(all(feature = "no_std", not(test)), no_std)]

#[cfg(all(feature = "no_std", not(test)))]
extern crate alloc;

pub mod clipboard;
pub mod clipboard_vsock;
pub mod compositor;
pub mod crash_screen;
pub mod font8x16;
pub mod ime;
pub mod input;
pub mod sdf_font;
use makepad_os_abi::wm as input_abi;
pub mod surface;

pub use compositor::Compositor;
pub use surface::{WmFrameSnapshot, WmInputEvent, WmRect, WmSurfaceDesc};
