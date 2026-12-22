//! The host end of the guest's vsock ports (plan §3.1): every stream the guest opens to the
//! host lands here, and only a port the VM's [`VsockCapabilities`] enable gets a service.
//!
//! | port | service |
//! | :--- | :--- |
//! | 5000 | the agent protocol (`MAVM`): a byte pipe to the host supervisor ([`HostPipe`]) |
//! | 5001 | [`BrowserRemoteGate`] ([`vsock_gate`](crate::vsock_gate)): a closed tool allow-list in front of the host browser |
//! | 5002 | [`ClipboardBridge`] ([`vsock_clip`](crate::vsock_clip), `MKPC` v1): host-to-guest only unless the user opts in |
//! | 5003 | [`WorkspaceBridge`] ([`vsock_fs`](crate::vsock_fs), `MKWS` v1 and virtio-fs): jailed to the workspace |
//! | 5004 | [`AiosGate`] ([`vsock_aios`](crate::vsock_aios)): the host's AI services, only with a gate and [`VsockCapabilities::AIOS`] |
//!
//! The device ([`VirtioVsockDevice`]) already resets every port outside `5000..=5004`; the
//! bridge resets the ones of the table this VM did not enable, or that have no service.
//!
//! Backpressure: a service takes guest bytes only while its replies to the guest are below
//! [`OUT_HIGH_WATER`], so a guest that writes without reading runs out of credit instead of
//! growing host memory. The bridge is driven by [`VsockBridge::pump`] from the VMM's run
//! loop; host-side writes wake that loop through [`Notify`].

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use crate::snapshot::SnapError;
use crate::virtio_vsock::{VirtioVsockDevice, VsockConnId, VSOCK_BUF_ALLOC, VSOCK_MAX_PAYLOAD};

pub use crate::vsock_aios::{AiosCall, AiosGate, AiosReply, AiosTarget};
pub use crate::vsock_clip::{ClipboardBridge, ClipboardHost, ClipboardPolicy};
pub use crate::vsock_fs::{WorkspaceBridge, WorkspaceFs, WorkspaceJail};
pub use crate::vsock_gate::{BrowserRemoteGate, BrowserRemoteTarget, BrowserToolCall, BrowserToolInfo, GateError, RemoteGatePolicy};

pub const PORT_AGENT: u32 = 5000;
pub const PORT_BROWSER: u32 = 5001;
pub const PORT_CLIPBOARD: u32 = 5002;
pub const PORT_WORKSPACE: u32 = 5003;
pub const PORT_AIOS: u32 = 5004;
/// Bytes queued for the guest on one stream above which its service stops reading.
pub const OUT_HIGH_WATER: usize = VSOCK_BUF_ALLOC as usize;
/// Guest bytes the agent pipe holds for the host, and host bytes it holds for the guest.
const PIPE_CAP: usize = VSOCK_BUF_ALLOC as usize;

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Which ports of the closed table one VM may open: bit `i` is port `5000 + i`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VsockCapabilities(u8);

impl VsockCapabilities {
    pub const NONE: Self = Self(0);
    pub const AGENT: Self = Self(1);
    pub const BROWSER: Self = Self(2);
    pub const CLIPBOARD: Self = Self(4);
    pub const WORKSPACE: Self = Self(8);
    pub const AIOS: Self = Self(16);
    pub const ALL: Self = Self(31);

    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    /// Whether the guest may open `port`: one of `5000..=5004`, enabled.
    pub fn allows(self, port: u32) -> bool {
        matches!(port.checked_sub(PORT_AGENT), Some(i @ 0..=4) if self.0 & (1 << i) != 0)
    }
}

impl Default for VsockCapabilities {
    /// Plan §3.1: the four services on (each with its own default policy). The AI services
    /// are opt-in: [`VsockCapabilities::AIOS`].
    fn default() -> Self {
        Self::ALL.without(Self::AIOS)
    }
}

/// The host's view of the vsock device: the streams the guest opened. [`VirtioVsockDevice`]
/// is the one in a VM.
pub trait VsockHost {
    fn accept(&mut self) -> Option<VsockConnId>;
    fn recv(&mut self, id: VsockConnId, max: usize) -> Vec<u8>;
    fn send(&mut self, id: VsockConnId, data: &[u8]) -> bool;
    fn pending_out(&self, id: VsockConnId) -> usize;
    fn is_open(&self, id: VsockConnId) -> bool;
    /// Closes the stream from the host (the guest gets `VSOCK_OP_RST`).
    fn close(&mut self, id: VsockConnId);
}

impl VsockHost for VirtioVsockDevice {
    fn accept(&mut self) -> Option<VsockConnId> {
        VirtioVsockDevice::accept(self)
    }
    fn recv(&mut self, id: VsockConnId, max: usize) -> Vec<u8> {
        VirtioVsockDevice::recv(self, id, max)
    }
    fn send(&mut self, id: VsockConnId, data: &[u8]) -> bool {
        VirtioVsockDevice::send(self, id, data)
    }
    fn pending_out(&self, id: VsockConnId) -> usize {
        VirtioVsockDevice::pending_out(self, id)
    }
    fn is_open(&self, id: VsockConnId) -> bool {
        VirtioVsockDevice::is_open(self, id)
    }
    fn close(&mut self, id: VsockConnId) {
        VirtioVsockDevice::close(self, id)
    }
}

/// A wake-up flag: host-side writers set it, the run loop waits on it.
#[derive(Default)]
pub struct Notify {
    flag: Mutex<bool>,
    cv: Condvar,
}

impl Notify {
    pub fn notify(&self) {
        *lock(&self.flag) = true;
        self.cv.notify_all();
    }

    /// Waits until notified or `timeout` passes; `true` when notified. Clears the flag.
    pub fn wait(&self, timeout: Duration) -> bool {
        let mut flag = lock(&self.flag);
        if !*flag {
            flag = self.cv.wait_timeout(flag, timeout).map_or_else(|p| p.into_inner().0, |r| r.0);
        }
        std::mem::replace(&mut *flag, false)
    }
}

