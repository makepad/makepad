//! The macOS driver: a Linux guest in Apple's Virtualization.framework,
//! reached through the Objective-C runtime with no bindings crate.
//!
//! The VM gets a kernel (and optionally an initial RAM disk and a read-only
//! root image), one virtio-fs share with the tag `workspace`, a virtio
//! socket, a console and an entropy source. It gets no network device: the
//! only way out of the guest is the socket to the host supervisor, whose
//! egress proxy decides what may pass.
//!
//! Starting a VM needs the `com.apple.security.virtualization` entitlement
//! on the running binary. [`entitlement`] reads it, and [`VzVm::start`]
//! refuses with what to do about it instead of failing inside the framework.
//!
//! Every use of the `VZVirtualMachine` object happens on its own serial
//! dispatch queue, as the framework requires; completion handlers come back
//! on that queue and hand their result to the calling thread over a channel.

use crate::backend::{Isolation, VmConfig, VmState};
use crate::supervisor::HostTransport;
use std::ffi::{c_char, c_int, c_ulong, c_void, CStr};
use std::fmt;
use std::fs::File;
use std::io;
use std::os::fd::{BorrowedFd, IntoRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::ptr;
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The entitlement a binary needs before macOS lets it run a VM.
pub const ENTITLEMENT: &str = "com.apple.security.virtualization";
/// The virtio-fs tag the guest init mounts on `/workspace`.
pub const WORKSPACE_TAG: &str = "workspace";

/// How long a start, a stop or a connect may take before it is reported as
/// failed. The framework answers each within a second or two.
const START_TIMEOUT: Duration = Duration::from_secs(60);
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Guest connections waiting for `accept`. A guest that opens more than the
/// host takes has the extra ones refused, and may connect again.
const ACCEPT_BACKLOG: usize = 16;

// ---- errors ----

/// Why a VM could not be built, started or reached.
#[derive(Debug)]
pub enum VzError {
    /// The binary lacks the virtualization entitlement.
    NotEntitled,
    /// The framework is missing, or this Mac cannot run VMs.
    Unavailable(String),
    /// The configuration was refused (a missing image, a bad share).
    Config(String),
    /// The VM did not start.
    Start(String),
    /// The guest's socket could not be reached.
    Socket(String),
    Io(io::Error),
}

impl fmt::Display for VzError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VzError::NotEntitled => write!(
                f,
                "this binary is not signed with the {ENTITLEMENT} entitlement, so macOS will not let it start a VM. \
                 Sign it with an entitlements file that sets that key to true \
                 (codesign --force --sign - --entitlements <file> <binary>) and start it again"
            ),
            VzError::Unavailable(why) => write!(f, "no hardware VM on this Mac: {why}"),
            VzError::Config(why) => write!(f, "the VM configuration was refused: {why}"),
            VzError::Start(why) => write!(f, "the VM did not start: {why}"),
            VzError::Socket(why) => write!(f, "the guest socket failed: {why}"),
            VzError::Io(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for VzError {}

impl From<io::Error> for VzError {
    fn from(err: io::Error) -> Self {
        VzError::Io(err)
    }
}

// ---- the Objective-C runtime ----

type Id = *mut c_void;
type Sel = *const c_void;
type Class = *mut c_void;
/// `BOOL`: a byte on both architectures, zero or one.
type ObjcBool = u8;

const NIL: Id = ptr::null_mut();
const NS_UTF8: usize = 4;
const RTLD_LAZY: c_int = 1;
const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

#[link(name = "objc")]
extern "C" {
    fn objc_getClass(name: *const c_char) -> Class;
    fn objc_getProtocol(name: *const c_char) -> *mut c_void;
    fn sel_registerName(name: *const c_char) -> Sel;
    /// Never called with this signature: each call site casts it to the
    /// method's own, as the arm64 calling convention requires.
    fn objc_msgSend();
    fn objc_allocateClassPair(superclass: Class, name: *const c_char, extra_bytes: usize) -> Class;
    fn objc_registerClassPair(class: Class);
    fn class_addMethod(class: Class, sel: Sel, imp: *const c_void, types: *const c_char) -> ObjcBool;
    fn class_addProtocol(class: Class, protocol: *mut c_void) -> ObjcBool;
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

extern "C" {
    static _NSConcreteStackBlock: [*const c_void; 32];
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> *mut c_void;
    fn dispatch_sync_f(queue: *mut c_void, context: *mut c_void, work: extern "C" fn(*mut c_void));
    fn dispatch_release(object: *mut c_void);
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFBooleanTrue: *const c_void;
    fn CFRelease(object: *const c_void);
    fn CFEqual(a: *const c_void, b: *const c_void) -> u8;
    fn CFStringCreateWithCString(allocator: *const c_void, text: *const c_char, encoding: u32) -> *const c_void;
}

#[link(name = "Security", kind = "framework")]
extern "C" {
    fn SecTaskCreateFromSelf(allocator: *const c_void) -> *const c_void;
    fn SecTaskCopyValueForEntitlement(task: *const c_void, entitlement: *const c_void, error: *mut *const c_void) -> *const c_void;
}

#[link(name = "Foundation", kind = "framework")]
extern "C" {}

fn sel(name: &CStr) -> Sel {
    unsafe { sel_registerName(name.as_ptr()) }
}

/// Sends a message: `msg![ReturnType; receiver, c"selector:", arg => ArgType, ...]`.
macro_rules! msg {
    ($ret:ty; $obj:expr, $sel:expr $(, $arg:expr => $ty:ty)* $(,)?) => {{
        let send: unsafe extern "C" fn(Id, Sel $(, $ty)*) -> $ret =
            std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        send($obj as Id, sel($sel) $(, $arg)*)
    }};
}

/// An object this code owns one reference to.
struct Owned(Id);

impl Owned {
    /// `None` for nil: an initializer that failed.
    fn non_nil(id: Id) -> Option<Self> {
        (!id.is_null()).then_some(Owned(id))
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { msg![(); self.0, c"release"] }
        }
    }
}

/// An autorelease pool for the calling thread, drained when it drops.
struct Pool(*mut c_void);

impl Pool {
    fn new() -> Self {
        Pool(unsafe { objc_autoreleasePoolPush() })
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        unsafe { objc_autoreleasePoolPop(self.0) }
    }
}

/// Loads the framework (it is not linked, so a Mac without it still runs
/// the preview driver).
fn framework_loaded() -> bool {
    static LOADED: OnceLock<bool> = OnceLock::new();
    *LOADED.get_or_init(|| unsafe {
        let path = c"/System/Library/Frameworks/Virtualization.framework/Virtualization";
        !dlopen(path.as_ptr(), RTLD_LAZY).is_null()
    })
}

fn class(name: &CStr) -> Result<Class, VzError> {
    if !framework_loaded() {
        return Err(VzError::Unavailable("Virtualization.framework could not be loaded".into()));
    }
    let class = unsafe { objc_getClass(name.as_ptr()) };
    if class.is_null() {
        return Err(VzError::Unavailable(format!("this macOS has no {}", name.to_string_lossy())));
    }
    Ok(class)
}

/// `[[Class alloc] init]`.
fn new_object(name: &CStr) -> Result<Owned, VzError> {
    let class = class(name)?;
    Owned::non_nil(unsafe { msg![Id; msg![Id; class, c"alloc"], c"init"] })
        .ok_or_else(|| VzError::Unavailable(format!("{} could not be created", name.to_string_lossy())))
}

fn alloc(name: &CStr) -> Result<Id, VzError> {
    Ok(unsafe { msg![Id; class(name)?, c"alloc"] })
}

fn ns_string(text: &str) -> Result<Owned, VzError> {
    let raw = unsafe {
        msg![Id; alloc(c"NSString")?, c"initWithBytes:length:encoding:",
            text.as_ptr() as *const c_void => *const c_void, text.len() => usize, NS_UTF8 => usize]
    };
    Owned::non_nil(raw).ok_or_else(|| VzError::Config("a string could not be created".into()))
}

fn file_url(path: &Path) -> Result<Owned, VzError> {
    let text = std::str::from_utf8(path.as_os_str().as_bytes())
        .map_err(|_| VzError::Config(format!("{} is not a UTF-8 path", path.display())))?;
    let text = ns_string(text)?;
    Owned::non_nil(unsafe { msg![Id; alloc(c"NSURL")?, c"initFileURLWithPath:", text.0 => Id] })
        .ok_or_else(|| VzError::Config(format!("{} is not a usable path", path.display())))
}

fn ns_array(items: &[Id]) -> Result<Owned, VzError> {
    let raw =
        unsafe { msg![Id; alloc(c"NSArray")?, c"initWithObjects:count:", items.as_ptr() => *const Id, items.len() => usize] };
    Owned::non_nil(raw).ok_or_else(|| VzError::Config("an array could not be created".into()))
}

/// The text of an `NSError`.
fn error_text(error: Id) -> String {
    if error.is_null() {
        return "unknown error".into();
    }
    unsafe {
        let description = msg![Id; error, c"localizedDescription"];
        if description.is_null() {
            return "unknown error".into();
        }
        let text = msg![*const c_char; description, c"UTF8String"];
        if text.is_null() {
            return "unknown error".into();
        }
        CStr::from_ptr(text).to_string_lossy().into_owned()
    }
}

fn array_count(array: Id) -> usize {
    if array.is_null() {
        return 0;
    }
    unsafe { msg![usize; array, c"count"] }
}

// ---- the dispatch queue ----

/// Runs `work` on `queue` and returns what it returned. Never called from
/// the queue itself.
fn on_queue<F: FnOnce() -> R, R>(queue: *mut c_void, work: F) -> R {
    struct Call<F, R> {
        work: Option<F>,
        result: Option<R>,
    }
    extern "C" fn run<F: FnOnce() -> R, R>(context: *mut c_void) {
        let call = unsafe { &mut *(context as *mut Call<F, R>) };
        if let Some(work) = call.work.take() {
            call.result = Some(work());
        }
    }
    let mut call = Call { work: Some(work), result: None };
    unsafe { dispatch_sync_f(queue, &mut call as *mut Call<F, R> as *mut c_void, run::<F, R>) };
    call.result.expect("dispatch_sync_f returns after the work ran")
}

// ---- completion blocks ----

#[repr(C)]
struct BlockDescriptor {
    reserved: c_ulong,
    size: c_ulong,
}

/// A block literal with one captured pointer. The framework copies it to
/// the heap (a plain byte copy: there are no copy or dispose helpers) and
/// calls it once; the call takes the captured box back and frees it.
#[repr(C)]
struct Block {
    isa: *const c_void,
    flags: c_int,
    reserved: c_int,
    invoke: *const c_void,
    descriptor: *const BlockDescriptor,
    context: *mut c_void,
}

static BLOCK_DESCRIPTOR: BlockDescriptor = BlockDescriptor { reserved: 0, size: std::mem::size_of::<Block>() as c_ulong };

impl Block {
    fn new<T>(invoke: *const c_void, context: Box<T>) -> Self {
        Block {
            isa: unsafe { _NSConcreteStackBlock.as_ptr() as *const c_void },
            flags: 0,
            reserved: 0,
            invoke,
            descriptor: &BLOCK_DESCRIPTOR,
            context: Box::into_raw(context) as *mut c_void,
        }
    }

    /// Takes the captured box; `None` on a second call.
    unsafe fn take<T>(block: *mut Block) -> Option<Box<T>> {
        let context = std::mem::replace(&mut (*block).context, ptr::null_mut());
        (!context.is_null()).then(|| Box::from_raw(context as *mut T))
    }
}

type Done = SyncSender<Result<(), String>>;

/// `void (^)(NSError *errorOrNil)`.
extern "C" fn error_block(block: *mut Block, error: Id) {
    if let Some(done) = unsafe { Block::take::<Done>(block) } {
        let _ = done.try_send(if error.is_null() { Ok(()) } else { Err(error_text(error)) });
    }
}

type Connected = SyncSender<Result<OwnedFd, String>>;

/// `void (^)(VZVirtioSocketConnection *connection, NSError *error)`.
extern "C" fn connection_block(block: *mut Block, connection: Id, error: Id) {
    if let Some(done) = unsafe { Block::take::<Connected>(block) } {
        let result = if connection.is_null() { Err(error_text(error)) } else { connection_fd(connection) };
        let _ = done.try_send(result);
    }
}

/// A descriptor of our own for a guest connection. The framework closes its
/// descriptor when the connection object goes; the duplicate keeps the
/// stream open for as long as the host uses it.
fn connection_fd(connection: Id) -> Result<OwnedFd, String> {
    let fd = unsafe { msg![c_int; connection, c"fileDescriptor"] };
    if fd < 0 {
        return Err("the connection has no descriptor".into());
    }
    unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned().map_err(|err| err.to_string())
}

// ---- the socket listener delegate ----

/// Where the connections of each listener go, by the listener's address.
static ACCEPTORS: Mutex<Vec<(usize, SyncSender<OwnedFd>)>> = Mutex::new(Vec::new());

fn acceptors() -> std::sync::MutexGuard<'static, Vec<(usize, SyncSender<OwnedFd>)>> {
    ACCEPTORS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `-listener:shouldAcceptNewConnection:fromSocketDevice:`, called on the
/// VM's queue for each connection the guest opens.
extern "C" fn should_accept(_this: Id, _cmd: Sel, listener: Id, connection: Id, _device: Id) -> ObjcBool {
    let Some(sender) = acceptors().iter().find(|(key, _)| *key == listener as usize).map(|(_, sender)| sender.clone())
    else {
        return 0;
    };
    let Ok(fd) = connection_fd(connection) else {
        return 0;
    };
    match sender.try_send(fd) {
        Ok(()) => 1,
        // Nobody takes connections (any more): refuse this one.
        Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => 0,
    }
}

/// The one delegate object every listener shares; it holds no state.
fn listener_delegate() -> Result<Id, VzError> {
    static DELEGATE: OnceLock<usize> = OnceLock::new();
    let delegate = *DELEGATE.get_or_init(|| unsafe {
        let class = objc_allocateClassPair(objc_getClass(c"NSObject".as_ptr()), c"MakepadAgentVmSocketDelegate".as_ptr(), 0);
        if class.is_null() {
            return 0;
        }
        let types = if cfg!(target_arch = "aarch64") { c"B@:@@@" } else { c"c@:@@@" };
        let method = sel(c"listener:shouldAcceptNewConnection:fromSocketDevice:");
        class_addMethod(class, method, should_accept as *const c_void, types.as_ptr());
        let protocol = objc_getProtocol(c"VZVirtioSocketListenerDelegate".as_ptr());
        if !protocol.is_null() {
            class_addProtocol(class, protocol);
        }
        objc_registerClassPair(class);
        msg![Id; msg![Id; class, c"alloc"], c"init"] as usize
    });
    if delegate == 0 {
        return Err(VzError::Socket("the listener delegate class could not be registered".into()));
    }
    Ok(delegate as Id)
}

// ---- entitlement and availability ----

/// Whether this binary may start VMs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entitlement {
    Granted,
    Missing,
}

/// Reads the virtualization entitlement of the running binary.
pub fn entitlement() -> Entitlement {
    unsafe {
        let task = SecTaskCreateFromSelf(ptr::null());
        if task.is_null() {
            return Entitlement::Missing;
        }
        let key = CFStringCreateWithCString(ptr::null(), c"com.apple.security.virtualization".as_ptr(), CF_STRING_ENCODING_UTF8);
        let value = if key.is_null() { ptr::null() } else { SecTaskCopyValueForEntitlement(task, key, ptr::null_mut()) };
        let granted = !value.is_null() && CFEqual(value, kCFBooleanTrue) != 0;
        for object in [value, key, task] {
            if !object.is_null() {
                CFRelease(object);
            }
        }
        if granted { Entitlement::Granted } else { Entitlement::Missing }
    }
}

/// Whether a hardware VM can be started here: the entitlement, the
/// framework, and a Mac that supports virtualization.
pub fn availability() -> Result<(), VzError> {
    if entitlement() != Entitlement::Granted {
        return Err(VzError::NotEntitled);
    }
    let machine = class(c"VZVirtualMachine")?;
    if unsafe { msg![ObjcBool; machine, c"isSupported"] } == 0 {
        return Err(VzError::Unavailable("virtualization is not supported on this hardware".into()));
    }
    Ok(())
}

// ---- the configuration ----

/// The guest's ends of the console: it reads the first, writes the second.
struct ConsoleEnds {
    guest_reads: OwnedFd,
    guest_writes: OwnedFd,
}

/// Sets an array-valued property to one object.
unsafe fn set_devices(configuration: Id, setter: &CStr, device: Id) -> Result<(), VzError> {
    let array = ns_array(&[device])?;
    msg![(); configuration, setter, array.0 => Id];
    Ok(())
}

fn require_file(path: &Path, what: &str) -> Result<(), VzError> {
    if path.is_file() {
        Ok(())
    } else {
        Err(VzError::Config(format!("the {what} {} is not a file", path.display())))
    }
}

/// Builds the `VZVirtualMachineConfiguration` for `config`. Everything a
/// later framework call would raise an exception for is checked here first.
fn build_configuration(config: &VmConfig, console: Option<ConsoleEnds>) -> Result<Owned, VzError> {
    require_file(&config.images.kernel, "kernel")?;
    if let Some(initrd) = &config.images.initrd {
        require_file(initrd, "initial RAM disk")?;
    }
    if let Some(rootfs) = &config.images.rootfs {
        require_file(rootfs, "root image")?;
    }
    if !config.workspace.is_dir() {
        return Err(VzError::Config(format!("the workspace {} is not a directory", config.workspace.display())));
    }
    let configuration_class = class(c"VZVirtualMachineConfiguration")?;
    unsafe {
        // The boot loader.
        let kernel = file_url(&config.images.kernel)?;
        let loader = Owned::non_nil(msg![Id; alloc(c"VZLinuxBootLoader")?, c"initWithKernelURL:", kernel.0 => Id])
            .ok_or_else(|| VzError::Config("the boot loader could not be created".into()))?;
        let command_line = ns_string(&config.cmdline)?;
        msg![(); loader.0, c"setCommandLine:", command_line.0 => Id];
        if let Some(initrd) = &config.images.initrd {
            let url = file_url(initrd)?;
            msg![(); loader.0, c"setInitialRamdiskURL:", url.0 => Id];
        }

        let configuration = new_object(c"VZVirtualMachineConfiguration")?;
        msg![(); configuration.0, c"setBootLoader:", loader.0 => Id];

        // Processors and memory, within both our bounds and the host's.
        let cpus = (config.cpu_count() as usize)
            .min(msg![usize; configuration_class, c"maximumAllowedCPUCount"])
            .max(msg![usize; configuration_class, c"minimumAllowedCPUCount"]);
        let memory = config
            .memory_size()
            .min(msg![u64; configuration_class, c"maximumAllowedMemorySize"])
            .max(msg![u64; configuration_class, c"minimumAllowedMemorySize"]);
        msg![(); configuration.0, c"setCPUCount:", cpus => usize];
        msg![(); configuration.0, c"setMemorySize:", memory => u64];
        let platform = new_object(c"VZGenericPlatformConfiguration")?;
        msg![(); configuration.0, c"setPlatform:", platform.0 => Id];

        // The one directory the guest sees.
        let tag = ns_string(WORKSPACE_TAG)?;
        let file_system = class(c"VZVirtioFileSystemDeviceConfiguration")?;
        let mut error: Id = NIL;
        if msg![ObjcBool; file_system, c"validateTag:error:", tag.0 => Id, &mut error => *mut Id] == 0 {
            return Err(VzError::Config(error_text(error)));
        }
        let workspace = file_url(&config.workspace)?;
        let read_only = ObjcBool::from(config.workspace_read_only);
        let directory = Owned::non_nil(
            msg![Id; alloc(c"VZSharedDirectory")?, c"initWithURL:readOnly:", workspace.0 => Id, read_only => ObjcBool],
        )
        .ok_or_else(|| VzError::Config("the workspace could not be shared".into()))?;
        let share = Owned::non_nil(msg![Id; alloc(c"VZSingleDirectoryShare")?, c"initWithDirectory:", directory.0 => Id])
            .ok_or_else(|| VzError::Config("the workspace share could not be created".into()))?;
        let device = Owned::non_nil(msg![Id; msg![Id; file_system, c"alloc"], c"initWithTag:", tag.0 => Id])
            .ok_or_else(|| VzError::Config("the workspace device could not be created".into()))?;
        msg![(); device.0, c"setShare:", share.0 => Id];
        set_devices(configuration.0, c"setDirectorySharingDevices:", device.0)?;

        // The root image, always read-only.
        if let Some(rootfs) = &config.images.rootfs {
            let url = file_url(rootfs)?;
            let mut error: Id = NIL;
            let attachment = Owned::non_nil(msg![Id; alloc(c"VZDiskImageStorageDeviceAttachment")?,
                c"initWithURL:readOnly:error:", url.0 => Id, 1 => ObjcBool, &mut error => *mut Id])
            .ok_or_else(|| VzError::Config(format!("the root image {}: {}", rootfs.display(), error_text(error))))?;
            let disk = Owned::non_nil(
                msg![Id; alloc(c"VZVirtioBlockDeviceConfiguration")?, c"initWithAttachment:", attachment.0 => Id],
            )
            .ok_or_else(|| VzError::Config("the root disk could not be created".into()))?;
            set_devices(configuration.0, c"setStorageDevices:", disk.0)?;
        }

        // The socket to the host supervisor.
        let socket = new_object(c"VZVirtioSocketDeviceConfiguration")?;
        set_devices(configuration.0, c"setSocketDevices:", socket.0)?;

        // The console (hvc0), on a pair of pipes.
        if let Some(console) = console {
            let handle = |fd: OwnedFd| -> Result<Owned, VzError> {
                let raw = fd.into_raw_fd();
                Owned::non_nil(msg![Id; alloc(c"NSFileHandle")?, c"initWithFileDescriptor:closeOnDealloc:",
                    raw => c_int, 1 => ObjcBool])
                .ok_or_else(|| VzError::Config("the console could not be attached".into()))
            };
            let (reading, writing) = (handle(console.guest_reads)?, handle(console.guest_writes)?);
            let attachment = Owned::non_nil(msg![Id; alloc(c"VZFileHandleSerialPortAttachment")?,
                c"initWithFileHandleForReading:fileHandleForWriting:", reading.0 => Id, writing.0 => Id])
            .ok_or_else(|| VzError::Config("the console could not be attached".into()))?;
            let port = new_object(c"VZVirtioConsoleDeviceSerialPortConfiguration")?;
            msg![(); port.0, c"setAttachment:", attachment.0 => Id];
            set_devices(configuration.0, c"setSerialPorts:", port.0)?;
        }

        let entropy = new_object(c"VZVirtioEntropyDeviceConfiguration")?;
        set_devices(configuration.0, c"setEntropyDevices:", entropy.0)?;

        // No network device, stated rather than assumed, and checked.
        let none = ns_array(&[])?;
        msg![(); configuration.0, c"setNetworkDevices:", none.0 => Id];
        if array_count(msg![Id; configuration.0, c"networkDevices"]) != 0 {
            return Err(VzError::Config("the configuration has a network device".into()));
        }
        Ok(configuration)
    }
}

/// Asks the framework whether it accepts the configuration.
fn validate(configuration: &Owned) -> Result<(), VzError> {
    let mut error: Id = NIL;
    if unsafe { msg![ObjcBool; configuration.0, c"validateWithError:", &mut error => *mut Id] } == 0 {
        return Err(VzError::Config(error_text(error)));
    }
    Ok(())
}

// ---- the VM ----

/// The VM object and its queue. Shared by the VM handle and its listeners;
/// the object is only ever used on the queue.
struct VmInner {
    machine: Id,
    queue: *mut c_void,
}

unsafe impl Send for VmInner {}
unsafe impl Sync for VmInner {}

impl VmInner {
    /// The VM's virtio socket device.
    fn socket_device(&self) -> Result<Id, VzError> {
        let devices = unsafe { msg![Id; self.machine, c"socketDevices"] };
        if array_count(devices) == 0 {
            return Err(VzError::Socket("the VM has no socket device".into()));
        }
        Ok(unsafe { msg![Id; devices, c"firstObject"] })
    }

    fn state(&self) -> VmState {
        // VZVirtualMachineState, in the order the framework declares it.
        match on_queue(self.queue, || unsafe { msg![isize; self.machine, c"state"] }) {
            0 => VmState::Stopped,
            1 | 2 | 5 | 6 | 8 | 9 => VmState::Running,
            3 => VmState::Error("the VM stopped on an error".into()),
            4 => VmState::Starting,
            7 => VmState::Stopping,
            other => VmState::Error(format!("unknown VM state {other}")),
        }
    }

    /// Stops the guest at once, without its cooperation.
    fn stop(&self) -> Result<(), String> {
        let (done, result) = sync_channel(1);
        let stopping = on_queue(self.queue, || unsafe {
            if msg![ObjcBool; self.machine, c"canStop"] == 0 {
                return false;
            }
            let block = Block::new(error_block as *const c_void, Box::new(done));
            msg![(); self.machine, c"stopWithCompletionHandler:", &block as *const Block as *const c_void => *const c_void];
            true
        });
        if !stopping {
            return Ok(());
        }
        match result.recv_timeout(STOP_TIMEOUT) {
            Ok(result) => result,
            Err(_) => Err("the VM did not confirm the stop".into()),
        }
    }
}

impl Drop for VmInner {
    fn drop(&mut self) {
        let _ = self.stop();
        let machine = self.machine;
        on_queue(self.queue, || unsafe { msg![(); machine, c"release"] });
        unsafe { dispatch_release(self.queue) };
    }
}

/// The host's ends of the guest console.
pub struct VmConsole {
    /// What the guest prints (kernel log, init messages).
    pub output: File,
    /// What the guest reads as its console input.
    pub input: File,
}

/// A running Linux guest.
pub struct VzVm {
    inner: Arc<VmInner>,
    console: Option<VmConsole>,
}

impl VzVm {
    /// Builds the VM and boots it. Returns once the guest's vCPUs run.
    pub fn start(config: &VmConfig) -> Result<Self, VzError> {
        availability()?;
        let _pool = Pool::new();
        let (guest_reads, host_writes) = io::pipe()?;
        let (host_reads, guest_writes) = io::pipe()?;
        let ends = ConsoleEnds { guest_reads: guest_reads.into(), guest_writes: guest_writes.into() };
        let configuration = build_configuration(config, Some(ends))?;
        validate(&configuration)?;

        let machine_class = alloc(c"VZVirtualMachine")?;
        let queue = unsafe { dispatch_queue_create(c"nl.makepad.agent-vm".as_ptr(), ptr::null()) };
        if queue.is_null() {
            return Err(VzError::Start("no dispatch queue".into()));
        }
        let machine = unsafe {
            msg![Id; machine_class, c"initWithConfiguration:queue:", configuration.0 => Id, queue => *mut c_void]
        };
        if machine.is_null() {
            unsafe { dispatch_release(queue) };
            return Err(VzError::Start("the VM could not be created".into()));
        }
        let inner = Arc::new(VmInner { machine, queue });

        let (done, result) = sync_channel(1);
        on_queue(queue, || unsafe {
            let block = Block::new(error_block as *const c_void, Box::new(done));
            msg![(); machine, c"startWithCompletionHandler:", &block as *const Block as *const c_void => *const c_void];
        });
        match result.recv_timeout(START_TIMEOUT) {
            Ok(Ok(())) => {}
            Ok(Err(why)) => return Err(VzError::Start(why)),
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => {
                return Err(VzError::Start("the framework did not answer the start".into()))
            }
        }
        let console = VmConsole { output: File::from(OwnedFd::from(host_reads)), input: File::from(OwnedFd::from(host_writes)) };
        Ok(VzVm { inner, console: Some(console) })
    }

    pub fn isolation(&self) -> Isolation {
        Isolation::HardwareVm
    }

    pub fn state(&self) -> VmState {
        self.inner.state()
    }

    /// The guest console; `None` once taken.
    pub fn take_console(&mut self) -> Option<VmConsole> {
        self.console.take()
    }

    /// Stops the guest at once; the time it took.
    pub fn stop_force(&mut self) -> Duration {
        let start = Instant::now();
        let _ = self.inner.stop();
        start.elapsed()
    }

    /// Lets the guest connect to `port` on the host. The guest init does so
    /// on the protocol's port as soon as it is up.
    pub fn vsock_listen(&self, port: u32) -> Result<VsockListener, VzError> {
        let _pool = Pool::new();
        let delegate = listener_delegate()?;
        let listener = new_object(c"VZVirtioSocketListener")?;
        let (sender, incoming) = sync_channel(ACCEPT_BACKLOG);
        acceptors().push((listener.0 as usize, sender));
        let listening = on_queue(self.inner.queue, || unsafe {
            let device = self.inner.socket_device()?;
            msg![(); listener.0, c"setDelegate:", delegate => Id];
            msg![(); device, c"setSocketListener:forPort:", listener.0 => Id, port => u32];
            Ok(())
        });
        let listener = VsockListener { vm: self.inner.clone(), listener, port, incoming };
        // On an error the listener's drop takes it out of the table again.
        listening.map(|()| listener)
    }

    /// Connects to a port the guest listens on.
    pub fn vsock_connect(&self, port: u32) -> Result<HostTransport, VzError> {
        let (done, result) = sync_channel(1);
        on_queue(self.inner.queue, || unsafe {
            let device = self.inner.socket_device()?;
            let block = Block::new(connection_block as *const c_void, Box::new(done));
            msg![(); device, c"connectToPort:completionHandler:",
                port => u32, &block as *const Block as *const c_void => *const c_void];
            Ok::<(), VzError>(())
        })?;
        match result.recv_timeout(CONNECT_TIMEOUT) {
            Ok(Ok(fd)) => transport(fd),
            Ok(Err(why)) => Err(VzError::Socket(why)),
            Err(_) => Err(VzError::Socket(format!("no answer from guest port {port}"))),
        }
    }
}

fn transport(fd: OwnedFd) -> Result<HostTransport, VzError> {
    // The descriptor is a stream socket; `UnixStream` gives it the read,
    // write and shutdown the supervisor needs.
    Ok(HostTransport::from_unix(UnixStream::from(fd))?)
}

/// A host port the guest may connect to.
pub struct VsockListener {
    vm: Arc<VmInner>,
    listener: Owned,
    port: u32,
    incoming: Receiver<OwnedFd>,
}

// The listener object is only used on the VM's queue.
unsafe impl Send for VsockListener {}

impl VsockListener {
    pub fn port(&self) -> u32 {
        self.port
    }

    /// Waits up to `timeout` for the guest to connect.
    pub fn accept(&self, timeout: Duration) -> Result<Option<HostTransport>, VzError> {
        match self.incoming.recv_timeout(timeout) {
            Ok(fd) => transport(fd).map(Some),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(VzError::Socket("the listener is closed".into())),
        }
    }
}

impl Drop for VsockListener {
    fn drop(&mut self) {
        let key = self.listener.0 as usize;
        acceptors().retain(|(listener, _)| *listener != key);
        let (machine, port) = (self.vm.machine, self.port);
        on_queue(self.vm.queue, || unsafe {
            let devices = msg![Id; machine, c"socketDevices"];
            if array_count(devices) != 0 {
                let device = msg![Id; devices, c"firstObject"];
                msg![(); device, c"removeSocketListenerForPort:", port => u32];
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{VmImages, DEFAULT_CMDLINE};
    use std::fs;
    use std::path::PathBuf;

    /// A scratch directory with a stand-in kernel, a root image and a
    /// workspace; removed when it drops.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("makepad-agent-vm-vz-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("workspace")).unwrap();
            fs::write(dir.join("Image"), [0u8; 4096]).unwrap();
            fs::write(dir.join("rootfs.img"), vec![0u8; 64 * 1024]).unwrap();
            Scratch(dir)
        }

        fn config(&self) -> VmConfig {
            let images = VmImages {
                kernel: self.0.join("Image"),
                initrd: None,
                rootfs: Some(self.0.join("rootfs.img")),
            };
            VmConfig::new(images, self.0.join("workspace"))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn count(configuration: &Owned, property: &CStr) -> usize {
        array_count(unsafe { msg![Id; configuration.0, property] })
    }

    #[test]
    fn configuration_has_the_workspace_share_and_no_network() {
        let _pool = Pool::new();
        let scratch = Scratch::new("graph");
        let mut config = scratch.config();
        config.cpus = 64;
        config.memory_bytes = 64 << 30;
        let (guest_reads, _host_writes) = io::pipe().unwrap();
        let (_host_reads, guest_writes) = io::pipe().unwrap();
        let ends = ConsoleEnds { guest_reads: guest_reads.into(), guest_writes: guest_writes.into() };
        let configuration = build_configuration(&config, Some(ends)).expect("the configuration");

        assert_eq!(count(&configuration, c"networkDevices"), 0, "the guest has no network device");
        assert_eq!(count(&configuration, c"directorySharingDevices"), 1, "one share: the workspace");
        assert_eq!(count(&configuration, c"storageDevices"), 1, "the root image");
        assert_eq!(count(&configuration, c"socketDevices"), 1);
        assert_eq!(count(&configuration, c"serialPorts"), 1);
        assert_eq!(count(&configuration, c"entropyDevices"), 1);
        unsafe {
            assert!(msg![usize; configuration.0, c"CPUCount"] <= 4, "vCPUs are clamped");
            assert!(msg![u64; configuration.0, c"memorySize"] <= 2 << 30, "memory is clamped");
            let loader = msg![Id; configuration.0, c"bootLoader"];
            let line = msg![*const c_char; msg![Id; loader, c"commandLine"], c"UTF8String"];
            assert_eq!(CStr::from_ptr(line).to_str().unwrap(), DEFAULT_CMDLINE);
            let share = msg![Id; msg![Id; configuration.0, c"directorySharingDevices"], c"firstObject"];
            let tag = msg![*const c_char; msg![Id; share, c"tag"], c"UTF8String"];
            assert_eq!(CStr::from_ptr(tag).to_str().unwrap(), "workspace");
            let disk = msg![Id; msg![Id; configuration.0, c"storageDevices"], c"firstObject"];
            assert_eq!(msg![ObjcBool; msg![Id; disk, c"attachment"], c"isReadOnly"], 1, "the root image is read-only");
        }
        // The framework's own check runs without raising; what it says
        // depends on the entitlement, so only its error text is looked at.
        if let Err(err) = validate(&configuration) {
            assert!(!err.to_string().is_empty());
        }

        // What would raise inside the framework is refused before it.
        let mut missing = scratch.config();
        missing.images.kernel = scratch.0.join("no-such-kernel");
        assert!(matches!(build_configuration(&missing, None), Err(VzError::Config(_))));
        let mut missing = scratch.config();
        missing.workspace = scratch.0.join("no-such-dir");
        assert!(matches!(build_configuration(&missing, None), Err(VzError::Config(_))));
    }

    #[test]
    fn start_without_the_entitlement_says_what_to_do() {
        // A test binary is not signed with the entitlement. One that is
        // (signed by hand) has nothing to check here.
        if entitlement() == Entitlement::Granted {
            return;
        }
        let scratch = Scratch::new("entitlement");
        let err = match VzVm::start(&scratch.config()) {
            Err(err) => err,
            Ok(_) => panic!("a VM started without the entitlement"),
        };
        assert!(matches!(err, VzError::NotEntitled), "{err}");
        let text = err.to_string();
        assert!(text.contains(ENTITLEMENT) && text.contains("codesign"), "{text}");
        assert!(matches!(availability(), Err(VzError::NotEntitled)));
    }
}
