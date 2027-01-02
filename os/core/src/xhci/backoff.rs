//! When to start hardware that stopped by itself again: the xHCI controller and the GPU engines.

/// The first wait doubles this often at most.
const DOUBLINGS: u32 = 7;

/// Restart times that grow while the restarts do not help. A calm run forgives them.
#[derive(Clone, Debug)]
pub struct Backoff {
    first_ns: u64,
    calm_ns: u64,
    limit: u32,
    due: Option<u64>,
    tries: u32,
    started_at: u64,
}

impl Backoff {
    /// Waits `first_ns`, then twice as long each time. After `limit` tries with no run of
    /// `calm_ns` between them the hardware is given up; `u32::MAX` never gives up.
    pub const fn new(first_ns: u64, calm_ns: u64, limit: u32) -> Self {
        Self { first_ns, calm_ns, limit, due: None, tries: 0, started_at: 0 }
    }

    /// When the planned restart is due.
    pub const fn due(&self) -> Option<u64> {
        self.due
    }

    /// Restarts tried since the last calm run.
    pub const fn tries(&self) -> u32 {
        self.tries
    }

    pub fn is_due(&self, now: u64) -> bool {
        self.due.is_some_and(|at| at <= now)
    }

    /// The hardware stopped. A restart that is planned already keeps its time.
    pub fn stopped(&mut self, now: u64) {
        if self.due.is_some() {
            return;
        }
        if now.saturating_sub(self.started_at) >= self.calm_ns {
            self.tries = 0;
        }
        self.plan(now);
    }

    /// Takes the planned restart, which the caller tries now.
    pub fn begin(&mut self) {
        self.due = None;
        self.tries += 1;
    }

    /// The hardware runs since `now`.
    pub fn started(&mut self, now: u64) {
        self.started_at = now;
    }

    /// The try did not start it: another one follows after the next, longer wait.
    pub fn failed(&mut self, now: u64) {
        self.plan(now);
    }

    /// No restart: the stop was asked for, or the hardware is not safe to start.
    pub fn cancel(&mut self) {
        self.due = None;
    }

    fn plan(&mut self, now: u64) {
        self.due = (self.tries < self.limit)
            .then(|| now.saturating_add(self.first_ns << self.tries.min(DOUBLINGS)));
    }
}
