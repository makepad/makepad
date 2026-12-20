//! CoreAudio devices and streams: the device list, input and output units, and the realtime
//! callbacks, which call the entry the app registered for the slot (`AudioEntry`) with one
//! planar block (`media::AudioBlock`).
//!
//! On macOS the devices are CoreAudio's (`AudioObject`s, each opened through the HAL output
//! unit) plus the ScreenCaptureKit loopback; on iOS and tvOS there is one default input and one
//! default output through the shared `AVAudioSession` (RemoteIO / VoiceProcessingIO units). iOS
//! configures the session lazily: playback-only until an input is used, then PlayAndRecord.
//!
//! Moved from os/apple/audio_unit.rs. The program owns the render function: the HAL
//! owns device enumeration, opening and closing. The unit hosting of audio plug-ins
//! (`new_audio_plugin`, instrument state, plug-in UI) has no caller in the tree and is not part
//! of the move. Callbacks hold their slot's lock while they run (as the closure slots did), so
//! replacing an entry returns only when the old one is no longer running.

#[cfg(target_os = "macos")]
use super::audio_tap::AudioTapAccess;
#[cfg(target_os = "macos")]
use super::util::cfstring_ref_to_string;
use super::util::OSError;
use super::Signal;
use crate::media::{audio_option, device_kind, name_hash, AudioBlock, AudioDeviceInfo, AudioEntry};
use makepad_apple_sys::*;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Slots per direction (the index of `AudioEntry`).
pub const MAX_AUDIO_DEVICE_INDEX: usize = 32;

/// A registered entry.
pub type Entry = AudioEntry;

/// The entry of one device slot: the HAL-wide lock-free slot (`media::EntrySlot`).
pub type Slot = Arc<crate::media::EntrySlot>;

/// Planar samples: `channels` runs of `frames` floats.
pub struct Planar {
    pub data: Vec<f32>,
    pub frames: usize,
    pub channels: usize,
}

impl Planar {
    pub fn new(frames: usize, channels: usize) -> Planar {
        Planar { data: vec![0.0; frames * channels], frames, channels }
    }
    pub fn channel_mut(&mut self, c: usize) -> &mut [f32] {
        &mut self.data[c * self.frames..(c + 1) * self.frames]
    }
}

/// Calls the input entry of `slot` with `buffer`, when there is one.
pub fn call_input(slot: &Slot, device: u64, time: Option<(f64, u64, f64)>, sample_rate: f64, buffer: &Planar) {
    slot.with(|entry| {
        let channels = buffer.channels.min(MAX_AUDIO_BUFFERS);
        let mut planes = [std::ptr::null_mut::<f32>(); MAX_AUDIO_BUFFERS];
        for (c, plane) in planes.iter_mut().enumerate().take(channels) {
            *plane = buffer.data[c * buffer.frames..].as_ptr() as *mut f32;
        }
        let (has_time, sample_time, host_time, rate_scalar) = match time {
            Some((s, h, r)) => (1, s, h, r),
            None => (0, 0.0, 0, 0.0),
        };
        let mut block = AudioBlock { device, sample_rate, sample_time, host_time, rate_scalar, has_time, frames: buffer.frames as u32, channels: channels as u32, planes: planes.as_mut_ptr() };
        entry.call(&mut block);
    });
}

pub struct AudioUnitAccess {
    pub change_signal: Signal,
    pub device_descs: Vec<CoreAudioDeviceDesc>,
    pub input_cb: [Slot; MAX_AUDIO_DEVICE_INDEX],
    pub output_cb: [Slot; MAX_AUDIO_DEVICE_INDEX],
    pub audio_inputs: Arc<Mutex<Vec<RunningAudioUnit>>>,
    pub audio_outputs: Arc<Mutex<Vec<RunningAudioUnit>>>,
    failed_devices: Arc<Mutex<HashSet<u64>>>,
    /// Set when a VoiceProcessingIO input unit fails to initialize: later echo-cancellation
    /// requests degrade to plain capture instead of repeatedly failing (the DEVICE is fine,
    /// the unit type is not).
    voice_input_unusable: Arc<AtomicBool>,
    /// Options the running inputs were created with; a change rebuilds them.
    last_input_options: u32,
    #[cfg(target_os = "macos")]
    _device_listeners: system_devices::Listeners,
    #[cfg(target_os = "macos")]
    audio_tap: Option<Arc<Mutex<AudioTapAccess>>>,
    #[cfg(target_os = "ios")]
    ios_session_state: IosSessionState,
}

/// How the shared `AVAudioSession` is configured on iOS: set (or upgraded) only when the app
/// uses an output or an input, so a playback-only app never gets PlayAndRecord (which prompts
/// for the microphone and forces voice-chat mode).
#[cfg(target_os = "ios")]
#[derive(Default, Clone, Copy, PartialEq)]
enum IosSessionState {
    #[default]
    Inactive,
    PlaybackOnly,
    PlayAndRecord,
}

pub struct CoreAudioDeviceDesc {
    pub core_device_id: AudioDeviceID,
    pub desc: AudioDeviceInfo,
}

pub struct PendingEntry<U> {
    device_id: u64,
    /// Which open request this entry waits for (or came from): an open that completes after
    /// its entry was removed or replaced by a newer open of the same device finds no match.
    open_id: u64,
    audio_unit: Option<U>,
}

pub type RunningAudioUnit = PendingEntry<AudioUnit>;

static NEXT_OPEN_ID: AtomicU64 = AtomicU64::new(1);

enum OpenResolution {
    Installed,
    DisposedStale,
    IgnoredStaleError,
    Failed(String),
}

/// The entry still waiting for open `open_id` of `device_id`, or `None` when a later
/// `use_audio_*` call removed it or replaced it with a newer open of the same device.
fn pending_open<U>(units: &mut [PendingEntry<U>], device_id: u64, open_id: u64) -> Option<&mut PendingEntry<U>> {
    units
        .iter_mut()
        .find(|v| v.device_id == device_id && v.open_id == open_id && v.audio_unit.is_none())
}

fn finish_open_completion<U>(
    units: &mut Vec<PendingEntry<U>>,
    device_id: u64,
    open_id: u64,
    result: Result<U, String>,
    install: impl FnOnce(&mut U),
    dispose: impl FnOnce(U),
) -> OpenResolution {
    match result {
        Ok(mut unit) => {
            if let Some(running) = pending_open(units, device_id, open_id) {
                install(&mut unit);
                running.audio_unit = Some(unit);
                OpenResolution::Installed
            } else {
                // Removed or superseded while opening: close it, don't leak it.
                dispose(unit);
                OpenResolution::DisposedStale
            }
        }
        Err(err) => {
            // A stale error must not touch a newer open of the same device.
            if pending_open(units, device_id, open_id).is_none() {
                return OpenResolution::IgnoredStaleError;
            }
            units.retain(|v| v.open_id != open_id);
            OpenResolution::Failed(err)
        }
    }
}

#[cfg(target_os = "macos")]
mod system_devices {
    use super::*;

    extern "C" {
        fn AudioObjectRemovePropertyListener(
            object: AudioObjectID,
            address: *const AudioObjectPropertyAddress,
            listener: AudioObjectPropertyListenerProc,
            client_data: *mut (),
        ) -> OSStatus;
        static _dispatch_source_type_data_or: u8;
        fn dispatch_source_create(kind: *const u8, handle: usize, mask: usize, queue: ObjcId) -> ObjcId;
        fn dispatch_source_set_event_handler(source: ObjcId, block: *const ());
        fn dispatch_activate(source: ObjcId);
        fn dispatch_source_merge_data(source: ObjcId, bits: usize);
        fn dispatch_source_cancel(source: ObjcId);
    }

