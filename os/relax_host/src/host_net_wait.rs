//! One resident worker waits for RX, a socket change or the earliest deadline: a TCP timer, or
//! what the DHCP and SNTP clients do next. An idle stack with a lease sleeps for minutes.
#![forbid(unsafe_code)]

use makepad_os_core::sync::ServiceWake;
use makepad_os_net::dhcp::{DhcpClient, DhcpState};
use std::sync::atomic::{AtomicBool, Ordering};

pub const NS_PER_MS: u64 = 1_000_000;
const RETRY_NS: u64 = 100_000;
const NS_PER_S: u64 = 1_000_000_000;
/// The longest wait: the kernel adds it to its clock.
const MAX_WAIT_NS: u64 = 3600 * NS_PER_S;
/// What `NetStack::poll_timers_ns` answers without a timer.
const NO_TIMER_NS: u64 = NS_PER_S;
/// How long an SNTP exchange stays open, and the shortest time between two. The longer times
/// are multiples of it.
const SNTP_EXCHANGE_NS: u64 = NS_PER_S;
const SNTP_INTERVAL_NS: u64 = 64 * NS_PER_S;

/// The delay until the stack's next timer, `u64::MAX` without one. `poll` is `poll_timers_ns`:
/// a timer that happens to be `NO_TIMER_NS` away is nearer a nanosecond later.
pub fn next_timer_ns(start_ns: u64, poll: impl Fn(u64) -> u64) -> u64 {
    match poll(start_ns) {
        NO_TIMER_NS if poll(start_ns + 1) == NO_TIMER_NS => u64::MAX,
        next => next,
    }
}

/// When `dhcp` wants its next `poll`, in milliseconds of the same clock: at the renewal of its
/// lease, or within a second while it asks for one (its retries are whole seconds apart).
pub fn dhcp_due_ms(dhcp: &DhcpClient, now_ms: u64) -> u64 {
    match (dhcp.state(), dhcp.lease()) {
        (DhcpState::Init, _) => now_ms,
        (DhcpState::Bound, Some(lease)) => lease.bound_at_ms.saturating_add(u64::from(lease.t1_secs) * 1000),
        _ => now_ms + 1000,
    }
}

/// When an `SntpClient` wants its next turn.
#[derive(Default)]
pub struct SntpTimer {
    exchange_ends: Option<u64>,
    next_ns: u64,
}

impl SntpTimer {
    /// After a turn that ended at `now_ns`: whether requests went out, and whether the exchange
    /// gave its answer. When the next turn is due, in nanoseconds of the same clock.
    pub fn after(&mut self, now_ns: u64, sent: bool, decided: bool) -> u64 {
        if sent && !decided {
            self.exchange_ends = Some(now_ns + SNTP_EXCHANGE_NS);
        } else if decided || self.exchange_ends.map_or(now_ns >= self.next_ns, |end| now_ns >= end) {
            self.exchange_ends = None;
            self.next_ns = now_ns + SNTP_INTERVAL_NS;
        }
        self.exchange_ends.unwrap_or(self.next_ns)
    }
}

pub struct NetWait {
    wake: ServiceWake,
    /// Whether a change can end the worker's wait early.
    can_kick: AtomicBool,
}

impl NetWait {
    pub fn new(can_kick: bool) -> Self {
        Self { wake: ServiceWake::new(), can_kick: AtomicBool::new(can_kick) }
    }

    /// The worker waits somewhere else from its next pass on.
    pub fn set_can_kick(&self, can_kick: bool) {
        self.can_kick.store(can_kick, Ordering::Release);
    }

    fn wake(&self) -> Option<&ServiceWake> {
        self.can_kick.load(Ordering::Acquire).then_some(&self.wake)
    }

    pub fn begin_pass(&self) {
        if let Some(wake) = self.wake() { wake.begin_pass(); }
    }

    pub fn notify(&self, kick: impl FnOnce()) {
        if let Some(wake) = self.wake() { wake.notify(|_| kick()); }
    }

    pub fn wait_ns(&self, start_ns: u64, now_ns: u64, timer_ns: u64, service_ms: u64, flushed: bool) -> i64 {
        let mut delay = timer_ns;
        if !flushed { delay = delay.min(RETRY_NS); }
        let wake = self.wake();
        if wake.is_none() { delay = delay.min(NS_PER_MS); }
        let due = start_ns.saturating_add(delay).min(service_ms.saturating_mul(NS_PER_MS));
        if due <= now_ns { return 0; }
        if wake.is_some_and(|wake| !wake.arm()) { return 0; }
        (due - now_ns).min(MAX_WAIT_NS) as i64
    }
}

