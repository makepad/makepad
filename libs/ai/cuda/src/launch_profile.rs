//! Opt-in per-launch timing: event pairs recorded around kernel launches while a step
//! is captured into a CUDA graph, read after one instrumented replay.
//!
//! One profile per thread. [`begin`] arms it on a stream, [`capture_start`] and
//! [`capture_stop`] bracket the captured step, each [`Guard`] brackets exactly one
//! launch, and [`end`] turns the events of the replay into microseconds for [`read`].
//! Rows and columns describe the operation, not its grid.
//!
//! - The events are recorded as external nodes, so they survive capture as timestamps
//!   readable after the replay. Around launches that are not captured they also time
//!   any host or driver stall between the two submissions.
//! - The first error sticks and is what every later call returns.
//! - While no profile is active a [`Guard`] costs one thread-local read.

use crate::driver::cudaError_t;
use crate::driver_rt::enter;
use crate::ptx_driver::{CUevent, CUresult, CUstream, DriverApi, CUDA_SUCCESS_DRV, CU_EVENT_RECORD_EXTERNAL};
use std::cell::{Cell, RefCell};
use std::ffi::CStr;
use std::ptr::null_mut;

/// `cudaErrorInvalidValue`.
const INVALID_VALUE: cudaError_t = 1;
/// `cudaErrorMemoryAllocation`.
const MEMORY_ALLOCATION: cudaError_t = 2;

/// One timed launch.
#[derive(Clone, Copy, Debug)]
pub struct KernelTiming {
    pub name: &'static CStr,
    pub rows: u32,
    pub cols: u32,
    pub microseconds: f64,
}

struct Slot {
    start: CUevent,
    stop: CUevent,
    timing: KernelTiming,
}

struct Profile {
    slots: Vec<Slot>,
    used: usize,
    step: [CUevent; 2],
    stream: CUstream,
    error: CUresult,
}

thread_local! {
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    static PROFILE: RefCell<Profile> = const {
        RefCell::new(Profile { slots: Vec::new(), used: 0, step: [null_mut(); 2], stream: null_mut(), error: CUDA_SUCCESS_DRV })
    };
}

impl Profile {
    fn remember(&mut self, status: CUresult) {
        if self.error == CUDA_SUCCESS_DRV {
            self.error = status;
        }
    }

    fn event(&mut self, api: &DriverApi) -> CUevent {
        let mut event = null_mut();
        self.remember(unsafe { (api.event_create)(&mut event, 0) });
        event
    }

    fn record(&mut self, api: &DriverApi, event: CUevent) {
        self.remember(unsafe { (api.event_record_flags)(event, self.stream, CU_EVENT_RECORD_EXTERNAL) });
    }

    /// Event pairs up to `count` slots; false (and the error kept) when storage or an
    /// event cannot be had.
    fn grow(&mut self, api: &DriverApi, count: usize) -> bool {
        if self.slots.try_reserve(count.saturating_sub(self.slots.len())).is_err() {
            self.remember(MEMORY_ALLOCATION);
            return false;
        }
        while self.slots.len() < count {
            let (start, stop) = (self.event(api), self.event(api));
            self.slots.push(Slot { start, stop, timing: KernelTiming { name: c"", rows: 0, cols: 0, microseconds: 0.0 } });
            if self.error != CUDA_SUCCESS_DRV {
                return false;
            }
        }
        true
    }

    fn clear(&mut self) {
        let events = self.slots.drain(..).flat_map(|slot| [slot.start, slot.stop]).chain(self.step);
        let events: Vec<CUevent> = events.filter(|event| !event.is_null()).collect();
        if !events.is_empty() {
            if let Ok(api) = enter() {
                for event in events {
                    unsafe { (api.event_destroy)(event) };
                }
            }
        }
        self.step = [null_mut(); 2];
        self.used = 0;
    }
}

/// Whether this thread has a profile armed.
#[inline]
pub fn is_active() -> bool {
    ACTIVE.get()
}

/// Disarms the profile and destroys its events.
pub fn clear() {
    ACTIVE.set(false);
    PROFILE.with_borrow_mut(Profile::clear);
}

