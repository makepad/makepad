//! The guest on MakepadOS's own hypervisor: [`MakepadOsVmBackend`] runs the userspace VMM
//! (`os/makepad_os/vmm`) on a [`HypervisorBackend`] and serves the guest's closed vsock ports
//! through [`VsockBridge`]: the agent protocol on 5000 (the supervisor's transport), the
//! browser gate on 5001, the clipboard on 5002 and the workspace on 5003 (plus virtio-fs).
//!
//! Where the hypervisor comes from: the MakepadOS host registers a factory
//! ([`register_hypervisor`]; `jit_host`'s `PalHypervisor` over the PAL v6 entries), and the app
//! picks this backend when one is registered ([`hypervisor_available`]). Tests hand a
//! `MockHypervisor` straight to [`MakepadOsVmBackend::start_with_hypervisor`].
//!
//! Threads: one VMM thread owns the hypervisor and runs the vCPUs in turn
//! (`HypervisorBackend` takes `&mut self`, so their entries are serialised); between turns it
//! pumps the bridge. With every vCPU halted it sleeps until the bridge is notified (a host
//! write) or 2 ms pass, so an idle guest costs nothing but that tick. The UI never waits on
//! it: `state()` reads an atomic and `stop_force` is called from the app's worker.

use crate::backend::{Isolation, VmConfig, VmState};
use crate::supervisor::HostTransport;
use makepad_os_vmm::machine::{LinuxDevices, LinuxMachine, LinuxVmConfig, VcpuStep};
use makepad_os_vmm::virtio_blk::BlockBackend;
use makepad_os_vmm::vsock_bridge::{
    BridgeServices, BrowserRemoteGate, BrowserRemoteTarget, ClipboardBridge, ClipboardHost, ClipboardPolicy, HostPipe, RemoteGatePolicy, VsockBridge, VsockCapabilities, WorkspaceBridge,
};
use makepad_os_vmm::{HvBackendKind, HypervisorBackend, VmmError};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub type HypervisorFactory = Box<dyn Fn() -> Result<Box<dyn HypervisorBackend + Send>, VmmError> + Send + Sync>;

static HYPERVISOR: Mutex<Option<Arc<HypervisorFactory>>> = Mutex::new(None);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The host's hypervisor, for every VM this process starts.
pub fn register_hypervisor(factory: HypervisorFactory) {
    *lock(&HYPERVISOR) = Some(Arc::new(factory));
}

pub fn clear_hypervisor() {
    *lock(&HYPERVISOR) = None;
}

pub fn hypervisor_available() -> bool {
    lock(&HYPERVISOR).is_some()
}

fn vmm_error(err: VmmError) -> io::Error {
    io::Error::other(format!("the VMM refused: {err:?}"))
}

/// The hardware engine behind the VM, as the status line names it.
pub fn engine_name(kind: HvBackendKind) -> &'static str {
    match kind {
        HvBackendKind::AmdSvm => "SVM+NPT",
        HvBackendKind::IntelVmx => "VMX+EPT",
        HvBackendKind::Arm64El2 => "EL2",
        HvBackendKind::None => "none",
    }
}

/// The host services the bridge puts behind ports 5001 and 5002, with their policies.
#[derive(Clone)]
pub struct BridgeHosts {
    pub browser: Option<Arc<dyn BrowserRemoteTarget>>,
    pub gate_policy: RemoteGatePolicy,
    pub clipboard: Option<Arc<dyn ClipboardHost>>,
    pub clipboard_policy: ClipboardPolicy,
}

impl Default for BridgeHosts {
    fn default() -> Self {
        Self { browser: None, gate_policy: RemoteGatePolicy::browser("linux-1"), clipboard: None, clipboard_policy: ClipboardPolicy::default() }
    }
}

/// A root image read in place (the device keeps it read-only).
struct FileDisk {
    file: File,
    len: u64,
}