/// One port's service on one stream.
pub(crate) trait Service: Send {
    /// Guest bytes the service takes now.
    fn room(&self) -> usize {
        usize::MAX
    }
    /// Takes guest bytes and appends any reply to `out`. `Err` resets the stream.
    fn on_data(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<(), &'static str>;
    /// Appends host-initiated bytes (at most about `max`) to `out`.
    fn poll_out(&mut self, _out: &mut Vec<u8>, _max: usize) {}
    /// The host side is done; the stream is closed once its bytes are out.
    fn finished(&self) -> bool {
        false
    }
    /// The stream is gone (guest closed, host closed or VM stopped).
    fn on_close(&mut self) {}
}

#[derive(Default)]
struct PipeState {
    to_host: VecDeque<u8>,
    to_guest: VecDeque<u8>,
    guest_closed: bool,
    host_closed: bool,
}

struct Pipe {
    state: Mutex<PipeState>,
    cv: Condvar,
    bridge: Arc<Notify>,
}

impl Pipe {
    fn update<R>(&self, change: impl FnOnce(&mut PipeState) -> R) -> R {
        let result = change(&mut lock(&self.state));
        self.cv.notify_all();
        result
    }
}

/// The host's end of the agent stream on port 5000: a blocking byte stream for the host
/// supervisor (`HostTransport` in `libs/agent_vm`).
pub struct HostPipe {
    pipe: Arc<Pipe>,
}

impl HostPipe {
    pub fn reader(&self) -> PipeReader {
        PipeReader(self.pipe.clone())
    }

    pub fn writer(&self) -> PipeWriter {
        PipeWriter(self.pipe.clone())
    }

    /// Closes the stream from the host: blocked reads and writes return, and the guest gets
    /// an RST once what was written has gone out.
    pub fn closer(&self) -> impl Fn() + Send + Sync + 'static {
        let pipe = self.pipe.clone();
        move || {
            pipe.update(|s| s.host_closed = true);
            pipe.bridge.notify();
        }
    }
}

pub struct PipeReader(Arc<Pipe>);

impl Read for PipeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut state = lock(&self.0.state);
        loop {
            if !state.to_host.is_empty() {
                let n = buf.len().min(state.to_host.len());
                for (dst, src) in buf.iter_mut().zip(state.to_host.drain(..n)) {
                    *dst = src;
                }
                drop(state);
                // Room freed: the bridge may take more from the guest.
                self.0.bridge.notify();
                return Ok(n);
            }
            if state.guest_closed || state.host_closed {
                return Ok(0);
            }
            state = self.0.cv.wait(state).unwrap_or_else(|p| p.into_inner());
        }
    }
}

pub struct PipeWriter(Arc<Pipe>);

impl Write for PipeWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        let mut state = lock(&self.0.state);
        loop {
            if state.guest_closed || state.host_closed {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "the guest stream is closed"));
            }
            let room = PIPE_CAP.saturating_sub(state.to_guest.len());
            if room > 0 {
                let n = room.min(data.len());
                state.to_guest.extend(&data[..n]);
                drop(state);
                self.0.bridge.notify();
                return Ok(n);
            }
            state = self.0.cv.wait(state).unwrap_or_else(|p| p.into_inner());
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The bridge's end of the agent pipe.
struct PipeService(Arc<Pipe>);

impl Service for PipeService {
    fn room(&self) -> usize {
        PIPE_CAP.saturating_sub(lock(&self.0.state).to_host.len())
    }
    fn on_data(&mut self, data: &[u8], _out: &mut Vec<u8>) -> Result<(), &'static str> {
        self.0.update(|s| s.to_host.extend(data));
        Ok(())
    }
    fn poll_out(&mut self, out: &mut Vec<u8>, max: usize) {
        self.0.update(|s| {
            let n = max.min(s.to_guest.len());
            out.extend(s.to_guest.drain(..n));
        });
    }
    fn finished(&self) -> bool {
        let state = lock(&self.0.state);
        state.host_closed && state.to_guest.is_empty()
    }
    fn on_close(&mut self) {
        self.0.update(|s| s.guest_closed = true);
    }
}

/// The services behind ports 5001..=5003; `None` keeps a port closed whatever the
/// capabilities say.
#[derive(Clone, Default)]
pub struct BridgeServices {
    pub browser: Option<Arc<BrowserRemoteGate>>,
    pub clipboard: Option<Arc<ClipboardBridge>>,
    pub workspace: Option<Arc<WorkspaceBridge>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BridgeStats {
    pub accepted: u64,
    /// Streams to a port this VM does not serve, reset on accept.
    pub refused: u64,
    /// Streams a service reset (a malformed or oversized frame).
    pub reset_by_service: u64,
}

struct Stream {
    id: VsockConnId,
    service: Box<dyn Service>,
}

#[derive(Default)]
struct BridgeInner {
    streams: Vec<Stream>,
    stats: BridgeStats,
    adopted: bool,
    agent_tx: Option<Sender<HostPipe>>,
}

pub struct VsockBridge {
    caps: VsockCapabilities,
    services: BridgeServices,
    aios: Option<Arc<AiosGate>>,
    notify: Arc<Notify>,
    inner: Mutex<BridgeInner>,
}

impl VsockBridge {
    /// The bridge, and where the agent streams (port 5000) the guest opens arrive.
    pub fn new(caps: VsockCapabilities, services: BridgeServices) -> (Arc<Self>, Receiver<HostPipe>) {
        Self::new_with_aios(caps, services, None)
    }