    pub(super) struct Listeners {
        source: ObjcId,
        registered: Vec<AudioObjectPropertyAddress>,
    }

    // Dispatch sources can be signalled and released from any thread.
    unsafe impl Send for Listeners {}

    unsafe extern "system" fn devices_changed(
        _: AudioObjectID,
        _: u32,
        _: *const AudioObjectPropertyAddress,
        source: *mut (),
    ) -> OSStatus {
        // Coalesce into the preallocated source. Signal::set wakes the HAL under a mutex,
        // so its dispatch handler does that part off the CoreAudio thread.
        dispatch_source_merge_data(source.cast(), 1);
        0
    }

    impl Listeners {
        pub(super) fn new(signal: Signal) -> Self {
            let source = unsafe {
                dispatch_source_create(&_dispatch_source_type_data_or, 0, 0, dispatch_get_global_queue(0, 0))
            };
            let mut listeners = Self { source, registered: Vec::new() };
            if source.is_null() {
                eprintln!("Could not create CoreAudio device change dispatch source");
                return listeners;
            }
            let handler = objc_block!(move || { signal.set(); });
            unsafe {
                dispatch_source_set_event_handler(source, (&raw const handler).cast());
                dispatch_activate(source);
            }
            use AudioObjectPropertySelector::*;
            for (selector, name) in [(Devices, "devices"), (DefaultInputDevice, "default input"), (DefaultOutputDevice, "default output")] {
                let address = AudioObjectPropertyAddress {
                    mSelector: selector,
                    mScope: AudioObjectPropertyScope::Global,
                    mElement: AudioObjectPropertyElement::Master,
                };
                let status = unsafe {
                    AudioObjectAddPropertyListener(kAudioObjectSystemObject, &address, Some(devices_changed), source.cast())
                };
                if status == 0 {
                    listeners.registered.push(address);
                } else {
                    eprintln!("Could not add CoreAudio {name} listener ({status})");
                }
            }
            listeners
        }
    }

    impl Drop for Listeners {
        fn drop(&mut self) {
            if self.source.is_null() {
                return;
            }
            let mut removed_all = true;
            for address in &self.registered {
                let status = unsafe {
                    AudioObjectRemovePropertyListener(kAudioObjectSystemObject, address, Some(devices_changed), self.source.cast())
                };
                if status != 0 {
                    eprintln!("Could not remove CoreAudio device change listener ({status})");
                    removed_all = false;
                }
            }
            unsafe {
                dispatch_source_cancel(self.source);
                // An unremoved listener can still reference this (now cancelled) source.
                if removed_all {
                    dispatch_release(self.source);
                }
            }
        }
    }
}

impl AudioUnitAccess {
    pub fn new(change_signal: Signal) -> Arc<Mutex<Self>> {
        #[cfg(target_os = "macos")]
        let device_listeners = system_devices::Listeners::new(change_signal.clone());
        #[cfg(not(target_os = "macos"))]
        Self::observe_route_changes(change_signal.clone());
        Arc::new(Mutex::new(Self {
            failed_devices: Default::default(),
            voice_input_unusable: Default::default(),
            last_input_options: 0,
            change_signal,
            device_descs: Default::default(),
            input_cb: Default::default(),
            output_cb: Default::default(),
            audio_inputs: Default::default(),
            audio_outputs: Default::default(),
            #[cfg(target_os = "macos")]
            _device_listeners: device_listeners,
            #[cfg(target_os = "macos")]
            audio_tap: Some(AudioTapAccess::new()),
            #[cfg(target_os = "ios")]
            ios_session_state: IosSessionState::Inactive,
        }))
    }

    /// The device list as the system has it now, with the loopback device on macOS.
    pub fn get_updated_descs(&mut self) -> Vec<AudioDeviceInfo> {
        let _ = self.update_device_list();
        #[allow(unused_mut)]
        let mut out: Vec<AudioDeviceInfo> = self.device_descs.iter().map(|d| d.desc.clone()).collect();
        #[cfg(target_os = "macos")]
        out.push(AudioTapAccess::get_loopback_desc());
        out
    }

    /// iOS: speaker unless something external (headphones, Bluetooth, AirPlay) is connected, so
    /// PlayAndRecord does not play through the earpiece.
    #[cfg(target_os = "ios")]
    fn update_ios_audio_route() {
        unsafe {
            let session: ObjcId = msg_send![class!(AVAudioSession), sharedInstance];
            let current_route: ObjcId = msg_send![session, currentRoute];
            let outputs: ObjcId = msg_send![current_route, outputs];
            let count: usize = msg_send![outputs, count];
            let mut has_external_audio = false;
            for i in 0..count {
                let output: ObjcId = msg_send![outputs, objectAtIndex: i];
                let port_type: ObjcId = msg_send![output, portType];
                let port_type = nsstring_to_string(port_type);
                if matches!(port_type.as_str(), "BluetoothA2DPOutput" | "BluetoothHFP" | "BluetoothLE" | "HeadsetMic" | "Headphones" | "AirPlay") {
                    has_external_audio = true;
                    break;
                }
            }
            let mut error: ObjcId = nil;
            // AVAudioSessionPortOverrideNone / AVAudioSessionPortOverrideSpeaker ('spkr')
            let port: u32 = if has_external_audio { 0 } else { 1936747378 };
            let () = msg_send![session, overrideOutputAudioPort: port error: &mut error];
        }
    }

    /// iOS: configures and activates the shared `AVAudioSession` for output (`for_input`
    /// false) or input. Never downgrades a PlayAndRecord session.
    #[cfg(target_os = "ios")]
    fn ensure_ios_session(&mut self, for_input: bool) {
        let target = if for_input { IosSessionState::PlayAndRecord } else { IosSessionState::PlaybackOnly };
        if self.ios_session_state == IosSessionState::PlayAndRecord || self.ios_session_state == target {
            return;
        }
        unsafe {
            let session: ObjcId = msg_send![class!(AVAudioSession), sharedInstance];
            let mut error: ObjcId = nil;
            if for_input {
                let _: BOOL = msg_send![
                    session,
                    setCategory: AVAudioSessionCategoryPlayAndRecord
                    withOptions: AVAudioSessionCategoryOption::DefaultToSpeaker as usize | AVAudioSessionCategoryOption::AllowBluetooth as usize
                    error: &mut error
                ];
                // voice-chat mode pairs with VoiceProcessingIO (echo cancellation, AGC, NS)
                let mode: ObjcId = str_to_nsstring("AVAudioSessionModeVoiceChat");
                let _: BOOL = msg_send![session, setMode: mode error: &mut error];
            } else {
                // playback only: no microphone, no permission prompt
                let _: BOOL = msg_send![session, setCategory: AVAudioSessionCategoryPlayback withOptions: 0usize error: &mut error];
            }
            // 48 kHz avoids 48k/44.1k drift on AirPods (the system may still pick another rate)
            let _: BOOL = msg_send![session, setPreferredSampleRate: 48000.0f64 error: &mut error];
            let _: BOOL = msg_send![session, setPreferredIOBufferDuration: 0.005f64 error: &mut error];
            let _: BOOL = msg_send![session, setActive: YES error: &mut error];
        }
        Self::update_ios_audio_route();
        self.ios_session_state = target;
    }