impl BlockBackend for FileDisk {
    fn len(&self) -> u64 {
        self.len
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool {
        self.file.seek(SeekFrom::Start(offset)).is_ok() && self.file.read_exact(buf).is_ok()
    }
    fn write_at(&mut self, _offset: u64, _data: &[u8]) -> bool {
        false
    }
}

const STATE_STOPPED: u8 = 0;
const STATE_RUNNING: u8 = 2;
const STATE_STOPPING: u8 = 3;
const STATE_ERROR: u8 = 4;
const IDLE_WAIT: Duration = Duration::from_millis(2);

struct Shared {
    state: AtomicU8,
    stop: AtomicBool,
    error: Mutex<Option<String>>,
}

impl Shared {
    fn fail(&self, why: String) {
        *lock(&self.error) = Some(why);
        self.state.store(STATE_ERROR, Ordering::Release);
    }
}

pub struct MakepadOsVmBackend {
    machine: Arc<Mutex<LinuxMachine>>,
    vmm_thread: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
    console_rx: Option<Receiver<Vec<u8>>>,
    bridge: Arc<VsockBridge>,
    agents: Receiver<HostPipe>,
    workspace: Option<Arc<WorkspaceBridge>>,
    clipboard: Option<Arc<ClipboardBridge>>,
    engine: &'static str,
    resources: String,
}

impl MakepadOsVmBackend {
    /// Boots `config` on the registered hypervisor.
    pub fn start(config: &VmConfig, capabilities: VsockCapabilities, hosts: BridgeHosts) -> io::Result<Self> {
        let factory = lock(&HYPERVISOR).clone().ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "no hypervisor on this host"))?;
        let hypervisor = factory().map_err(vmm_error)?;
        Self::start_with_hypervisor(hypervisor, config, capabilities, hosts)
    }

    /// Boots `config` on `hypervisor`: loads the kernel, builds the devices and the bridge,
    /// and starts the VMM thread. The guest's agent stream arrives through
    /// [`accept_agent`](Self::accept_agent).
    pub fn start_with_hypervisor(mut hypervisor: Box<dyn HypervisorBackend + Send>, config: &VmConfig, capabilities: VsockCapabilities, hosts: BridgeHosts) -> io::Result<Self> {
        let kernel = std::fs::read(&config.images.kernel)?;
        let initrd = config.images.initrd.as_ref().map(std::fs::read).transpose()?;
        let mut devices = LinuxDevices::default();
        if let Some(rootfs) = &config.images.rootfs {
            let file = File::open(rootfs)?;
            let len = file.metadata()?.len();
            devices.root_disk = Some(Box::new(FileDisk { file, len }));
        }
        let workspace = match capabilities.allows(makepad_os_vmm::vsock_bridge::PORT_WORKSPACE) {
            true => Some(Arc::new(WorkspaceBridge::new(&config.workspace, config.workspace_read_only)?)),
            false => None,
        };
        if let Some(workspace) = &workspace {
            devices.fs = Some(Box::new(workspace.fs_backend()));
        }
        let engine = engine_name(HvBackendKind::from_u32(hypervisor.caps().map_err(vmm_error)?.backend));
        let vm_config = LinuxVmConfig { ram_bytes: config.memory_size(), vcpu_count: config.cpu_count(), cmdline: config.cmdline.clone(), ..LinuxVmConfig::default() };
        let machine = LinuxMachine::new(&mut *hypervisor, &vm_config, &kernel, initrd.as_deref(), devices).map_err(vmm_error)?;

        let gate = hosts.browser.map(|target| Arc::new(BrowserRemoteGate::new(hosts.gate_policy, target)));
        let clipboard = hosts.clipboard.map(|host| Arc::new(ClipboardBridge::new(host, hosts.clipboard_policy)));
        let services = BridgeServices { browser: gate, clipboard: clipboard.clone(), workspace: workspace.clone() };
        let (bridge, agents) = VsockBridge::new(capabilities, services);

        let machine = Arc::new(Mutex::new(machine));
        let shared = Arc::new(Shared { state: AtomicU8::new(STATE_RUNNING), stop: AtomicBool::new(false), error: Mutex::new(None) });
        let (console_tx, console_rx) = channel();
        let vcpus = vm_config.vcpu_count;
        let (thread_machine, thread_shared, thread_bridge) = (machine.clone(), shared.clone(), bridge.clone());
        let vmm_thread = std::thread::Builder::new().name("agent-vm-vmm".to_string()).spawn(move || {
            vmm_loop(&mut *hypervisor, vcpus, &thread_machine, &thread_shared, &thread_bridge, &console_tx);
            let mut machine = lock(&thread_machine);
            thread_bridge.shutdown(Some(machine.vsock.device_mut()));
            drop(machine);
            let _ = thread_shared.state.compare_exchange(STATE_RUNNING, STATE_STOPPED, Ordering::AcqRel, Ordering::Acquire);
            let _ = thread_shared.state.compare_exchange(STATE_STOPPING, STATE_STOPPED, Ordering::AcqRel, Ordering::Acquire);
        })?;
        let resources = format!("{engine}, {vcpus} vCPU, {} MiB", vm_config.ram_bytes >> 20);
        Ok(Self { machine, vmm_thread: Some(vmm_thread), shared, console_rx: Some(console_rx), bridge, agents, workspace, clipboard, engine, resources })
    }

    pub fn isolation(&self) -> Isolation {
        Isolation::HardwareVm
    }

    /// `SVM+NPT`, `VMX+EPT` or `EL2`.
    pub fn engine(&self) -> &'static str {
        self.engine
    }

    /// The engine, vCPUs and memory, for the status line.
    pub fn resources(&self) -> &str {
        &self.resources
    }

    pub fn state(&self) -> VmState {
        match self.shared.state.load(Ordering::Acquire) {
            STATE_RUNNING => VmState::Running,
            STATE_STOPPING => VmState::Stopping,
            STATE_ERROR => VmState::Error(lock(&self.shared.error).clone().unwrap_or_default()),
            _ => VmState::Stopped,
        }
    }

    /// The guest console (`hvc0` and COM1) output, as it arrives.
    /// The machine the VMM thread runs (devices, guest memory, serial).
    pub fn machine(&self) -> &Arc<Mutex<LinuxMachine>> {
        &self.machine
    }

    pub fn take_console(&mut self) -> Option<Receiver<Vec<u8>>> {
        self.console_rx.take()
    }

    pub fn bridge(&self) -> &Arc<VsockBridge> {
        &self.bridge
    }

    pub fn workspace(&self) -> Option<&Arc<WorkspaceBridge>> {
        self.workspace.as_ref()
    }

    /// The clipboard bridge: the host's copy events go to [`ClipboardBridge::host_copied`],
    /// the user's toggle to [`ClipboardBridge::set_policy`].
    pub fn clipboard(&self) -> Option<&Arc<ClipboardBridge>> {
        self.clipboard.as_ref()
    }

    /// The next agent stream the guest's init opened on port 5000, waiting up to `timeout`.
    pub fn accept_agent(&self, timeout: Duration) -> io::Result<Option<HostTransport>> {
        match self.agents.recv_timeout(timeout) {
            Ok(pipe) => Ok(Some(HostTransport { reader: Box::new(pipe.reader()), writer: Box::new(pipe.writer()), closer: Box::new(pipe.closer()) })),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(io::Error::new(io::ErrorKind::BrokenPipe, "the VM is gone")),
        }
    }

    /// Stops the vCPUs, resets every guest stream (the host side reads end of file) and
    /// waits for the VMM thread. Returns how long that took.
    pub fn stop_force(&mut self) -> Duration {
        let started = Instant::now();
        let _ = self.shared.state.compare_exchange(STATE_RUNNING, STATE_STOPPING, Ordering::AcqRel, Ordering::Acquire);
        self.shared.stop.store(true, Ordering::Release);
        self.bridge.notifier().notify();
        if let Some(thread) = self.vmm_thread.take() {
            let _ = thread.join();
        }
        if self.shared.state.load(Ordering::Acquire) != STATE_ERROR {
            self.shared.state.store(STATE_STOPPED, Ordering::Release);
        }
        started.elapsed()
    }
}