#[test]
fn socket_changes_on_both_sides_of_the_wait_coalesce() {
    let worker = NetWait::new(true);
    worker.begin_pass();
    worker.notify(|| panic!("still polling timers"));
    assert_eq!(worker.wait_ns(0, 0, 1_000_000_000, 50, true), 0);
    worker.begin_pass();
    assert_eq!(worker.wait_ns(0, 0, 1_000_000_000, 50, true), 50_000_000);
    let mut kicks = 0;
    for _ in 0..64 { worker.notify(|| kicks += 1); }
    assert_eq!(kicks, 1);
    worker.begin_pass();
    assert_eq!(worker.wait_ns(0, 0, 12_304, 50, true), 12_304);
    worker.notify(|| kicks += 1);
    assert_eq!(kicks, 2);
}

#[test]
fn an_idle_stack_with_a_lease_sleeps_until_the_lease_or_the_clock_needs_it() {
    use makepad_os_net::sntp::SntpClient;
    let worker = NetWait::new(true);
    // No timer and no service: nothing but an event ends the wait early.
    let none = next_timer_ns(5, |_| NO_TIMER_NS);
    assert_eq!(none, u64::MAX);
    worker.begin_pass();
    assert_eq!(worker.wait_ns(5, 5, none, u64::MAX, true), MAX_WAIT_NS as i64);
    worker.notify(|| ());
    // A timer a second away is one.
    assert_eq!(next_timer_ns(5, |now| 5 + NO_TIMER_NS - now), NO_TIMER_NS);
    assert_eq!(next_timer_ns(5, |_| 7 * NS_PER_S), 7 * NS_PER_S);

    // DHCP: asks at once, retries by the second, and rests until T1 once it has a lease.
    let mac = [2, 0, 0, 0, 0, 1];
    let mut dhcp = DhcpClient::new(mac, 7);
    assert_eq!(dhcp_due_ms(&dhcp, 100), 100);
    assert!(dhcp.poll(100).is_some());
    assert_eq!(dhcp_due_ms(&dhcp, 100), 1_100);
    let reply = |kind: u8| {
        let mut p = vec![0; 236];
        p[..4].copy_from_slice(&[2, 1, 6, 0]);
        p[4..8].copy_from_slice(&7u32.to_be_bytes());
        p[16..20].copy_from_slice(&[192, 0, 2, 9]);
        p[28..34].copy_from_slice(&mac);
        p.extend([0x63, 0x82, 0x53, 0x63, 53, 1, kind, 54, 4, 192, 0, 2, 1, 51, 4, 0, 0, 0x1c, 0x20, 255]);
        p
    };
    dhcp.on_packet(&reply(2), 200);
    let lease = dhcp.on_packet(&reply(5), 300).expect("a lease of two hours");
    assert_eq!((lease.lease_secs, lease.t1_secs), (7200, 3600));
    let due = dhcp_due_ms(&dhcp, 300);
    assert_eq!(due, 300 + 3_600_000);
    worker.begin_pass();
    assert_eq!(worker.wait_ns(300 * NS_PER_MS, 300 * NS_PER_MS, u64::MAX, due, true), MAX_WAIT_NS as i64, "an hour, not 50 ms");
    assert!(dhcp.poll(due - 1).is_none() && dhcp.poll(due).is_some(), "exactly then");

    // SNTP: every turn the timer asks for either does something or is on the 64 s grid.
    let mut sntp = SntpClient::new(&[[192, 0, 2, 1]]);
    let mut timer = SntpTimer::default();
    let (mut now, mut turns, mut polls) = (NS_PER_S, 0, 0);
    while now < 3600 * NS_PER_S {
        let sent = !sntp.poll(now, 0, || [1; 8]).is_empty();
        let decided = sntp.decision(now, false).is_some();
        polls += u32::from(sent);
        turns += 1;
        let due = timer.after(now, sent, decided);
        assert!(due > now);
        now = due;
    }
    assert_eq!((polls, turns), (56, 112), "a silent server is asked every 65 s, and heard out for one");
}

#[test]
fn flush_time_counts_against_pacing_retry_and_absolute_service_deadlines() {
    for (can_kick, idle_ns) in [(true, 50_000_000), (false, 1_000_000)] {
        let worker = NetWait::new(can_kick);
        let start = 100 * NS_PER_MS;
        let wait = |elapsed, timer, flushed| {
            worker.begin_pass();
            worker.wait_ns(start, start + elapsed, timer, 150, flushed)
        };
        assert_eq!(wait(1_234, 1_000_000_000, true), idle_ns - 1_234);
        if !can_kick { worker.notify(|| panic!("legacy PAL")); }
        assert_eq!(wait(2_000, 12_304, true), 10_304);
        assert_eq!(wait(2_000, 12_304, false), 10_304);
        assert_eq!(wait(2_000, 1_000_000_000, false), 98_000);
        assert_eq!(wait(100_001, 1_000_000_000, false), 0);
        worker.begin_pass();
        assert_eq!(worker.wait_ns(149_950_000, 149_980_000, NS_PER_MS, 150, true), 20_000);
        worker.begin_pass();
        assert_eq!(worker.wait_ns(149_950_000, 150_000_001, NS_PER_MS, 150, true), 0);
    }
}
