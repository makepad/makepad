//! Thread-local storage. `thread_local!` (Relax's frontend, base/thread_local_mac.rs) makes each
//! key a `const LocalKey<T>` whose fn returns the calling thread's value, as std's expansion does:
//! a `const` initialiser of a type without drop glue is a `#[thread_local]` static (the compiler
//! places it at a fixed offset from the thread pointer where the platform has static TLS);
//! every other key lazily creates one domain-local runtime key (`LazyKey`), and a thread's value
//! lives in a heap slot whose destructor runs before the runtime deregisters its domain thread.
//! Such a key's fn reads the slot through a cache in a `#[thread_local]` static of its own
//! (`KeyCache`): the domain it last found the slot in and the value's address. A thread can run
//! several domains' code, each with its own values, so a hit needs the running domain.
//! The web targets keep every value in a `#[thread_local]` static (`EagerStorage`, the inline
//! `LazyKey`), as rustc's wasm std: thread-local destructors never run there. A standalone image
//! has one program and no runtime to keep keys: its inline `LazyKey` drops its value at the
//! thread's end, as std's native storage.

#[cfg(not(any(target_family = "wasm", relax_standalone)))]
use alloc::alloc::{handle_alloc_error, GlobalAlloc, Layout, System};
use core::cell::{Cell, RefCell};
use core::error::Error;
#[cfg(not(target_family = "wasm"))]
use core::ffi::c_void;
use core::fmt;
#[cfg(not(any(target_family = "wasm", relax_standalone)))]
use core::sync::atomic::AtomicUsize;
#[cfg(not(any(target_family = "wasm", relax_standalone)))]
use core::sync::atomic::Ordering::{AcqRel, Acquire};

#[cfg(not(target_family = "wasm"))]
use crate::sys;

/// A thread-local's handle: the fn the expansion made for this key returns the calling thread's
/// value (null: destroyed), as std's `LocalKey { inner }` (library/std/src/thread/local.rs). The key
/// is a `const`, so a `with` reaches that fn directly (a constant).
pub struct LocalKey<T: 'static> {
    inner: fn() -> *const T,
}

/// One key's cache on the calling thread (a `#[thread_local]` static the expansion makes beside
/// the key, zero on every new thread): `tag` is the inverted base of the domain whose slot
/// `value` points into (0: empty -- no domain's base is all ones). `LazyKey::get` fills it; the
/// slot's destructor empties it first (`key_dtor`), so later access fails as before.
pub struct KeyCache {
    tag: Cell<usize>,
    value: Cell<*const u8>,
}

// only a `#[thread_local]` static holds one (on a target without threads, a plain static)
unsafe impl Sync for KeyCache {}

impl KeyCache {
    pub const fn new() -> KeyCache {
        KeyCache { tag: Cell::new(0), value: Cell::new(core::ptr::null()) }
    }
}

/// The lazily created runtime key of a thread-local that needs one (lazy initialisation or
/// drop glue): its `get` is what `LocalKey`'s fn calls. One per key (a `static` in that fn).
#[cfg(not(any(target_family = "wasm", relax_standalone)))]
pub struct LazyKey<T: 'static> {
    key: AtomicUsize, // runtime key + 1; 0 = not created yet
    _t: core::marker::PhantomData<*const T>,
}

// the key word is shared by all threads; the values are each thread's own
unsafe impl<T: 'static> Sync for LazyKey<T> {}

/// The web targets: a thread-local is a `#[thread_local]` static (each thread's own block with
/// threads, ordinary static storage without), never destroyed at thread exit, including values
/// with drop glue (rustc's wasm std).
#[cfg(target_family = "wasm")]
pub struct EagerStorage<T> { pub value: T }
#[cfg(target_family = "wasm")]
unsafe impl<T> Sync for EagerStorage<T> {}

#[cfg(any(target_family = "wasm", relax_standalone))]
pub struct LazyKey<T: 'static> {
    value: core::cell::UnsafeCell<core::mem::MaybeUninit<T>>,
    state: Cell<u8>, // initial, alive, destroying
}
#[cfg(any(target_family = "wasm", relax_standalone))]
impl<T: 'static> LazyKey<T> {
    pub const fn new() -> Self {
        Self { value: core::cell::UnsafeCell::new(core::mem::MaybeUninit::uninit()), state: Cell::new(0) }
    }
}
#[cfg(target_family = "wasm")]
impl<T: 'static> LazyKey<T> {
    pub fn get(&self, init: fn() -> T) -> *const T {
        if self.state.get() != 1 {
            let value = init();
            if self.state.get() == 1 {
                self.state.set(2);
                unsafe { core::ptr::drop_in_place(self.value.get() as *mut T); }
                self.state.set(0);
            }
            if self.state.get() == 2 { panic!("Attempted to initialize thread-local while it is being dropped"); }
            unsafe { self.value.get().write(core::mem::MaybeUninit::new(value)); }
            self.state.set(1);
        }
        self.value.get() as *const T
    }
}

