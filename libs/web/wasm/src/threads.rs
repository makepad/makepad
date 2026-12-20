//! Shared linear memory. A single access covers the read and write of an RMW.
//! Hosts can share both the bytes and the waiter list with SharedArrayBuffer.
use crate::ir::{CompiledModule, Instr};
use crate::{MemoryBytes, Result, TrapKind, ValType, WasmError};
use std::collections::VecDeque;
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub trait SharedBytes: Send + Sync + 'static {
    fn as_any(&self) -> &dyn std::any::Any;
    fn len(&self) -> usize;
    fn is_guarded(&self) -> bool { false }
    fn is_empty(&self) -> bool { self.len() == 0 }
    /// Run once, synchronously, with exclusive access to the requested range.
    fn access(&self, range: Range<usize>, f: &mut dyn FnMut(&mut [u8])) -> bool;
    /// Compare the old length and zero-extend in the same critical section.
    fn grow(&self, expected: usize, new_len: usize) -> bool;
    /// Return 0 for notified, 1 for mismatch, 2 for timeout. Negative timeouts are infinite.
    fn wait(&self, offset: usize, width: usize, expected: u64, timeout_ns: i64)
        -> std::result::Result<u32, TrapKind>;
    fn notify(&self, offset: usize, count: u32) -> u32;
}

pub type SharedAllocator = Arc<dyn Fn(usize, usize) -> Option<Arc<dyn SharedBytes>> + Send + Sync>;

/// A store's charge for one shared memory. Only growth and agent lifetime
/// changes walk the accounts. A normal call reads one counter per store.
pub struct SharedMemory {
    pub(crate) bytes: Arc<dyn SharedBytes>,
    accounts: Arc<Mutex<Vec<(Arc<AtomicUsize>, usize)>>>,
    owner: Arc<AtomicUsize>,
}

impl SharedMemory {
    pub(crate) fn new(bytes: Arc<dyn SharedBytes>, owner: Arc<AtomicUsize>) -> Self {
        owner.fetch_add(bytes.len(), Ordering::AcqRel);
        Self { bytes, accounts: Arc::new(Mutex::new(vec![(owner.clone(), 1)])), owner }
    }
    pub(crate) fn import(&self, owner: Arc<AtomicUsize>, max_pages: u64) -> Result<Self> {
        let mut accounts = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
        let len = self.len();
        if (len / crate::PAGE_SIZE) as u64 > max_pages { return Err(WasmError::LinkError("memory limit")); }
        if let Some((_, count)) = accounts.iter_mut().find(|(a, _)| Arc::ptr_eq(a, &owner)) {
            *count += 1;
        } else {
            accounts.try_reserve(1).map_err(|_| WasmError::LinkError("memory count"))?;
            owner.fetch_add(len, Ordering::AcqRel);
            accounts.push((owner.clone(), 1));
        }
        Ok(Self { bytes: self.bytes.clone(), accounts: self.accounts.clone(), owner })
    }
    pub fn as_any(&self) -> &dyn std::any::Any { self.bytes.as_any() }
    pub fn len(&self) -> usize { self.bytes.len() }
    pub fn is_empty(&self) -> bool { self.bytes.is_empty() }

    pub(crate) fn grow(&self, expected: usize, new_len: usize) -> bool {
        let accounts = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
        if self.len() != expected { return false; }
        // Charge every agent before publishing the longer slice. Roll back
        // the reservation on failure while imports and releases are excluded.
        for (owner, _) in accounts.iter() {
            owner.fetch_add(new_len - expected, Ordering::AcqRel);
        }
        if self.bytes.grow(expected, new_len) { return true; }
        for (owner, _) in accounts.iter() {
            owner.fetch_sub(new_len - expected, Ordering::AcqRel);
        }
        false
    }
}

impl Drop for SharedMemory {
    fn drop(&mut self) {
        let mut accounts = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = accounts.iter().position(|(a, _)| Arc::ptr_eq(a, &self.owner)) {
            accounts[i].1 -= 1;
            if accounts[i].1 == 0 {
                accounts.swap_remove(i);
                self.owner.fetch_sub(self.len(), Ordering::AcqRel);
            }
        }
    }
}

struct State {
    bytes: MemoryBytes,
    waiters: VecDeque<(usize, Arc<Condvar>)>,
}

pub(crate) struct SharedBlock {
    state: Mutex<State>,
    len: AtomicUsize,
    max: usize,
}

impl SharedBlock {
    pub(crate) fn allocate(bytes: MemoryBytes, max: usize) -> Arc<dyn SharedBytes> {
        Arc::new(Self { len: AtomicUsize::new(bytes.len()), max,
            state: Mutex::new(State { bytes, waiters: VecDeque::new() }) })
    }
}

impl SharedBytes for SharedBlock {
    fn as_any(&self) -> &dyn std::any::Any { self }
    fn len(&self) -> usize { self.len.load(Ordering::Acquire) }
    fn is_guarded(&self) -> bool {
        matches!(self.state.lock().unwrap_or_else(|e| e.into_inner()).bytes, MemoryBytes::Guarded(_))
    }