    /// Opens the input devices in `devices` and closes the other inputs. `options` is
    /// `audio_option::*`.
    pub fn use_audio_inputs(&mut self, devices: &[u64], options: u32) {
        #[cfg(target_os = "ios")]
        self.ensure_ios_session(true);

        // Capture options changed (e.g. echo cancellation toggled while the
        // assistant speaks): tear down running inputs so they rebuild with
        // the new unit type. Keyed globally — captures share one options set.
        if self.last_input_options != options && !devices.is_empty() {
            let mut audio_inputs = self.audio_inputs.lock().unwrap();
            for input in audio_inputs.iter_mut() {
                if let Some(audio_unit) = &mut input.audio_unit {
                    audio_unit.stop_hardware();
                    audio_unit.clear_input_handler();
                    audio_unit.release_audio_unit();
                }
            }
            audio_inputs.clear();
        }
        self.last_input_options = options;

        // the loopback device is ScreenCaptureKit's (macOS)
        #[cfg(target_os = "macos")]
        {
            let has_loopback = devices
                .iter()
                .any(|d| AudioTapAccess::is_loopback_device(*d));
            if let Some(ref audio_tap) = self.audio_tap {
                let mut tap = audio_tap.lock().unwrap();
                if has_loopback && !tap.is_running() {
                    // Find the index for loopback in the devices array
                    if let Some((index, _)) = devices
                        .iter()
                        .enumerate()
                        .find(|(_, d)| AudioTapAccess::is_loopback_device(**d))
                    {
                        let slot = self.input_cb[index].clone();
                        tap.start_capture(Box::new(move |buffer, sample_rate| {
                            call_input(&slot, super::audio_tap::LOOPBACK_DEVICE_ID, None, sample_rate, buffer);
                        }));
                    }
                } else if !has_loopback && tap.is_running() {
                    tap.stop_capture();
                }
            }
        }

        #[cfg(target_os = "macos")]
        let devices: Vec<u64> = devices
            .iter()
            .filter(|d| !AudioTapAccess::is_loopback_device(**d))
            .copied()
            .collect();

        let new = {
            let mut audio_inputs = self.audio_inputs.lock().unwrap();
            // lets shut down the ones we dont use
            audio_inputs.retain_mut(|v| {
                if devices.contains(&v.device_id) {
                    true
                } else if let Some(audio_unit) = &mut v.audio_unit {
                    audio_unit.stop_hardware();
                    audio_unit.clear_input_handler();
                    audio_unit.release_audio_unit();
                    false
                } else {
                    false
                }
            });
            // create the new ones
            let mut new = Vec::new();
            for (index, device_id) in devices.iter().enumerate() {
                if index < MAX_AUDIO_DEVICE_INDEX
                    && self.device_descs.iter().any(|v| v.desc.id == *device_id)
                    && audio_inputs.iter().find(|v| v.device_id == *device_id).is_none()
                    && !new.iter().any(|&(_, id)| id == *device_id)
                {
                    new.push((index, *device_id))
                }
            }
            let new: Vec<_> = new
                .into_iter()
                .map(|(index, device_id)| (index, device_id, NEXT_OPEN_ID.fetch_add(1, Ordering::Relaxed)))
                .collect();
            for (_, device_id, open_id) in &new {
                audio_inputs.push(RunningAudioUnit {
                    device_id: *device_id,
                    open_id: *open_id,
                    audio_unit: None,
                });
            }
            new
        };
        for (index, device_id, open_id) in new {
            // lets create an audio input
            let use_voice = options & audio_option::ECHO_CANCELLATION != 0
                && !self.voice_input_unusable.load(Ordering::Relaxed);
            let query = if use_voice {
                AudioUnitQuery::VoiceInput
            } else {
                AudioUnitQuery::Input
            };
            let units = AudioUnitAccess::query_audio_units(query);
            let Some(unit_info) = units.first() else {
                self.audio_inputs.lock().unwrap().retain(|v| v.open_id != open_id);
                continue;
            };
            let audio_inputs = self.audio_inputs.clone();
            let slot = self.input_cb[index].clone();
            let failed_devices = self.failed_devices.clone();
            let voice_input_unusable = self.voice_input_unusable.clone();
            let change_signal = self.change_signal.clone();
            self.new_audio_io(
                self.change_signal.clone(),
                unit_info,
                device_id,
                move |result| {
                    let mut audio_inputs = audio_inputs.lock().unwrap();
                    match finish_open_completion(
                        &mut audio_inputs,
                        device_id,
                        open_id,
                        result,
                        |audio_unit| {
                            let sample_rate = audio_unit.sample_rate;
                            audio_unit.set_input_handler(slot.clone(), device_id, sample_rate);
                        },
                        |mut audio_unit| {
                            audio_unit.stop_hardware();
                            audio_unit.release_audio_unit();
                        },
                    ) {
                        OpenResolution::Installed
                        | OpenResolution::DisposedStale
                        | OpenResolution::IgnoredStaleError => {}
                        OpenResolution::Failed(err) => {
                            if use_voice {
                                // The voice-processing unit failed, not the
                                // device: degrade to plain capture. The
                                // change signal re-runs device selection,
                                // which recreates this input without VPIO.
                                voice_input_unusable.store(true, Ordering::Relaxed);
                                change_signal.set();
                                eprintln!(
                                    "voice-processing input failed ({:?}); falling back to plain capture",
                                    err
                                );
                            } else {
                                failed_devices.lock().unwrap().insert(device_id);
                                change_signal.set();
                                eprintln!("spawn_audio_input Error {:?}", err)
                            }
                        }
                    }
                },
            )
        }
    }


    pub fn use_audio_outputs(&mut self, devices: &[u64]) {
        #[cfg(target_os = "ios")]
        self.ensure_ios_session(false);
        let new = {
            let mut audio_outputs = self.audio_outputs.lock().unwrap();
            // lets shut down the ones we dont use
            audio_outputs.retain_mut(|v| {
                if devices.contains(&v.device_id) {
                    true
                } else if let Some(audio_unit) = &mut v.audio_unit {
                    audio_unit.stop_hardware();
                    audio_unit.clear_output_provider();
                    audio_unit.release_audio_unit();
                    false
                } else {
                    false
                }
            });
            // create the new ones
            let mut new = Vec::new();
            for (index, device_id) in devices.iter().enumerate() {
                if index < MAX_AUDIO_DEVICE_INDEX
                    && self.device_descs.iter().any(|v| v.desc.id == *device_id)
                    && audio_outputs.iter().find(|v| v.device_id == *device_id).is_none()
                    && !new.iter().any(|&(_, id)| id == *device_id)
                {
                    new.push((index, *device_id))
                }
            }
            let new: Vec<_> = new
                .into_iter()
                .map(|(index, device_id)| (index, device_id, NEXT_OPEN_ID.fetch_add(1, Ordering::Relaxed)))
                .collect();
            for (_, device_id, open_id) in &new {
                audio_outputs.push(RunningAudioUnit {
                    device_id: *device_id,
                    open_id: *open_id,
                    audio_unit: None,
                });
            }
            new
        };
        for (index, device_id, open_id) in new {
            let units = AudioUnitAccess::query_audio_units(AudioUnitQuery::Output);
            let Some(unit_info) = units.first() else {
                self.audio_outputs.lock().unwrap().retain(|v| v.open_id != open_id);
                continue;
            };
            let audio_outputs = self.audio_outputs.clone();
            let slot = self.output_cb[index].clone();
            let failed_devices = self.failed_devices.clone();
            let change_signal = self.change_signal.clone();
            self.new_audio_io(
                self.change_signal.clone(),
                unit_info,
                device_id,
                move |result| {
                    let mut audio_outputs = audio_outputs.lock().unwrap();
                    match finish_open_completion(
                        &mut audio_outputs,
                        device_id,
                        open_id,
                        result,
                        |audio_unit| {
                            let sample_rate = audio_unit.sample_rate;
                            audio_unit.set_output_provider(slot.clone(), device_id, sample_rate);
                        },
                        |mut audio_unit| {
                            audio_unit.stop_hardware();
                            audio_unit.release_audio_unit();
                        },
                    ) {
                        OpenResolution::Installed
                        | OpenResolution::DisposedStale
                        | OpenResolution::IgnoredStaleError => {}
                        OpenResolution::Failed(_err) => {
                            failed_devices.lock().unwrap().insert(device_id);
                            change_signal.set();
                            //eprintln!("spawn_audio_output Error {:?}", _err)
                        }
                    }
                },
            )
        }
    }