impl Drop for MakepadOsVmBackend {
    fn drop(&mut self) {
        self.stop_force();
    }
}

/// The VMM thread: vCPU turns, then the bridge and the devices, until stopped or the guest
/// powers off.
fn vmm_loop(hv: &mut dyn HypervisorBackend, vcpus: u32, machine: &Mutex<LinuxMachine>, shared: &Shared, bridge: &VsockBridge, console: &std::sync::mpsc::Sender<Vec<u8>>) {
    let epoch = Instant::now();
    while !shared.stop.load(Ordering::Acquire) {
        let mut busy = false;
        let mut m = lock(machine);
        for vcpu in 0..vcpus {
            let now_ns = epoch.elapsed().as_nanos() as u64;
            match m.run_vcpu_once(hv, vcpu, now_ns) {
                Ok(VcpuStep::Continue) => busy = true,
                Ok(VcpuStep::Halted { .. } | VcpuStep::WaitingForSipi) => {}
                Ok(VcpuStep::Shutdown | VcpuStep::Reset) => return,
                Ok(VcpuStep::Failed { raw_exit_code }) => return shared.fail(format!("vCPU {vcpu} stopped on an exit the VMM cannot handle ({raw_exit_code:#x})")),
                Err(err) => return shared.fail(format!("vCPU {vcpu}: {err:?}")),
            }
        }
        busy |= bridge.pump(m.vsock.device_mut());
        m.poll_devices();
        let mut out = m.serial.take_tx();
        if let Some(console) = m.console.as_mut() {
            out.extend(console.device_mut().take_output());
        }
        drop(m);
        if !out.is_empty() {
            let _ = console.send(out);
        }
        if !busy {
            bridge.notifier().wait(IDLE_WAIT);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::backend::VmImages;
    use crate::proxy::{EgressProxy, ProxyPolicy};
    use crate::supervisor::{HostEvent, HostSession};
    use makepad_agent_vm_init::remote_proxy::{run_mcp_browser, unix_connector, HostStream, RemoteProxy};
    use makepad_agent_vm_init::{run_guest, GuestConfig, GuestTransport};
    use makepad_os_vmm::virtio_mmio::{reg, status, MmioDevice, VIRTIO_F_VERSION_1};
    use makepad_os_vmm::virtio_vsock::{VsockHdr, VSOCK_CID_HOST, VSOCK_GUEST_CID, VSOCK_HDR_LEN, VSOCK_OP_REQUEST, VSOCK_OP_RST, VSOCK_OP_RW, VSOCK_OP_SHUTDOWN, VSOCK_TYPE_STREAM};
    use makepad_os_vmm::vsock_bridge::{BrowserToolCall, BrowserToolInfo, PORT_AGENT, PORT_BROWSER};
    use makepad_os_vmm::MockHypervisor;
    use std::io::{BufReader, ErrorKind, Write};
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};

    const QSIZE: u16 = 16;
    const RINGS: u64 = 0x400_0000;
    const RX_BUFS: u64 = 0x410_0000;
    const TX_BUFS: u64 = 0x420_0000;
    const BUF: u64 = 0x1_0000;
    const RX_POSTED: u16 = 4;

    struct Ring {
        base: u64,
        avail_idx: u16,
        used_seen: u16,
    }

    impl Ring {
        fn publish(&mut self, m: &mut LinuxMachine, head: u16) {
            m.mem.write_u16(self.base + 0x1000 + 4 + 2 * u64::from(self.avail_idx % QSIZE), head).unwrap();
            self.avail_idx = self.avail_idx.wrapping_add(1);
            m.mem.write_u16(self.base + 0x1000 + 2, self.avail_idx).unwrap();
        }
        fn desc(m: &mut LinuxMachine, base: u64, index: u16, gpa: u64, len: u32, writable: bool) {
            let entry = base + 16 * u64::from(index);
            m.mem.write_u64(entry, gpa).unwrap();
            m.mem.write_u32(entry + 8, len).unwrap();
            m.mem.write_u16(entry + 12, if writable { 2 } else { 0 }).unwrap();
        }
        fn pop_used(&mut self, m: &LinuxMachine) -> Option<u16> {
            let used = self.base + 0x2000;
            if m.mem.read_u16(used + 2).unwrap() == self.used_seen {
                return None;
            }
            let head = m.mem.read_u32(used + 4 + 8 * u64::from(self.used_seen % QSIZE)).unwrap() as u16;
            self.used_seen = self.used_seen.wrapping_add(1);
            Some(head)
        }
    }

    struct GuestConn {
        guest_port: u32,
        host_port: u32,
        app: UnixStream,
        fwd_cnt: u32,
    }

    /// The guest's virtio-vsock driver, as Linux would drive it: rings in guest RAM, MMIO
    /// writes to the device, and one Unix socket pair per stream for the code above it.
    struct GuestDriver {
        machine: Arc<Mutex<LinuxMachine>>,
        rx: Ring,
        tx: Ring,
        tx_next: u16,
        conns: Vec<GuestConn>,
        next_port: u32,
    }

    impl GuestDriver {
        fn bring_up(machine: Arc<Mutex<LinuxMachine>>) -> Self {
            let mut guard = lock(&machine);
            let m = &mut *guard;
            let wr = |m: &mut LinuxMachine, r: u64, v: u64| {
                m.vsock.mmio_write(r, 4, v, &mut m.mem);
            };
            wr(m, reg::STATUS, u64::from(status::ACKNOWLEDGE | status::DRIVER));
            wr(m, reg::DRIVER_FEATURES_SEL, 1);
            wr(m, reg::DRIVER_FEATURES, VIRTIO_F_VERSION_1 >> 32);
            wr(m, reg::STATUS, u64::from(status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK));
            for q in 0..3u64 {
                let base = RINGS + q * 0x4000;
                wr(m, reg::QUEUE_SEL, q);
                wr(m, reg::QUEUE_NUM, u64::from(QSIZE));
                for (r, addr) in [(reg::QUEUE_DESC_LOW, base), (reg::QUEUE_DRIVER_LOW, base + 0x1000), (reg::QUEUE_DEVICE_LOW, base + 0x2000)] {
                    wr(m, r, addr);
                    wr(m, r + 4, 0);
                }
                wr(m, reg::QUEUE_READY, 1);
            }
            wr(m, reg::STATUS, u64::from(status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK | status::DRIVER_OK));
            let mut rx = Ring { base: RINGS, avail_idx: 0, used_seen: 0 };
            for i in 0..RX_POSTED {
                Ring::desc(m, RINGS, i, RX_BUFS + u64::from(i) * BUF, BUF as u32, true);
                rx.publish(m, i);
            }
            drop(guard);
            Self { machine, rx, tx: Ring { base: RINGS + 0x4000, avail_idx: 0, used_seen: 0 }, tx_next: 0, conns: Vec::new(), next_port: 50000 }
        }

        fn send(&mut self, m: &mut LinuxMachine, op: u16, guest_port: u32, host_port: u32, fwd_cnt: u32, payload: &[u8]) {
            let hdr = VsockHdr { src_cid: VSOCK_GUEST_CID, dst_cid: VSOCK_CID_HOST, src_port: guest_port, dst_port: host_port, len: payload.len() as u32, kind: VSOCK_TYPE_STREAM, op, flags: 0, buf_alloc: 256 * 1024, fwd_cnt };
            let (index, gpa) = (self.tx_next, TX_BUFS + u64::from(self.tx_next) * BUF);
            self.tx_next = (self.tx_next + 1) % QSIZE;
            m.mem.write_bytes(gpa, &hdr.encode()).unwrap();
            m.mem.write_bytes(gpa + VSOCK_HDR_LEN as u64, payload).unwrap();
            Ring::desc(m, self.tx.base, index, gpa, (VSOCK_HDR_LEN + payload.len()) as u32, false);
            self.tx.publish(m, index);
            m.vsock.mmio_write(reg::QUEUE_NOTIFY, 4, 1, &mut m.mem);
            while self.tx.pop_used(m).is_some() {}
        }

        /// Opens a stream to `host_port`; the returned socket is the guest program's end.
        fn connect(&mut self, host_port: u32) -> UnixStream {
            let (app, ours) = UnixStream::pair().unwrap();
            ours.set_nonblocking(true).unwrap();
            let guest_port = self.next_port;
            self.next_port += 1;
            let machine = self.machine.clone();
            self.send(&mut lock(&machine), VSOCK_OP_REQUEST, guest_port, host_port, 0, &[]);
            self.conns.push(GuestConn { guest_port, host_port, app: ours, fwd_cnt: 0 });
            app
        }

        /// One round of moving bytes both ways.
        fn shuttle(&mut self) {
            let machine = self.machine.clone();
            let mut guard = lock(&machine);
            let m = &mut *guard;
            let mut buf = [0u8; 16 * 1024];
            for i in 0..self.conns.len() {
                let (guest_port, host_port, fwd_cnt) = (self.conns[i].guest_port, self.conns[i].host_port, self.conns[i].fwd_cnt);
                match self.conns[i].app.read(&mut buf) {
                    Ok(0) => self.send(m, VSOCK_OP_SHUTDOWN, guest_port, host_port, fwd_cnt, &[]),
                    Ok(n) => self.send(m, VSOCK_OP_RW, guest_port, host_port, fwd_cnt, &buf[..n]),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(_) => {}
                }
            }
            m.vsock.poll(&mut m.mem);
            while let Some(head) = self.rx.pop_used(m) {
                let gpa = RX_BUFS + u64::from(head) * BUF;
                let mut raw = [0u8; VSOCK_HDR_LEN];
                m.mem.read_bytes(gpa, &mut raw).unwrap();
                let hdr = VsockHdr::decode(&raw);
                let mut payload = vec![0u8; hdr.len as usize];
                m.mem.read_bytes(gpa + VSOCK_HDR_LEN as u64, &mut payload).unwrap();
                self.rx.publish(m, head);
                let Some(conn) = self.conns.iter_mut().find(|c| c.guest_port == hdr.dst_port) else { continue };
                match hdr.op {
                    VSOCK_OP_RW => {
                        conn.fwd_cnt = conn.fwd_cnt.wrapping_add(hdr.len);
                        let mut rest = payload.as_slice();
                        while !rest.is_empty() {
                            match conn.app.write(rest) {
                                Ok(n) => rest = &rest[n..],
                                Err(e) if e.kind() == ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(1)),
                                Err(_) => break,
                            }
                        }
                    }
                    VSOCK_OP_RST => {
                        let _ = conn.app.shutdown(std::net::Shutdown::Both);
                        conn.guest_port = 0;
                    }
                    _ => {}
                }
            }
            self.conns.retain(|c| c.guest_port != 0);
        }
    }

    /// The driver on a thread of its own until `stop`; streams are opened through `open`.
    fn drive(machine: Arc<Mutex<LinuxMachine>>, stop: Arc<AtomicBool>) -> (std::sync::mpsc::Sender<(u32, std::sync::mpsc::Sender<UnixStream>)>, JoinHandle<()>) {
        let (open_tx, open_rx) = channel::<(u32, std::sync::mpsc::Sender<UnixStream>)>();
        let thread = std::thread::spawn(move || {
            let mut driver = GuestDriver::bring_up(machine);
            while !stop.load(Ordering::Acquire) {
                while let Ok((port, reply)) = open_rx.try_recv() {
                    let _ = reply.send(driver.connect(port));
                }
                driver.shuttle();
                std::thread::sleep(Duration::from_micros(200));
            }
        });
        (open_tx, thread)
    }

    fn open(opener: &std::sync::mpsc::Sender<(u32, std::sync::mpsc::Sender<UnixStream>)>, port: u32) -> UnixStream {
        let (tx, rx) = channel();
        opener.send((port, tx)).unwrap();
        rx.recv().unwrap()
    }

    /// A minimal `bzImage` (boot protocol 2.15, 64-bit entry) and a VM config around it.
    fn vm_config(dir: &Path) -> VmConfig {
        let mut k = vec![0u8; 5 * 512 + 4096];
        k[0x1F1] = 4;
        k[0x1FE..0x200].copy_from_slice(&0xAA55u16.to_le_bytes());
        k[0x200] = 0xEB;
        k[0x201] = 0x66;
        k[0x202..0x206].copy_from_slice(b"HdrS");
        k[0x206..0x208].copy_from_slice(&0x020Fu16.to_le_bytes());
        k[0x211] = 1;
        k[0x22C..0x230].copy_from_slice(&0x7FFF_FFFFu32.to_le_bytes());
        k[0x236..0x238].copy_from_slice(&1u16.to_le_bytes());
        k[0x238..0x23C].copy_from_slice(&2048u32.to_le_bytes());
        k[0x258..0x260].copy_from_slice(&0x100_0000u64.to_le_bytes());
        k[0x260..0x264].copy_from_slice(&0x40_0000u32.to_le_bytes());
        let kernel = dir.join("bzImage");
        std::fs::write(&kernel, k).unwrap();
        let workspace = dir.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut config = VmConfig::new(VmImages { kernel, initrd: None, rootfs: None }, workspace);
        config.memory_bytes = 256 << 20;
        config
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agent-vm-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn makepados_vm_backend_lifecycle_and_stop_force() {
        let dir = scratch("makepados-lifecycle");
        let config = vm_config(&dir);
        let hv = Box::new(MockHypervisor::new(4));
        let mut vm = MakepadOsVmBackend::start_with_hypervisor(hv, &config, VsockCapabilities::ALL, BridgeHosts::default()).unwrap();
        assert_eq!(vm.isolation(), Isolation::HardwareVm);
        assert_eq!(vm.isolation().badge(), "[EL2 HARDWARE VM]");
        assert_eq!((vm.engine(), vm.resources()), ("SVM+NPT", "SVM+NPT, 2 vCPU, 256 MiB"));
        assert_eq!(vm.state(), VmState::Running);
        assert!(vm.take_console().is_some() && vm.take_console().is_none());
        assert!(vm.accept_agent(Duration::from_millis(10)).unwrap().is_none(), "no agent stream before the guest opens one");

        // The guest init, over the guest's own vsock driver, on port 5000.
        let stop_driver = Arc::new(AtomicBool::new(false));
        let (opener, driver) = drive(vm.machine.clone(), stop_driver.clone());
        let init_end = open(&opener, PORT_AGENT);
        let guest = std::thread::spawn(move || run_guest(GuestTransport::Unix(init_end), GuestConfig::local()));
        let transport = vm.accept_agent(Duration::from_secs(5)).unwrap().expect("the guest's agent stream");
        let session = HostSession::start(transport, Arc::new(EgressProxy::new(ProxyPolicy::deny_all())), Arc::new(|| {})).unwrap();
        session.ping(7).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let pong = loop {
            match session.try_event() {
                Some(HostEvent::Pong { seq, .. }) => break seq,
                Some(_) => {}
                None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(1)),
                None => panic!("no pong over vsock port 5000"),
            }
        };
        assert_eq!(pong, 7, "the MAVM handshake crossed the virtqueues");

        // stop_force: the VMM stops, the guest's streams are reset, the host reads EOF.
        let took = vm.stop_force();
        assert!(took < Duration::from_secs(2), "stop_force took {took:?}");
        assert_eq!(vm.state(), VmState::Stopped);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !session.is_closed() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(session.is_closed(), "the host session sees the VM go");
        stop_driver.store(true, Ordering::Release);
        driver.join().unwrap();
        session.close();
        let _ = guest.join();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[derive(Default)]
    struct FakeBrowser {
        calls: Mutex<Vec<BrowserToolCall>>,
    }

    impl BrowserRemoteTarget for FakeBrowser {
        fn list_tools(&self) -> Vec<BrowserToolInfo> {
            ["page", "tabs", "navigate", "new_tab", "cookies"]
                .iter()
                .map(|name| BrowserToolInfo { service: "browser".into(), name: name.to_string(), description: format!("{name} tool"), parameters_json: "{\"type\":\"object\"}".into(), risk: "read".into() })
                .collect()
        }
        fn call(&self, call: &BrowserToolCall) -> Result<String, String> {
            lock(&self.calls).push(call.clone());
            Ok("title: Example\nurl: https://example.org".to_string())
        }
    }

    fn stream(socket: UnixStream) -> io::Result<HostStream> {
        let (reader, closer) = (socket.try_clone()?, socket.try_clone()?);
        Ok(HostStream { reader: Box::new(reader), writer: Box::new(socket), closer: Box::new(move || drop(closer.shutdown(std::net::Shutdown::Both))) })
    }

    #[test]
    fn guest_mcp_through_browser_remote_gate_roundtrip() {
        let dir = scratch("makepados-mcp");
        let config = vm_config(&dir);
        let browser = Arc::new(FakeBrowser::default());
        let hosts = BridgeHosts { browser: Some(browser.clone()), ..BridgeHosts::default() };
        let mut vm = MakepadOsVmBackend::start_with_hypervisor(Box::new(MockHypervisor::new(4)), &config, VsockCapabilities::ALL, hosts).unwrap();
        let stop_driver = Arc::new(AtomicBool::new(false));
        let (opener, driver) = drive(vm.machine.clone(), stop_driver.clone());

        // The guest's browser.sock, each client a fresh vsock stream to port 5001.
        let socket = dir.join("browser.sock");
        let vsock_opener = Mutex::new(opener);
        let to_5001: makepad_agent_vm_init::remote_proxy::Connector = Arc::new(move || stream(open(&lock(&vsock_opener), PORT_BROWSER)));
        let proxy = RemoteProxy::start(vec![(socket.clone(), to_5001)]).unwrap();
        let input = [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"browser__page","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"browser__cookies","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"browser__navigate","arguments":{"url":"file:///etc/passwd"}}}"#,
        ]
        .join("\n");
        let mut output = Vec::new();
        run_mcp_browser(&unix_connector(socket.clone()), BufReader::new(input.as_bytes()), &mut output).unwrap();
        let output = String::from_utf8(output).unwrap();
        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(lines.len(), 5, "{output}");
        assert!(lines[1].contains("browser__page") && lines[1].contains("browser__new_tab"), "{}", lines[1]);
        assert!(!lines[1].contains("cookies"), "tools off the allow-list are stripped from tools/list");
        assert!(lines[2].contains("title: Example") && lines[2].contains("\"isError\":false"), "{}", lines[2]);
        for (i, what) in [(3, "a tool off the allow-list"), (4, "a file:// URL")] {
            assert!(lines[i].contains("\"isError\":true") && lines[i].contains("permission denied"), "{what}: {}", lines[i]);
        }
        let calls = lock(&browser.calls).clone();
        assert_eq!(calls.len(), 1, "only the allowed call reached the browser");
        assert_eq!((calls[0].tool.as_str(), calls[0].caller.as_str()), ("page", "vm:linux-1"), "stamped with the VM's caller token");

        proxy.stop();
        vm.stop_force();
        stop_driver.store(true, Ordering::Release);
        driver.join().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_registry_starts_vms_on_the_host_hypervisor() {
        // The only test touching the process-wide registry.
        clear_hypervisor();
        assert!(!hypervisor_available());
        let dir = scratch("makepados-registry");
        let config = vm_config(&dir);
        let err = MakepadOsVmBackend::start(&config, VsockCapabilities::ALL, BridgeHosts::default()).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        register_hypervisor(Box::new(|| Ok(Box::new(MockHypervisor::new(4)) as Box<dyn HypervisorBackend + Send>)));
        assert!(hypervisor_available());
        let mut vm = MakepadOsVmBackend::start(&config, VsockCapabilities::ALL, BridgeHosts::default()).unwrap();
        assert_eq!(vm.state(), VmState::Running);
        vm.stop_force();
        clear_hypervisor();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn clipboard_wire_matches_the_proto_codec() {
        use makepad_agent_vm_proto::clipboard as proto;
        use makepad_os_vmm::vsock_clip::{encode_clip_frame, parse_clip_frame, ClipParse, ClipWireHeader, ClipWireMsg, ClipWireTag, CLIPBOARD_MAX_BYTES};
        let entries = vec![("text/plain;charset=utf-8".to_string(), b"copied".to_vec()), ("image/png".to_string(), vec![0x89, b'P', b'N', b'G'])];
        let hdr = proto::ClipWireHeader { tag: proto::ClipWireTag::Data, flags: 0, generation: 3, content_hash: 0xfeed, origin_nonce: 0xbeef };
        let theirs = proto::encode_clip_frame(&proto::ClipWireMsg::Data { hdr: hdr.clone(), entries: entries.clone() }).unwrap();
        let ours = ClipWireMsg::Data { hdr: ClipWireHeader { tag: ClipWireTag::Data, flags: 0, generation: 3, content_hash: 0xfeed, origin_nonce: 0xbeef }, entries };
        assert_eq!(encode_clip_frame(&ours), theirs, "byte for byte the proto's MKPC v1");
        assert_eq!(parse_clip_frame(&theirs, CLIPBOARD_MAX_BYTES), ClipParse::Frame(ours, theirs.len()));
        for msg in [
            proto::ClipWireMsg::Announce { hdr: proto::ClipWireHeader { tag: proto::ClipWireTag::Announce, ..hdr }, mimes: vec!["image/png".into()] },
            proto::ClipWireMsg::RequestData { hdr: proto::ClipWireHeader { tag: proto::ClipWireTag::RequestData, ..hdr }, wanted_mimes: vec![] },
            proto::ClipWireMsg::Clear { hdr: proto::ClipWireHeader { tag: proto::ClipWireTag::Clear, ..hdr } },
            proto::ClipWireMsg::Reject { hdr: proto::ClipWireHeader { tag: proto::ClipWireTag::Reject, ..hdr }, reason: "no".into() },
        ] {
            let bytes = proto::encode_clip_frame(&msg).unwrap();
            let ClipParse::Frame(parsed, used) = parse_clip_frame(&bytes, CLIPBOARD_MAX_BYTES) else { panic!("{msg:?} did not parse") };
            assert_eq!((encode_clip_frame(&parsed), used), (bytes.clone(), bytes.len()), "{msg:?} round-trips");
            let mut decoder = proto::ClipFrameDecoder::new();
            decoder.push(&encode_clip_frame(&parsed)).unwrap();
            assert_eq!(decoder.next_frame().unwrap(), Some(msg), "the proto reads what the bridge writes");
        }
    }
}