    fn access(&self, range: Range<usize>, f: &mut dyn FnMut(&mut [u8])) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(bytes) = state.bytes.get_mut(range) else { return false; };
        f(bytes);
        true
    }

    fn grow(&self, expected: usize, new_len: usize) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.bytes.len() != expected || new_len < expected || new_len > self.max { return false; }
        if !state.bytes.grow(new_len) { return false; }
        self.len.store(new_len, Ordering::Release);
        true
    }

    fn wait(&self, offset: usize, width: usize, expected: u64, timeout_ns: i64)
        -> std::result::Result<u32, TrapKind> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(width, 4 | 8) { return Err(TrapKind::HostException); }
        let bytes = state.bytes.get(offset..offset.saturating_add(width)).ok_or(TrapKind::MemoryOutOfBounds)?;
        if bytes != &expected.to_le_bytes()[..width] { return Ok(1); }
        if timeout_ns == 0 { return Ok(2); }

        // Test, enqueue and unlock atomically with respect to notify. Removal
        // under this lock decides the winner of a notification/timeout race.
        let waiter = Arc::new(Condvar::new());
        state.waiters.try_reserve(1).map_err(|_| TrapKind::BudgetExceeded)?;
        state.waiters.push_back((offset, Arc::clone(&waiter)));
        let start = Instant::now();
        loop {
            let Some(i) = state.waiters.iter().position(|(_, w)| Arc::ptr_eq(w, &waiter)) else { return Ok(0); };
            if timeout_ns < 0 {
                state = waiter.wait(state).unwrap_or_else(|e| e.into_inner());
            } else {
                let left = Duration::from_nanos(timeout_ns as u64).saturating_sub(start.elapsed());
                if left.is_zero() { state.waiters.remove(i); return Ok(2); }
                state = waiter.wait_timeout(state, left).unwrap_or_else(|e| e.into_inner()).0;
            }
        }
    }

    fn notify(&self, offset: usize, count: u32) -> u32 {
        if count == 0 { return 0; }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut woken = 0;
        state.waiters.retain(|(pos, waiter)| {
            if *pos != offset || woken == count { return true; }
            waiter.notify_one();
            woken += 1;
            false
        });
        woken
    }
}

// MemoryAt's high opcode bit selects the 0xfe opcode space. The memory
// index and full 64-bit offset have the same representation as scalar accesses.
pub(crate) const ATOMIC: u8 = 0x80;

pub(crate) fn alignment(op: u8) -> Option<u32> {
    Some(match op {
        0 | 1 => 2,
        2 => 3,
        0x10..=0x4e => [2, 3, 0, 1, 0, 1, 2][usize::from((op - 0x10) % 7)],
        _ => return None,
    })
}

pub use crate::jit::{helper_signature as operation_signature, HelperSignature};

pub fn atomic_signature(module: &CompiledModule, ins: Instr) -> Option<HelperSignature> {
    use HelperSignature as Sig;
    use ValType::{I32, I64};
    let Instr::MemoryAt(op @ ATOMIC.., mem, _) = ins else { return None; };
    let op = op & !ATOMIC;
    if op == 3 { return Some(Sig::new(&[], None)); }
    let addr = module.memories.get(mem as usize)?.addr;
    Some(match op {
        0 => Sig::new(&[addr, I32], Some(I32)),
        1 | 2 => Sig::new(&[addr, if op == 1 { I32 } else { I64 }, I64], Some(I32)),
        0x10..=0x4e => {
            let ty = match (op - 0x10) % 7 { 0 | 2 | 3 => I32, _ => I64 };
            match op {
                0x10..=0x16 => Sig::new(&[addr], Some(ty)),
                0x17..=0x1d => Sig::new(&[addr, ty], None),
                0x48..=0x4e => Sig::new(&[addr, ty, ty], Some(ty)),
                _ => Sig::new(&[addr, ty], Some(ty)),
            }
        }
        _ => return None,
    })
}

pub(crate) fn execute(memories: &mut crate::store::Slots<crate::WasmMemory>, inst: &crate::WasmInstance,
    host: &mut impl crate::ExecutionHost, op: u8, index: u32, offset: u64, args: &[u64]) -> Result<Option<u64>> {
    let op = op & !ATOMIC;
    if op == 3 {
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        return Ok(None);
    }
    let addr = inst.memories[index as usize];
    let memory = &mut memories[addr];
    let width = 1 << alignment(op).ok_or(TrapKind::HostException)?;
    let range = crate::exec::address(args[0], offset, width, memory.byte_len())?;
    if range.start % width != 0 { return Err(TrapKind::MemoryOutOfBounds.into()); }
    if op == 0 {
        return Ok(Some(memory.shared().map_or(0, |m| u64::from(m.bytes.notify(range.start, args[1] as u32)))));
    }
    if op == 1 || op == 2 {
        let shared = memory.shared().ok_or(TrapKind::HostException)?;
        return Ok(Some(u64::from(shared.bytes.wait(range.start, width, args[1], args[2] as i64)?)));
    }
    memory.access(host, addr, range, |bytes| {
        let mut word = [0; 8];
        word[..width].copy_from_slice(bytes);
        let old = u64::from_le_bytes(word);
        let next = match op {
            0x10..=0x16 => return Ok(Some(old)),
            0x17..=0x1d | 0x41..=0x47 => args[1],
            0x1e..=0x24 => old.wrapping_add(args[1]),
            0x25..=0x2b => old.wrapping_sub(args[1]),
            0x2c..=0x32 => old & args[1],
            0x33..=0x39 => old | args[1],
            0x3a..=0x40 => old ^ args[1],
            0x48..=0x4e if bytes == &args[1].to_le_bytes()[..width] => args[2],
            0x48..=0x4e => return Ok(Some(old)),
            _ => return Err(WasmError::Trap(TrapKind::HostException)),
        };
        bytes.copy_from_slice(&next.to_le_bytes()[..width]);
        Ok((op >= 0x1e).then_some(old))
    })
}
