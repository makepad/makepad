//! The connected services: who is there, where each instance lives, what
//! it can do, and the channels to it.
//!
//! The registry is the host's authority on identity. It issues every
//! [`EndpointId`], answers each port's `Register` with `Registered`,
//! stamps nothing on trust, and forgets an instance the moment its link
//! dies. It also holds the host's risk floors: a service may declare a
//! tool riskier than the floor, never safer.
//!
//! Shared by handle (`Clone` = same registry) between the host, which
//! plugs links in and out as apps come and go, and the engine core, which
//! reads the tool table and routes calls.

use crate::port::ServiceLink;
use crate::state::ServiceInfo;
use crate::wire::*;
use crate::engine::ToolDefinition;
use makepad_platform::thread::SignalToUI;
use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

/// Instances one host will register at once.
pub const MAX_INSTANCES: usize = 32;

struct Entry {
    manifest: ServiceManifest,
    meta: InstanceMeta,
    context: String,
    link: ServiceLink,
    /// The port's nonce, once its `Register` has been seen.
    port_tag: Option<u32>,
}

#[derive(PartialEq)]
enum RemotePhase { Awaiting, Allowed, Running }

struct RemoteCall {
    endpoint: EndpointId,
    replies: Sender<RegistryUp>,
    phase: RemotePhase,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<EndpointId, Entry>,
    /// Registration order, so listings are stable.
    order: Vec<EndpointId>,
    next_endpoint: u64,
    next_focus: u64,
    generation: u64,
    /// Apps the host can start that are not running: `(id, label)`.
    launchable: Vec<(String, String)>,
    /// Per app id: the least risk any of its tools is treated as.
    risk_floors: HashMap<String, Risk>,
    /// Calls made through [`ServiceRegistry::call_remote`] (the process's `app` service): their
    /// progress and result go to the waiting caller, whoever drains the links.
    remote: HashMap<String, RemoteCall>,
    /// Up-frames for the conversation (the core's calls, publications) drained by a remote
    /// caller's pump, kept for the core's next [`ServiceRegistry::pump`].
    queued: Vec<RegistryUp>,
    /// Registrations promised and not made yet ([`ServiceRegistry::expect`]).
    expecting: usize,
}

/// One frame from a service, as the core receives it.
#[derive(Clone, Debug, PartialEq)]
pub enum RegistryUp {
    ConfirmAnswer { endpoint: EndpointId, call_id: String, allow: bool },
    Result(EndpointId, ToolResult),
    Progress { endpoint: EndpointId, call_id: String, note: String, permille: u16, task: Option<TaskCard> },
    Message { endpoint: EndpointId, sub_id: String, message: Message },
}

#[derive(Clone, Default)]
pub struct ServiceRegistry {
    inner: Arc<Mutex<Inner>>,
    /// Wakes the callers waiting for promised registrations ([`ServiceRegistry::wait_expected`]).
    expected: Arc<Condvar>,
}