    #[cfg(not(target_os = "macos"))]
    pub fn observe_route_changes(device_change: Signal) {
        let center: ObjcId = unsafe { msg_send![class!(NSNotificationCenter), defaultCenter] };
        unsafe {
            let mut err: ObjcId = nil;
            let audio_session: ObjcId = msg_send![class!(AVAudioSession), sharedInstance];
            // Do not force MultiRoute; keep the app's configured category/mode active
            let () = msg_send![audio_session, setActive: true error: &mut err];
        }
        let block = objc_block!(move |_note: ObjcId| {
            #[cfg(target_os = "ios")]
            AudioUnitAccess::update_ios_audio_route();
            device_change.set();
        });
        let () = unsafe {
            msg_send![
                center,
                addObserverForName: AVAudioSessionRouteChangeNotification
                object: nil
                queue: nil
                usingBlock: &block
            ]
        };
    }

    #[cfg(target_os = "macos")]
    pub fn observe_audio_unit_termination(
        change_signal: Signal,
        core_device_id: AudioDeviceID,
    ) {
        #[allow(non_snake_case)]
        unsafe extern "system" fn listener_fn(
            _inObjectID: AudioObjectID,
            _inNumberAddresses: u32,
            _inAddresses: *const AudioObjectPropertyAddress,
            inClientData: *mut (),
        ) -> OSStatus {
            let x: *const Signal = inClientData as *const _;
            (*x).set();
            0
        }

        let prop_addr = AudioObjectPropertyAddress {
            mSelector: AudioObjectPropertySelector::DeviceIsAlive,
            mScope: AudioObjectPropertyScope::Global,
            mElement: AudioObjectPropertyElement::Master,
        };

        let result = unsafe {
            AudioObjectAddPropertyListener(
                core_device_id,
                &prop_addr,
                Some(listener_fn),
                Box::into_raw(Box::new(change_signal)) as *mut _,
            )
        };

        if result != 0 {
            println!("Error in adding DeviceIsAlive listener");
        }
    }