    /// [`Self::new`] with the gate behind port 5004; `None` keeps the port closed whatever
    /// the capabilities say.
    pub fn new_with_aios(caps: VsockCapabilities, services: BridgeServices, aios: Option<Arc<AiosGate>>) -> (Arc<Self>, Receiver<HostPipe>) {
        let notify = Arc::new(Notify::default());
        if let Some(clipboard) = &services.clipboard {
            *lock(&clipboard.waker) = Some(notify.clone());
        }
        let (agent_tx, agent_rx) = channel();
        let inner = Mutex::new(BridgeInner { agent_tx: Some(agent_tx), ..Default::default() });
        let bridge = Self { caps, services, aios, notify, inner };
        (Arc::new(bridge), agent_rx)
    }

    pub fn capabilities(&self) -> VsockCapabilities {
        self.caps
    }

    pub fn stats(&self) -> BridgeStats {
        lock(&self.inner).stats
    }

    pub fn stream_count(&self) -> usize {
        lock(&self.inner).streams.len()
    }

    /// The flag host-side writers raise; the run loop waits on it between turns.
    pub fn notifier(&self) -> Arc<Notify> {
        self.notify.clone()
    }

    /// Reattach the sole pre-freeze agent to a fresh bridge, without another
    /// guest REQUEST or RESPONSE. Only this stream may carry the clone's session.
    pub fn adopt_agent(&self, dev: &VirtioVsockDevice) -> Result<(), SnapError> {
        let id = dev.saved_agent()?;
        let mut inner = lock(&self.inner);
        if inner.adopted || !inner.streams.is_empty() {
            return Err(SnapError::Busy);
        }
        let service = self.service_for(id.host_port, inner.agent_tx.as_ref()).ok_or(SnapError::Invalid)?;
        inner.streams.push(Stream { id, service });
        inner.stats.accepted += 1;
        inner.adopted = true;
        Ok(())
    }

    fn service_for(&self, port: u32, agent_tx: Option<&Sender<HostPipe>>) -> Option<Box<dyn Service>> {
        if !self.caps.allows(port) {
            return None;
        }
        match port {
            PORT_AGENT => {
                let pipe = Arc::new(Pipe { state: Mutex::default(), cv: Condvar::new(), bridge: self.notify.clone() });
                // Nobody waiting for agent streams: the stream is refused.
                agent_tx?.send(HostPipe { pipe: pipe.clone() }).ok()?;
                Some(Box::new(PipeService(pipe)))
            }
            PORT_BROWSER => {
                let gate = self.services.browser.clone()?;
                Some(Box::new(GateService { gate, buf: Vec::new() }))
            }
            PORT_CLIPBOARD => Some(ClipboardBridge::service(self.services.clipboard.as_ref()?)),
            PORT_WORKSPACE => Some(WorkspaceBridge::service(self.services.workspace.as_ref()?)),
            PORT_AIOS => Some(self.aios.as_ref()?.service(self.notify.clone())),
            _ => None,
        }
    }

    /// Moves bytes between the guest's streams and their services. `true` when anything
    /// moved. Per call: one pass over the open streams, each moving at most what the guest's
    /// credit and [`OUT_HIGH_WATER`] allow.
    pub fn pump(&self, dev: &mut dyn VsockHost) -> bool {
        let mut guard = lock(&self.inner);
        let BridgeInner { streams, stats, adopted, agent_tx } = &mut *guard;
        let mut worked = false;
        while let Some(id) = dev.accept() {
            worked = true;
            if *adopted && id.host_port == PORT_AGENT {
                stats.refused += 1;
                dev.close(id);
                continue;
            }
            match self.service_for(id.host_port, agent_tx.as_ref()) {
                Some(service) => {
                    stats.accepted += 1;
                    streams.push(Stream { id, service });
                }
                None => {
                    stats.refused += 1;
                    dev.close(id);
                }
            }
        }
        let mut out = Vec::new();
        let mut i = 0;
        while i < streams.len() {
            let Stream { id, service } = &mut streams[i];
            let id = *id;
            let mut reset = false;
            loop {
                let room = service.room().min(VSOCK_MAX_PAYLOAD);
                if room == 0 || dev.pending_out(id) >= OUT_HIGH_WATER {
                    break;
                }
                let data = dev.recv(id, room);
                if data.is_empty() {
                    break;
                }
                worked = true;
                out.clear();
                let result = service.on_data(&data, &mut out);
                if !out.is_empty() {
                    dev.send(id, &out);
                }
                if result.is_err() {
                    stats.reset_by_service += 1;
                    reset = true;
                    break;
                }
            }
            if !reset {
                let room = OUT_HIGH_WATER.saturating_sub(dev.pending_out(id));
                if room > 0 {
                    out.clear();
                    service.poll_out(&mut out, room);
                    if !out.is_empty() {
                        worked = true;
                        dev.send(id, &out);
                    }
                }
                if !dev.is_open(id) {
                    // The guest closed it and the host read everything: the device forgets it.
                    service.on_close();
                    streams.remove(i);
                    worked = true;
                    continue;
                }
            }
            if reset || service.finished() {
                service.on_close();
                streams.remove(i);
                dev.close(id);
                worked = true;
                continue;
            }
            i += 1;
        }
        worked
    }

