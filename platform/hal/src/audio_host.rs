//! Audio devices supplied by the resident MakepadOS host.
#![forbid(unsafe_code)]

use crate::cmds::HalCmd;
use crate::media::{self, audio_dir, AudioDeviceInfo, AudioEntry, EntryChange};
use crate::session::{Session, World};
use std::sync::{Arc, OnceLock};

/// Called with the HAL's state held: nothing here waits. The host tells a changed list of devices
/// with [`crate::HostMsg::AudioDevices`].
pub trait MakepadOsAudioHost: Send + Sync + 'static {
    fn list_devices(&self) -> Vec<AudioDeviceInfo>;
    fn use_devices(&self, session: u32, dir: u32, options: u32, devices: &[u64]);
    /// The previous callback is retired, including any invocation in flight, once the change is
    /// finished.
    fn set_entry(&self, session: u32, dir: u32, index: u32, entry: Option<AudioEntry>) -> EntryChange;
    /// Returns the retirement of the session's callbacks.
    fn session_closed(&self, session: u32) -> Vec<EntryChange>;
}

static HOST: OnceLock<Arc<dyn MakepadOsAudioHost>> = OnceLock::new();

pub fn register(host: Arc<dyn MakepadOsAudioHost>) {
    HOST.set(host).unwrap_or_else(|_| panic!("an OS audio host is already registered"));
}

pub(crate) fn registered() -> Option<&'static dyn MakepadOsAudioHost> {
    HOST.get().map(Arc::as_ref)
}

pub(crate) fn dispatch(host: &dyn MakepadOsAudioHost, s: &mut Session, cmd: &HalCmd) -> bool {
    match *cmd {
        HalCmd::AudioUse { dir, options, devices } => {
            if matches!(dir, audio_dir::INPUT | audio_dir::OUTPUT) && devices.len() % 8 == 0 {
                host.use_devices(s.id, dir, options, &media::read_u64s(devices));
            } else {
                s.bad();
            }
        }
        HalCmd::AudioEntry { dir, index, entry, ctx } => {
            if matches!(dir, audio_dir::INPUT | audio_dir::OUTPUT) {
                s.entry_changes.push(host.set_entry(s.id, dir, index, AudioEntry::registered(entry, ctx)));
            } else {
                s.bad();
            }
        }
        _ => return false,
    }
    true
}

pub(crate) fn tell_devices(host: &dyn MakepadOsAudioHost, world: &mut World) {
    let bytes = media::pack_audio_devices(&host.list_devices());
    for sid in world.session_ids() {
        world.to_session(sid, |q| q.audio_devices(&bytes));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::event_tag;
    use crate::media::{AudioBlock, EntrySlot};
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn hal_audio_host_dispatch_and_device_list_roundtrip() {
        const DEVICE: u64 = 0x1234_5678_90ab_cdef;
        static CALLS: AtomicU32 = AtomicU32::new(0);
        extern "C" fn entry(ctx: *mut std::ffi::c_void, _: *mut AudioBlock) {
            CALLS.store(ctx as usize as u32, Ordering::Relaxed);
        }
        struct Host {
            sid: u32,
            slot: Arc<EntrySlot>,
            uses: AtomicU32,
        }
        impl MakepadOsAudioHost for Host {
            fn list_devices(&self) -> Vec<AudioDeviceInfo> {
                vec![AudioDeviceInfo {
                    id: DEVICE,
                    kind: audio_dir::OUTPUT,
                    is_default: true,
                    channels: 2,
                    has_failed: false,
                    name: "HDMI".into(),
                }]
            }
            fn use_devices(&self, sid: u32, dir: u32, options: u32, ids: &[u64]) {
                assert_eq!((sid, dir, options, ids), (self.sid, audio_dir::OUTPUT, 0, &[DEVICE][..]));
                self.uses.fetch_add(1, Ordering::Relaxed);
            }
            fn set_entry(&self, sid: u32, dir: u32, index: u32, entry: Option<AudioEntry>) -> EntryChange {
                assert_eq!((sid, dir, index), (self.sid, audio_dir::OUTPUT, 1));
                self.slot.begin_replace(entry)
            }
            fn session_closed(&self, _: u32) -> Vec<EntryChange> {
                vec![self.slot.begin_replace(None)]
            }
        }
        let mut world = World::new();
        let sid = world.open_session(1, 0, false, 1.0);
        let other = world.open_session(2, 0, false, 1.0);
        let host = Host { sid, slot: Arc::default(), uses: 0.into() };
        let s = world.session_mut(sid).unwrap();
        let dir = audio_dir::OUTPUT;
        assert!(dispatch(
            &host,
            s,
            &HalCmd::AudioUse { dir, options: 0, devices: &media::pack_u64s(&[DEVICE]) }
        ));
        assert_eq!(host.uses.load(Ordering::Relaxed), 1);
        for address in [entry as *const () as u64, 0] {
            dispatch(&host, s, &HalCmd::AudioEntry { dir, index: 1, entry: address, ctx: 42 });
            for change in s.entry_changes.drain(..) { change.finish(); }
            let called = host.slot.with(|e| {
                let mut planes = [[0f32]; 2];
                let mut pointers = [planes[0].as_mut_ptr(), planes[1].as_mut_ptr()];
                e.invoke(&mut AudioBlock {
                    device: DEVICE,
                    sample_rate: 48_000.,
                    sample_time: 0.,
                    host_time: 0,
                    rate_scalar: 1.,
                    has_time: 1,
                    frames: 1,
                    channels: 2,
                    planes: pointers.as_mut_ptr(),
                });
            });
            assert_eq!(called.is_some(), address != 0, "entry installation and retirement");
        }
        assert_eq!(CALLS.load(Ordering::Relaxed), 42, "callback saw the registered context");
        tell_devices(&host, &mut world);
        for id in [sid, other] {
            let mut lists = 0;
            world.session_mut(id).unwrap().events.drain_with(|event, data| {
                if event.tag == event_tag::AudioDevices {
                    assert_eq!(media::read_audio_devices(data), host.list_devices());
                    lists += 1;
                }
            });
            assert_eq!(lists, 1, "each session hears the device change exactly once");
        }
    }
}
