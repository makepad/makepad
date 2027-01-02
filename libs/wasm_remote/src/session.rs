//! One browser's live link to the app, whatever carries it.
//!
//! A message has a channel. [`LINK`] is the page's own: it tells the client when the link comes
//! up and goes down. The others are the app's to use; by convention [`LIVE`] carries pictures of
//! the present that a slow browser may miss, and [`LINES`] ordered text.

use std::{collections::{BTreeMap, VecDeque}, sync::{Arc, Condvar, Mutex}, time::{Duration, Instant}};

/// The page to its client: one byte, 1 when the link is up and 0 when it is lost.
pub const LINK: u8 = 0;
pub const LIVE: u8 = 1;
pub const LINES: u8 = 2;
/// Browsers at a time over each path.
pub const MAX_VIEWERS: usize = 4;
/// Ordered bytes that wait for a browser before its link is given up as stuck.
pub const MAX_QUEUED_BYTES: usize = 4 << 20;
/// Live messages a browser has not answered for before the next one waits: a picture for each
/// display frame of a 60 ms round trip. What the network's buffers took beyond that would only be older.
pub(crate) const LIVE_AHEAD: u32 = 4;
/// The largest message a browser may send.
pub const MAX_INCOMING_BYTES: usize = 64 << 10;

/// What the app does with its viewers.
pub trait RemoteApp: Send + Sync + 'static {
    /// A browser's client is up. The app keeps `out` to send to it, and gets what it sends
    /// through the session. `None` refuses it. Called on a transport's thread: it must not block.
    fn open(&self, out: LinkOut) -> Option<Box<dyn Session>>;
}

/// The app's side of one viewer. It is dropped when the link ends.
pub trait Session: Send {
    /// One message of the browser's. Called on a transport's thread: it must not block.
    fn message(&mut self, channel: u8, bytes: &[u8]);
}

#[derive(Default)]
struct Queues {
    ordered: VecDeque<(u8, Vec<u8>)>,
    queued_bytes: usize,
    /// The newest message of each live channel, not sent yet.
    latest: BTreeMap<u8, Vec<u8>>,
    /// Live messages that [`LinkOut::next`] gave out, and the last of them the browser has answered for.
    live_sent: u32,
    live_heard: u32,
    closed: bool,
}

/// What a transport sends next.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Message {
    pub(crate) channel: u8,
    pub(crate) bytes: Vec<u8>,
    /// A live message's number, which the browser is to answer for ([`LinkOut::heard`]).
    pub(crate) live: Option<u32>,
}

impl Queues {
    fn ordered(&mut self) -> Option<(u8, Vec<u8>)> {
        let message = self.ordered.pop_front()?;
        self.queued_bytes -= message.1.len();
        Some(message)
    }

    fn has_live_room(&self) -> bool { self.live_sent.wrapping_sub(self.live_heard) < LIVE_AHEAD }

    fn next(&mut self) -> Option<Message> {
        if let Some((channel, bytes)) = self.ordered() { return Some(Message { channel, bytes, live: None }) }
        if !self.has_live_room() { return None }
        let (channel, bytes) = self.latest.pop_first()?;
        self.live_sent = self.live_sent.wrapping_add(1);
        Some(Message { channel, bytes, live: Some(self.live_sent) })
    }

    fn is_empty(&self) -> bool { self.ordered.is_empty() && self.latest.is_empty() }

    /// Whether a live message would leave at once.
    fn is_clear(&self) -> bool { self.is_empty() && self.has_live_room() }
}

struct Shared {
    queues: Mutex<Queues>,
    ready: Condvar,
    /// Wakes a transport that waits on something other than `ready`.
    wake: Box<dyn Fn() + Send + Sync>,
}

/// Where an app sends to one viewer. No call here blocks on the browser or the network.
#[derive(Clone)]
pub struct LinkOut { shared: Arc<Shared> }

