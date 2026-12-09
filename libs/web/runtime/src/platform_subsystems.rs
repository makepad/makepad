//! The per-lane platform API seam: every Google-compat lane (messaging, WebCrypto, Web Workers,
//! IndexedDB, contentEditable/Clipboard, WebAssembly, ServiceWorker/CacheStorage, and future
//! audio/rtc wiring) plugs in here with one field and one dispatcher line, without editing
//! `js_host.rs` or `session.rs` again.
//!
//! Dynamic `EventTarget` subclasses reuse `HostClass::EventTargetObj` (as `media_youtube_apis.rs`
//! and `mse_js.rs` do) and keep per-instance state in their lane struct keyed by `data_id`, so
//! `events_js.rs` needs no edits either. Non-EventTarget host classes allocate a dynamic
//! `HostClassId` in `install` through `WebHost::register_dynamic_class`.
#![forbid(unsafe_code)]

use crate::js_host::WebHost;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, HostClassId};

/// One field per lane, each `Default` so `WebHost::new` builds an empty set.
#[derive(Default)]
pub(crate) struct PlatformSubsystems {
    /// DevTools: the performance flags and the frame being timed, `$0`.
    pub devtools: crate::devtools_perf::DevToolsHostState,
    pub wiz: crate::messaging_js::WizState,
    pub codecs: crate::webcodecs_js::CodecsHost,
    pub crypto: crate::subtle_js::CryptoState,
    pub workers: crate::worker_js::WorkersState,
    pub idb: crate::idb_js::IdbHost,
    pub edit: crate::editable::EditSubsystem,
    #[cfg(feature = "wasm")]
    pub wasm: crate::wasm_host::WasmHost,
    pub sw_cache: crate::sw_js::SwCacheState,
    #[cfg(feature = "audio")]
    pub audio: crate::audio_host::WebAudioHost,
    #[cfg(feature = "rtc")]
    pub rtc: crate::rtc_js::RtcHostState,
    /// Web Locks and OPFS: per-realm bindings over the profile's shared `Arc<LockRegistry>` and
    /// `Arc<OpfsStore>` (`opfs_store::profile_storage`), which workers share through the config.
    pub locks: crate::locks_js::LocksState,
    pub opfs: crate::opfs_js::OpfsState,
    pub view_transitions: crate::view_transitions_js::VtState,
    /// What the host last heard about the document's sound (`session_ext`).
    pub audio_signals: crate::session_ext::AudioSignals,
    /// The document's WebTransport sessions and their network threads.
    pub webtransport: crate::webtransport_host::WebTransportHost,
}

