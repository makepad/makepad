//! The per-lane platform API seam: every Google-compat lane (messaging, WebCrypto, Web Workers,
//! IndexedDB, contentEditable/Clipboard, WebAssembly, ServiceWorker/CacheStorage, and future
//! audio/rtc wiring) plugs in here with one field and one dispatcher line, without editing
//! `js_host.rs` or `session.rs` again.
//!
//! Dynamic `EventTarget` subclasses reuse `HostClass::EventTargetObj` (as `media_youtube_apis.rs`
//! and `mse_js.rs` do) and keep per-instance state in their lane struct keyed by `data_id`, so
//! `events_js.rs` needs no edits either. Non-EventTarget host classes allocate a dynamic
//! `HostClassId` in `install` through `Vm::register_host_class`.
#![forbid(unsafe_code)]

use crate::js_host::WebHost;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, HostClassId, JsRuntime};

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
    pub pseudo_elements: crate::pseudo_element_js::PseudoElements,
    /// The global scopes of the documents' paint worklets.
    pub paint: crate::paint_worklet_js::PaintWorklets,
    pub highlights: crate::highlight_paint::Highlights,
    /// What the host last heard about the document's sound (`session_ext`).
    pub audio_signals: crate::session_ext::AudioSignals,
    /// The document's WebTransport sessions and their network threads.
    pub webtransport: crate::webtransport_host::WebTransportHost,
    /// The document's Relax JIT backends, made only while `RuntimeConfig::jit_enabled` is on.
    pub jit: jit::JitBackends,
}