    /// iOS / tvOS: the session's default input (mono) and default output.
    #[cfg(any(target_os = "ios", target_os = "tvos"))]
    pub fn update_device_list(&mut self) -> Result<(), OSError> {
        self.device_descs.clear();
        let failed = self.failed_devices.lock().unwrap_or_else(|e| e.into_inner());
        for (name, id, kind, channels) in [("Default Input", "default_input", device_kind::INPUT, 1), ("Default Output", "default_output", device_kind::OUTPUT, 2)] {
            let id = name_hash(id);
            self.device_descs.push(CoreAudioDeviceDesc {
                core_device_id: 0,
                desc: AudioDeviceInfo { has_failed: failed.contains(&id), id, kind, channels, is_default: true, name: name.to_string() },
            });
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    pub fn update_device_list(&mut self) -> Result<(), OSError> {
        self.device_descs.clear();

        fn get_value<T: Sized>(
            device_id: AudioDeviceID,
            selector: AudioObjectPropertySelector,
            scope: AudioObjectPropertyScope,
            default: T,
        ) -> Result<T, OSError> {
            let prop_addr = AudioObjectPropertyAddress {
                mSelector: selector,
                mScope: scope,
                mElement: AudioObjectPropertyElement::Master,
            };

            let value = default;
            let data_size = std::mem::size_of::<T>();
            OSError::from(unsafe {
                AudioObjectGetPropertyData(
                    device_id,
                    &prop_addr,
                    0,
                    std::ptr::null(),
                    &data_size as *const _ as *mut _,
                    &value as *const _ as *mut _,
                )
            })?;
            Ok(value)
        }

        fn get_array<T: Sized>(
            device_id: AudioDeviceID,
            selector: AudioObjectPropertySelector,
            scope: AudioObjectPropertyScope,
        ) -> Result<Vec<T>, OSError> {
            let prop_addr = AudioObjectPropertyAddress {
                mSelector: selector,
                mScope: scope,
                mElement: AudioObjectPropertyElement::Master,
            };
            let data_size = 0u32;
            OSError::from(unsafe {
                AudioObjectGetPropertyDataSize(
                    device_id,
                    &prop_addr as *const _,
                    0,
                    std::ptr::null(),
                    &data_size as *const _ as *mut _,
                )
            })?;

            let mut buf: Vec<T> = vec![];
            let elements = data_size as usize / std::mem::size_of::<T>();
            buf.reserve_exact(elements);
            OSError::from(unsafe {
                AudioObjectGetPropertyData(
                    device_id,
                    &prop_addr as *const _,
                    0,
                    std::ptr::null(),
                    &data_size as *const _ as *mut _,
                    buf.as_mut_ptr() as *mut _,
                )
            })?;
            unsafe { buf.set_len(elements) };
            Ok(buf)
        }

        let default_input_id: AudioDeviceID = get_value(
            kAudioObjectSystemObject,
            AudioObjectPropertySelector::DefaultInputDevice,
            AudioObjectPropertyScope::Global,
            0,
        )
        .unwrap();
        let default_output_id: AudioDeviceID = get_value(
            kAudioObjectSystemObject,
            AudioObjectPropertySelector::DefaultOutputDevice,
            AudioObjectPropertyScope::Global,
            0,
        )
        .unwrap();

        let core_device_ids: Vec<AudioDeviceID> = get_array(
            kAudioObjectSystemObject,
            AudioObjectPropertySelector::Devices,
            AudioObjectPropertyScope::Global,
        )?;

        for core_device_id in core_device_ids {
            let device_name: Result<CFStringRef, OSError> = get_value(
                core_device_id,
                AudioObjectPropertySelector::DeviceNameCFString,
                AudioObjectPropertyScope::Output,
                std::ptr::null(),
            );
            if device_name.is_err() {
                println!("Error getting name for device {}", core_device_id);
                continue;
            }

            let device_name = device_name.unwrap();
            let device_name = unsafe { cfstring_ref_to_string(device_name) };

            // lets probe input/outputness
            fn probe_channels(
                device_id: AudioDeviceID,
                scope: AudioObjectPropertyScope,
            ) -> Result<usize, OSError> {
                let buffer_data: Vec<u8> = get_array(
                    device_id,
                    AudioObjectPropertySelector::StreamConfiguration,
                    scope,
                )?;
                let audio_buffer_list =
                    unsafe { &*(buffer_data.as_ptr() as *const AudioBufferList) };
                if audio_buffer_list.mNumberBuffers == 0 {
                    return Ok(0);
                }
                let mut channels = 0;
                for i in 0..audio_buffer_list.mNumberBuffers as usize {
                    channels += audio_buffer_list.mBuffers[i].mNumberChannels as usize;
                }
                Ok(channels)
            }

            let input_channels = probe_channels(core_device_id, AudioObjectPropertyScope::Input)?;
            let output_channels = probe_channels(core_device_id, AudioObjectPropertyScope::Output)?;

            if input_channels > 0 {
                let device_id = name_hash(&format!("{} {} input", device_name, core_device_id));
                self.device_descs.push(CoreAudioDeviceDesc {
                    core_device_id,
                    desc: AudioDeviceInfo {
                        has_failed: self.failed_devices.lock().unwrap().contains(&device_id),
                        id: device_id,
                        kind: device_kind::INPUT,
                        channels: input_channels as u32,
                        is_default: core_device_id == default_input_id,
                        name: device_name.clone(),
                    },
                })
            }
            if output_channels > 0 {
                let device_id = name_hash(&format!("{} {} output", device_name, core_device_id));
                self.device_descs.push(CoreAudioDeviceDesc {
                    core_device_id,
                    desc: AudioDeviceInfo {
                        has_failed: self.failed_devices.lock().unwrap().contains(&device_id),
                        id: device_id,
                        kind: device_kind::OUTPUT,
                        channels: input_channels as u32,
                        is_default: core_device_id == default_output_id,
                        name: device_name.clone(),
                    },
                })
            }
        }
        Ok(())
    }
    pub fn query_audio_units(unit_query: AudioUnitQuery) -> Vec<AudioUnitInfo> {
        let desc = match unit_query {
            #[cfg(target_os = "macos")]
            AudioUnitQuery::Output | AudioUnitQuery::Input => AudioComponentDescription::new_all_manufacturers(AudioUnitType::IO, AudioUnitSubType::HalOutput),
            // iOS plays through the voice-processing unit too (the session's voice-chat mode)
            #[cfg(target_os = "ios")]
            AudioUnitQuery::Output => AudioComponentDescription::new_all_manufacturers(AudioUnitType::IO, AudioUnitSubType::VoiceProcessingIO),
            #[cfg(target_os = "tvos")]
            AudioUnitQuery::Output => AudioComponentDescription::new_all_manufacturers(AudioUnitType::IO, AudioUnitSubType::RemoteIO),
            #[cfg(any(target_os = "ios", target_os = "tvos"))]
            AudioUnitQuery::Input => AudioComponentDescription::new_all_manufacturers(AudioUnitType::IO, AudioUnitSubType::VoiceProcessingIO),
            // Voice-processing capture (echo cancellation): on macOS it swaps HAL for VPIO, which
            // cancels device playback out of the mic system-wide.
            AudioUnitQuery::VoiceInput => AudioComponentDescription::new_all_manufacturers(AudioUnitType::IO, AudioUnitSubType::VoiceProcessingIO),
        };
        unsafe {
            let manager: ObjcId = msg_send![class!(AVAudioUnitComponentManager), sharedAudioUnitComponentManager];
            let components: ObjcId = msg_send![manager, componentsMatchingDescription: desc];
            let count: usize = msg_send![components, count];
            let mut out = Vec::new();
            for i in 0..count {
                let component: ObjcId = msg_send![components, objectAtIndex: i];
                let desc: AudioComponentDescription = msg_send!(component, audioComponentDescription);
                out.push(AudioUnitInfo { unit_query, desc });
            }
            out
        }
    }

    pub fn new_audio_io<F: Fn(Result<AudioUnit, String>) + Send + 'static>(
        &self,
        change_signal: Signal,
        unit_info: &AudioUnitInfo,
        device_id: u64,
        unit_callback: F,
    ) {
        let unit_query = unit_info.unit_query;

        let Some(core_device_id) = self
            .device_descs
            .iter()
            .find(|v| v.desc.id == device_id)
            .map(|v| v.core_device_id)
        else {
            unit_callback(Err(format!("audio device {device_id} not found")));
            return;
        };

        let instantiation_handler = objc_block!(move |av_audio_unit: ObjcId, error: ObjcId| {
            let () = unsafe { msg_send![av_audio_unit, retain] };
            unsafe fn inner(
                _change_signal: Signal,
                core_device_id: AudioDeviceID,
                av_audio_unit: ObjcId,
                error: ObjcId,
                unit_query: AudioUnitQuery,
            ) -> Result<AudioUnit, OSError> {
                OSError::from_nserror(error)?;
                let au_audio_unit: ObjcId = msg_send![av_audio_unit, AUAudioUnit];

                // Configure stream format before allocating resources
                let mut render_block = None;
                // the iOS / tvOS microphone is mono
                let mut input_channels: usize = if cfg!(target_os = "macos") { 2 } else { 1 };

                let mut stream_desc = CAudioStreamBasicDescription {
                    mSampleRate: 48000.0,
                    mFormatID: AudioFormatId::LinearPCM,
                    mFormatFlags: LinearPcmFlags::IS_FLOAT as u32
                        | LinearPcmFlags::IS_NON_INTERLEAVED as u32
                        | LinearPcmFlags::IS_PACKED as u32,
                    mBytesPerPacket: 4,
                    mFramesPerPacket: 1,
                    mBytesPerFrame: 4,
                    mChannelsPerFrame: 2,
                    mBitsPerChannel: 32,
                    mReserved: 0,
                };

                // the device's nominal sample rate (macOS), the session's rate (iOS / tvOS)
                #[cfg(any(target_os = "ios", target_os = "tvos"))]
                {
                    let _ = core_device_id;
                    let session: ObjcId = msg_send![class!(AVAudioSession), sharedInstance];
                    let sample_rate: f64 = msg_send![session, sampleRate];
                    if sample_rate > 0.0 {
                        stream_desc.mSampleRate = sample_rate;
                    }
                }
                #[cfg(target_os = "macos")]
                {
                    let prop_addr = AudioObjectPropertyAddress {
                        mSelector: AudioObjectPropertySelector::NominalSampleRate,
                        mScope: AudioObjectPropertyScope::Global,
                        mElement: AudioObjectPropertyElement::Master,
                    };
                    let mut sample_rate: f64 = 48000.0;
                    let mut data_size = std::mem::size_of::<f64>() as u32;
                    let result = unsafe {
                        AudioObjectGetPropertyData(
                            core_device_id,
                            &prop_addr,
                            0,
                            std::ptr::null(),
                            &mut data_size,
                            &mut sample_rate as *mut f64 as *mut _,
                        )
                    };
                    if result == 0 && sample_rate > 0.0 {
                        stream_desc.mSampleRate = sample_rate;
                    }
                }

                let av_audio_format: ObjcId = msg_send![class!(AVAudioFormat), alloc];
                let () = msg_send![av_audio_format, initWithStreamDescription: &stream_desc];

                match unit_query {
                    AudioUnitQuery::Output => {
                        let mut err: ObjcId = nil;
                        let () = msg_send![au_audio_unit, allocateRenderResourcesAndReturnError: &mut err];
                        OSError::from_nserror(err)?;
                        let busses: ObjcId = msg_send![au_audio_unit, inputBusses];
                        let count: usize = msg_send![busses, count];
                        if count > 0 {
                            let bus: ObjcId = msg_send![busses, objectAtIndexedSubscript: 0];
                            let mut err: ObjcId = nil;
                            let () = msg_send![bus, setFormat: av_audio_format error: &mut err];
                            OSError::from_nserror(err)?;
                            let () = msg_send![bus, setEnabled: true];
                        }

                        let () = msg_send![au_audio_unit, setOutputEnabled: false];
                        let () = msg_send![au_audio_unit, setInputEnabled: true];
                        #[cfg(target_os = "macos")]
                        {
                            let mut err: ObjcId = nil;
                            let () = msg_send![au_audio_unit, setDeviceID: core_device_id error: &mut err];
                            OSError::from_nserror(err)?;
                        }

                        let () = msg_send![au_audio_unit, setOutputEnabled: true];
                        let () = msg_send![au_audio_unit, setInputEnabled: false];
                        #[cfg(target_os = "macos")]
                        {
                            let mut err: ObjcId = nil;
                            let () = msg_send![au_audio_unit, setDeviceID: core_device_id error: &mut err];
                            OSError::from_nserror(err)?;
                        }
                        // Ensure final state for output units before allocation
                        let () = msg_send![au_audio_unit, setOutputEnabled: true];
                        let () = msg_send![au_audio_unit, setInputEnabled: false];
                        #[cfg(target_os = "macos")]
                        {
                            let mut err: ObjcId = nil;
                            let () = msg_send![au_audio_unit, setDeviceID: core_device_id error: &mut err];
                            OSError::from_nserror(err)?;
                        }
                        let () = msg_send![au_audio_unit, startHardwareAndReturnError: &mut err];
                        OSError::from_nserror(err)?;
                    }
                    AudioUnitQuery::Input | AudioUnitQuery::VoiceInput => {
                        // the iOS / tvOS microphone is mono
                        if cfg!(not(target_os = "macos")) {
                            stream_desc.mChannelsPerFrame = 1;
                        }
                        // The macOS voice-processing unit REJECTS any custom
                        // bus format (allocate fails -10875): leave its
                        // native format untouched and read it back after
                        // allocation instead. iOS / tvOS take the format.
                        let skip_format = cfg!(target_os = "macos") && matches!(unit_query, AudioUnitQuery::VoiceInput);
                        if !skip_format {
                            // Recreate AVAudioFormat with possibly adjusted channel count
                            let av_audio_format: ObjcId = msg_send![class!(AVAudioFormat), alloc];
                            let () =
                                msg_send![av_audio_format, initWithStreamDescription: &stream_desc];

                            let busses: ObjcId = msg_send![au_audio_unit, outputBusses];
                            let count: usize = msg_send![busses, count];
                            if count > 0 {
                                // RemoteIO/VoiceProcessingIO uses bus 1 for input on iOS/tvOS
                                let bus_index = 1;
                                if count > bus_index {
                                    let bus: ObjcId =
                                        msg_send![busses, objectAtIndexedSubscript: bus_index];
                                    let mut err: ObjcId = nil;
                                    let () = msg_send![bus, setFormat: av_audio_format error: &mut err];
                                    OSError::from_nserror(err)?;
                                    let () = msg_send![bus, setEnabled: true];
                                }
                            }
                        }
                        let () = msg_send![au_audio_unit, setOutputEnabled: false];
                        let () = msg_send![au_audio_unit, setInputEnabled: true];

                        // The voice-processing unit manages its own device
                        // aggregation and fails initialization when pinned to
                        // a HAL device — it follows the system default input.
                        #[cfg(target_os = "macos")]
                        if !matches!(unit_query, AudioUnitQuery::VoiceInput) {
                            let mut err: ObjcId = nil;
                            let () = msg_send![au_audio_unit, setDeviceID: core_device_id error: &mut err];
                            OSError::from_nserror(err)?;
                        }

                        // Allocate after configuration
                        let mut err: ObjcId = nil;
                        let () = msg_send![au_audio_unit, allocateRenderResourcesAndReturnError: &mut err];
                        OSError::from_nserror(err)?;
                        // VPIO kept its native bus format — read back the
                        // ACTUAL sample rate + channel count so the input
                        // callback and downstream resamplers see the truth.
                        if matches!(unit_query, AudioUnitQuery::VoiceInput) {
                            let busses: ObjcId = msg_send![au_audio_unit, outputBusses];
                            let count: usize = msg_send![busses, count];
                            if count > 1 {
                                let bus: ObjcId = msg_send![busses, objectAtIndexedSubscript: 1usize];
                                let format: ObjcId = msg_send![bus, format];
                                if format != nil {
                                    let sample_rate: f64 = msg_send![format, sampleRate];
                                    let channel_count: u32 = msg_send![format, channelCount];
                                    if sample_rate > 0.0 {
                                        stream_desc.mSampleRate = sample_rate;
                                    }
                                    if channel_count > 0 {
                                        input_channels = channel_count as usize;
                                    }
                                    // eprintln!(
                                    //     "voice input: native format {}Hz {}ch",
                                    //     stream_desc.mSampleRate,
                                    //     input_channels
                                    // );
                                }
                            }
                        }

                        // VPIO defaults to voice-chat mode, which DUCKS all
                        // other app audio (music drops to a whisper). Request
                        // advanced ducking at the minimum level — AEC keeps
                        // working, other audio stays near full volume.
                        // macOS 14+/iOS 17+; older systems return an error we
                        // ignore (they keep the default ducking).
                        if matches!(unit_query, AudioUnitQuery::VoiceInput) {
                            #[repr(C)]
                            struct DuckingConfig {
                                enable_advanced_ducking: u8,
                                _pad: [u8; 3],
                                ducking_level: u32,
                            }
                            const OTHER_AUDIO_DUCKING_CONFIGURATION: u32 = 2108;
                            const DUCKING_LEVEL_MIN: u32 = 10;
                            const SCOPE_GLOBAL: u32 = 0;
                            #[link(name = "AudioToolbox", kind = "framework")]
                            extern "C" {
                                fn AudioUnitSetProperty(
                                    unit: *mut std::ffi::c_void,
                                    property_id: u32,
                                    scope: u32,
                                    element: u32,
                                    data: *const std::ffi::c_void,
                                    data_size: u32,
                                ) -> i32;
                            }
                            let raw_unit: *mut std::ffi::c_void =
                                msg_send![av_audio_unit, audioUnit];
                            if !raw_unit.is_null() {
                                // Standard (non-advanced) ducking at Min is
                                // the gentlest combination — advanced mode
                                // dips other audio hard on voice activity.
                                // MAKEPAD_VPIO_DUCKING=min|mid|max|default
                                // and MAKEPAD_VPIO_ADVANCED=1 override for
                                // experimentation.
                                let level = match relax_api::env::var("MAKEPAD_VPIO_DUCKING")
                                    .unwrap_or_default()
                                    .as_str()
                                {
                                    "mid" => 20,
                                    "max" => 30,
                                    "default" => 0,
                                    _ => DUCKING_LEVEL_MIN,
                                };
                                let advanced =
                                    relax_api::env::var("MAKEPAD_VPIO_ADVANCED").is_ok_and(|v| v == "1");
                                let config = DuckingConfig {
                                    enable_advanced_ducking: advanced as u8,
                                    _pad: [0; 3],
                                    ducking_level: level,
                                };
                                let status = AudioUnitSetProperty(
                                    raw_unit,
                                    OTHER_AUDIO_DUCKING_CONFIGURATION,
                                    SCOPE_GLOBAL,
                                    0,
                                    (&config as *const DuckingConfig).cast(),
                                    std::mem::size_of::<DuckingConfig>() as u32,
                                );
                                if status == 0 {
                                    // eprintln!(
                                    //     "voice input: other-audio ducking level {level} advanced {advanced}"
                                    // );
                                } else {
                                    eprintln!(
                                        "voice input: ducking config not applied (OSStatus {status})"
                                    );
                                }
                            }
                        }

                        let () = msg_send![au_audio_unit, startHardwareAndReturnError: &mut err];
                        OSError::from_nserror(err)?;

                        let block_ptr: ObjcId = msg_send![au_audio_unit, renderBlock];
                        let () = msg_send![block_ptr, retain];
                        render_block = Some(block_ptr);
                    }
                }
                #[cfg(target_os = "macos")]
                AudioUnitAccess::observe_audio_unit_termination(_change_signal, core_device_id);
                // Retain the AU handle only on SUCCESS (balanced by
                // release_audio_unit) — retaining earlier leaked it on any
                // error return. NOT av again: that historic double retain
                // made every IO unit immortal, so failed/stopped
                // VoiceProcessingIO units kept system-wide ducking engaged
                // until process exit.
                let () = msg_send![au_audio_unit, retain];
                Ok(AudioUnit {
                    render_block,
                    unit_query,
                    av_audio_unit,
                    au_audio_unit,
                    sample_rate: stream_desc.mSampleRate,
                    input_channels,
                })
            }
            let change_signal = change_signal.clone();
            match unsafe {
                inner(
                    change_signal,
                    core_device_id,
                    av_audio_unit,
                    error,
                    unit_query,
                )
            } {
                Err(err) => {
                    // Release the instantiated unit on failure or it leaks
                    // FOREVER — a failed-but-alive VoiceProcessingIO unit
                    // keeps the system-wide voice-chat ducking engaged until
                    // the process dies.
                    if av_audio_unit != nil {
                        let () = unsafe { msg_send![av_audio_unit, release] };
                    }
                    unit_callback(Err(format!("{:?}", err)))
                }
                Ok(device) => unit_callback(Ok(device)),
            }
        });

        // Instantiate output audio unit
        let () = unsafe {
            msg_send![
                class!(AVAudioUnit),
                instantiateWithComponentDescription: unit_info.desc
                options: kAudioComponentInstantiation_LoadOutOfProcess
                completionHandler: &instantiation_handler
            ]
        };
    }
}

#[derive(Copy, Clone, Debug)]
pub enum AudioUnitQuery {
    Output,
    Input,
    /// Input through the OS voice-processing unit (echo cancellation).
    VoiceInput,
}
unsafe impl Send for AudioUnitQuery {}
unsafe impl Sync for AudioUnitQuery {}

#[derive(Clone, Debug)]
pub struct AudioUnitInfo {
    pub unit_query: AudioUnitQuery,
    desc: AudioComponentDescription,
}

unsafe impl Send for AudioUnit {}
unsafe impl Sync for AudioUnit {}
pub struct AudioUnit {
    av_audio_unit: ObjcId,
    au_audio_unit: ObjcId,
    render_block: Option<ObjcId>,
    unit_query: AudioUnitQuery,
    sample_rate: f64,
    /// Channel count the input render block delivers (VPIO native is mono).
    input_channels: usize,
}

impl AudioUnit {
    /// Output: the unit's provider calls the slot's entry with the block to fill.
    pub fn set_output_provider(&self, slot: Slot, device: u64, sample_rate: f64) {
        match self.unit_query {
            AudioUnitQuery::Output => (),
            x => panic!("cannot call set_output_provider on this device {:?}", x),
        }
        let output_provider = objc_block!(
            move | _flags: *mut u32,
            time_stamp: *const AudioTimeStamp,
            frame_count: u32,
            _input_bus_number: u64,
            buffers: *mut AudioBufferList |: i32 {
                let buffers_ref = unsafe {&*buffers};
                let frames = frame_count as usize;
                let channels = (buffers_ref.mNumberBuffers as usize).min(MAX_AUDIO_BUFFERS);
                let mut planes = [std::ptr::null_mut::<f32>(); MAX_AUDIO_BUFFERS];
                for i in 0..channels {
                    let plane = buffers_ref.mBuffers[i].mData as *mut f32;
                    // an entry that writes less than a block leaves silence
                    unsafe { std::ptr::write_bytes(plane, 0, frames) };
                    planes[i] = plane;
                }
                slot.with(|entry| {
                    let (sample_time, host_time, rate_scalar) = unsafe { ((*time_stamp).mSampleTime, (*time_stamp).mHostTime, (*time_stamp).mRateScalar) };
                    let mut block = AudioBlock { device, sample_rate, sample_time, host_time, rate_scalar, has_time: 1, frames: frame_count, channels: channels as u32, planes: planes.as_mut_ptr() };
                    entry.call(&mut block);
                });
                0
            }
        );
        let () = unsafe { msg_send![self.au_audio_unit, setOutputProvider: &output_provider] };
    }