impl ServiceRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// The registry of this process's AI services, shared by its in-process chat panels.
    /// On native platforms with an `app` service, the first use also serves this registry
    /// on the process's own endpoint, including when a window manager hosts the app.
    pub fn process() -> ServiceRegistry {
        static PROCESS: OnceLock<ServiceRegistry> = OnceLock::new();
        PROCESS
            .get_or_init(|| {
                #[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
                crate::app_service::serve();
                ServiceRegistry::new()
            })
            .clone()
    }

    /// Sends `call` to `endpoint` for a caller outside the conversation (the `app` service): its
    /// progress and result arrive on the returned channel, whoever drains the links; drive them
    /// with [`pump_remote`](Self::pump_remote). `None` when the endpoint is gone.
    pub fn call_remote(&self, endpoint: &EndpointId, call: ServiceCall) -> Option<Receiver<RegistryUp>> {
        self.begin_remote(endpoint, call.call_id.clone(), ServiceDown::Call(call))
    }

    // Only the `app` service (native, outside Android) holds a remote call for the person's confirm.
    #[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
    pub(crate) fn confirm_remote(&self, endpoint: &EndpointId, call: &ServiceCall) -> Option<Receiver<RegistryUp>> {
        self.begin_remote(endpoint, call.call_id.clone(), ServiceDown::Confirm {
            call_id: call.call_id.clone(), tool: call.tool.clone(), args: call.args.clone(),
        })
    }

    fn begin_remote(&self, endpoint: &EndpointId, call_id: String, msg: ServiceDown) -> Option<Receiver<RegistryUp>> {
        let (tx, rx) = channel();
        let mut inner = self.inner.lock().unwrap();
        inner.remote.insert(call_id.clone(), RemoteCall {
            endpoint: endpoint.clone(), replies: tx,
            phase: if matches!(msg, ServiceDown::Confirm { .. }) { RemotePhase::Awaiting } else { RemotePhase::Running },
        });
        if Self::send_locked(&inner, endpoint, msg) {
            Some(rx)
        } else {
            inner.remote.remove(&call_id);
            None
        }
    }

    /// Consume this endpoint's approval once. Removing and re-registering an endpoint
    /// between the answer and dispatch cannot transfer its outstanding approvals.
    // Only the `app` service (native, outside Android) holds a remote call for the person's confirm.
    #[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
    pub(crate) fn dispatch_allowed(&self, endpoint: &EndpointId, call: ServiceCall) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let Some(pending) = inner.remote.get_mut(&call.call_id) else { return false };
        if &pending.endpoint != endpoint || pending.phase != RemotePhase::Allowed { return false }
        pending.phase = RemotePhase::Running;
        Self::send_locked(&inner, endpoint, ServiceDown::Call(call))
    }

    #[cfg(test)]
    pub(crate) fn confirm_pending(&self, endpoint: &EndpointId, id: &str) -> bool {
        self.inner.lock().unwrap().remote.get(id).is_some_and(|r| &r.endpoint == endpoint && r.phase == RemotePhase::Awaiting)
    }

    /// The remote caller stopped waiting (answered, cancelled, or gave up): later frames of the
    /// call are dropped.
    pub fn end_remote(&self, call_id: &str) {
        self.inner.lock().unwrap().remote.remove(call_id);
    }

    /// Drains every link for a remote caller: remote calls' frames go to their callers, the rest
    /// is kept for the conversation (woken to take it).
    pub fn pump_remote(&self) {
        let mut inner = self.inner.lock().unwrap();
        let before = inner.queued.len();
        Self::drain(&mut inner);
        if inner.queued.len() != before {
            SignalToUI::set_ui_signal();
        }
    }

    /// Plug a service in. Issues its endpoint at once (the manifest came
    /// with the link); the `Registered` answer goes down as soon as the
    /// port's `Register` frame is seen in `pump`. `location` is the host's
    /// one-line placement; `parent` the enclosing instance, if nested.
    pub fn register(&self, link: ServiceLink, location: &str, parent: Option<EndpointId>) -> Result<EndpointId, String> {
        link.manifest.validate()?;
        let mut inner = self.inner.lock().unwrap();
        if inner.entries.len() >= MAX_INSTANCES {
            return Err(format!("too many instances ({MAX_INSTANCES})"));
        }
        if let Some(p) = &parent {
            if !inner.entries.contains_key(p) {
                return Err("parent endpoint is not registered".into());
            }
        }
        inner.next_endpoint += 1;
        let endpoint = EndpointId(format!("e{}", inner.next_endpoint));
        let same_app = inner.order.iter().filter(|e| inner.entries[*e].manifest.id == link.manifest.id).count();
        let display_name = if same_app == 0 {
            link.manifest.label.clone()
        } else {
            format!("{} ({})", link.manifest.label, same_app + 1)
        };
        let mut location = location.to_string();
        truncate_to_char_boundary(&mut location, MAX_META_BYTES);
        let meta = InstanceMeta {
            app_id: link.manifest.id.clone(),
            display_name,
            parent,
            location,
            focus_epoch: 0,
            pid: 0,
        };
        inner.entries.insert(
            endpoint.clone(),
            Entry { manifest: link.manifest.clone(), meta, context: String::new(), link, port_tag: None },
        );
        inner.order.push(endpoint.clone());
        inner.generation += 1;
        // The port announced itself when it opened, before anyone held its
        // link: answer that `Register` NOW, so a call dispatched before the
        // next pump (a console line adopted in the same event) reaches a
        // port that already knows its address — otherwise the frames arrive
        // as Call, then Registered, and the port drops the call.
        Self::answer_pending_register(&mut inner, &endpoint);
        Ok(endpoint)
    }

    /// A `Register` already waiting on a fresh link is answered at once;
    /// anything else waiting stays for `pump`. (The channel is drained in
    /// order, so only a leading `Register` is taken.)
    fn answer_pending_register(inner: &mut Inner, endpoint: &EndpointId) {
        let entry = inner.entries.get_mut(endpoint).unwrap();
        if let Ok(HostedUp { msg: ServiceUp::Register { manifest, port_tag }, .. }) = entry.link.up.try_recv() {
            if manifest.validate().is_ok() {
                entry.manifest = manifest;
            }
            entry.port_tag = Some(port_tag);
            let _ = entry.link.down.send(HostedDown {
                to: None,
                msg: ServiceDown::Registered { port_tag, endpoint: endpoint.clone() },
            });
        }
    }

    /// Plug in a service whose endpoint ANOTHER host already issued — the
    /// window manager's bus hands the aichat child endpoints it minted, and
    /// this registry adopts them instead of minting its own.
    pub fn register_as(
        &self,
        link: ServiceLink,
        endpoint: EndpointId,
        location: &str,
        parent: Option<EndpointId>,
    ) -> Result<(), String> {
        link.manifest.validate()?;
        if !is_opaque_id(endpoint.as_str()) {
            return Err("bad endpoint".into());
        }
        let mut inner = self.inner.lock().unwrap();
        if inner.entries.contains_key(&endpoint) {
            return Err("endpoint already registered".into());
        }
        if inner.entries.len() >= MAX_INSTANCES {
            return Err(format!("too many instances ({MAX_INSTANCES})"));
        }
        let same_app = inner.order.iter().filter(|e| inner.entries[*e].manifest.id == link.manifest.id).count();
        let display_name = if same_app == 0 {
            link.manifest.label.clone()
        } else {
            format!("{} ({})", link.manifest.label, same_app + 1)
        };
        let mut location = location.to_string();
        truncate_to_char_boundary(&mut location, MAX_META_BYTES);
        let meta = InstanceMeta { app_id: link.manifest.id.clone(), display_name, parent, location, focus_epoch: 0, pid: 0 };
        inner.entries.insert(
            endpoint.clone(),
            Entry { manifest: link.manifest.clone(), meta, context: String::new(), link, port_tag: None },
        );
        inner.order.push(endpoint);
        inner.generation += 1;
        Ok(())
    }

    /// Forget an instance: its link is dropped, its children with it.
    pub fn unregister(&self, endpoint: &EndpointId) {
        let mut inner = self.inner.lock().unwrap();
        Self::remove(&mut inner, endpoint);
    }

    fn remove(inner: &mut Inner, endpoint: &EndpointId) {
        if inner.entries.remove(endpoint).is_none() {
            return;
        }
        // a remote caller waiting on the instance hears that it went away
        inner.remote.retain(|call_id, remote| {
            if &remote.endpoint != endpoint {
                return true;
            }
            let _ = remote.replies.send(RegistryUp::Result(endpoint.clone(), ToolResult::unavailable(call_id.as_str(), "the app went away")));
            false
        });
        inner.order.retain(|e| e != endpoint);
        inner.generation += 1;
        let children: Vec<EndpointId> = inner
            .entries
            .iter()
            .filter(|(_, e)| e.meta.parent.as_ref() == Some(endpoint))
            .map(|(k, _)| k.clone())
            .collect();
        for child in children {
            Self::remove(inner, &child);
        }
    }

    /// The host says this instance is the focused one now.
    pub fn focus(&self, endpoint: &EndpointId) {
        let mut inner = self.inner.lock().unwrap();
        inner.next_focus += 1;
        let epoch = inner.next_focus;
        if let Some(e) = inner.entries.get_mut(endpoint) {
            e.meta.focus_epoch = epoch;
        }
    }

    /// The volatile context of an instance whose frames this host makes
    /// itself (the desktop's own service): a port sends its own.
    pub fn set_context(&self, endpoint: &EndpointId, text: &str) {
        if let Some(e) = self.inner.lock().unwrap().entries.get_mut(endpoint) {
            e.context = text.to_string();
            truncate_to_char_boundary(&mut e.context, MAX_CONTEXT_BYTES);
        }
    }

    /// The process an instance runs in, when it is not this one.
    pub fn set_pid(&self, endpoint: &EndpointId, pid: u32) {
        if let Some(e) = self.inner.lock().unwrap().entries.get_mut(endpoint) {
            e.meta.pid = pid;
        }
    }

    pub fn set_location(&self, endpoint: &EndpointId, location: &str) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(e) = inner.entries.get_mut(endpoint) {
            let mut location = location.to_string();
            truncate_to_char_boundary(&mut location, MAX_META_BYTES);
            e.meta.location = location;
        }
    }

    /// An app the host can start (`os.launch`) that is not running.
    pub fn mark_launchable(&self, id: &str, label: &str) {
        let mut inner = self.inner.lock().unwrap();
        if !inner.launchable.iter().any(|(i, _)| i == id) {
            inner.launchable.push((id.to_string(), label.to_string()));
            inner.generation += 1;
        }
    }

    /// The host's floor for an app's tools. A tool declared below it is
    /// treated as the floor.
    pub fn set_risk_floor(&self, app_id: &str, risk: Risk) {
        self.inner.lock().unwrap().risk_floors.insert(app_id.to_string(), risk);
    }

    pub fn risk_floor(&self, app_id: &str) -> Risk {
        self.inner.lock().unwrap().risk_floors.get(app_id).copied().unwrap_or(Risk::Read)
    }

    /// Bumps on every change that alters the tool table or the instance
    /// list; the core reconfigures the model when it moves.
    pub fn generation(&self) -> u64 {
        self.inner.lock().unwrap().generation
    }

    pub fn manifest(&self, endpoint: &EndpointId) -> Option<ServiceManifest> {
        self.inner.lock().unwrap().entries.get(endpoint).map(|e| e.manifest.clone())
    }

    pub fn meta(&self, endpoint: &EndpointId) -> Option<InstanceMeta> {
        self.inner.lock().unwrap().entries.get(endpoint).map(|e| e.meta.clone())
    }

    /// Running instances of one app, in registration order.
    pub fn instances_of(&self, app_id: &str) -> Vec<EndpointId> {
        let inner = self.inner.lock().unwrap();
        inner.order.iter().filter(|e| inner.entries[*e].manifest.id == app_id).cloned().collect()
    }

    /// This process will register services soon (a window registers its product's once its
    /// first frame is on screen): until the matching [`Self::expected`], a caller that finds no
    /// instance of a service waits for them ([`Self::wait_expected`]) instead of being told none
    /// runs. Each `expect` takes one `expected`.
    pub fn expect(&self) {
        self.inner.lock().unwrap().expecting += 1;
    }

    /// What one [`Self::expect`] promised is registered (or will not be): the waiting callers
    /// look again.
    pub fn expected(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.expecting = inner.expecting.saturating_sub(1);
        drop(inner);
        self.expected.notify_all();
    }

    /// Waits while registrations are promised, until they are made or `cancelled` is set.
    /// Blocks the calling thread: a caller's own thread (the `app` service answers each request
    /// on one), never the UI's. The wake-ups to read `cancelled` cost nothing while nothing is
    /// promised, which is the usual case: then it returns at once.
    pub fn wait_expected(&self, cancelled: &AtomicBool) {
        let mut inner = self.inner.lock().unwrap();
        while inner.expecting > 0 && !cancelled.load(Ordering::Relaxed) {
            inner = self.expected.wait_timeout(inner, Duration::from_millis(250)).unwrap().0;
        }
    }

    /// The endpoint the model most likely means for an app: the one it
    /// named, else the most recently focused, else the only one.
    pub fn pick_instance(&self, app_id: &str, wanted: Option<&str>) -> Option<EndpointId> {
        let inner = self.inner.lock().unwrap();
        let mut candidates: Vec<&EndpointId> =
            inner.order.iter().filter(|e| inner.entries[*e].manifest.id == app_id).collect();
        if candidates.is_empty() {
            return None;
        }
        if let Some(w) = wanted {
            let w = w.trim();
            if let Some(hit) = candidates.iter().find(|e| {
                e.as_str() == w || inner.entries[*e].meta.display_name.eq_ignore_ascii_case(w)
            }) {
                return Some((*hit).clone());
            }
        }
        candidates.sort_by_key(|e| std::cmp::Reverse(inner.entries[*e].meta.focus_epoch));
        candidates.first().map(|e| (*e).clone())
    }

    /// Whether an app is known but not running.
    pub fn is_launchable(&self, app_id: &str) -> bool {
        self.inner.lock().unwrap().launchable.iter().any(|(i, _)| i == app_id)
    }

    /// Every app id with a running instance or a launchable entry.
    pub fn known_app_ids(&self) -> Vec<String> {
        let inner = self.inner.lock().unwrap();
        let mut ids: Vec<String> = Vec::new();
        for e in &inner.order {
            let id = &inner.entries[e].manifest.id;
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        for (id, _) in &inner.launchable {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        ids
    }

    /// What the apps row shows.
    pub fn services(&self) -> Vec<ServiceInfo> {
        let inner = self.inner.lock().unwrap();
        let mut out: Vec<ServiceInfo> = inner
            .order
            .iter()
            .map(|e| {
                let entry = &inner.entries[e];
                ServiceInfo {
                    id: entry.manifest.id.clone(),
                    endpoint: e.as_str().to_string(),
                    label: entry.meta.display_name.clone(),
                    parent: entry.meta.parent.as_ref().map(|p| p.as_str().to_string()),
                    location: entry.meta.location.clone(),
                    connected: true,
                    launchable: false,
                    tool_count: entry.manifest.tools.len(),
                }
            })
            .collect();
        for (id, label) in &inner.launchable {
            if !out.iter().any(|s| &s.id == id) {
                out.push(ServiceInfo {
                    id: id.clone(),
                    endpoint: String::new(),
                    label: label.clone(),
                    parent: None,
                    location: "not running".into(),
                    connected: false,
                    launchable: true,
                    tool_count: 0,
                });
            }
        }
        out
    }

    /// The tool table for the model: each app once, canonical names.
    pub fn tool_definitions(&self) -> Vec<ToolDefinition> {
        let inner = self.inner.lock().unwrap();
        let mut seen: Vec<String> = Vec::new();
        let mut out = Vec::new();
        for e in &inner.order {
            let m = &inner.entries[e].manifest;
            if seen.contains(&m.id) {
                continue;
            }
            seen.push(m.id.clone());
            for t in &m.tools {
                out.push(ToolDefinition {
                    name: canonical_name(&m.id, &t.name),
                    description: t.description.clone(),
                    parameters: t.parameters.clone(),
                });
            }
        }
        out
    }

    /// The services section of the system prompt: each app's brief once,
    /// then where its instances are.
    pub fn briefs(&self) -> String {
        self.briefs_for(None)
    }

    /// The briefs a turn scoped to the app `only` reads: that app's alone
    /// (the other apps' tools are not in the turn, so their briefs would
    /// only cost context and invite calls that do not exist). `None`: all.
    pub fn briefs_for(&self, only: Option<&str>) -> String {
        let inner = self.inner.lock().unwrap();
        let mut out = String::new();
        let mut seen: Vec<String> = Vec::new();
        for e in &inner.order {
            let entry = &inner.entries[e];
            let m = &entry.manifest;
            if seen.contains(&m.id) {
                continue;
            }
            seen.push(m.id.clone());
            if only.is_some_and(|only| only != m.id) {
                continue;
            }
            let instances: Vec<String> = inner
                .order
                .iter()
                .filter(|x| inner.entries[*x].manifest.id == m.id)
                .map(|x| {
                    let me = &inner.entries[x].meta;
                    if me.location.is_empty() {
                        format!("{} [{}]", me.display_name, x.as_str())
                    } else {
                        format!("{} [{}] — {}", me.display_name, x.as_str(), me.location)
                    }
                })
                .collect();
            out.push_str(&format!("## {} (tools `{}.*`)\n{}\n", m.label, m.id, m.brief.trim()));
            if !m.topics.is_empty() {
                let topics = m
                    .topics
                    .iter()
                    .map(|topic| format!("`{}` — {}", topic.name, topic.description.trim()))
                    .collect::<Vec<_>>()
                    .join("; ");
                out.push_str(&format!("Topics: {topics}\n"));
            }
            if instances.len() > 1 {
                out.push_str("Running instances (say which with the `instance` argument when it matters): ");
                out.push_str(&instances.join("; "));
                out.push('\n');
            } else if let Some(one) = instances.first() {
                out.push_str(&format!("Running: {one}\n"));
            }
            out.push('\n');
        }
        if !inner.launchable.is_empty() && only.is_none() {
            let names: Vec<String> = inner
                .launchable
                .iter()
                .filter(|(id, _)| !seen.contains(id))
                .map(|(id, label)| format!("{label} (`{id}`)"))
                .collect();
            if !names.is_empty() {
                out.push_str("Not running but available through `os.launch`: ");
                out.push_str(&names.join(", "));
                out.push('\n');
            }
        }
        out
    }

    /// The volatile per-turn context every instance last sent, labelled.
    pub fn dynamic_context(&self) -> String {
        let inner = self.inner.lock().unwrap();
        let mut out = String::new();
        // The instance of the latest focus, so "this file" and "close this"
        // resolve. Focus on a window with no service leaves no such entry.
        if let Some((endpoint, entry)) = inner
            .order
            .iter()
            .map(|e| (e, &inner.entries[e]))
            .find(|(_, entry)| inner.next_focus != 0 && entry.meta.focus_epoch == inner.next_focus)
        {
            out.push_str(&format!("Focused now: {} ({}, app={})\n", entry.meta.display_name, endpoint.as_str(), entry.manifest.id));
        }
        // What can be called right now, at a glance: each running app with
        // its tool names, then the apps that need an os.launch first — so
        // the model never launches what is already up.
        let mut running: Vec<String> = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        for e in &inner.order {
            let entry = &inner.entries[e];
            if seen.contains(&entry.manifest.id) {
                continue;
            }
            seen.push(entry.manifest.id.clone());
            let tools: Vec<String> = entry.manifest.tools.iter().map(|t| canonical_name(&entry.manifest.id, &t.name)).collect();
            running.push(format!("{} ({})", entry.meta.display_name, tools.join(", ")));
        }
        if !running.is_empty() {
            out.push_str(&format!("Running now — call their tools directly: {}\n", running.join("; ")));
        }
        let idle: Vec<String> = inner
            .launchable
            .iter()
            .filter(|(id, _)| !seen.contains(id))
            .map(|(id, label)| format!("{label} (`{id}`)"))
            .collect();
        if !idle.is_empty() {
            out.push_str(&format!("Not running — os.launch starts them: {}\n", idle.join(", ")));
        }
        for e in &inner.order {
            let entry = &inner.entries[e];
            if !entry.context.trim().is_empty() {
                out.push_str(&format!("[{}] {}\n", entry.meta.display_name, entry.context.trim()));
            }
        }
        out
    }

    /// Send one frame down to an instance. False when it is gone. An
    /// in-process port drains its link on the app's events, so the UI is
    /// woken: a call must not wait for the next mouse move.
    pub fn send(&self, endpoint: &EndpointId, msg: ServiceDown) -> bool {
        Self::send_locked(&self.inner.lock().unwrap(), endpoint, msg)
    }

    fn send_locked(inner: &Inner, endpoint: &EndpointId, msg: ServiceDown) -> bool {
        let sent = match inner.entries.get(endpoint) {
            Some(e) => e.link.down.send(HostedDown { to: Some(endpoint.clone()), msg }).is_ok(),
            None => false,
        };
        if sent {
            SignalToUI::set_ui_signal();
        }
        sent
    }

    /// Tell every instance whether the chat pane is showing.
    pub fn broadcast_chat_open(&self, open: bool) {
        let inner = self.inner.lock().unwrap();
        for (endpoint, e) in &inner.entries {
            let _ = e.link.down.send(HostedDown { to: Some(endpoint.clone()), msg: ServiceDown::ChatOpen { open } });
        }
        SignalToUI::set_ui_signal();
    }

    /// Drain every link. Registrations are answered, contexts stored,
    /// dead links removed; results and progress go to the caller.
    pub fn pump(&self) -> Vec<RegistryUp> {
        let mut inner = self.inner.lock().unwrap();
        Self::drain(&mut inner);
        std::mem::take(&mut inner.queued)
    }

    /// A result or progress frame: to its remote caller, or kept for the conversation.
    fn deliver(inner: &mut Inner, up: RegistryUp) {
        let (endpoint, call_id, done) = match &up {
            RegistryUp::ConfirmAnswer { endpoint, call_id, allow } => {
                if let Some(remote) = inner.remote.get_mut(call_id) {
                    if remote.phase == RemotePhase::Awaiting && &remote.endpoint == endpoint {
                        remote.phase = RemotePhase::Allowed;
                        let _ = remote.replies.send(up.clone());
                        if !allow { inner.remote.remove(call_id); }
                    }
                }
                return;
            }
            RegistryUp::Result(endpoint, r) => (endpoint, r.call_id.as_str(), true),
            RegistryUp::Progress { endpoint, call_id, .. } => (endpoint, call_id.as_str(), false),
            RegistryUp::Message { .. } => return inner.queued.push(up),
        };
        if let Some(remote) = inner.remote.get(call_id) {
            if &remote.endpoint != endpoint || remote.phase != RemotePhase::Running { return }
            let _ = remote.replies.send(up.clone());
            if done {
                let call_id = call_id.to_string();
                inner.remote.remove(&call_id);
            }
            return;
        }
        inner.queued.push(up);
    }

    fn drain(inner: &mut Inner) {
        let mut out = Vec::new();
        let mut dead: Vec<EndpointId> = Vec::new();
        let endpoints: Vec<EndpointId> = inner.order.clone();
        for endpoint in endpoints {
            loop {
                let frame = {
                    let entry = inner.entries.get_mut(&endpoint).unwrap();
                    match entry.link.up.try_recv() {
                        Ok(f) => f,
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            dead.push(endpoint.clone());
                            break;
                        }
                    }
                };
                // A frame's own `from` is never trusted: the link IS the sender.
                if let Err(err) = frame.msg.validate() {
                    if let ServiceUp::Result(r) = frame.msg {
                        if is_opaque_id(&r.call_id) {
                            let mut failed = ToolResult::failed(r.call_id, format!("tool reply rejected: {err}"));
                            failed.bound();
                            out.push(RegistryUp::Result(endpoint.clone(), failed));
                        }
                    }
                    continue;
                }
                match frame.msg {
                    ServiceUp::Register { manifest, port_tag } => {
                        let entry = inner.entries.get_mut(&endpoint).unwrap();
                        let changed = entry.manifest != manifest;
                        entry.manifest = manifest;
                        entry.port_tag = Some(port_tag);
                        let _ = entry.link.down.send(HostedDown {
                            to: None,
                            msg: ServiceDown::Registered { port_tag, endpoint: endpoint.clone() },
                        });
                        if changed {
                            inner.generation += 1;
                        }
                    }
                    ServiceUp::ConfirmAnswer { call_id, allow } => out.push(RegistryUp::ConfirmAnswer {
                        endpoint: endpoint.clone(), call_id, allow,
                    }),
                    ServiceUp::Result(r) => out.push(RegistryUp::Result(endpoint.clone(), r)),
                    ServiceUp::Progress { call_id, note, permille, task } => {
                        out.push(RegistryUp::Progress { endpoint: endpoint.clone(), call_id, note, permille, task })
                    }
                    ServiceUp::Context(c) => {
                        inner.entries.get_mut(&endpoint).unwrap().context = c.text;
                    }
                    ServiceUp::Message { sub_id, topic, text, data, final_ } => {
                        out.push(RegistryUp::Message {
                            endpoint: endpoint.clone(),
                            sub_id,
                            message: Message { topic, text, data, final_ },
                        });
                    }
                    ServiceUp::Unregister => {
                        dead.push(endpoint.clone());
                        break;
                    }
                    // Focus is the host's word ([`ServiceRegistry::focus`]), never a service's.
                    ServiceUp::Focused => {}
                }
            }
        }
        for up in out {
            Self::deliver(inner, up);
        }
        for d in dead {
            Self::remove(inner, &d);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::port::AiServicePort;

    fn app(id: &str, label: &str, tools: &[&str]) -> ServiceManifest {
        let mut m = ServiceManifest::new(id, label, format!("The {label} app."));
        for t in tools {
            m = m.with_tool(ToolDef::new(*t, "Does it.", r#"{"type":"object","properties":{}}"#, Risk::Act));
        }
        m
    }

    #[test]
    fn registration_issues_endpoints_answers_ports_and_builds_the_table() {
        let reg = ServiceRegistry::new();
        let (mut p1, l1) = AiServicePort::in_process(app("route", "Route", &["plan", "status"])).unwrap();
        let (mut p2, l2) = AiServicePort::in_process(app("route", "Route", &["plan", "status"])).unwrap();
        let (mut p3, l3) = AiServicePort::in_process(app("files", "Files", &["list_dir"])).unwrap();
        let e1 = reg.register(l1, "workspace 1", None).unwrap();
        let e2 = reg.register(l2, "workspace 2", None).unwrap();
        let e3 = reg.register(l3, "", Some(e1.clone())).unwrap();
        assert_ne!(e1, e2);
        let gen_before = reg.generation();
        assert!(reg.pump().is_empty());
        assert_eq!(reg.generation(), gen_before, "a matching re-register does not bump");
        // Every port learned its own endpoint and nobody else's.
        // handle_event needs a Cx; the test seam drains the transport directly.
        let cx_free = |p: &mut AiServicePort| p.test_drain();
        assert_eq!(cx_free(&mut p1), vec![crate::port::PortEvent::Registered(e1.clone())]);
        assert_eq!(cx_free(&mut p2), vec![crate::port::PortEvent::Registered(e2.clone())]);
        assert_eq!(cx_free(&mut p3), vec![crate::port::PortEvent::Registered(e3.clone())]);
        // The table lists each app once; the briefs list both Route instances.
        let names: Vec<String> = reg.tool_definitions().into_iter().map(|t| t.name).collect();
        assert_eq!(names, vec!["route.plan", "route.status", "files.list_dir"]);
        let briefs = reg.briefs();
        assert!(briefs.contains("Route (2)"), "{briefs}");
        assert!(briefs.contains("workspace 2"));
        // Instance choice: focus wins, a name wins over focus.
        reg.focus(&e2);
        assert_eq!(reg.pick_instance("route", None), Some(e2.clone()));
        assert_eq!(reg.pick_instance("route", Some("Route")), Some(e1.clone()));
        assert_eq!(reg.pick_instance("route", Some(e1.as_str())), Some(e1.clone()));
        assert_eq!(reg.pick_instance("photos", None), None);
        // Nested instance goes with its parent.
        reg.unregister(&e1);
        assert!(reg.manifest(&e3).is_none(), "children die with the parent");
        assert_eq!(reg.instances_of("route"), vec![e2.clone()]);
        let infos = reg.services();
        assert_eq!(infos.len(), 1);
        assert!(infos[0].connected);
    }

    #[test]
    fn a_dead_port_is_forgotten_and_launchables_are_listed() {
        let reg = ServiceRegistry::new();
        let (port, link) = AiServicePort::in_process(app("files", "Files", &["stat"])).unwrap();
        let e = reg.register(link, "", None).unwrap();
        reg.mark_launchable("route", "Route");
        assert_eq!(reg.services().len(), 2);
        assert!(reg.is_launchable("route"));
        assert!(reg.briefs().contains("os.launch"));
        drop(port);
        reg.pump();
        assert!(reg.manifest(&e).is_none());
        assert_eq!(reg.services().len(), 1);
        assert!(!reg.services()[0].connected);
    }

    #[test]
    fn results_and_context_flow_up_and_calls_flow_down() {
        let reg = ServiceRegistry::new();
        let (mut port, link) = AiServicePort::in_process(app("files", "Files", &["stat"])).unwrap();
        let e = reg.register(link, "", None).unwrap();
        reg.pump();
        port.test_drain();
        assert!(reg.send(&e, ServiceDown::Call(ServiceCall { call_id: "c1".into(), tool: "stat".into(), args: "{}".into(), caller: None, origin: CallOrigin::Conversation })));
        let ev = port.test_drain();
        assert!(matches!(&ev[0], crate::port::PortEvent::Call(c) if c.call_id == "c1"));
        port.set_context("cwd=~");
        port.progress("c1", "reading", 500);
        port.reply(ToolResult::ok("c1", "12 bytes", "stat"));
        let ups = reg.pump();
        assert_eq!(ups.len(), 2);
        assert!(matches!(&ups[0], RegistryUp::Progress { call_id, .. } if call_id == "c1"));
        assert!(matches!(&ups[1], RegistryUp::Result(ep, r) if ep == &e && r.call_id == "c1"));
        assert_eq!(reg.dynamic_context(), "Running now — call their tools directly: Files (files.stat)\n[Files] cwd=~\n");
        assert!(!reg.send(&EndpointId("nope".into()), ServiceDown::ChatOpen { open: true }));
    }

    #[test]
    fn focus_is_named_first_and_only_the_host_can_set_it() {
        let reg = ServiceRegistry::new();
        let (files, files_host) = ServiceLink::pair(app("files", "Files", &["stat"]));
        let (notes, notes_host) = ServiceLink::pair(app("notes", "Notes", &["open"]));
        let files = reg.register(files, "", None).unwrap();
        let notes = reg.register(notes, "", None).unwrap();
        assert!(!reg.dynamic_context().contains("Focused now:"), "nothing has had focus");
        reg.focus(&files);
        assert!(reg.dynamic_context().starts_with(&format!("Focused now: Files ({}, app=files)\n", files.as_str())));
        // A service cannot claim the focus for itself.
        notes_host.up.send(HostedUp { from: Some(notes.clone()), msg: ServiceUp::Focused }).unwrap();
        reg.pump();
        assert!(reg.dynamic_context().starts_with("Focused now: Files ("));
        reg.focus(&notes);
        assert!(reg.dynamic_context().starts_with("Focused now: Notes ("));
        reg.set_context(&notes, "view=editor");
        assert!(reg.dynamic_context().contains("[Notes] view=editor\n"));
        drop(files_host);
    }

    #[test]
    fn invalid_result_on_link_surfaces_as_failed_instead_of_dropping() {
        let reg = ServiceRegistry::new();
        let (link, host) = ServiceLink::pair(app("files", "Files", &["stat"]));
        let endpoint = reg.register(link, "", None).expect("the link registers");
        let result = ToolResult::ok("c1", "x".repeat(MAX_RESULT_WIRE_BYTES + 1), "");
        host.up.send(HostedUp { from: None, msg: ServiceUp::Result(result) }).unwrap();
        assert!(matches!(reg.pump().as_slice(), [RegistryUp::Result(from, r)]
            if from == &endpoint && r.call_id == "c1" && r.outcome == ToolOutcome::Failed && r.text.contains("result: payload over wire cap")),
            "the registry delivers an oversized reply as a failure for its caller");

        let result = ToolResult::ok("bad id", "", "");
        host.up.send(HostedUp { from: None, msg: ServiceUp::Result(result) }).unwrap();
        assert!(reg.pump().is_empty(), "an invalid call id cannot receive a synthetic failure");
    }

    #[test]
    fn unregister_discards_later_frames_from_the_same_endpoint_queue() {
        let reg = ServiceRegistry::new();
        let manifest = app("files", "Files", &["stat"])
            .with_topic(TopicDef::new("watch", "File changes."));
        let (link, host) = crate::port::ServiceLink::pair(manifest);
        let endpoint = reg.register(link, "", None).unwrap();
        host.up.send(HostedUp { from: None, msg: ServiceUp::Unregister }).unwrap();
        host.up
            .send(HostedUp {
                from: None,
                msg: ServiceUp::Message {
                    sub_id: "lease-s1".into(),
                    topic: "watch".into(),
                    text: "too late".into(),
                    data: None,
                    final_: false,
                },
            })
            .unwrap();
        assert!(reg.pump().is_empty(), "nothing after Unregister is delivered");
        assert!(reg.manifest(&endpoint).is_none());
        assert!(reg.pump().is_empty(), "the discarded queue cannot surface later");
    }
}