impl LinkOut {
    pub(crate) fn new(wake: Box<dyn Fn() + Send + Sync>) -> Self {
        Self { shared: Arc::new(Shared { queues: Mutex::default(), ready: Condvar::new(), wake }) }
    }

    /// Replaces a message of `channel` that has not gone out: a slow browser gets the newest.
    pub fn latest(&self, channel: u8, bytes: Vec<u8>) {
        let mut queues = self.shared.queues.lock().unwrap();
        if queues.closed { return }
        queues.latest.insert(channel, bytes);
        self.told(queues);
    }

    /// Queues a message that arrives, in order. A link that has [`MAX_QUEUED_BYTES`] waiting is
    /// stuck: it is closed, and `false` returned, as for one that has ended.
    pub fn send(&self, channel: u8, bytes: Vec<u8>) -> bool {
        let mut queues = self.shared.queues.lock().unwrap();
        if queues.closed { return false }
        queues.queued_bytes += bytes.len();
        queues.closed = queues.queued_bytes > MAX_QUEUED_BYTES;
        let open = !queues.closed;
        if open { queues.ordered.push_back((channel, bytes)); }
        self.told(queues);
        open
    }

    fn told(&self, queues: std::sync::MutexGuard<'_, Queues>) {
        drop(queues);
        self.shared.ready.notify_all();
        (self.shared.wake)();
    }

    /// Waits up to `timeout` until nothing is queued for the browser and it keeps up with the live
    /// messages. False when it does not, or the link has ended. An app whose messages build on
    /// each other makes the next one only then, so that a slow browser gets fewer of them and
    /// [`Self::latest`] replaces none.
    pub fn wait_sent(&self, timeout: Duration) -> bool {
        let queues = self.shared.queues.lock().unwrap();
        let (queues, _) = self.shared.ready.wait_timeout_while(queues, timeout, |q| !q.closed && !q.is_clear()).unwrap();
        !queues.closed && queues.is_clear()
    }

    pub fn is_closed(&self) -> bool { self.shared.queues.lock().unwrap().closed }

    pub fn close(&self) {
        let mut queues = self.shared.queues.lock().unwrap();
        *queues = Queues { closed: true, ..Queues::default() };
        self.told(queues);
    }

    pub(crate) fn try_ordered(&self) -> Option<(u8, Vec<u8>)> { self.take(Queues::ordered) }
    pub(crate) fn try_latest(&self) -> Option<(u8, Vec<u8>)> { self.take(|queues| queues.latest.pop_first()) }

    fn take(&self, next: impl Fn(&mut Queues) -> Option<(u8, Vec<u8>)>) -> Option<(u8, Vec<u8>)> {
        let mut queues = self.shared.queues.lock().unwrap();
        let message = next(&mut queues)?;
        if queues.is_clear() { self.shared.ready.notify_all(); }
        Some(message)
    }

    /// The number of the last live message that [`Self::next`] gave out.
    pub(crate) fn live_sent(&self) -> u32 { self.shared.queues.lock().unwrap().live_sent }

    /// The browser has every live message up to number `live`.
    pub(crate) fn heard(&self, live: u32) {
        let mut queues = self.shared.queues.lock().unwrap();
        if queues.live_sent.wrapping_sub(live) >= queues.live_sent.wrapping_sub(queues.live_heard) { return }
        queues.live_heard = live;
        self.told(queues);
    }

    /// The next message, waiting up to `timeout` for one. `Err` once the link has ended. A live one
    /// waits while the browser has [`LIVE_AHEAD`] to answer for; a newer one can still replace it.
    pub(crate) fn next(&self, timeout: Duration) -> Result<Option<Message>, ()> {
        let until = Instant::now() + timeout;
        let mut queues = self.shared.queues.lock().unwrap();
        loop {
            if queues.closed { return Err(()) }
            let message = queues.next();
            if message.is_some() {
                if queues.is_clear() { self.shared.ready.notify_all(); }
                return Ok(message)
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() { return Ok(None) }
            queues = self.shared.ready.wait_timeout(queues, left).unwrap().0;
        }
    }
}