    pub fn clear_output_provider(&mut self) {
        unsafe {
            let () = msg_send![self.au_audio_unit, setOutputProvider: nil];
        }
    }

    /// Input: the handler renders the captured block and calls the slot's entry with it.
    pub fn set_input_handler(&self, slot: Slot, device: u64, sample_rate: f64) {
        match self.unit_query {
            AudioUnitQuery::Input | AudioUnitQuery::VoiceInput => (),
            x => panic!("cannot call set_input_handler on this device {:?}", x),
        }
        if let Some(render_block) = self.render_block {
            // SAFETY: the unit copies the handler and retains its render block until hardware stops.
            // The serial IO callback lends a non-null timestamp for this call, if present. Each
            // output plane points into exclusive scratch for at most `most` frames during render.
            unsafe {
                let input_channels = self.input_channels.max(1);
                // The captured block lives here between calls, allocated now for the most the unit
                // renders at once (its contract): a block only changes `frames`, never allocates.
                // Only the unit's IO thread uses it, one block at a time.
                let most: u32 = msg_send![self.au_audio_unit, maximumFramesToRender];
                let most = (most as usize).max(4096);
                let scratch = makepad_lock_free::Slot::new(Some(Planar::new(most, input_channels)));
                let input_handler = objc_block!(move |_flags: *mut u32, time_stamp: *const AudioTimeStamp, frame_count: u32, _input_bus_number: u64| {
                    let frames = frame_count as usize;
                    // past its own maximum the unit renders nothing
                    if frames > most { return }
                    scratch.with(|buffer| {
                        buffer.frames = frames;
                        let mut flags = 0u32;
                        let mut buffer_list = AudioBufferList { mNumberBuffers: input_channels.min(MAX_AUDIO_BUFFERS) as u32, mBuffers: [_AudioBuffer { mNumberChannels: 0, mDataByteSize: 0, mData: 0 as *mut ::std::os::raw::c_void }; MAX_AUDIO_BUFFERS] };
                        for i in 0..input_channels.min(MAX_AUDIO_BUFFERS) {
                            buffer_list.mBuffers[i] = _AudioBuffer { mNumberChannels: 0, mDataByteSize: (frames * 4) as u32, mData: buffer.channel_mut(i).as_mut_ptr() as *mut ::std::os::raw::c_void };
                        }
                        // For RemoteIO/VoiceProcessingIO input, use bus 1
                        let bus_index = 1u64;
                        let status = objc_block_invoke!(render_block, invoke(
                            (&mut flags as *mut u32): *mut u32,
                            (time_stamp): *const AudioTimeStamp,
                            (frame_count): u32,
                            (bus_index): u64,
                            (&mut buffer_list as *mut AudioBufferList): *mut AudioBufferList,
                            (nil): ObjcId
                        ) -> i32);
                        if status != 0 { return; }
                        let time = (!time_stamp.is_null()).then(|| {
                            ((*time_stamp).mSampleTime, (*time_stamp).mHostTime, (*time_stamp).mRateScalar)
                        });
                        call_input(&slot, device, time, sample_rate, buffer);
                    });
                });
                let () = msg_send![self.au_audio_unit, setInputHandler: &input_handler];
            }
        }
    }