impl PlatformSubsystems {
    /// Realm setup, once per document after the built-in interfaces: each lane registers its
    /// classes and prototypes and stores them in `h.sub.<field>`.
    pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
        crate::worker_js::prepare(h);
        crate::messaging_js::install(vm, h);
        crate::subtle_js::install(vm, h);
        crate::worker_js::install(vm, h);
        crate::idb_js::install(vm, h);
        crate::clipboard_js::install(vm, h);
        crate::editable_js::install(vm, h);
        #[cfg(feature = "wasm")]
        crate::wasm_js::install(vm, h);
        crate::cache_js::install(vm, h);
        crate::sw_js::install(vm, h);
        // rtc first: it registers the one MediaStream/MediaStreamTrack WebAudio also uses.
        #[cfg(feature = "rtc")]
        crate::rtc_js::install(vm, h);
        #[cfg(feature = "audio")]
        crate::audio_js::install(vm, h);
        let (locks, opfs) = crate::opfs_store::profile_storage(&h.config.shared_idb);
        crate::locks_js::install(vm, h, locks);
        crate::opfs_js::install(vm, h, opfs);
        crate::permissions_js::install(vm, h);
        crate::view_transitions_js::install(vm, h);
        if h.config.wire_profile != crate::WireProfile::SafariMacOs { crate::webtransport_js::install(vm, h); }
    }

    /// Whether `class` is one of the dynamic classes a lane registered.
    pub(crate) fn owns_class(&self, class: HostClassId) -> bool {
        #[cfg(feature = "wasm")]
        if self.wasm.owns_class(class) { return true; }
        #[cfg(feature = "rtc")]
        if self.rtc.owns_class(class) { return true; }
        self.codecs.owns_class(class) || self.wiz.owns_class(class)
            || self.crypto.owns_class(class)
            || self.workers.owns_class(class)
            || self.idb.owns_class(class)
            || self.edit.owns_class(class)
            || self.sw_cache.owns_class(class)
            || self.owns_audio_class(class)
            || self.locks.owns_class(class)
            || self.opfs.owns_class(class)
            || self.view_transitions.owns_class(class)
    }

    /// GC roots: the JS objects a lane keeps alive while it has work in flight.
    pub(crate) fn mark_roots(&mut self, tr: &mut GcTracer<'_>) {
        self.codecs.mark_roots(tr);
        self.wiz.mark_roots(tr);
        self.crypto.mark_roots(tr);
        self.workers.mark_roots(tr);
        self.idb.mark_roots(tr);
        self.edit.mark_roots(tr);
        #[cfg(feature = "wasm")]
        self.wasm.mark_roots(tr);
        self.sw_cache.mark_roots(tr);
        #[cfg(feature = "audio")]
        self.audio.mark_roots(tr);
        #[cfg(feature = "rtc")]
        self.rtc.mark_roots(tr);
        self.locks.mark_roots(tr);
        self.opfs.mark_roots(tr);
        self.view_transitions.mark_roots(tr);
    }

    /// Traces the JS values a live wrapper of one of the owned classes holds.
    pub(crate) fn trace_object(&mut self, class: HostClassId, id: u64, tr: &mut GcTracer<'_>) {
        if self.codecs.owns_class(class) { return self.codecs.trace(id, tr); }
        if self.wiz.owns_class(class) { return self.wiz.trace_object(class, id, tr); }
        // CryptoKey metadata is in the host wrapper's internal slots, traced by the VM.
        if self.workers.owns_class(class) { return self.workers.trace_object(class, id, tr); }
        if self.idb.owns_class(class) { return self.idb.trace_object(class, id, tr); }
        if self.edit.owns_class(class) { return self.edit.trace_object(class, id, tr); }
        #[cfg(feature = "wasm")]
        if self.wasm.owns_class(class) { return self.wasm.trace_object(class, id, tr); }
        if self.sw_cache.owns_class(class) { return self.sw_cache.trace_object(class, id, tr); }
        #[cfg(feature = "audio")]
        if self.audio.owns_class(class) { return self.audio.trace_object(class, id, tr); }
        #[cfg(feature = "rtc")]
        if self.rtc.owns_class(class) { return self.rtc.trace_object(class, id, tr); }
        if self.locks.owns_class(class) { return self.locks.trace_object(class, id, tr); }
        if self.opfs.owns_class(class) { return self.opfs.trace_object(class, id, tr); }
        if self.view_transitions.owns_class(class) { self.view_transitions.trace_object(class, id, tr); }
    }

    /// Drops the state behind a collected wrapper of one of the owned classes.
    pub(crate) fn finalize_object(&mut self, class: HostClassId, id: u64) {
        if self.codecs.owns_class(class) { return self.codecs.finalize(id); }
        if self.wiz.owns_class(class) { return self.wiz.finalize_object(class, id); }
        if self.crypto.owns_class(class) { return self.crypto.finalize_object(class, id); }
        if self.workers.owns_class(class) { return self.workers.finalize_object(class, id); }
        if self.idb.owns_class(class) { return self.idb.finalize_object(class, id); }
        if self.edit.owns_class(class) { return self.edit.finalize_object(class, id); }
        #[cfg(feature = "wasm")]
        if self.wasm.owns_class(class) { return self.wasm.finalize_object(class, id); }
        if self.sw_cache.owns_class(class) { return self.sw_cache.finalize_object(class, id); }
        #[cfg(feature = "audio")]
        if self.audio.owns_class(class) { return self.audio.finalize_object(class, id); }
        #[cfg(feature = "rtc")]
        if self.rtc.owns_class(class) { return self.rtc.finalize_object(class, id); }
        if self.locks.owns_class(class) { return self.locks.finalize_object(class, id); }
        if self.opfs.owns_class(class) { return self.opfs.finalize_object(class, id); }
        if self.view_transitions.owns_class(class) { self.view_transitions.finalize_object(class, id); }
    }

    /// Releases what outlives the document (threads, ports, open stores, host leases). Runs on
    /// navigation (`PageSession::reset_subsystems`) and again when the host drops, so each lane's
    /// `shutdown` must be idempotent.
    pub(crate) fn shutdown(&mut self) {
        self.codecs.shutdown();
        self.wiz.shutdown();
        self.crypto.shutdown();
        self.workers.shutdown();
        self.idb.shutdown();
        self.edit.shutdown();
        #[cfg(feature = "wasm")]
        self.wasm.shutdown();
        self.sw_cache.shutdown();
        #[cfg(feature = "audio")]
        self.audio.shutdown();
        #[cfg(feature = "rtc")]
        self.rtc.shutdown();
        // A navigated or dropped realm releases its Web Locks (waking other clients) and file locks.
        self.locks.shutdown();
        self.opfs.shutdown();
        self.view_transitions.shutdown();
        // Closes every WebTransport session and joins its thread.
        self.webtransport.shutdown();
    }

    #[cfg(feature = "audio")]
    fn owns_audio_class(&self, class: HostClassId) -> bool { self.audio.owns_class(class) }
    #[cfg(not(feature = "audio"))]
    fn owns_audio_class(&self, _: HostClassId) -> bool { false }

    /// The page saw a user gesture (activation): live `AudioContext`s waiting on autoplay start.
    pub(crate) fn on_user_gesture(&mut self) {
        #[cfg(feature = "audio")]
        self.audio.notify_user_gesture();
    }
}
