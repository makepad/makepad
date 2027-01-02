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

use crate::js_host::with_host;
use late::{place, Group};
use makepad_js::error::JsResult;
use makepad_js::{GcTracer, HostClassId, JsContext, JsRuntime};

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
    /// The interfaces the document's realm gets when its script first touches one.
    pub late: late::LateInterfaces,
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
            self.late.mark_roots(tr);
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
    pub(crate) fn install(cx: &mut JsContext) -> JsResult<()> {
        place(cx, Group::Graphics)?;
        with_host(cx, |vm, h| {
            crate::worker_js::prepare(h);
            crate::messaging_js::install(vm, h);
            crate::subtle_js::install(vm, h);
            crate::worker_js::install(vm, h);
            Ok(())
        })?;
        place(cx, Group::IndexedDb)?;
        with_host(cx, |vm, h| {
            crate::clipboard_js::install(vm, h);
            crate::editable_js::install(vm, h);
            Ok(())
        })?;
        place(cx, Group::Wasm)?;
        with_host(cx, |vm, h| {
            crate::cache_js::install(vm, h);
            crate::sw_js::install(vm, h);
            Ok(())
        })?;
        // rtc first: it registers the one MediaStream/MediaStreamTrack WebAudio also uses.
        place(cx, Group::Rtc)?;
        place(cx, Group::Audio)?;
        with_host(cx, |vm, h| {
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
            crate::layout_worklet::install(vm, h);
            Ok(())
        })?;
        place(cx, Group::Codecs)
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

/// Interfaces few pages name: graphics, codecs, WebRTC, WebAudio, IndexedDB and WebAssembly.
/// The page's realm starts with a placeholder accessor under each of their names. The first
/// touch of any installs them all, in the usual order, and puts back what the page had changed
/// meanwhile, so script never sees a placeholder. A frame's realm copies the finished ones.
pub(crate) mod late {
    use crate::frame_proxy::trace_properties;
    use crate::js_host::{arg, own, with_host, WebHost};
    use makepad_js::error::JsResult;
    use makepad_js::object::SlotValue;
    use makepad_js::vm::Vm;
    use makepad_js::{Atom, GcTracer, JsBudget, JsContext, JsValue, NativeCallback, ObjId, PropFlags};

    type Property = (Atom, SlotValue, PropFlags);

    /// What is installed together, in the order the realm gets it.
    #[derive(Clone, Copy)]
    pub(crate) enum Group { Graphics, IndexedDb, Wasm, Rtc, Audio, Codecs }

    const GROUPS: [Group; 6] = [Group::Graphics, Group::IndexedDb, Group::Wasm, Group::Rtc, Group::Audio, Group::Codecs];

    struct Entry {
        holder: ObjId,
        /// The accessor that stands under the name.
        placeholder: Property,
        /// A property the realm has already, whose first use needs the others.
        real: Option<Property>,
    }

    #[derive(Default)]
    pub(crate) struct LateInterfaces {
        entries: Vec<Entry>,
        /// Script may run: the groups placed are still to be installed.
        waiting: bool,
        /// The realm's own functions of [`REFLECTION`].
        reflection: Vec<ObjId>,
        /// What the installers' own script uses of objects a frame's realm does not copy.
        kept: Vec<(ObjId, Property)>,
    }

    impl LateInterfaces {
        pub(super) fn mark_roots(&self, tr: &mut GcTracer<'_>) {
            for &function in &self.reflection { tr.mark_obj(function); }
            for &(holder, property) in &self.kept {
                tr.mark_obj(holder);
                trace_properties(tr, &[property]);
            }
            for entry in &self.entries {
                tr.mark_obj(entry.holder);
                trace_properties(tr, &[entry.placeholder]);
                trace_properties(tr, entry.real.as_slice());
            }
        }

        #[cfg(test)]
        pub(crate) fn waiting(&self) -> bool { self.waiting }
    }

    /// A worker's realm is small and has other interfaces.
    fn defers(h: &WebHost) -> bool {
        cfg!(all(feature = "webgl", feature = "webgpu", feature = "wasm", feature = "rtc", feature = "audio"))
            && h.config.worker_scope.is_none() && !h.config.skip_service_worker && !tests::eager()
    }

    /// Realm setup: installs `group`, or leaves its names for later.
    pub(crate) fn place(cx: &mut JsContext, group: Group) -> JsResult<()> {
        if with_host(cx, |_, h| Ok(defers(h)))? { with_host(cx, |vm, h| { group.defer(vm, h); Ok(()) }) } else { group.install(cx) }
    }

    impl Group {
        fn install(self, cx: &mut JsContext) -> JsResult<()> {
            match self {
                Group::Graphics => return crate::gpu_bridge::install(cx),
                Group::Codecs => return crate::webcodecs_js::install(cx),
                #[cfg(feature = "audio")]
                Group::Audio => return crate::audio_js::install(cx),
                _ => {}
            }
            with_host(cx, |vm, h| {
                match self {
                    Group::IndexedDb => crate::idb_js::install(vm, h),
                    #[cfg(feature = "wasm")]
                    Group::Wasm => crate::wasm_js::install(vm, h),
                    #[cfg(feature = "rtc")]
                    Group::Rtc => crate::rtc_js::install(vm, h),
                    _ => {}
                }
                Ok(())
            })
        }

        /// Placeholders for what [`Self::install`] would define under this configuration.
        fn defer(self, vm: &mut Vm, h: &mut WebHost) {
            use crate::gpu_bridge::{gate, Gate};
            use makepad_web_types::Web3dApi;
            match self {
                Group::Graphics => {
                    if gate(h, Web3dApi::WebGl2) == Gate::Allowed { globals(vm, h, WEBGL); }
                    match gate(h, Web3dApi::WebGpu) {
                        Gate::Allowed => globals(vm, h, WEBGPU),
                        Gate::Blocked => globals(vm, h, &["GPU"]),
                        Gate::Hidden => {}
                    }
                    if gate(h, Web3dApi::WebGpu) != Gate::Hidden { member!(vm, h, "Navigator", "gpu"); }
                    member!(vm, h, "HTMLCanvasElement", "toDataURL", set);
                    member!(vm, h, "HTMLCanvasElement", "getContext", set);
                    // These bring objects of the interfaces from another realm, or make them.
                    globals(vm, h, &["BroadcastChannel", "SpeechRecognition", "webkitSpeechRecognition"]);
                }
                Group::IndexedDb => {
                    globals(vm, h, &["Worker", "SharedWorker"]);
                    globals(vm, h, IDB);
                }
                Group::Wasm => globals(vm, h, &["WebAssembly"]),
                Group::Rtc => {
                    member!(vm, h, "Navigator", "serviceWorker");
                    globals(vm, h, &["MediaStream", "MediaStreamTrack", "MediaStreamTrackEvent"]);
                    let (devices, peers) = rtc_parts(h);
                    if devices {
                        globals(vm, h, &["MediaDeviceInfo", "MediaDevices"]);
                        member!(vm, h, "Navigator", "mediaDevices");
                    }
                    if peers { globals(vm, h, RTC); }
                }
                Group::Audio => {
                    if h.config.web_audio_policy == makepad_web_types::WebAudioPolicy::Disabled { return; }
                    globals(vm, h, AUDIO);
                    // The other worklets share it, so it is there from the start.
                    if h.try_bootstrap_root_proto("Worklet").is_none() {
                        crate::messaging_js::define_interface(vm, h, "Worklet", "", crate::messaging_js::illegal);
                    }
                    member!(vm, h, "Worklet", "addModule", hidden);
                    globals(vm, h, AUDIO_WORKLET);
                }
                Group::Codecs => {
                    globals(vm, h, CODEC_VALUES);
                    if crate::locks_js::secure_context(h) { globals(vm, h, CODECS); }
                    member!(vm, h, "HTMLCanvasElement", "transferControlToOffscreen", set);
                }
            }
        }
    }

    /// Whether WebRTC installs its devices, and its peer connections.
    #[cfg(feature = "rtc")]
    fn rtc_parts(h: &WebHost) -> (bool, bool) {
        let rtc = &h.config.rtc_config;
        (makepad_web_rtc::is_secure_context(&h.page.origin.to_string())
            || h.config.media_device_policy == makepad_web_types::rtc::MediaDevicePolicy::AllowAllForTests,
        rtc.enable_webrtc && rtc.webrtc_policy != makepad_web_types::rtc::WebRtcPolicy::Disabled)
    }
    #[cfg(not(feature = "rtc"))]
    fn rtc_parts(_: &WebHost) -> (bool, bool) { (false, false) }

    /// A placeholder for member `$name` of `$holder`; `set` for one script can assign, `hidden`
    /// for one that is not enumerable besides.
    macro_rules! member {
        ($vm:expr, $h:expr, $holder:literal, $name:literal) => { member!(@ $vm, $h, $holder, $name, None, true) };
        ($vm:expr, $h:expr, $holder:literal, $name:literal, set) => { member!(@set $vm, $h, $holder, $name, true) };
        ($vm:expr, $h:expr, $holder:literal, $name:literal, hidden) => { member!(@set $vm, $h, $holder, $name, false) };
        (@set $vm:expr, $h:expr, $holder:literal, $name:literal, $enumerable:expr) => {{
            let set = $vm.new_native_fn($name, 1, |cx, t, a| {
                let key = cx.vm.atoms.intern($name);
                install(cx)?;
                cx.set_v(t, key, arg(a, 0)).map(|_| JsValue::UNDEFINED)
            }, false);
            member!(@ $vm, $h, $holder, $name, Some(set), $enumerable)
        }};
        (@ $vm:expr, $h:expr, $holder:literal, $name:literal, $set:expr, $enumerable:expr) => {
            if let Some(holder) = $h.try_bootstrap_root_proto($holder) {
                let get = $vm.new_native_fn($name, 0, |cx, t, _| {
                    let key = cx.vm.atoms.intern($name);
                    install(cx)?;
                    read(cx, t, $holder, key)
                }, false);
                hold($vm, $h, holder, $name, SlotValue::Accessor { get: Some(get), set: $set }, $enumerable);
            }
        };
    }
    use member;

    /// Placeholders under global names. One bound function is both halves of each accessor: it is
    /// called with the name and, to assign, the value.
    fn globals(vm: &mut Vm, h: &mut WebHost, names: &[&str]) {
        let global = vm.global;
        let touch = vm.new_native_fn("", 1, |cx, _, a| {
            let name = cx.to_string(arg(a, 0))?.to_string();
            let key = cx.vm.atoms.intern(&name);
            install(cx)?;
            let global = JsValue::from_obj(cx.vm.global);
            match a.get(1) {
                Some(&value) => cx.set_v(global, key, value).map(|_| JsValue::UNDEFINED),
                None => cx.get_v(global, key),
            }
        }, false);
        for &name in names {
            let bound = vm.new_string(name);
            let f = vm.alloc_bound_fn(Some(vm.realm.function_proto), touch, JsValue::UNDEFINED, vec![bound]);
            let set = (name != "indexedDB").then_some(f);
            // Interface and namespace objects are not enumerable.
            let enumerable = !name.starts_with(|c: char| c.is_ascii_uppercase());
            hold(vm, h, global, name, SlotValue::Accessor { get: Some(f), set }, enumerable);
        }
    }

    /// Names that only trigger the installation stand for a property the realm has; without it
    /// (a configuration that leaves it out) there is nothing to trigger.
    const TRIGGERS: &[&str] = &["getContext", "serviceWorker", "BroadcastChannel", "Worker", "SharedWorker",
        "SpeechRecognition", "webkitSpeechRecognition"];

    fn hold(vm: &mut Vm, h: &mut WebHost, holder: ObjId, name: &str, slot: SlotValue, enumerable: bool) {
        let key = vm.atoms.intern(name);
        let real = vm.get_own(holder, key).map(|(slot, flags)| (key, slot, flags));
        if real.is_none() && TRIGGERS.contains(&name) { return; }
        let flags = real.map_or(PropFlags(PropFlags::CONFIGURABLE | if enumerable { PropFlags::ENUMERABLE } else { 0 }),
            |(_, _, flags)| PropFlags(flags.0 & !PropFlags::WRITABLE));
        // A data property's place, so that no half of a real accessor stays.
        vm.define_value(holder, key, JsValue::UNDEFINED, flags);
        vm.define_own(holder, key, slot, flags);
        h.sub.late.entries.push(Entry { holder, placeholder: (key, slot, flags), real });
    }

    /// The property under `key` of `holder` as script reads it from `t`.
    fn read(cx: &mut JsContext, t: JsValue, holder: &str, key: Atom) -> JsResult<JsValue> {
        let slot = with_host(cx, |vm, h| Ok(h.try_bootstrap_root_proto(holder).and_then(|holder| vm.get_own(holder, key))))?;
        match slot {
            Some((SlotValue::Data(value), _)) => Ok(value),
            Some((SlotValue::Accessor { get: Some(get), .. }, _)) => cx.call(JsValue::from_obj(get), t, &[]),
            _ => Ok(JsValue::UNDEFINED),
        }
    }

    /// The last step of realm setup, before any script of the page.
    pub(crate) fn seal(vm: &mut Vm, h: &mut WebHost) {
        if h.sub.late.entries.is_empty() { return; }
        h.sub.late.waiting = true;
        let holders = [own(vm, vm.global, "Object").as_obj(), own(vm, vm.global, "Reflect").as_obj(), Some(vm.realm.object_proto)];
        for (i, &(holder, name, _)) in REFLECTION.iter().enumerate() {
            let holder = holders[holder].expect("a built-in object");
            let key = vm.atoms.intern(name);
            let length = vm.atoms.intern("length");
            let Some((SlotValue::Data(function), flags)) = vm.get_own(holder, key) else { unreachable!("{name} is a built-in") };
            let function = function.as_obj().expect("a built-in function");
            let arguments = own_number(vm, function, length);
            h.sub.late.reflection.push(function);
            let hook = vm.new_native_fn(name, arguments, HOOKS[i], false);
            vm.define_value(holder, key, JsValue::from_obj(hook), flags);
        }
        for holder in [vm.realm.function_proto, vm.realm.array_iter_proto] {
            for key in vm.own_keys(holder) {
                if let Some((slot, flags)) = vm.get_own(holder, key) { h.sub.late.kept.push((holder, (key, slot, flags))); }
            }
        }
    }

    fn own_number(vm: &mut Vm, obj: ObjId, key: Atom) -> u16 {
        match vm.get_own(obj, key) { Some((SlotValue::Data(v), _)) => v.as_number().unwrap_or(0.0) as u16, _ => 0 }
    }

    /// The functions that see how a property is defined: the holder's place in [`seal`]'s list,
    /// the name, and which argument is the property's key. Without one the first argument's
    /// every property is seen.
    const REFLECTION: [(usize, &str, Option<usize>); 14] = [
        (0, "getOwnPropertyDescriptor", Some(1)), (0, "defineProperty", Some(1)), (0, "getOwnPropertyDescriptors", None),
        (0, "defineProperties", None), (0, "freeze", None), (0, "seal", None), (0, "isFrozen", None), (0, "isSealed", None),
        (1, "getOwnPropertyDescriptor", Some(1)), (1, "defineProperty", Some(1)),
        (2, "__lookupGetter__", Some(0)), (2, "__lookupSetter__", Some(0)),
        (2, "__defineGetter__", Some(0)), (2, "__defineSetter__", Some(0)),
    ];
    const HOOKS: [NativeCallback; REFLECTION.len()] = [hook::<0>, hook::<1>, hook::<2>, hook::<3>, hook::<4>, hook::<5>, hook::<6>,
        hook::<7>, hook::<8>, hook::<9>, hook::<10>, hook::<11>, hook::<12>, hook::<13>];

    fn hook<const I: usize>(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> { reflect(cx, t, a, I) }

    /// Reflection function `i`, once no placeholder is where it looks.
    fn reflect(cx: &mut JsContext, t: JsValue, a: &[JsValue], i: usize) -> JsResult<JsValue> {
        let name = REFLECTION[i].2.map(|at| arg(a, at));
        let key = match name {
            Some(name) if name.is_string() => Some(cx.to_property_key(name)?),
            _ => None,
        };
        let (function, seen) = with_host(cx, |vm, h| {
            let late = &h.sub.late;
            let seen = late.waiting && match (name, key) {
                (_, Some(key)) => late.entries.iter().any(|e| e.placeholder.0 == key),
                // A key object says its name only once.
                (Some(name), None) => name.is_object(),
                (None, _) => arg(a, 0).as_obj().is_some_and(|o| vm.is_proxy(o) || late.entries.iter().any(|e| e.holder == o)),
            };
            Ok((JsValue::from_obj(late.reflection[i]), seen))
        })?;
        if seen { install(cx)?; }
        cx.call(function, t, a)
    }

    fn put(vm: &mut Vm, holder: ObjId, (key, slot, flags): Property) { vm.define_own(holder, key, slot, flags); }

    /// Changes of the page's, undone while the installers read the realm: the property as the
    /// page left it, or `None` where the page deleted it.
    type Changes = Vec<(ObjId, Atom, Option<Property>)>;

    /// Installs every group still waiting into the page's realm. No script of the page's runs in
    /// it, and the one of the installers' own does not meet the page's limits.
    pub(crate) fn install(cx: &mut JsContext) -> JsResult<()> {
        let mark = cx.root_mark();
        let Some((entries, changes, budget, fuel)) = with_host(cx, |vm, h| {
            if !std::mem::take(&mut h.sub.late.waiting) { return Ok(None); }
            debug_assert_eq!(vm.current_realm().0, 0, "frames copy a finished realm");
            let entries = std::mem::take(&mut h.sub.late.entries);
            let kept = std::mem::take(&mut h.sub.late.kept);
            let mut changes = Changes::new();
            for &Entry { holder, placeholder: (key, slot, flags), real } in &entries {
                let now = vm.get_own(holder, key).map(|(slot, flags)| (key, slot, flags));
                if now.is_none_or(|now| now.1 != slot) { changes.push((holder, key, now)); }
                put(vm, holder, real.unwrap_or((key, SlotValue::Data(JsValue::UNDEFINED), flags)));
            }
            restore_read(vm, h, &entries, &kept, &mut changes);
            // The page's own limits are for its script, wherever it is when it touches a name.
            let page = vm.budget;
            vm.budget.max_heap_bytes = page.max_heap_bytes.max(JsBudget::default().max_heap_bytes).saturating_add(64 << 20);
            vm.budget.max_call_depth = page.max_call_depth.saturating_add(64);
            if page.max_native_stack_bytes != 0 { vm.budget.max_native_stack_bytes = page.max_native_stack_bytes.saturating_add(256 << 10); }
            // Many times what it takes, and too little to come to the next poll of the page's clock.
            let fuel = std::mem::replace(&mut vm.fuel, makepad_js::jit::POLL_MASK);
            Ok(Some((entries, changes, page, fuel)))
        })? else { return Ok(()) };
        // Nothing else holds what the page had while a script runs.
        for &(holder, key, change) in &changes {
            cx.root_atom(key);
            if let Some(change) = change { root(cx, holder, change); }
        }
        let installed = GROUPS.into_iter().try_for_each(|group| group.install(cx));
        with_host(cx, |vm, h| {
            (vm.budget, vm.fuel) = (budget, fuel);
            finish(vm, h, &entries);
            for (holder, key, change) in changes {
                match change {
                    Some(property) => put(vm, holder, property),
                    None => { vm.delete_own(holder, key); }
                }
            }
            Ok(())
        })?;
        cx.root_reset(mark);
        installed
    }

    fn root(cx: &mut JsContext, holder: ObjId, (key, slot, _): Property) {
        cx.root(JsValue::from_obj(holder));
        cx.root_atom(key);
        match slot {
            SlotValue::Data(value) => { cx.root(value); }
            SlotValue::Accessor { get, set } => for f in [get, set].into_iter().flatten() { cx.root(JsValue::from_obj(f)); }
        }
    }

    /// Puts back, as they were before any script, the properties the installers read. The window's
    /// `navigator` is still a plain value to them.
    fn restore_read(vm: &mut Vm, h: &WebHost, entries: &[Entry], kept: &[(ObjId, Property)], changes: &mut Changes) {
        let global = vm.global;
        let key = vm.atoms.intern("navigator");
        if let Some(value) = crate::window_attributes::value(vm, h, global, "navigator") {
            changes.push((global, key, vm.get_own(global, key).map(|(slot, flags)| (key, slot, flags))));
            put(vm, global, (key, SlotValue::Data(value), PropFlags::DEFAULT));
        }
        let mut held: Vec<(ObjId, &[Property])> = Vec::new();
        for name in ["Uint8Array", "Object", "Function", "WeakMap", "Map", "Symbol", "fetch", "URL", "Worklet"] {
            let key = vm.atoms.intern(name);
            if let Some(property) = h.frames.pristine_root_props.iter().find(|p| p.0 == key) { held.push((global, std::slice::from_ref(property))); }
        }
        held.extend(kept.iter().map(|(holder, property)| (*holder, std::slice::from_ref(property))));
        // A property descriptor inherits from here.
        for name in ["get", "set", "value", "writable", "enumerable", "configurable"] {
            let (holder, key) = (vm.realm.object_proto, vm.atoms.intern(name));
            if let Some((slot, flags)) = vm.get_own(holder, key) {
                changes.push((holder, key, Some((key, slot, flags))));
                vm.delete_own(holder, key);
            }
        }
        let object = h.frames.pristine_root_props.iter().find(|p| vm.atoms.to_rc(p.0).as_ref() == "Object").and_then(|p| match p.1 {
            SlotValue::Data(value) => value.as_obj(),
            _ => None,
        });
        let interfaces = ["Event", "EventTarget", "HTMLCanvasElement", "MessagePort", "Navigator", "ReadableStream",
            "ReadableStreamDefaultReader", "Response", "Worklet"];
        let typed = vm.realm.typed_array_ctor;
        let builtins = [vm.realm.array_proto, vm.realm.buffer_proto, vm.realm.data_view_proto, vm.realm.promise_ctor,
            vm.realm.promise_proto, typed, vm.realm.collection_protos[0], vm.realm.collection_protos[1]];
        let typed_proto = h.frames.pristine_objs.get(&typed).and_then(|o| o.props.iter().find_map(|&(key, slot, _)| match slot {
            SlotValue::Data(v) if key == Atom::PROTOTYPE => v.as_obj(),
            _ => None,
        }));
        for obj in interfaces.into_iter().filter_map(|name| h.try_bootstrap_root_proto(name)).chain(builtins).chain(typed_proto).chain(object) {
            if let Some(snapshot) = h.frames.pristine_objs.get(&obj) { held.push((obj, &snapshot.props)); }
        }
        for (holder, properties) in held {
            for &property in properties {
                // The snapshot has the placeholder itself there.
                if entries.iter().any(|e| (e.holder, e.placeholder.0) == (holder, property.0)) { continue; }
                let now = vm.get_own(holder, property.0).map(|(slot, flags)| (property.0, slot, flags));
                if now.is_some_and(|now| now.1 == property.1) { continue; }
                changes.push((holder, property.0, now));
                put(vm, holder, property);
            }
        }
    }

    /// What realm setup does after its installers, for the names of `entries`.
    fn finish(vm: &mut Vm, h: &mut WebHost, entries: &[Entry]) {
        for entry in entries {
            let (holder, key) = (entry.holder, entry.placeholder.0);
            let Some((slot, flags)) = vm.get_own(holder, key) else { continue };
            if entry.real.is_none() && matches!(slot, SlotValue::Data(v) if v.is_undefined()) {
                vm.delete_own(holder, key);
                continue;
            }
            if entry.real.is_none() && holder == vm.global && vm.atoms.to_rc(key).starts_with(|c: char| c.is_ascii_uppercase()) {
                put(vm, holder, (key, slot, PropFlags(flags.0 & !PropFlags::ENUMERABLE)));
            }
        }
        let names: Vec<(ObjId, Atom)> = entries.iter().map(|e| (e.holder, e.placeholder.0)).collect();
        crate::frame_proxy::snapshot_late(vm, h, &names);
    }

    const WEBGL: &[&str] = &[
        "WebGLRenderingContext", "WebGL2RenderingContext", "WebGLBuffer", "WebGLFramebuffer", "WebGLProgram",
        "WebGLRenderbuffer", "WebGLShader", "WebGLTexture", "WebGLUniformLocation", "WebGLActiveInfo",
        "WebGLShaderPrecisionFormat", "WebGLContextEvent", "WebGLQuery", "WebGLSampler", "WebGLSync",
        "WebGLTransformFeedback", "WebGLVertexArrayObject",
    ];
    const WEBGPU: &[&str] = &[
        "GPU", "GPUAdapter", "GPUAdapterInfo", "GPUSupportedFeatures", "WGSLLanguageFeatures",
        "GPUSupportedLimits", "GPUDevice", "GPUDeviceLostInfo", "GPUQueue", "GPUCanvasContext", "GPUBuffer",
        "GPUTexture", "GPUTextureView", "GPUExternalTexture", "GPUSampler", "GPUShaderModule",
        "GPUCompilationInfo", "GPUCompilationMessage", "GPUQuerySet", "GPUBindGroupLayout", "GPUBindGroup",
        "GPUPipelineLayout", "GPURenderPipeline", "GPUComputePipeline", "GPUCommandEncoder",
        "GPURenderPassEncoder", "GPUComputePassEncoder", "GPURenderBundleEncoder", "GPURenderBundle",
        "GPUCommandBuffer", "GPUError", "GPUValidationError", "GPUOutOfMemoryError", "GPUInternalError",
        "GPUPipelineError", "GPUUncapturedErrorEvent", "GPUBufferUsage", "GPUTextureUsage", "GPUShaderStage",
        "GPUColorWrite", "GPUMapMode",
    ];
    const IDB: &[&str] = &[
        "DOMStringList", "IDBFactory", "IDBDatabase", "IDBTransaction", "IDBObjectStore", "IDBIndex",
        "IDBKeyRange", "IDBVersionChangeEvent", "IDBRequest", "IDBOpenDBRequest", "IDBCursor",
        "IDBCursorWithValue", "IDBRecord", "indexedDB",
    ];
    const RTC: &[&str] = &[
        "RTCError", "RTCPeerConnectionIceEvent", "RTCPeerConnectionIceErrorEvent", "RTCTrackEvent",
        "RTCDataChannelEvent", "RTCErrorEvent", "RTCDTMFToneChangeEvent", "RTCSessionDescription",
        "RTCIceCandidate", "RTCStatsReport", "RTCRtpTransceiver", "RTCRtpSender", "RTCDTMFSender",
        "RTCRtpReceiver", "RTCSctpTransport", "RTCDtlsTransport", "RTCIceTransport", "RTCIceCandidatePair",
        "RTCCertificate", "RTCDataChannel", "RTCPeerConnection",
    ];
    /// What comes before `Worklet`, and after it.
    const AUDIO: &[&str] = &[
        "AudioParam", "AudioBuffer", "PeriodicWave", "AudioListener", "OfflineAudioCompletionEvent", "AudioNode",
        "AudioDestinationNode", "AudioScheduledSourceNode", "GainNode", "OscillatorNode", "AudioBufferSourceNode",
        "ConstantSourceNode", "BiquadFilterNode", "IIRFilterNode", "DelayNode", "StereoPannerNode", "PannerNode",
        "DynamicsCompressorNode", "WaveShaperNode", "ConvolverNode", "ChannelSplitterNode", "ChannelMergerNode",
        "AnalyserNode", "MediaElementAudioSourceNode", "MediaStreamAudioSourceNode",
        "MediaStreamTrackAudioSourceNode", "MediaStreamAudioDestinationNode", "AudioProcessingEvent",
        "ScriptProcessorNode", "AudioSinkInfo", "AudioPlaybackStats", "BaseAudioContext", "AudioContext",
        "OfflineAudioContext",
    ];
    const AUDIO_WORKLET: &[&str] = &["AudioWorklet", "AudioParamMap", "AudioWorkletNode"];
    const CODEC_VALUES: &[&str] = &[
        "VideoFrame", "AudioData", "EncodedAudioChunk", "EncodedVideoChunk", "OffscreenCanvas",
        "OffscreenCanvasRenderingContext2D", "ImageBitmap", "createImageBitmap",
    ];
    const CODECS: &[&str] = &[
        "AudioEncoder", "AudioDecoder", "VideoEncoder", "VideoDecoder", "ImageDecoder", "ImageTrackList",
        "ImageTrack",
    ];

    #[cfg(not(test))]
    mod tests { pub(super) fn eager() -> bool { false } }
    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::{PageSession, RtcPolicyConfig, RuntimeConfig, WebRtcPolicy};
        use makepad_web_types::{FixedTextMeasurer, MockGpuBackend, PageCommand, Size, WebAudioPolicy, WebGpuPolicy};
        use std::cell::Cell;
        use std::collections::HashMap;
        use std::fmt::Write;
        use std::sync::Arc;

        thread_local!(static EAGER: Cell<bool> = const { Cell::new(false) });
        pub(super) fn eager() -> bool { EAGER.get() }

        fn load(url: &str, script: &str, config: RuntimeConfig, eager: bool) -> PageSession {
            EAGER.set(eager);
            let mut page = PageSession::new(Size { width: 200.0, height: 100.0 }, config);
            let html = format!("<!doctype html><body><canvas></canvas><script>{script}</script>");
            page.handle_command(PageCommand::LoadHtml { base_url: url.into(), html }, &mut FixedTextMeasurer::default());
            EAGER.set(false);
            page
        }

        fn eval(page: &mut PageSession, source: &str) -> String {
            let js = page.js.as_mut().unwrap();
            let value = js.eval_with_host(source, "late.js", &mut page.host).unwrap();
            js.with_context(Some(&mut page.host), |cx| Ok(cx.to_string(value)?.to_string())).unwrap()
        }

        fn open_config() -> RuntimeConfig {
            RuntimeConfig {
                web_gpu_policy: WebGpuPolicy::AllowAll, gpu_backend: Some(Arc::new(MockGpuBackend::new())),
                web_audio_policy: WebAudioPolicy::AllowAll,
                rtc_config: RtcPolicyConfig { enable_webrtc: true, webrtc_policy: WebRtcPolicy::AllowAll, ..Default::default() },
                ..Default::default()
            }
        }

        /// Everything the global and the interface prototypes lead to: each object by the order
        /// it is met in, with its prototype and its properties in order. Atoms the engine made
        /// for itself are left out: their order is that of the installation.
        fn realm(page: &mut PageSession) -> String {
            page.js.as_mut().unwrap().with_context(Some(&mut page.host), |cx| with_host(cx, |vm, h| {
                let mut names: Vec<_> = h.bootstrap_root_protos().collect();
                names.sort_by_key(|p| p.0);
                let mut order = vec![vm.global];
                let mut out = String::new();
                for (name, proto) in names { writeln!(out, "{name}").unwrap(); order.push(proto); }
                let mut ids: HashMap<ObjId, usize> = HashMap::new();
                order.retain(|&o| { let id = ids.len(); let new = !ids.contains_key(&o); if new { ids.insert(o, id); } new });
                let mut at = 0;
                while let Some(&obj) = order.get(at) {
                    let mut id = |o: ObjId, order: &mut Vec<ObjId>| *ids.entry(o).or_insert_with(|| { order.push(o); order.len() - 1 });
                    let constructs = vm.is_constructor(JsValue::from_obj(obj));
                    let proto = vm.object_proto(obj).map(|p| id(p, &mut order));
                    writeln!(out, "#{at} {:?} {constructs} {proto:?} {}", vm.object_class(obj), vm.heap.obj(obj).extensible()).unwrap();
                    for key in vm.own_keys(obj) {
                        let Some((slot, flags)) = vm.get_own(obj, key) else { continue };
                        let mut say = |v: JsValue| match v.as_obj() {
                            Some(o) => format!("#{}", id(o, &mut order)),
                            None if v.is_string() => vm.str_of(v.as_str_id().unwrap()).to_owned(),
                            // Times differ from run to run.
                            None if v.as_number().is_some_and(|n| n.fract() != 0.0 || n > 1e9) => "number".into(),
                            None => format!("{v:?}"),
                        };
                        let slot = match slot {
                            SlotValue::Data(v) => say(v),
                            SlotValue::Accessor { get, set } => {
                                let [get, set] = [get, set].map(|f| f.map(|f| say(JsValue::from_obj(f))));
                                format!("{get:?} {set:?}")
                            }
                        };
                        writeln!(out, "  {} {} {slot}", vm.atoms.to_rc(key), flags.0).unwrap();
                    }
                    at += 1;
                }
                Ok(out)
            })).unwrap()
        }

        #[track_caller]
        fn assert_same_realm(url: &str, script: &str, touch: &str, config: fn() -> RuntimeConfig) {
            let [mut eager, mut late] = [true, false].map(|eager| load(url, script, config(), eager));
            assert!(late.host.sub.late.waiting(), "{url}: the script touched nothing");
            assert_eq!(eval(&mut eager, touch), eval(&mut late, touch), "{url}: {touch}");
            assert!(!late.host.sub.late.waiting(), "{url}: {touch}");
            assert_equal_realms(&mut eager, &mut late, url);
        }

        #[track_caller]
        fn assert_equal_realms(eager: &mut PageSession, late: &mut PageSession, url: &str) {
            let [eager, late] = [eager, late].map(realm);
            if eager != late {
                let mut lines = eager.lines().zip(late.lines()).enumerate();
                let (at, (a, b)) = lines.find(|(_, (a, b))| a != b).expect("one is longer");
                let holder = eager.lines().take(at + 1).filter(|l| l.starts_with('#')).last();
                panic!("{url}: line {at} of {holder:?}: eager {a:?}, late {b:?}");
            }
        }

        #[test]
        fn a_realm_completed_late_is_the_one_made_whole() {
            for url in ["https://a.test/", "http://a.test/", "data:text/html,a"] {
                assert_same_realm(url, "", "typeof AudioContext", open_config);
                assert_same_realm(url, "", "typeof Worklet.prototype.addModule", open_config);
                assert_same_realm(url, "", "typeof indexedDB", RuntimeConfig::default);
            }
            let blocked = || RuntimeConfig { web_gpu_policy: WebGpuPolicy::PromptPerOrigin, ..open_config() };
            assert_same_realm("https://a.test/", "", "String(navigator.gpu)", blocked);
        }

        #[test]
        fn what_the_page_changed_first_stays_and_never_reaches_the_installers() {
            let script = "
                window.AudioContext = 7; delete window.RTCPeerConnection; var before = document.body;
                const stop = () => { throw new Error('page code ran in an installer') };
                for (const [o, k] of [[Response.prototype, 'arrayBuffer'], [Promise, 'resolve'], [Promise.prototype, 'then'],
                    [Array.prototype, 'values'], [ReadableStream.prototype, 'getReader'], [EventTarget.prototype, 'addEventListener'],
                    [Object, 'defineProperties'], [Object, 'getOwnPropertyDescriptors'], [Object, 'create'], [Map.prototype, 'get'],
                    [Function.prototype, 'bind'], [Object.getPrototypeOf([][Symbol.iterator]()), 'next']].map(x => ({ o: x[0], k: x[1] })).values())
                    o[k] = stop;
                delete MessagePort.prototype.onmessage; delete window.Uint8Array; delete window.WeakMap;
                Object.prototype.get = 1; const fetch = stop; class BaseAudioContext {}";
            // The first line of the script touches a name; the rest of the page is as it left it.
            let mut eager = load("https://a.test/", script, open_config(), true);
            let mut late = load("https://a.test/", script, open_config(), false);
            let [eager, late] = [&mut eager, &mut late].map(realm);
            assert!(eager == late);
            let script = script.replacen("window.AudioContext = 7;", "", 1);
            assert_same_realm("https://a.test/", &script, "typeof WebAssembly.instantiate + typeof RTCPeerConnection", open_config);
        }

        #[test]
        fn no_script_tells_a_placeholder_from_the_interface() {
            for source in [
                "'AudioContext' in window && 'gpu' in navigator && !Object.keys(window).includes('GPU')",
                "JSON.stringify(Object.keys(Object.getOwnPropertyDescriptor(window, 'GPUDevice')))",
                "typeof Reflect.getOwnPropertyDescriptor(window, 'IDBFactory').value",
                "typeof Object.getOwnPropertyDescriptors(window).ImageBitmap.value",
                "typeof Object.getOwnPropertyDescriptor(new Proxy(window, {}), 'VideoFrame').value",
                "typeof Object.getOwnPropertyDescriptor(window, { toString: () => 'WebAssembly' }).value",
                "String(window.__lookupGetter__('RTCPeerConnection'))",
                "Object.defineProperty(window, 'MediaStream', { enumerable: true }); typeof MediaStream",
                "HTMLCanvasElement.prototype.getContext = function () { return 5 }; document.querySelector('canvas').getContext('2d')",
                "document.querySelector('canvas').toDataURL.name + HTMLCanvasElement.prototype.getContext.length",
                "'use strict'; try { indexedDB = 1 } catch (e) { e.name } typeof indexedDB",
                "AudioContext = 1; Object.getOwnPropertyDescriptor(window, 'AudioContext').enumerable + ':' + AudioContext",
                "Object.freeze(Navigator.prototype); typeof navigator.mediaDevices + Object.isFrozen(Navigator.prototype)",
                "location.ancestorOrigins instanceof DOMStringList",
                "Object.keys(Worklet.prototype).length + typeof Object.getOwnPropertyDescriptor(Worklet.prototype, 'addModule').value",
                "Worklet.prototype.addModule = 5; Worklet.prototype.addModule + typeof GainNode",
                "typeof CSS.paintWorklet.addModule + (CSS.paintWorklet instanceof Worklet) + (AudioWorklet.prototype instanceof Worklet)",
                "typeof new OfflineAudioContext(1, 1, 44100).audioWorklet.addModule + AudioContext.prototype.close.name",
                "Object.defineProperty.name + Object.freeze.length + Object.defineProperty.toString()",
            ] {
                let [eager, late] = [true, false].map(|eager| eval(&mut load("https://a.test/", "", open_config(), eager), source));
                assert_eq!(eager, late, "{source}");
            }
        }

        #[test]
        fn a_page_at_its_limits_gets_whole_interfaces() {
            assert_same_realm("https://a.test/", "", "(function f() { try { f() } catch { typeof AudioContext } })()", open_config);

            let mut late = load("https://a.test/", "", open_config(), false);
            let js = late.js.as_mut().unwrap();
            let budget = js.budget();
            js.set_budget(JsBudget { ops_remaining: 2, max_run_time: Some(std::time::Duration::ZERO), ..budget });
            js.eval_with_host("typeof AudioContext", "late.js", &mut late.host).unwrap();
            assert!(js.last_ops_used() <= 2 && !late.host.sub.late.waiting());
            js.set_budget(budget);
            let mut eager = load("https://a.test/", "", open_config(), true);
            assert_equal_realms(&mut eager, &mut late, "out of fuel");
        }

        #[test]
        fn a_frame_gets_untouched_interfaces_after_the_page_changed_its_own() {
            let mut page = load("https://a.test/", "
                window.Object = null; Navigator.prototype.x = 1; window.GPU = 3; window.touched = 1;", open_config(), false);
            assert_eq!(eval(&mut page, "
                const f = document.body.appendChild(document.createElement('iframe')).contentWindow;
                [typeof f.Object, f.navigator.x, typeof f.GPU, typeof f.AudioContext, f.AudioContext === AudioContext, GPU,
                    typeof f.navigator.gpu, typeof f.indexedDB, f.touched].join()"),
                "function,,function,function,false,3,object,object,");
        }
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

    /// Before something from another realm reaches the page, whose interfaces it may need.
    pub(crate) fn install_late_interfaces(&mut self) {
        let Some(js) = &mut self.js else { return };
        js.with_context(Some(&mut self.host), late::install).expect("install late interfaces");
    }

    pub fn jit_enabled(&self) -> bool { self.config.jit_enabled }

    pub fn jit_stats(&self) -> JitStats { self.host.sub.jit_stats(self.config.jit_enabled, self.js.as_ref()) }
}
