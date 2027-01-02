use core::cell::Cell;
use core::panic::Location;

const SITES: usize = 8;

/// The locks this thread holds. `top` is the newest acquisition's token: the number of retained
/// sites in its low `LEN_BITS` bits, a number no other held lock has above them. Dropping the
/// newest lock puts back the `top` it found, so a token equal to `top` is always the newest one.
/// Only the eight newest sites are retained; `forgotten` counts the held locks without one.
struct HeldLocks {
    top: Cell<u64>,
    forgotten: Cell<u64>,
    tokens: [Cell<u64>; SITES],
    sites: [Cell<Option<&'static Location<'static>>>; SITES],
}

const LEN_BITS: u32 = 4;
const LEN: u64 = (1 << LEN_BITS) - 1;
/// One more number and one more site.
const PUSH: u64 = (1 << LEN_BITS) + 1;

// (not `thread_local!`: a LocalKey reads its slot through a fn pointer, at each lock and unlock)
#[thread_local]
static HELD_LOCKS: HeldLocks = HeldLocks {
    top: Cell::new(0),
    forgotten: Cell::new(0),
    tokens: [const { Cell::new(0) }; SITES],
    sites: [const { Cell::new(None) }; SITES],
};

pub(crate) struct HeldLock(u64);

impl HeldLock {
    #[inline]
    #[track_caller]
    pub(crate) fn new() -> Self {
        let site = Location::caller();
        let held = &HELD_LOCKS;
        if held.top.get() & LEN == SITES as u64 {
            held.forget_oldest();
        }
        let token = held.top.get().wrapping_add(PUSH);
        let at = (token & LEN) as usize - 1;
        // SAFETY: fewer than SITES sites were retained, so `at` is below SITES.
        unsafe {
            held.tokens.get_unchecked(at).set(token);
            held.sites.get_unchecked(at).set(Some(site));
        }
        held.top.set(token);
        Self(token)
    }
}

impl Drop for HeldLock {
    #[inline]
    fn drop(&mut self) {
        let held = &HELD_LOCKS;
        if held.top.get() == self.0 {
            held.top.set(self.0.wrapping_sub(PUSH));
        } else {
            held.remove(self.0);
        }
    }
}

impl HeldLocks {
    /// Makes room for one more site.
    #[cold]
    #[inline(never)]
    fn forget_oldest(&self) {
        self.close_gap(0);
        self.forgotten.set(self.forgotten.get().wrapping_add(1));
    }

    /// A lock dropped while a newer one is held, or after its site was forgotten.
    #[cold]
    #[inline(never)]
    fn remove(&self, token: u64) {
        let len = (self.top.get() & LEN) as usize;
        match self.tokens[..len].iter().rposition(|t| t.get() == token) {
            Some(at) => self.close_gap(at),
            None => self.forgotten.set(self.forgotten.get().wrapping_sub(1)),
        }
    }

    /// Takes out site `at`. The number in `top` stays: it is no smaller than any held lock's.
    fn close_gap(&self, at: usize) {
        let len = (self.top.get() & LEN) as usize;
        for i in at + 1..len {
            self.tokens[i - 1].set(self.tokens[i].get());
            self.sites[i - 1].set(self.sites[i].get());
        }
        self.top.set(self.top.get() - 1);
    }
}

/// The current thread's held-lock count and newest retained acquisition site.
/// With more than eight simultaneous acquisitions, older sites can be forgotten;
/// the count is still exact (`u32::MAX` stands for any larger one) and a missing site never means
/// that parking is safe.
#[inline]
pub fn held_lock() -> (u32, Option<&'static Location<'static>>) {
    let held = &HELD_LOCKS;
    let len = (held.top.get() & LEN) as usize;
    let site = if len == 0 { None } else { held.sites[len - 1].get() };
    let count = held.forgotten.get().saturating_add(len as u64);
    (u32::try_from(count).unwrap_or(u32::MAX), site)
}