/// Arms a profile on `stream`. `reserve` is an allocation hint, never a launch limit:
/// event creation stays out of the measured replay, and launches past it grow the
/// storage. 1 when a profile is already active.
pub fn begin(reserve: u32, stream: CUstream) -> cudaError_t {
    if is_active() {
        return INVALID_VALUE;
    }
    clear();
    let api = match enter() {
        Ok(api) => api,
        Err(status) => return status,
    };
    PROFILE.with_borrow_mut(|profile| {
        profile.error = CUDA_SUCCESS_DRV;
        profile.stream = stream;
        if !profile.grow(api, reserve as usize) {
            return profile.error;
        }
        profile.step = [profile.event(api), profile.event(api)];
        profile.remember(unsafe { (api.sync)(stream) });
        ACTIVE.set(profile.error == CUDA_SUCCESS_DRV);
        profile.error
    })
}

fn record_step(index: usize) -> cudaError_t {
    if !is_active() {
        return INVALID_VALUE;
    }
    let api = match enter() {
        Ok(api) => api,
        Err(status) => return status,
    };
    PROFILE.with_borrow_mut(|profile| {
        profile.record(api, profile.step[index]);
        profile.error
    })
}

/// Marks the start of the captured step, inside the capture.
pub fn capture_start() -> cudaError_t {
    record_step(0)
}

/// Marks the end of the captured step, inside the capture.
pub fn capture_stop() -> cudaError_t {
    record_step(1)
}

/// Ends the profile after its replay: the step's span in microseconds, the number of
/// timed launches, and each launch's time ready for [`read`].
pub fn end(span_us: &mut f64, count: &mut usize) -> cudaError_t {
    if !is_active() {
        return INVALID_VALUE;
    }
    ACTIVE.set(false);
    let api = match enter() {
        Ok(api) => api,
        Err(status) => return status,
    };
    PROFILE.with_borrow_mut(|profile| {
        profile.remember(unsafe { (api.event_sync)(profile.step[1]) });
        if profile.error != CUDA_SUCCESS_DRV {
            return profile.error;
        }
        let mut ms = 0.0f32;
        profile.remember(unsafe { (api.event_elapsed)(&mut ms, profile.step[0], profile.step[1]) });
        *span_us = f64::from(ms) * 1000.0;
        *count = profile.used;
        for index in 0..profile.used {
            let (start, stop) = (profile.slots[index].start, profile.slots[index].stop);
            profile.remember(unsafe { (api.event_elapsed)(&mut ms, start, stop) });
            profile.slots[index].timing.microseconds = f64::from(ms) * 1000.0;
        }
        profile.error
    })
}

/// Launch `index` of the profile [`end`] closed; 1 while a profile is active or past
/// its count.
pub fn read(index: usize) -> Result<KernelTiming, cudaError_t> {
    if is_active() {
        return Err(INVALID_VALUE);
    }
    PROFILE.with_borrow(|profile| {
        if index < profile.used {
            Ok(profile.slots[index].timing)
        } else {
            Err(INVALID_VALUE)
        }
    })
}

/// The slot of a launch that starts now on `stream`; none for a launch on another
/// stream (remembered as error 1), after an error, or when storage cannot grow.
fn start(name: &'static CStr, stream: CUstream, rows: u32, cols: u32) -> Option<usize> {
    let api = enter().ok()?;
    PROFILE.with_borrow_mut(|profile| {
        if stream != profile.stream {
            profile.remember(INVALID_VALUE);
            return None;
        }
        if profile.error != CUDA_SUCCESS_DRV {
            return None;
        }
        if profile.used == profile.slots.len() && !profile.grow(api, (profile.used * 2).max(1)) {
            return None;
        }
        let slot = profile.used;
        profile.used += 1;
        profile.slots[slot].timing = KernelTiming { name, rows, cols, microseconds: 0.0 };
        profile.record(api, profile.slots[slot].start);
        Some(slot)
    })
}

fn stop(slot: usize) {
    if let Ok(api) = enter() {
        PROFILE.with_borrow_mut(|profile| {
            // A profile cleared under a live guard has no such slot any more.
            if let Some(event) = profile.slots.get(slot).map(|slot| slot.stop) {
                profile.record(api, event);
            }
        });
    }
}

/// Times the one launch made while it lives, when this thread has a profile armed.
pub struct Guard(Option<usize>);

impl Guard {
    #[inline]
    pub fn start(name: &'static CStr, stream: CUstream, rows: u32, cols: u32) -> Self {
        Self(if is_active() { start(name, stream, rows, cols) } else { None })
    }
}

impl Drop for Guard {
    #[inline]
    fn drop(&mut self) {
        if let Some(slot) = self.0 {
            stop(slot);
        }
    }
}