    pub fn clear_input_handler(&mut self) {
        unsafe {
            let () = msg_send![self.au_audio_unit, setInputHandler: nil];
        }
    }

    pub fn stop_hardware(&mut self) {
        unsafe {
            let () = msg_send![self.au_audio_unit, stopHardware];
        }
    }

    pub fn release_audio_unit(&mut self) {
        unsafe {
            // Full teardown, not just refcounts: a VoiceProcessingIO unit keeps the system-wide
            // voice-chat session (and its ducking of other apps' audio) alive until its render
            // resources are deallocated, and the retained render_block otherwise pins the unit
            // for the life of the process.
            let () = msg_send![self.au_audio_unit, stopHardware];
            let () = msg_send![self.au_audio_unit, deallocateRenderResources];
            if let Some(render_block) = self.render_block.take() {
                let () = msg_send![render_block, release];
            }
            let () = msg_send![self.av_audio_unit, release];
            self.av_audio_unit = nil;
            let () = msg_send![self.au_audio_unit, release];
            self.au_audio_unit = nil;
        }
    }
}

impl Drop for AudioUnitAccess {
    fn drop(&mut self) {
        // streams stop before their slots go
        for list in [&self.audio_inputs, &self.audio_outputs] {
            let mut units = list.lock().unwrap_or_else(|e| e.into_inner());
            for running in units.iter_mut() {
                if let Some(unit) = &mut running.audio_unit {
                    unit.stop_hardware();
                    unit.clear_input_handler();
                    unit.clear_output_provider();
                    unit.release_audio_unit();
                }
            }
            units.clear();
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    extern "C" {
        fn AudioHardwareCreateAggregateDevice(description: ObjcId, device: *mut AudioDeviceID) -> OSStatus;
        fn AudioHardwareDestroyAggregateDevice(device: AudioDeviceID) -> OSStatus;
    }

    struct PrivateOutput(AudioDeviceID);

    impl PrivateOutput {
        fn new(output: AudioDeviceID, name: &str) -> Self {
            // kAudioDevicePropertyDeviceUID is not in AudioObjectPropertySelector.
            let address = [u32::from_be_bytes(*b"uid "), AudioObjectPropertyScope::Global as u32, 0];
            let mut uid: CFStringRef = std::ptr::null();
            let mut size = std::mem::size_of_val(&uid) as u32;
            unsafe {
                let status = AudioObjectGetPropertyData(
                    output, address.as_ptr().cast(), 0, std::ptr::null(), &mut size, (&raw mut uid).cast(),
                );
                assert_eq!(status, 0, "could not read default output UID");
                let pool: ObjcId = msg_send![class!(NSAutoreleasePool), new];
                let sub: ObjcId = msg_send![class!(NSDictionary), dictionaryWithObject: uid as ObjcId forKey: str_to_nsstring("uid")];
                CFRelease(uid.cast());
                let subs: ObjcId = msg_send![class!(NSArray), arrayWithObject: sub];
                let dict: ObjcId = msg_send![class!(NSMutableDictionary), dictionary];
                let () = msg_send![dict, setObject: subs forKey: str_to_nsstring("subdevices")];
                let private: ObjcId = msg_send![class!(NSNumber), numberWithInt: 1i32];
                let () = msg_send![dict, setObject: private forKey: str_to_nsstring("private")];
                let () = msg_send![dict, setObject: str_to_nsstring(name) forKey: str_to_nsstring("name")];
                let () = msg_send![dict, setObject: str_to_nsstring(name) forKey: str_to_nsstring("uid")];
                let mut id = 0;
                let status = AudioHardwareCreateAggregateDevice(dict, &mut id);
                let () = msg_send![pool, drain];
                assert_eq!(status, 0, "could not create private output");
                Self(id)
            }
        }
    }

    impl Drop for PrivateOutput {
        fn drop(&mut self) {
            let status = unsafe { AudioHardwareDestroyAggregateDevice(self.0) };
            if status != 0 && !std::thread::panicking() {
                panic!("could not destroy private output ({status})");
            }
        }
    }

    fn pending(device_id: u64, open_id: u64) -> PendingEntry<u64> {
        PendingEntry { device_id, open_id, audio_unit: None }
    }

    #[test]
    fn pending_open_ignores_stale_completions() {
        let mut units = vec![pending(7, 1), pending(8, 2)];
        let mut installed = 0usize;
        let mut disposed = 0usize;

        // 1. Removed before async open completes: stale Ok disposes instead of panicking or attaching.
        units.retain(|v| v.device_id != 7);
        let res = finish_open_completion(
            &mut units,
            7,
            1,
            Ok(101),
            |_| installed += 1,
            |_| disposed += 1,
        );
        assert!(matches!(res, OpenResolution::DisposedStale));
        assert_eq!((installed, disposed), (0, 1));

        // 2. Removed and re-added with same device_id (open 3): stale Ok(2) disposes, stale Err(2)
        // is ignored without removing open 3.
        units.retain(|v| v.device_id != 8);
        units.push(pending(8, 3));
        let res = finish_open_completion(
            &mut units,
            8,
            2,
            Ok(102),
            |_| installed += 1,
            |_| disposed += 1,
        );
        assert!(matches!(res, OpenResolution::DisposedStale));
        assert_eq!((installed, disposed), (0, 2));

        let res = finish_open_completion(
            &mut units,
            8,
            2,
            Err("stale error".into()),
            |_| installed += 1,
            |_| disposed += 1,
        );
        assert!(matches!(res, OpenResolution::IgnoredStaleError));
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].open_id, 3);

        // 3. Matching open 3 succeeds: installs once, and duplicate completion for open 3 disposes.
        let res = finish_open_completion(
            &mut units,
            8,
            3,
            Ok(103),
            |_| installed += 1,
            |_| disposed += 1,
        );
        assert!(matches!(res, OpenResolution::Installed));
        assert_eq!((installed, disposed), (1, 2));
        assert_eq!(units[0].audio_unit, Some(103));

        let res = finish_open_completion(
            &mut units,
            8,
            3,
            Ok(104),
            |_| installed += 1,
            |_| disposed += 1,
        );
        assert!(matches!(res, OpenResolution::DisposedStale));
        assert_eq!((installed, disposed), (1, 3));

        // 4. Matching pending open error removes that entry and reports Failed.
        units.push(pending(9, 4));
        let res = finish_open_completion(
            &mut units,
            9,
            4,
            Err("real failure".into()),
            |_| installed += 1,
            |_| disposed += 1,
        );
        assert!(matches!(res, OpenResolution::Failed(_)));
        assert!(!units.iter().any(|v| v.device_id == 9));
    }