    /// Close streams and wake an agent accept even if boot failed before
    /// the first connection. The supervisor may still own the bridge.
    pub fn shutdown(&self, dev: Option<&mut dyn VsockHost>) {
        let streams = {
            let mut inner = lock(&self.inner);
            inner.agent_tx.take();
            std::mem::take(&mut inner.streams)
        };
        let mut dev = dev;
        for mut stream in streams {
            stream.service.on_close();
            if let Some(dev) = dev.as_deref_mut() {
                dev.close(stream.id);
            }
        }
    }
}

/// Port 5001's line framing around the gate.
struct GateService {
    gate: Arc<BrowserRemoteGate>,
    buf: Vec<u8>,
}

impl Service for GateService {
    fn on_data(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<(), &'static str> {
        self.buf.extend_from_slice(data);
        while let Some(end) = self.buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=end).collect();
            let reply = match std::str::from_utf8(&line[..end]) {
                Ok(text) => self.gate.handle_line(text.trim_end_matches('\r')),
                Err(_) => "{\"err\":\"bad request: not UTF-8\",\"code\":\"bad_request\"}".to_string(),
            };
            out.extend_from_slice(reply.as_bytes());
            out.push(b'\n');
        }
        // A line longer than the cap resets the stream (at most one read past it is held).
        if self.buf.len() > self.gate.policy().max_frame_bytes {
            return Err("request line over the frame limit");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_fs::FsBackend;
    use crate::vsock_aios::{MAX_AIOS_FRAME_BYTES, MAX_AIOS_WORKERS};
    use crate::vsock_clip::{encode_clip_frame, parse_clip_frame, ClipParse, ClipWireHeader, ClipWireMsg, ClipWireTag, CLIPBOARD_MAX_BYTES, MIME_TEXT};
    use crate::vsock_fs::{ws_op, WsFrame, EACCES};
    use std::collections::HashMap;

    /// The guest's side of streams, without virtqueues (the device has its own test).
    #[derive(Default)]
    struct FakeDev {
        accept: VecDeque<VsockConnId>,
        inbound: HashMap<VsockConnId, Vec<u8>>,
        outbound: HashMap<VsockConnId, Vec<u8>>,
        closed: Vec<VsockConnId>,
    }

    impl FakeDev {
        fn open(&mut self, port: u32, guest_port: u32) -> VsockConnId {
            let id = VsockConnId { guest_port, host_port: port };
            self.accept.push_back(id);
            id
        }
        /// Sends `data` from the guest, pumps and returns what came back.
        fn exchange(&mut self, bridge: &VsockBridge, id: VsockConnId, data: &[u8]) -> Vec<u8> {
            self.inbound.entry(id).or_default().extend_from_slice(data);
            bridge.pump(self);
            self.outbound.remove(&id).unwrap_or_default()
        }
    }

    impl VsockHost for FakeDev {
        fn accept(&mut self) -> Option<VsockConnId> {
            self.accept.pop_front()
        }
        fn recv(&mut self, id: VsockConnId, max: usize) -> Vec<u8> {
            let buf = self.inbound.entry(id).or_default();
            buf.drain(..max.min(buf.len())).collect()
        }
        fn send(&mut self, id: VsockConnId, data: &[u8]) -> bool {
            self.outbound.entry(id).or_default().extend_from_slice(data);
            true
        }
        fn pending_out(&self, _id: VsockConnId) -> usize {
            0
        }
        fn is_open(&self, id: VsockConnId) -> bool {
            !self.closed.contains(&id)
        }
        fn close(&mut self, id: VsockConnId) {
            self.closed.push(id);
        }
    }

    #[derive(Default)]
    struct FakeBrowser {
        calls: Mutex<Vec<BrowserToolCall>>,
    }

    impl BrowserRemoteTarget for FakeBrowser {
        fn list_tools(&self) -> Vec<BrowserToolInfo> {
            let tool = |service: &str, name: &str| BrowserToolInfo {
                service: service.into(),
                name: name.into(),
                description: format!("{name} tool"),
                parameters_json: "{\"type\":\"object\"}".into(),
                risk: "read".into(),
            };
            vec![tool("browser", "page"), tool("browser", "tabs"), tool("browser", "navigate"), tool("browser", "new_tab"), tool("browser", "cookies"), tool("files", "read")]
        }
        fn call(&self, call: &BrowserToolCall) -> Result<String, String> {
            lock(&self.calls).push(call.clone());
            Ok(format!("{} done", call.tool))
        }
    }

    fn services(browser: Option<Arc<BrowserRemoteGate>>, clipboard: Option<Arc<ClipboardBridge>>, workspace: Option<Arc<WorkspaceBridge>>) -> BridgeServices {
        BridgeServices { browser, clipboard, workspace }
    }

    #[test]
    fn browser_remote_gate_allows_only_whitelisted_tools() {
        let browser = Arc::new(FakeBrowser::default());
        let gate = Arc::new(BrowserRemoteGate::new(RemoteGatePolicy::browser("linux-1"), browser.clone()));
        let (bridge, _agents) = VsockBridge::new(VsockCapabilities::ALL, services(Some(gate), None, None));
        let mut dev = FakeDev::default();
        let id = dev.open(PORT_BROWSER, 40001);
        let requests = [
            r#"{"cmd":"ping"}"#,
            r#"{"cmd":"app list"}"#,
            "app call browser.page",
            r#"{"cmd":"app call","service":"browser","tool":"navigate","args":{"url":"https://example.org/a%20b?q=1"}}"#,
            "ui eval code=1+1",
            "edit patch file=src/main.rs",
            "logs",
            "inspect tree",
            "hub list",
            r#"{"cmd":"exec","argv":["sh"]}"#,
            r#"{"cmd":"app call","service":"browser","tool":"navigate","args":{"url":"file:///etc/passwd"}}"#,
            r#"{"cmd":"app call","service":"browser","tool":"new_tab","args":"{\"url\":\" JaVa\\tScript:alert(1)\"}"}"#,
            "app call browser.navigate url=data:text/html,<b>x</b>",
            r#"{"cmd":"app call","service":"browser","tool":"page","caller":"host-admin","args":{}}"#,
            "app call browser.cookies",
            r#"{"cmd":"app call","service":"files","tool":"read","args":{"path":"/etc/passwd"}}"#,
            "frames",
            "app quit",
            r#"{"cmd":"app call","service":"browser","tool":"navigate","args":{"url":"https://a","url":"file:///x"}}"#,
        ];
        let out = String::from_utf8(dev.exchange(&bridge, id, (requests.join("\n") + "\n").as_bytes())).unwrap();
        let replies: Vec<&str> = out.lines().collect();
        assert_eq!(replies.len(), requests.len(), "one reply line per request: {out}");
        let ok = |i: usize| replies[i].starts_with("{\"ok\":");
        let denied = |i: usize| replies[i].ends_with("\"code\":\"permission_denied\"}");
        assert_eq!(replies[0], "{\"ok\":\"pong\"}");
        assert!(ok(1) && replies[1].contains("\"name\":\"page\"") && replies[1].contains("\"name\":\"new_tab\""), "list: {}", replies[1]);
        assert!(!replies[1].contains("cookies") && !replies[1].contains("files"), "app list hides tools off the allow-list");
        assert_eq!(replies[2], "{\"ok\":\"page done\"}");
        assert_eq!(replies[3], "{\"ok\":\"navigate done\"}");
        for (i, what) in [(4, "ui"), (5, "edit"), (6, "logs"), (7, "inspect"), (8, "hub"), (9, "exec")] {
            assert!(denied(i), "{what} must be denied: {}", replies[i]);
        }
        for (i, what) in [(10, "file://"), (11, "javascript:"), (12, "data:")] {
            assert!(denied(i), "{what} URLs must be denied: {}", replies[i]);
        }
        assert!(ok(13), "a spoofed caller still reaches an allowed tool: {}", replies[13]);
        assert!(denied(14) && denied(15), "tools off the allow-list are denied");
        assert!(denied(16), "frames are off by default");
        assert!(denied(17), "other app commands are denied");
        assert!(replies[18].contains("\"code\":\"bad_request\""), "a duplicate key is refused, not resolved: {}", replies[18]);

        let calls = lock(&browser.calls);
        assert_eq!(calls.len(), 3, "only allowed calls reach the browser: {calls:?}");
        assert!(calls.iter().all(|c| c.caller == "vm:linux-1"), "every call carries the VM's stamp, never the guest's claim");
        assert_eq!(calls[1].args_json, r#"{"url":"https://example.org/a%20b?q=1"}"#, "URLs pass unchanged");
        assert_eq!(calls[2].args_json, "{}", "the spoofed caller is not passed on");
        drop(calls);

        // An over-long line, and a port the VM was not given, reset the stream.
        let policy = RemoteGatePolicy { max_frame_bytes: 64, ..RemoteGatePolicy::browser("linux-1") };
        let gate = Arc::new(BrowserRemoteGate::new(policy, browser.clone()));
        let (bridge, _agents) = VsockBridge::new(VsockCapabilities::ALL, services(Some(gate), None, None));
        let id = dev.open(PORT_BROWSER, 40002);
        dev.exchange(&bridge, id, &[b'a'; 100]);
        assert!(dev.closed.contains(&id) && bridge.stats().reset_by_service == 1, "an endless line is cut off");
        let (closed, _agents) = VsockBridge::new(VsockCapabilities::ALL.without(VsockCapabilities::BROWSER), BridgeServices::default());
        let id = dev.open(PORT_BROWSER, 40003);
        closed.pump(&mut dev);
        assert!(dev.closed.contains(&id) && closed.stats().refused == 1, "a disabled port is reset on accept");
        assert!(!VsockCapabilities::ALL.allows(9999) && !VsockCapabilities::ALL.allows(4999) && VsockCapabilities::ALL.allows(5003));
    }

    #[derive(Default)]
    struct FakeClipboard {
        content: Mutex<Vec<(String, Vec<u8>)>>,
        writes: Mutex<u32>,
    }

    impl ClipboardHost for FakeClipboard {
        fn read(&self) -> Vec<(String, Vec<u8>)> {
            lock(&self.content).clone()
        }
        fn write(&self, entries: &[(String, Vec<u8>)]) {
            *lock(&self.content) = entries.to_vec();
            *lock(&self.writes) += 1;
        }
    }

    const GUEST_NONCE: u64 = 0x6775_6573_74;

    fn hdr(tag: ClipWireTag, nonce: u64) -> ClipWireHeader {
        ClipWireHeader { tag, flags: 0, generation: 1, content_hash: 7, origin_nonce: nonce }
    }

    fn text(t: &str) -> Vec<(String, Vec<u8>)> {
        vec![(MIME_TEXT.to_string(), t.as_bytes().to_vec())]
    }

    fn guest_data(t: &str) -> Vec<u8> {
        encode_clip_frame(&ClipWireMsg::Data { hdr: hdr(ClipWireTag::Data, GUEST_NONCE), entries: text(t) })
    }

    fn decode(mut bytes: &[u8]) -> Vec<ClipWireMsg> {
        let mut out = Vec::new();
        while let ClipParse::Frame(msg, used) = parse_clip_frame(bytes, CLIPBOARD_MAX_BYTES) {
            out.push(msg);
            bytes = &bytes[used..];
        }
        assert!(bytes.is_empty(), "whole frames only");
        out
    }

    #[test]
    fn clipboard_bridge_policy_bounds_and_loop_suppression() {
        let host = Arc::new(FakeClipboard::default());
        *lock(&host.content) = text("host secret");
        let clip = Arc::new(ClipboardBridge::new(host.clone(), ClipboardPolicy::default()));
        assert_eq!(clip.policy(), ClipboardPolicy::HostToGuestOnly, "the default");
        let (bridge, _agents) = VsockBridge::new(VsockCapabilities::ALL, services(None, Some(clip.clone()), None));
        let mut dev = FakeDev::default();
        let id = dev.open(PORT_CLIPBOARD, 40010);

        // HostToGuestOnly: whatever the guest starts is rejected; nothing of the host leaks.
        let mut wire = encode_clip_frame(&ClipWireMsg::RequestData { hdr: hdr(ClipWireTag::RequestData, GUEST_NONCE), wanted_mimes: vec![] });
        wire.extend(guest_data("guest text"));
        wire.extend(encode_clip_frame(&ClipWireMsg::Announce { hdr: hdr(ClipWireTag::Announce, GUEST_NONCE), mimes: vec![MIME_TEXT.into()] }));
        wire.extend(encode_clip_frame(&ClipWireMsg::Clear { hdr: hdr(ClipWireTag::Clear, GUEST_NONCE) }));
        let replies = decode(&dev.exchange(&bridge, id, &wire));
        assert_eq!(replies.len(), 4);
        assert!(replies.iter().all(|m| matches!(m, ClipWireMsg::Reject { .. })), "all rejected: {replies:?}");
        assert_eq!((*lock(&host.writes), clip.stats().rejected), (0, 4));

        // A host copy reaches the guest, once.
        assert!(clip.host_copied(text("pasted")));
        let pushed = decode(&dev.exchange(&bridge, id, &[]));
        let ClipWireMsg::Data { hdr: push_hdr, entries } = &pushed[0] else { panic!("a Data push: {pushed:?}") };
        assert_eq!((entries, push_hdr.origin_nonce), (&text("pasted"), clip.nonce()));
        assert!(dev.exchange(&bridge, id, &[]).is_empty(), "a push goes out once");
        assert!(!clip.host_copied(vec![("application/x-sh".into(), b"x".to_vec())]), "types outside the allow-list stay on the host");

        // Bidirectional: Announce -> RequestData, RequestData -> Data, Data writes; no echoes.
        clip.set_policy(ClipboardPolicy::Bidirectional);
        let announce = ClipWireMsg::Announce { hdr: hdr(ClipWireTag::Announce, GUEST_NONCE), mimes: vec![MIME_TEXT.into(), "text/html".into()] };
        let reply = decode(&dev.exchange(&bridge, id, &encode_clip_frame(&announce)));
        assert!(matches!(&reply[0], ClipWireMsg::RequestData { wanted_mimes, .. } if *wanted_mimes == [MIME_TEXT]), "{reply:?}");
        let pull = ClipWireMsg::RequestData { hdr: hdr(ClipWireTag::RequestData, GUEST_NONCE), wanted_mimes: vec![] };
        let reply = decode(&dev.exchange(&bridge, id, &encode_clip_frame(&pull)));
        assert!(matches!(&reply[0], ClipWireMsg::Data { entries, .. } if *entries == text("host secret")), "the guest may pull now: {reply:?}");
        // The guest hands back the host's own push, once with the host's nonce, once as its own.
        let echo = ClipWireMsg::Data { hdr: hdr(ClipWireTag::Data, clip.nonce()), entries: text("x") };
        dev.exchange(&bridge, id, &encode_clip_frame(&echo));
        dev.exchange(&bridge, id, &guest_data("pasted"));
        assert_eq!(*lock(&host.writes), 0, "nothing echoes back to the host");
        dev.exchange(&bridge, id, &guest_data("from guest"));
        assert_eq!((*lock(&host.content)).clone(), text("from guest"));
        assert!(!clip.host_copied(text("from guest")), "the host's change event for the guest's write does not echo back");
        assert_eq!((*lock(&host.writes), clip.stats().echoes_suppressed), (1, 3));
        assert!(!dev.closed.contains(&id));

        // Over 4 MiB: refused from the header alone, and the stream reset.
        let mut big = guest_data("");
        big[32..36].copy_from_slice(&(CLIPBOARD_MAX_BYTES as u32 + 8192).to_le_bytes());
        assert_eq!(parse_clip_frame(&big[..36], CLIPBOARD_MAX_BYTES), ClipParse::Bad("clipboard frame over the 4 MiB cap"));
        dev.exchange(&bridge, id, &big[..36]);
        assert!(dev.closed.contains(&id), "an oversized frame resets the stream");
        assert!(!clip.host_copied(vec![(MIME_TEXT.into(), vec![b'x'; CLIPBOARD_MAX_BYTES + 1])]), "nor does the host send one");
        assert_eq!(*lock(&host.writes), 1);
    }

    #[cfg(unix)]
    #[test]
    fn workspace_bridge_blocks_traversal_and_symlink_escape() {
        let base = std::env::temp_dir().join(format!("vmm-ws-jail-{}", std::process::id()));
        let (share, outside) = (base.join("share"), base.join("outside"));
        std::fs::create_dir_all(share.join("src")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), b"host secret").unwrap();
        std::fs::write(share.join("src/main.rs"), b"fn main() {}").unwrap();
        std::os::unix::fs::symlink(&outside, share.join("escape")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", share.join("passwd")).unwrap();
        std::os::unix::fs::symlink("src/main.rs", share.join("inner")).unwrap();

        let ws = Arc::new(WorkspaceBridge::new(&share, false).unwrap());
        // Data plane (virtio-fs LOOKUP and friends).
        let mut fs = ws.fs_backend();
        for name in ["..", "escape", "passwd", "a/b", ""] {
            assert_eq!(fs.lookup(1, name.as_bytes()).err(), Some(EACCES), "LOOKUP {name:?}");
        }
        assert!(fs.lookup(1, b"inner").is_ok(), "a link inside the workspace is followed");
        let src = fs.lookup(1, b"src").unwrap().ino;
        let main_rs = fs.lookup(src, b"main.rs").unwrap().ino;
        assert_eq!(fs.read(main_rs, 0, 64).unwrap(), b"fn main() {}");
        assert_eq!(fs.create(1, b"..", 0o644).err(), Some(EACCES));
        assert_eq!(fs.unlink(1, b"escape").err(), Some(EACCES), "a link out cannot even be removed through the jail");

        // Control plane (MKWS on port 5003), through the bridge.
        let (bridge, _agents) = VsockBridge::new(VsockCapabilities::ALL, services(None, None, Some(ws.clone())));
        let mut dev = FakeDev::default();
        let id = dev.open(PORT_WORKSPACE, 40030);
        let ask = |dev: &mut FakeDev, op: u16, path: &str, data: &[u8]| {
            let req = WsFrame { op, req_id: 9, len: 64, path: path.into(), data: data.to_vec(), ..WsFrame::default() };
            let out = dev.exchange(&bridge, id, &req.encode());
            let (reply, used) = WsFrame::parse(&out).unwrap().expect("a whole reply");
            assert_eq!((used, reply.op, reply.req_id), (out.len(), op | ws_op::REPLY, 9));
            reply
        };
        for path in ["../outside/secret.txt", "/etc/passwd", "escape/secret.txt", "passwd", "src/../../outside/secret.txt"] {
            assert_eq!(ask(&mut dev, ws_op::READ_CHUNK, path, b"").status, -EACCES, "read {path}");
            assert_eq!(ask(&mut dev, ws_op::WRITE_CHUNK, path, b"pwned").status, -EACCES, "write {path}");
            assert_eq!(ask(&mut dev, ws_op::DELETE, path, b"").status, -EACCES, "delete {path}");
        }
        assert_eq!(std::fs::read(outside.join("secret.txt")).unwrap(), b"host secret", "host files untouched");
        assert_eq!(ask(&mut dev, ws_op::READ_CHUNK, "inner", b"").data, b"fn main() {}");
        assert_eq!(ask(&mut dev, ws_op::WRITE_CHUNK, "src/new.rs", b"// new").status, 0);
        assert_eq!(std::fs::read(share.join("src/new.rs")).unwrap(), b"// new");
        let list = ask(&mut dev, ws_op::LIST, "src", b"");
        assert_eq!((list.status, list.data.as_slice(), list.offset), (0, &b"f 12 main.rs\nf 6 new.rs\n"[..], 0));
        assert_eq!(ask(&mut dev, ws_op::FLUSH_DIFF, "", b"").status, 0);
        assert!(ws.take_flush_request() && !ws.take_flush_request());

        // Read-only, and a malformed frame resets the stream.
        let ro = WorkspaceBridge::new(&share, true).unwrap();
        let req = WsFrame { op: ws_op::WRITE_CHUNK, path: "src/x.rs".into(), data: b"x".to_vec(), ..WsFrame::default() };
        assert_eq!(ro.handle(&req).status, -crate::virtio_fs::EROFS);
        dev.exchange(&bridge, id, b"MKWX\x01\x00\x00\x00 not a frame at all, just bytes");
        assert!(dev.closed.contains(&id));
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Echoes `args`, refuses the tool `deny`, and holds the tool `wait` until released.
    #[derive(Default)]
    struct FakeAios {
        calls: Mutex<Vec<(String, AiosCall)>>,
        closed: Mutex<Vec<String>>,
        entered: Notify,
        release: Notify,
    }

    impl AiosTarget for FakeAios {
        fn handle_call(&self, vm_id: &str, call: AiosCall) -> AiosReply {
            lock(&self.calls).push((vm_id.to_string(), call.clone()));
            match call.tool.as_str() {
                "deny" => AiosReply::Err { code: "denied_by_user", message: "no".into() },
                "wait" => {
                    self.entered.notify();
                    self.release.wait(Duration::from_secs(5));
                    AiosReply::Ok { value_json: "true".into() }
                }
                _ => AiosReply::Ok { value_json: call.args_json },
            }
        }
        fn on_stream_close(&self, vm_id: &str) {
            lock(&self.closed).push(vm_id.to_string());
        }
    }

    fn aios_bridge(caps: VsockCapabilities, target: Option<&Arc<FakeAios>>) -> Arc<VsockBridge> {
        let gate = target.map(|t| Arc::new(AiosGate::new("linux-1", t.clone())));
        VsockBridge::new_with_aios(caps, BridgeServices::default(), gate).0
    }

    fn aios_frame(body: &str) -> Vec<u8> {
        [&(body.len() as u32).to_le_bytes()[..], body.as_bytes()].concat()
    }

    fn aios_request(req_id: &str, service: &str, tool: &str) -> Vec<u8> {
        aios_frame(&format!(r#"{{"req_id":"{req_id}","bearer_token":"zq9-private","service":"{service}","tool":"{tool}","args":{{"n":1}}}}"#))
    }

    /// Sends `data` and pumps until one whole reply is back.
    fn aios_ask(dev: &mut FakeDev, bridge: &VsockBridge, id: VsockConnId, data: &[u8]) -> String {
        let mut out = dev.exchange(bridge, id, data);
        while out.first_chunk::<4>().is_none_or(|head| out.len() < 4 + u32::from_le_bytes(*head) as usize) {
            assert!(bridge.notifier().wait(Duration::from_secs(5)), "no reply");
            out.extend(dev.exchange(bridge, id, &[]));
        }
        assert_eq!(out.len(), 4 + u32::from_le_bytes(*out.first_chunk().unwrap()) as usize, "one reply");
        String::from_utf8(out.split_off(4)).unwrap()
    }

    #[test]
    fn aios_port_needs_the_capability_and_a_gate() {
        let target = Arc::new(FakeAios::default());
        let mut dev = FakeDev::default();
        for (guest_port, bridge) in [
            aios_bridge(VsockCapabilities::default(), Some(&target)),
            aios_bridge(VsockCapabilities::ALL.without(VsockCapabilities::AIOS), Some(&target)),
            aios_bridge(VsockCapabilities::ALL, None),
        ]
        .iter()
        .enumerate()
        {
            let id = dev.open(PORT_AIOS, guest_port as u32);
            bridge.pump(&mut dev);
            assert!(dev.closed.contains(&id) && bridge.stats().refused == 1, "bridge {guest_port}");
        }
        let bridge = aios_bridge(VsockCapabilities::NONE.with(VsockCapabilities::AIOS), Some(&target));
        let id = dev.open(PORT_AIOS, 9);
        bridge.pump(&mut dev);
        assert!(!dev.closed.contains(&id) && bridge.stats().accepted == 1);
        assert!(VsockCapabilities::ALL.allows(PORT_AIOS) && !VsockCapabilities::ALL.allows(5005));
    }

    #[test]
    fn aios_calls_round_trip_and_streams_report_their_close_once() {
        let target = Arc::new(FakeAios::default());
        let bridge = aios_bridge(VsockCapabilities::ALL, Some(&target));
        let mut dev = FakeDev::default();
        let id = dev.open(PORT_AIOS, 40040);
        assert_eq!(aios_ask(&mut dev, &bridge, id, &aios_request("1", "files", "list")), r#"{"req_id":"1","ok":{"n":1}}"#);
        assert_eq!(aios_ask(&mut dev, &bridge, id, &aios_request("2", "os", "deny")), r#"{"req_id":"2","err":"no","code":"denied_by_user"}"#);
        let refused = aios_ask(&mut dev, &bridge, id, &aios_request("3", "vault", "list"));
        assert!(refused.contains("\"code\":\"permission_denied\"") && !refused.contains("zq9-private"), "{refused}");
        assert!(aios_ask(&mut dev, &bridge, id, &aios_frame("{")).starts_with("{\"req_id\":null,"));

        // A frame may arrive byte by byte; two sent at once are answered in turn.
        let request = aios_request("4", "msh", "run");
        for byte in &request[..request.len() - 1] {
            assert!(dev.exchange(&bridge, id, &[*byte]).is_empty());
        }
        assert!(aios_ask(&mut dev, &bridge, id, &request[request.len() - 1..]).contains("\"req_id\":\"4\""));
        let two = [aios_request("5", "print", "a"), aios_request("6", "clipboard", "b")].concat();
        assert!(aios_ask(&mut dev, &bridge, id, &two).contains("\"req_id\":\"5\""));
        assert!(aios_ask(&mut dev, &bridge, id, &[]).contains("\"req_id\":\"6\""));

        let calls: Vec<_> = lock(&target.calls).iter().map(|(vm, c)| (vm.clone(), c.req_id.clone())).collect();
        assert_eq!(calls, ["1", "2", "4", "5", "6"].map(|r| ("linux-1".to_string(), r.to_string())), "refused requests stop at the gate");

        // A guest close, a shutdown and a dropped bridge each report once.
        assert!(lock(&target.closed).is_empty());
        dev.closed.push(id);
        bridge.pump(&mut dev);
        bridge.pump(&mut dev);
        assert_eq!(*lock(&target.closed), ["linux-1"]);
        dev.open(PORT_AIOS, 40041);
        bridge.pump(&mut dev);
        bridge.shutdown(Some(&mut dev));
        bridge.shutdown(None);
        assert_eq!(lock(&target.closed).len(), 2);
        dev.open(PORT_AIOS, 40042);
        bridge.pump(&mut dev);
        drop(bridge);
        assert_eq!(lock(&target.closed).len(), 3);
    }

    #[test]
    fn aios_bad_lengths_reset_and_waiting_calls_never_block_the_pump() {
        let target = Arc::new(FakeAios::default());
        let bridge = aios_bridge(VsockCapabilities::ALL, Some(&target));
        let mut dev = FakeDev::default();
        for (guest_port, len) in [0, MAX_AIOS_FRAME_BYTES as u32 + 1, u32::MAX].into_iter().enumerate() {
            let id = dev.open(PORT_AIOS, guest_port as u32);
            assert!(dev.exchange(&bridge, id, &len.to_le_bytes()).is_empty());
            assert!(dev.closed.contains(&id), "length {len}");
        }
        assert_eq!((bridge.stats().reset_by_service, lock(&target.closed).len()), (3, 3));

        // Calls stuck on the host, their streams closed, hold the workers: then `busy`.
        for n in 0..MAX_AIOS_WORKERS as u32 {
            let id = dev.open(PORT_AIOS, 100 + n);
            assert!(dev.exchange(&bridge, id, &aios_request("w", "os", "wait")).is_empty(), "the pump returns");
            assert!(target.entered.wait(Duration::from_secs(5)), "the worker is in the call");
            dev.closed.push(id);
            bridge.pump(&mut dev);
        }
        assert_eq!((bridge.stream_count(), lock(&target.closed).len()), (0, 3 + MAX_AIOS_WORKERS));
        let id = dev.open(PORT_AIOS, 200);
        assert!(aios_ask(&mut dev, &bridge, id, &aios_request("7", "os", "list")).contains("\"code\":\"busy\""));
        target.release.notify();
    }

    #[test]
    fn shutdown_disconnects_an_agent_accept_before_the_first_stream() {
        use std::sync::mpsc::TryRecvError;
        let (bridge, agents) = VsockBridge::new(VsockCapabilities::AGENT, BridgeServices::default());
        let mut dev = FakeDev::default();
        assert!(matches!(agents.try_recv(), Err(TryRecvError::Empty)));
        bridge.shutdown(Some(&mut dev));
        assert!(matches!(agents.try_recv(), Err(TryRecvError::Disconnected)));
        let late = dev.open(PORT_AGENT, 40021);
        bridge.pump(&mut dev);
        assert_eq!(dev.closed, [late]);
        assert_eq!(bridge.stream_count(), 0);
    }

    #[test]
    fn agent_pipe_carries_bytes_both_ways_and_closes() {
        let (bridge, agents) = VsockBridge::new(VsockCapabilities::ALL, BridgeServices::default());
        let mut dev = FakeDev::default();
        let id = dev.open(PORT_AGENT, 40020);
        assert!(dev.exchange(&bridge, id, b"MAVM hello").is_empty());
        let pipe = agents.try_recv().expect("the agent stream reaches the host");
        let mut buf = [0u8; 32];
        let n = pipe.reader().read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"MAVM hello");
        pipe.writer().write_all(b"welcome").unwrap();
        assert_eq!(dev.exchange(&bridge, id, &[]), b"welcome");
        (pipe.closer())();
        bridge.pump(&mut dev);
        assert!(dev.closed.contains(&id) && bridge.stream_count() == 0, "a host close resets the stream");
        assert_eq!(pipe.reader().read(&mut buf).unwrap(), 0, "and the host reads end of file");
        assert!(pipe.writer().write(b"x").is_err());
    }
}