// All dynamic host classes use the same ownership test for tracing and finalization.
// The caller falls through to the GPU bindings when no subsystem claimed the class.
macro_rules! subsystem_hooks {
    ($($(#[$attr:meta])* $field:ident),+ $(,)?) => {
        pub(crate) fn mark_roots(&mut self, tr: &mut GcTracer<'_>) {
            $($(#[$attr])* self.$field.mark_roots(tr);)+
            self.pseudo_elements.mark_roots(tr);
        }

        pub(crate) fn trace_object(&mut self, class: HostClassId, id: u64, tr: &mut GcTracer<'_>) -> bool {
            $(
                $(#[$attr])*
                if self.$field.owns_class(class) {
                    self.$field.trace_object(class, id, tr);
                    return true;
                }
            )+
            false
        }

        pub(crate) fn finalize_object(&mut self, class: HostClassId, id: u64) -> bool {
            $(
                $(#[$attr])*
                if self.$field.owns_class(class) {
                    self.$field.finalize_object(class, id);
                    return true;
                }
            )+
            false
        }

        /// Navigation and drop both release threads, ports, Web Locks, file locks and
        /// host leases. Each subsystem must tolerate a second shutdown.
        pub(crate) fn shutdown(&mut self) {
            $($(#[$attr])* self.$field.shutdown();)+
            self.webtransport.shutdown();
        }
    };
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
        crate::paint_worklet_js::install(vm, h);
        let (locks, opfs) = crate::opfs_store::profile_storage(&h.config.profile_id);
        crate::locks_js::install(vm, h, locks);
        crate::opfs_js::install(vm, h, opfs);
        crate::permissions_js::install(vm, h);
        crate::view_transitions_js::install(vm, h);
        crate::highlight_js::install(vm, h);
        crate::pseudo_element_js::install(vm, h);
        crate::cookie_store_js::install(vm, h);
        crate::webtransport_js::install(vm, h);
    }

    subsystem_hooks! {
        codecs, wiz, crypto, workers, idb, edit,
        #[cfg(feature = "wasm")] wasm,
        sw_cache,
        #[cfg(feature = "audio")] audio,
        #[cfg(feature = "rtc")] rtc,
        locks, opfs, view_transitions,
    }

    /// The page saw a user gesture (activation): live `AudioContext`s waiting on autoplay start.
    pub(crate) fn on_user_gesture(&mut self) {
        #[cfg(feature = "audio")]
        self.audio.notify_user_gesture();
    }
}

/// Whether this build can run the JIT: the `jit` feature on a supported 64-bit host OS/arch
/// (macOS/Linux/Android on aarch64/x86_64, or Windows on x86_64).
pub const JIT_SUPPORTED: bool = cfg!(all(
    feature = "jit",
    any(target_arch = "aarch64", target_arch = "x86_64"),
    any(target_os = "macos", target_os = "linux", target_os = "android", all(target_os = "windows", target_arch = "x86_64")),
));

/// One JIT backend's counters; all zero while the backend does not exist.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JitCounters {
    /// Functions compiled to native code, and those the backend left to the interpreter.
    pub compiled_funcs: u64,
    pub declined_funcs: u64,
    /// Entries into native code.
    pub jit_calls: u64,
    /// Native calls handed back to the interpreter.
    pub interpreter_fallbacks: u64,
    /// Executable code mappings made, and those still mapped.
    pub code_mappings_created: u64,
    pub live_code_mappings: u64,
}

/// The JIT of a page session as [`crate::PageSession::jit_stats`] reads it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JitStats {
    /// `RuntimeConfig::jit_enabled` as the session has it now.
    pub enabled: bool,
    /// [`JIT_SUPPORTED`].
    pub supported: bool,
    /// Whether the document's JavaScript runtime and WebAssembly store hold a backend.
    pub js_backend_active: bool,
    pub wasm_backend_active: bool,
    pub js: JitCounters,
    pub wasm: JitCounters,
}

/// The Relax backends behind `RuntimeConfig::jit_enabled`. Invariant: off, neither backend
/// exists and neither runtime holds one, so no executable page is mapped; turned off, both
/// runtimes drop their compiled code before the backends are dropped.
#[cfg(all(
    feature = "jit",
    any(target_arch = "aarch64", target_arch = "x86_64"),
    any(target_os = "macos", target_os = "linux", target_os = "android", all(target_os = "windows", target_arch = "x86_64")),
))]
mod jit {
    use super::{JitCounters, JitStats, PlatformSubsystems};
    use makepad_js::JsRuntime;
    use makepad_web_js_jit::{JsJitStatsSnapshot, RelaxJsJit};
    #[cfg(feature = "wasm")]
    use makepad_web_wasm_jit::{RelaxWasmJit, WasmJitStatsSnapshot};
    use std::sync::Arc;

    #[derive(Default)]
    pub(crate) struct JitBackends {
        js: Option<Arc<RelaxJsJit>>,
        #[cfg(feature = "wasm")]
        wasm: Option<Arc<RelaxWasmJit>>,
    }

    impl From<JsJitStatsSnapshot> for JitCounters {
        fn from(s: JsJitStatsSnapshot) -> Self {
            Self { compiled_funcs: s.compiled_funcs, declined_funcs: s.declined_funcs, jit_calls: s.jit_calls,
                interpreter_fallbacks: s.interpreter_fallbacks, code_mappings_created: s.code_mappings_created,
                live_code_mappings: s.live_code_mappings }
        }
    }

    #[cfg(feature = "wasm")]
    impl From<WasmJitStatsSnapshot> for JitCounters {
        fn from(s: WasmJitStatsSnapshot) -> Self {
            Self { compiled_funcs: s.compiled_funcs, declined_funcs: s.declined_funcs, jit_calls: s.jit_calls,
                interpreter_fallbacks: s.interpreter_fallbacks, code_mappings_created: s.code_mappings_created,
                live_code_mappings: s.live_code_mappings }
        }
    }

    impl PlatformSubsystems {
        /// On: makes the backends (once) and hands them to `js` and the Wasm store; a runtime
        /// that already holds its backend keeps it and its compiled code. Off: both runtimes drop
        /// their compiled code, then the backends go. Returns the released backends' counters,
        /// read after the runtimes let go and before the backends are dropped.
        pub(crate) fn set_jit(&mut self, on: bool, js: &mut JsRuntime) -> Option<JitStats> {
            if on {
                js.set_jit_backend(Some(self.jit.js.get_or_insert_with(|| Arc::new(RelaxJsJit::new())).clone()));
                #[cfg(feature = "wasm")]
                if self.wasm.store.jit_backend().is_none() {
                    self.wasm.store.set_jit_backend(Some(self.jit.wasm.get_or_insert_with(|| Arc::new(RelaxWasmJit::new())).clone()));
                }
                return None;
            }
            js.set_jit_backend(None);
            #[cfg(feature = "wasm")]
            self.wasm.store.set_jit_backend(None);
            // Both backends are made together, so the JS one stands for the pair.
            let released = self.jit.js.is_some().then(|| self.jit_stats(false, Some(&*js)));
            self.jit = JitBackends::default();
            released
        }
    }

    impl JitBackends {
        /// The JavaScript and WebAssembly backends' counters.
        pub(super) fn counters(&self) -> (JitCounters, JitCounters) {
            #[cfg(feature = "wasm")]
            let wasm = self.wasm.as_ref().map(|b| b.stats().into()).unwrap_or_default();
            #[cfg(not(feature = "wasm"))]
            let wasm = JitCounters::default();
            (self.js.as_ref().map(|b| b.stats().into()).unwrap_or_default(), wasm)
        }
    }
}

/// A build without the JIT: the switch is stored and changes nothing.
#[cfg(not(all(
    feature = "jit",
    any(target_arch = "aarch64", target_arch = "x86_64"),
    any(target_os = "macos", target_os = "linux", target_os = "android", all(target_os = "windows", target_arch = "x86_64")),
)))]
mod jit {
    use super::{JitCounters, JitStats, PlatformSubsystems};
    use makepad_js::JsRuntime;