#[cfg(all(relax_standalone, not(target_family = "wasm")))]
impl<T: 'static> LazyKey<T> {
    /// The calling thread's value, initialised by `init` on its first access; null from the
    /// start of its destructor on.
    #[inline]
    pub fn get(&self, init: fn() -> T) -> *const T {
        match self.state.get() {
            0 => self.start(init),
            1 => self.value.get() as *const T,
            _ => core::ptr::null(),
        }
    }

    #[cold]
    #[inline(never)]
    fn start(&self, init: fn() -> T) -> *const T {
        let value = init();
        let place = self.value.get() as *mut T;
        match self.state.get() {
            0 => unsafe {
                place.write(value);
                self.state.set(1);
                if core::mem::needs_drop::<T>() {
                    sys::at_thread_exit(Self::destroy, self as *const Self as *mut c_void);
                }
            },
            // init initialised this key itself: its value goes once the new one is in place
            1 => drop(unsafe { core::mem::replace(&mut *place, value) }),
            _ => return core::ptr::null(),
        }
        place
    }

    unsafe extern "C" fn destroy(key: *mut c_void) {
        let key = &*(key as *const Self);
        key.state.set(2);
        core::ptr::drop_in_place(key.value.get() as *mut T);
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
#[non_exhaustive]
pub struct AccessError;

impl fmt::Debug for AccessError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("AccessError").finish()
    }
}

impl fmt::Display for AccessError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Display::fmt("already destroyed", f)
    }
}

impl Error for AccessError {}

/// Header first so one non-generic key destructor can drop any slot type. `cache`: the owning
/// thread's cache of the key (the last one filled from this slot).
#[cfg(not(any(target_family = "wasm", relax_standalone)))]
#[repr(C)]
struct Slot<T> {
    drop_slot: unsafe fn(*mut u8),
    key: sys::Key,
    cache: *const KeyCache,
    value: T,
}

#[cfg(not(any(target_family = "wasm", relax_standalone)))]
#[repr(C)]
struct SlotHeader {
    drop_slot: unsafe fn(*mut u8),
    key: sys::Key,
    cache: *const KeyCache,
}

/// Stored in the key while a slot is being destroyed (and after): access fails.
#[cfg(not(any(target_family = "wasm", relax_standalone)))]
const DESTROYED: usize = 1;

/// A slot is the thread's storage of the value, which std keeps in the thread's own TLS block
/// (sys/thread_local/native): it comes from System, never from the program's global allocator
/// (a `#[global_allocator]` may use thread-locals itself).
#[cfg(not(any(target_family = "wasm", relax_standalone)))]
unsafe fn drop_slot<T>(p: *mut u8) {
    core::ptr::drop_in_place(p as *mut Slot<T>);
    System.dealloc(p, Layout::new::<Slot<T>>());
}

#[cfg(not(any(target_family = "wasm", relax_standalone)))]
extern "C" fn key_dtor(p: *mut c_void) {
    unsafe {
        // std's `destroy` (sys/thread_local/native/lazy.rs): the key is marked destroyed for good
        // before the value drops, so access from this and every later destructor fails with
        // AccessError and nothing re-initialises it. The runtime calls this once per key, last
        // registered first; a late key's (no drop glue) only after every other destructor ran.
        let header = &*(p as *const SlotHeader);
        let drop_fn = header.drop_slot;
        // (the cache is the thread's own: this runs on the slot's thread, its block installed)
        (*header.cache).tag.set(0);
        sys::key_set(header.key, DESTROYED as *const c_void);
        drop_fn(p as *mut u8);
    }
}

/// The calling thread's value of `key`: read inline from the table the runtime keeps in the
/// thread's block (word 1 points at its record, whose first three words are the domain the table
/// belongs to, the table and its length -- domain_threads.rs ThreadData), the host call only
/// when the thread runs another domain, has no record yet or has not set that key.
#[cfg(not(any(target_family = "wasm", relax_standalone)))]
#[inline(always)]
fn key_value(key: sys::Key) -> usize {
    unsafe {
        let block = core::intrinsics_rt::tls_block();
        let record = *block.add(1) as *const usize;
        if !record.is_null() && *record == *block && (key as usize) < *record.add(2) {
            return *(*record.add(1) as *const usize).add(key as usize);
        }
    }
    sys::key_get(key) as usize
}