    #[test]
    fn private_output_appears_and_disappears() {
        let signal = Signal::new(0);
        let access = AudioUnitAccess::new(signal.clone());
        let output = {
            let mut audio = access.lock().unwrap();
            audio.update_device_list().unwrap();
            let descs = &audio.device_descs;
            let Some(default) = descs.iter().find(|d| d.desc.kind == device_kind::OUTPUT && d.desc.is_default) else {
                eprintln!("No default output available for a private aggregate");
                return;
            };
            if descs.iter().any(|d| d.core_device_id == default.core_device_id && d.desc.kind == device_kind::INPUT) {
                eprintln!("Default output is a duplex device, which cannot be the output-only subdevice");
                return;
            }
            default.core_device_id
        };

        let name = format!("Makepad HAL private output {}", std::process::id());
        let wait_for = |present| loop {
            let wake = &crate::Hal::global().sig;
            drop(wake.cv.wait_while(wake.signal.lock().unwrap(), |_| !signal.take()).unwrap());
            let devices = access.lock().unwrap().get_updated_descs();
            if devices.iter().any(|d| d.name == name && d.kind == device_kind::OUTPUT) == present {
                return;
            }
        };
        let aggregate = PrivateOutput::new(output, &name);
        wait_for(true);
        signal.take();
        drop(aggregate);
        wait_for(false);
    }
}