    #[derive(Default)]
    pub(crate) struct JitBackends;

    impl PlatformSubsystems {
        pub(crate) fn set_jit(&mut self, _on: bool, _js: &mut JsRuntime) -> Option<JitStats> { None }
    }

    impl JitBackends {
        pub(super) fn counters(&self) -> (JitCounters, JitCounters) { Default::default() }
    }
}

impl PlatformSubsystems {
    /// O(1): two flags and two atomic snapshots.
    pub(crate) fn jit_stats(&self, enabled: bool, js: Option<&JsRuntime>) -> JitStats {
        let (js_counters, wasm) = self.jit.counters();
        JitStats { enabled, supported: JIT_SUPPORTED, js_backend_active: js.is_some_and(|js| js.jit_backend().is_some()),
            wasm_backend_active: self.wasm_jit_active(), js: js_counters, wasm }
    }

    #[cfg(feature = "wasm")]
    fn wasm_jit_active(&self) -> bool { self.wasm.store.jit_backend().is_some() }
    #[cfg(not(feature = "wasm"))]
    fn wasm_jit_active(&self) -> bool { false }
}

impl crate::PageSession {
    /// Turns the JIT on or off for this session and its dedicated workers without touching the
    /// profile's shared service-worker registry (used by `sw_thread` / `worker_thread` directly).
    pub(crate) fn set_local_jit_enabled(&mut self, enabled: bool) -> Option<JitStats> {
        self.config.jit_enabled = enabled;
        self.host.config.jit_enabled = enabled;
        self.host.sub.workers.set_jit_enabled(enabled);
        let js = self.js.as_mut()?;
        self.host.sub.set_jit(enabled, js)
    }

    /// Turns the JIT on or off: the shown document, its workers, its service-worker registry,
    /// and each later navigation. Off, the JavaScript runtime and the WebAssembly store drop their
    /// compiled code and then both backends are dropped. Returns the released backends' last
    /// counters (`live_code_mappings` is zero), else `None`.
    pub fn set_jit_enabled(&mut self, enabled: bool) -> Option<JitStats> {
        self.host.config.shared_sw_registry.set_jit_enabled(enabled);
        self.set_local_jit_enabled(enabled)
    }

    pub fn jit_enabled(&self) -> bool { self.config.jit_enabled }

    pub fn jit_stats(&self) -> JitStats { self.host.sub.jit_stats(self.config.jit_enabled, self.js.as_ref()) }
}