#[cfg(not(any(target_family = "wasm", relax_standalone)))]
impl<T: 'static> LazyKey<T> {
    pub const fn new() -> LazyKey<T> {
        LazyKey { key: AtomicUsize::new(0), _t: core::marker::PhantomData }
    }

    fn os_key(&self) -> sys::Key {
        let k = self.key.load(Acquire);
        if k != 0 {
            return (k - 1) as sys::Key;
        }
        // rustc never destroys a thread-local whose type has no drop glue (std's native TLS
        // registers no destructor for it): its value stays readable in every other destructor
        let new_key = match sys::key_create(key_dtor, !core::mem::needs_drop::<T>()) {
            Some(k) => k,
            None => panic!("failed to allocate a thread-local storage key"),
        };
        match self.key.compare_exchange(0, new_key as usize + 1, AcqRel, Acquire) {
            Ok(_) => new_key,
            Err(other) => {
                sys::key_delete(new_key);
                (other - 1) as sys::Key
            }
        }
    }

    /// The calling thread's value, initialised by `init` on its first access; null once it is
    /// being destroyed. A hit in the thread's cache for the running domain is the value.
    #[inline(always)]
    pub fn get(&'static self, cache: *const KeyCache, init: fn() -> T) -> *const T {
        unsafe {
            if (*cache).tag.get() == !*core::intrinsics_rt::tls_block() {
                return (*cache).value.get() as *const T;
            }
        }
        self.get_slow(cache, init)
    }

    /// The value through the runtime key (creating the key, or the thread's value, when it has
    /// none yet); the cache then holds it.
    #[cold]
    #[inline(never)]
    fn get_slow(&'static self, cache: *const KeyCache, init: fn() -> T) -> *const T {
        let key = self.os_key();
        let p = key_value(key);
        if p == DESTROYED {
            return core::ptr::null();
        }
        if p != 0 {
            return unsafe { fill(cache, p as *mut Slot<T>) };
        }
        let value = init();
        // init may have initialized this key itself (init-on-init): as std's lazy storage,
        // the outer value replaces the inner one, which is dropped after the replacement
        // (so its destructor already sees the new value).
        let again = sys::key_get(key) as usize;
        if again == DESTROYED {
            drop(value);
            return core::ptr::null();
        }
        if again != 0 {
            unsafe {
                let slot = again as *mut Slot<T>;
                let old = core::mem::replace(&mut (*slot).value, value);
                drop(old);
                return fill(cache, slot);
            }
        }
        let layout = Layout::new::<Slot<T>>();
        let slot = unsafe { System.alloc(layout) } as *mut Slot<T>;
        if slot.is_null() {
            handle_alloc_error(layout);
        }
        unsafe {
            slot.write(Slot { drop_slot: drop_slot::<T>, key, cache, value });
            sys::key_set(key, slot as *const c_void);
            fill(cache, slot)
        }
    }
}

/// `slot` is the calling thread's value of its key in the running domain: the thread's `cache`
/// holds it from now on (and the slot's destructor empties that cache). The value's address.
#[cfg(not(any(target_family = "wasm", relax_standalone)))]
unsafe fn fill<T>(cache: *const KeyCache, slot: *mut Slot<T>) -> *const T {
    let value = &(*slot).value as *const T;
    (*slot).cache = cache;
    (*cache).value.set(value as *const u8);
    (*cache).tag.set(!*core::intrinsics_rt::tls_block());
    value
}

impl<T: 'static> LocalKey<T> {
    /// `inner` returns the calling thread's value (null: destroyed); the expansion's.
    pub const fn new(inner: fn() -> *const T) -> LocalKey<T> {
        LocalKey { inner }
    }

    pub fn with<F: FnOnce(&T) -> R, R>(&'static self, f: F) -> R {
        match self.try_with(f) {
            Ok(r) => r,
            Err(_) => panic!("cannot access a Thread Local Storage value during or after destruction: AccessError"),
        }
    }

    #[inline]
    pub fn try_with<F: FnOnce(&T) -> R, R>(&'static self, f: F) -> Result<R, AccessError> {
        let p = (self.inner)();
        if p.is_null() {
            return Err(AccessError);
        }
        Ok(f(unsafe { &*p }))
    }
}

impl<T: 'static> LocalKey<Cell<T>> {
    /// rustc 1.99.0 (local_key_cell_update): updates the current thread's cell using its copied value.
    pub fn update(&'static self, f: impl FnOnce(T) -> T)
    where
        T: Copy,
    {
        self.with(|cell| cell.update(f))
    }
    pub fn set(&'static self, value: T) {
        self.with(|cell| cell.set(value))
    }
    pub fn get(&'static self) -> T
    where
        T: Copy,
    {
        self.with(|cell| cell.get())
    }
    pub fn take(&'static self) -> T
    where
        T: Default,
    {
        self.with(|cell| cell.take())
    }
    pub fn replace(&'static self, value: T) -> T {
        self.with(|cell| cell.replace(value))
    }
}

impl<T: 'static> LocalKey<RefCell<T>> {
    pub fn with_borrow<F: FnOnce(&T) -> R, R>(&'static self, f: F) -> R {
        self.with(|cell| f(&cell.borrow()))
    }
    pub fn with_borrow_mut<F: FnOnce(&mut T) -> R, R>(&'static self, f: F) -> R {
        self.with(|cell| f(&mut cell.borrow_mut()))
    }
    pub fn set(&'static self, value: T) {
        self.with(|cell| {
            *cell.borrow_mut() = value;
        })
    }
    pub fn take(&'static self) -> T
    where
        T: Default,
    {
        self.with(|cell| cell.take())
    }
    pub fn replace(&'static self, value: T) -> T {
        self.with(|cell| cell.replace(value))
    }
}

impl<T: 'static> fmt::Debug for LocalKey<T> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("LocalKey").finish_non_exhaustive()
    }
}
