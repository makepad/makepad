//! With `MAKEPAD_MUTE` the process makes no sound. Its outputs open no device.
//! Their callbacks run on a paced clock, so taps used by recordings and shares
//! still hear the app. Video players start muted. Hiding windows does not mute audio.

/// Whether this process was launched with sound muted.
pub fn process_muted() -> bool {
    #[cfg(not(target_arch = "wasm32"))]
    {
        static MUTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *MUTED.get_or_init(|| muted_in(|name| std::env::var_os(name)))
    }
    #[cfg(target_arch = "wasm32")]
    {
        false
    }
}

#[cfg(any(test, not(target_arch = "wasm32")))]
fn muted_in(env: impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    env("MAKEPAD_MUTE").is_some_and(|v| !v.is_empty() && v != "0")
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use paced::{install, select, stop};

#[cfg(not(target_arch = "wasm32"))]
mod paced {
    use crate::audio::{AudioBuffer, AudioDeviceId, AudioInfo, AudioOutputFn, MAX_AUDIO_DEVICE_INDEX};
    use crate::live_id::LiveId;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::thread;
    use std::time::{Duration, Instant};

    // Only inputs take options. Apps cannot request an output rate or block size.
    const RATE: u32 = 48_000;
    const FRAMES: usize = 512;
    const NS_PER_SECOND: u64 = 1_000_000_000;

    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum Pace {
        Sleep(u64),
        Run,
        Resync,
    }

    fn due_ns(origin_ns: u64, frames_done: u64) -> u128 {
        u128::from(origin_ns) + u128::from(frames_done) * u128::from(NS_PER_SECOND) / u128::from(RATE)
    }

    pub(super) fn pace(origin_ns: u64, frames_done: u64, now_ns: u64) -> Pace {
        let due = due_ns(origin_ns, frames_done);
        let now = u128::from(now_ns);
        if now < due {
            Pace::Sleep((due - now).min(u128::from(u64::MAX)) as u64)
        } else if now - due > u128::from(NS_PER_SECOND) {
            Pace::Resync
        } else {
            Pace::Run
        }
    }

    #[derive(Default)]
    struct Paced {
        incoming: AtomicPtr<AudioOutputFn>,
        outgoing: AtomicPtr<AudioOutputFn>,
        device: AtomicU64,
        selected: AtomicBool,
        stop: AtomicBool,
        thread: OnceLock<thread::Thread>,
        handle: Mutex<Option<thread::JoinHandle<()>>>,
    }

    static OUTPUTS: [OnceLock<Arc<Paced>>; MAX_AUDIO_DEVICE_INDEX] =
        [const { OnceLock::new() }; MAX_AUDIO_DEVICE_INDEX];
    static STOPPED: AtomicBool = AtomicBool::new(false);

    // A slot owns the outer box (a thin pointer to the boxed callback). Only
    // the thread that swaps the pointer out may access or destroy that box.
    fn exchange(slot: &AtomicPtr<AudioOutputFn>, new: Option<Box<AudioOutputFn>>) -> Option<Box<AudioOutputFn>> {
        let old = slot.swap(new.map_or(ptr::null_mut(), Box::into_raw), Ordering::AcqRel);
        if old.is_null() {
            None
        } else {
            // SAFETY: every non-null pointer came from into_raw above, and this swap took ownership.
            Some(unsafe { Box::from_raw(old) })
        }
    }

    impl Paced {
        fn start(index: usize) -> Arc<Self> {
            let output = Arc::new(Self::default());
            let worker = output.clone();
            let handle = thread::Builder::new()
                .name(format!("makepad-muted-output-{index}"))
                .spawn(move || worker.run(index))
                .expect("start the muted audio output clock");
            output.thread.set(handle.thread().clone()).expect("first thread for this output");
            *output.handle.lock().unwrap() = Some(handle);
            output
        }

        fn wake(&self) {
            self.thread.get().expect("the output thread is installed before use").unpark();
        }

        fn stop(&self) {
            self.stop.store(true, Ordering::Release);
            self.wake();
            if let Some(handle) = self.handle.lock().unwrap().take() {
                let _ = handle.join();
            }
            drop(exchange(&self.incoming, None));
            drop(exchange(&self.outgoing, None));
        }

        fn run(&self, index: usize) {
            let mut buffer = AudioBuffer::new_with_size(FRAMES, 2);
            let mut current: Option<Box<AudioOutputFn>> = None;
            let clock = Instant::now();
            let mut origin_ns = 0;
            let mut frames_done = 0;
            let mut restart = true;
            let mut first_block = true;
            let mut reported_replacement = false;
            let mut reported_stall = false;
            let mut reported_panic = false;
            loop {
                if self.stop.load(Ordering::Acquire) {
                    return;
                }
                if let Some(new) = exchange(&self.incoming, None) {
                    if let Some(old) = current.replace(new) {
                        if exchange(&self.outgoing, Some(old)).is_some() && !reported_replacement {
                            reported_replacement = true;
                            crate::warning!("audio output {index}: a second replacement freed a callback on the paced thread");
                        }
                    }
                }
                let Some(callback) = current.as_mut().filter(|_| self.selected.load(Ordering::Acquire)) else {
                    thread::park_timeout(Duration::from_millis(100));
                    restart = true;
                    continue;
                };
                // Start on the first selected pass so the clock never owes time from before selection.
                if restart {
                    origin_ns = clock.elapsed().as_nanos() as u64;
                    frames_done = 0;
                    restart = false;
                }
                let now_ns = clock.elapsed().as_nanos() as u64;
                match pace(origin_ns, frames_done, now_ns) {
                    Pace::Sleep(ns) => {
                        thread::park_timeout(Duration::from_nanos(ns));
                        continue;
                    }
                    Pace::Resync => {
                        if !reported_stall {
                            reported_stall = true;
                            let behind = u128::from(now_ns) - due_ns(origin_ns, frames_done);
                            let seconds = behind as f64 / NS_PER_SECOND as f64;
                            crate::warning!("audio output {index}: the paced clock was {seconds:.3} s behind; it starts again from now");
                        }
                        origin_ns = now_ns;
                        frames_done = 0;
                    }
                    Pace::Run => {}
                }
                if first_block {
                    first_block = false;
                    crate::log!("audio output {index}: muted (MAKEPAD_MUTE): no device, the app's callback runs at 48000 Hz in 512-frame blocks");
                }
                let device_id = AudioDeviceId(LiveId(self.device.load(Ordering::Acquire)));
                buffer.resize(FRAMES, 2);
                buffer.zero();
                let info = AudioInfo { device_id, time: None, sample_rate: f64::from(RATE) };
                if catch_unwind(AssertUnwindSafe(|| callback(info, &mut buffer))).is_err() {
                    buffer.zero();
                    if !reported_panic {
                        reported_panic = true;
                        crate::warning!("audio output {index}: the muted callback panicked; silencing the block");
                    }
                }
                frames_done += FRAMES as u64;
            }
        }
    }

    pub(crate) fn install(index: usize, seam: AudioOutputFn) {
        if STOPPED.load(Ordering::Acquire) {
            return;
        }
        let Some(slot) = OUTPUTS.get(index) else {
            crate::warning!("audio output {index}: outside the platform's output slots");
            return;
        };
        let output = slot.get_or_init(|| Paced::start(index));
        drop(exchange(&output.outgoing, None));
        drop(exchange(&output.incoming, Some(Box::new(seam))));
        output.wake();
    }

    pub(crate) fn select(devices: &[AudioDeviceId]) {
        if STOPPED.load(Ordering::Acquire) {
            return;
        }
        for (index, slot) in OUTPUTS.iter().enumerate() {
            if let Some(&AudioDeviceId(LiveId(device))) = devices.get(index) {
                let output = slot.get_or_init(|| Paced::start(index));
                drop(exchange(&output.outgoing, None));
                output.device.store(device, Ordering::Release);
                output.selected.store(true, Ordering::Release);
                output.wake();
            } else if let Some(output) = slot.get() {
                drop(exchange(&output.outgoing, None));
                if output.selected.swap(false, Ordering::AcqRel) {
                    output.wake();
                }
            }
        }
    }

    pub(crate) fn stop() {
        STOPPED.store(true, Ordering::Release);
        for output in OUTPUTS.iter().filter_map(OnceLock::get) {
            output.stop();
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::{atomic::AtomicUsize, mpsc};

        #[test]
        fn a_stopped_muted_output_ends_its_thread_and_drops_its_callback_there() {
            struct RecordDrop(Arc<OnceLock<String>>);
            impl Drop for RecordDrop {
                fn drop(&mut self) {
                    self.0.set(thread::current().name().unwrap().to_owned()).unwrap();
                }
            }

            let output = Paced::start(7);
            let dropped_on = Arc::new(OnceLock::new());
            let guard = RecordDrop(dropped_on.clone());
            let calls = Arc::new(AtomicUsize::new(0));
            let counted = calls.clone();
            let (third, ready) = mpsc::sync_channel(1);
            let callback: AudioOutputFn = Box::new(move |_, _| {
                let _guard = &guard;
                if counted.fetch_add(1, Ordering::Relaxed) == 2 {
                    let _ = third.try_send(());
                }
            });
            drop(exchange(&output.incoming, Some(Box::new(callback))));
            output.wake();
            output.device.store(7, Ordering::Release);
            output.selected.store(true, Ordering::Release);
            output.wake();

            let started = ready.recv_timeout(Duration::from_secs(2));
            output.stop();
            assert!(started.is_ok(), "the selected callback ran at least three times within two seconds");
            let drop_thread = dropped_on.get().expect("stop joined the worker before returning");
            assert_eq!(drop_thread, "makepad-muted-output-7", "the paced thread dropped its current callback");
            assert!(output.handle.lock().unwrap().is_none(), "stop consumed the join handle");
            let at_stop = calls.load(Ordering::Relaxed);
            thread::sleep(Duration::from_millis(50));
            assert_eq!(calls.load(Ordering::Relaxed), at_stop, "no callback ran after stop returned");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_muted_output_runs_the_apps_callback_on_a_paced_clock_and_opens_no_device() {
        use crate::audio::{AudioBuffer, AudioDeviceId, AudioInfo};
        use crate::audio_output_tap::{add_audio_output_tap, remove_audio_output_tap, serial};
        use crate::live_id::LiveId;
        use crate::media_api::{install_output, select_outputs, test_backend::Bench};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{mpsc, Arc};
        use std::time::{Duration, Instant};

        let _turn = serial();
        let device = AudioDeviceId(LiveId(13));
        let info = AudioInfo { device_id: device, time: None, sample_rate: 48_000.0 };
        let mut bench = Bench::default();
        install_output(&mut bench, 0, Box::new(|_, buffer| buffer.data.fill(0.25)), true);
        assert_eq!(bench.installed.len(), 1, "one entry triggers device enumeration");
        let (index, placeholder) = &mut bench.installed[0];
        assert_eq!(*index, 0);
        let mut probe = AudioBuffer::new_with_size(4, 2);
        probe.data.fill(1.0);
        placeholder(info, &mut probe);
        assert!(probe.data.iter().all(|&s| s == 0.0), "the backend only received the silent placeholder");

        let frames = Arc::new(AtomicUsize::new(0));
        let valid = Arc::new(AtomicBool::new(true));
        let (heard, blocks_valid) = (frames.clone(), valid.clone());
        let (four_blocks, ready) = mpsc::sync_channel(1);
        let tap = add_audio_output_tap(move |info, buffer| {
            if info.device_id != device || info.time.is_some() || info.sample_rate != 48_000.0
                || buffer.frame_count() != 512 || buffer.channel_count() != 2
                || !buffer.data.iter().all(|&s| s == 0.25)
            {
                blocks_valid.store(false, Ordering::Relaxed);
            }
            let count = buffer.frame_count();
            let before = heard.fetch_add(count, Ordering::Relaxed);
            if before < 4 * 512 && before + count >= 4 * 512 {
                let _ = four_blocks.try_send(());
            }
        }).expect("a slot for the paced output's tap");
        let t_sel = Instant::now();
        select_outputs(&mut bench, &[device], true);
        let started = ready.recv_timeout(Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(200));
        let heard = frames.load(Ordering::Relaxed);
        let since = t_sel.elapsed();
        let max_frames = since.as_secs_f64() * 48_000.0 + 512.0;

        select_outputs(&mut bench, &[], true);
        let c0 = frames.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(50));
        let c1 = frames.load(Ordering::Relaxed);
        remove_audio_output_tap(tap);

        assert!(started.is_ok(), "the selected output delivered four blocks");
        assert!(valid.load(Ordering::Relaxed), "every block carries the selected device, format and app samples");
        assert!(heard as f64 <= max_frames, "the paced clock never runs ahead of real time from its selection: heard {heard} frames, bound {max_frames:.1}");
        assert!(c1 - c0 <= 512, "at most the block in flight lands after deselect: {c0} frames at deselect, {c1} after rest");
        assert_eq!(bench.installed.len(), 1, "the placeholder was the only backend entry");
        assert!(bench.selections.is_empty(), "a muted output never opens a backend device");

        install_output(&mut bench, 0, Box::new(|_, buffer| buffer.data.fill(0.5)), false);
        select_outputs(&mut bench, &[device], false);
        select_outputs(&mut bench, &[], false);
        assert_eq!(bench.selections, [vec![device], vec![]], "the unmuted backend opens and closes the device");
        assert_eq!(bench.installed.len(), 2);
        let (index, callback) = &mut bench.installed[1];
        assert_eq!(*index, 0);
        callback(info, &mut probe);
        assert!(probe.data.iter().all(|&s| s == 0.5), "the unmuted backend received the app callback");
    }

    #[test]
    fn hiding_windows_is_not_muting() {
        let muted = |mute: Option<&str>, hide: Option<&str>| muted_in(|name| match name {
            "MAKEPAD_MUTE" => mute.map(Into::into),
            "MAKEPAD_HIDE_WINDOWS" => hide.map(Into::into),
            _ => None,
        });
        assert!(muted(Some("1"), None));
        assert!(muted(Some("1"), Some("1")));
        assert!(!muted(None, Some("1")));
        assert!(!muted(Some("0"), None));
        assert!(!muted(Some(""), None));
        assert!(!muted(None, None));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn the_pace_runs_late_blocks_back_to_back_and_starts_again_after_a_long_stall() {
        use paced::{pace, Pace};
        let at = |now| pace(100_000_000, 960, now); // due at 120 ms
        assert_eq!(at(117_000_000), Pace::Sleep(3_000_000));
        assert_eq!(at(120_000_000), Pace::Run);
        assert_eq!(at(150_000_000), Pace::Run);
        assert_eq!(at(1_120_000_000), Pace::Run);
        assert_eq!(at(2_120_000_000), Pace::Resync);
    }
}
