//! Trusted native service calls. Only the launch hooks can create a principal.
//! A VM monitor uses Directory::dispatch_guest with host-owned buffers instead.

use makepad_os_core::abi::services::{self as wire, Words};
use makepad_os_core::service_dispatch::{Directory, Principal};
use makepad_os_core::services::Error;
use makepad_os_relax_host::{hwenc_bridge, wm_authority};
use relax_compiler::{domain, jit, zone_alloc};
use std::collections::BTreeMap;
use std::sync::Mutex;

pub const EXPORT: (&str, &str) = makepad_os_core::abi::host_exports::SERVICE_HOST_C_ABI_EXPORT;

struct Binding {
    id: domain::DomainId,
    heap: usize,
    principal: Principal,
}

struct Host {
    directory: Directory,
    by_base: BTreeMap<u64, Binding>,
}

static HOST: Mutex<Host> = Mutex::new(Host { directory: Directory::new(), by_base: BTreeMap::new() });

impl Host {
    fn remove(&mut self, base: u64) {
        if let Some(binding) = self.by_base.remove(&base) {
            self.directory.disconnect(binding.principal);
        }
    }
}

pub struct Registration {
    base: u64,
    principal: Principal,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let _kept = zone_alloc::kept();
        let mut host = HOST.lock().unwrap_or_else(|e| e.into_inner());
        // A terminal notification can already have revoked this incarnation.
        if host.by_base.get(&self.base).is_some_and(|b| b.principal == self.principal) {
            host.remove(self.base);
            wm_authority::retire(self.base);
        }
        drop(host);
        // The domain's threads are gone: nobody collects the pictures it still had queued.
        hwenc_bridge::reap_owner(self.base);
    }
}

/// The desktop's block: domains it launches are its children. A WM launched beside the boot
/// app has its own; otherwise the boot app's (the unit's static block) is the WM.
fn desktop_base() -> u64 {
    wm_authority::launched_base().unwrap_or_else(domain::default_base)
}

pub fn attach(id: domain::DomainId) -> Result<Registration, Error> {
    attach_as(id, if id == 0 { Role::App } else { Role::Child })
}

/// The WM launched as domain `id` beside the boot app: a root principal like the boot app's,
/// registered as the desktop (`wm_authority`) until its registration drops or it disconnects.
pub fn attach_wm(id: domain::DomainId) -> Result<Registration, Error> {
    if id == 0 { return Err(Error::Invalid); }
    attach_as(id, Role::Desktop)
}

/// The resident app launched as domain `id` (`app_boot::supervisor`): a root principal, as the
/// boot app in domain zero is.
pub fn attach_app(id: domain::DomainId) -> Result<Registration, Error> {
    if id == 0 { return Err(Error::Invalid); }
    attach_as(id, Role::App)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    /// Launched by the desktop, and its child.
    Child,
    /// A root principal.
    App,
    /// A root principal that is the desktop.
    Desktop,
}

fn attach_as(id: domain::DomainId, role: Role) -> Result<Registration, Error> {
    let _kept = zone_alloc::kept();
    // Domain zero runs on the published unit's static block and system heap.
    // A child's around hook runs after Relax switched both parts of its TLS.
    let (base, heap) = if id == 0 {
        (domain::default_base(), 0)
    } else {
        (domain::current(), zone_alloc::domain::current() as usize)
    };
    if base == 0 || (id != 0 && heap == 0) { return Err(Error::Invalid); }
    let mut host = HOST.lock().unwrap_or_else(|e| e.into_inner());
    // A recycled address always starts with a fresh identity and no grants.
    host.remove(base);
    wm_authority::retire(base);
    let principal = if role != Role::Child {
        host.directory.connect()?
    } else {
        // Only the privileged WM launches domains on the resident HAL.
        let parent = host.by_base.get(&desktop_base()).ok_or(Error::Denied)?.principal;
        host.directory.connect_child(parent, id)?
    };
    host.by_base.insert(base, Binding { id, heap, principal });
    if role == Role::Desktop {
        wm_authority::register(base);
    }
    Ok(Registration { base, principal })
}

pub fn disconnect(id: domain::DomainId) {
    let _kept = zone_alloc::kept();
    let mut host = HOST.lock().unwrap_or_else(|e| e.into_inner());
    // Relax holds this id until its final observer returns. Its old static
    // address may already have been reassigned to a different domain.
    let base = host.by_base.iter().find_map(|(&base, b)| (b.id == id).then_some(base));
    if let Some(base) = base {
        host.remove(base);
        wm_authority::retire(base);
    }
}

/// # Safety
/// Only trusted native callers may supply these pointers. Header and response
/// span four aligned words. Nonempty byte buffers are valid initialized slices.
/// The writable ranges are exclusive for the duration of this call.
pub unsafe extern "C" fn call(
    header: *const u64, input: *const u8, len: usize, output: *mut u8,
    capacity: usize, response: *mut u64,
) -> i32 {
    if header.is_null() || !header.is_aligned() || response.is_null() || !response.is_aligned()
        || (len != 0 && input.is_null()) || (capacity != 0 && output.is_null())
        || len > isize::MAX as usize || capacity > isize::MAX as usize {
        return wire::INVALID;
    }
    // current() alone would initialize a new native thread with the boot base.
    if jit::tls_block_if_any() == 0 { return wire::DENIED; }
    let base = domain::current();
    let heap = zone_alloc::domain::current() as usize;
    let _kept = zone_alloc::kept();
    let Ok(mut host) = HOST.try_lock() else { return wire::BUSY };
    let Some(binding) = host.by_base.get(&base) else { return wire::DENIED };
    if binding.heap != heap { return wire::DENIED; }
    let principal = binding.principal;
    // SAFETY: RawCall guarantees valid native ranges. Empty byte buffers may
    // have null pointers. Dispatch copies any retained data before returning.
    let (header, input, output) = unsafe {
        let header = header.cast::<Words>().read();
        let input = if len == 0 { &[] } else { std::slice::from_raw_parts(input, len) };
        let output = if capacity == 0 { &mut [] } else { std::slice::from_raw_parts_mut(output, capacity) };
        (header, input, output)
    };
    let mut result = [0; 4];
    let status = host.directory.dispatch(principal, &header, input, output, &mut result);
    drop(host);
    // SAFETY: the response is an exclusive four-word destination.
    unsafe { response.cast::<Words>().write(result) };
    if status == wire::OK && matches!(header[0], wire::SEND | wire::REPLY) {
        makepad_hal::Hal::global().wake();
    }
    status
}
