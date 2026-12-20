//! Resolver answers only. A caller still admits the chosen addresses under
//! its own network policy, and a timeout never cancels another caller's DNS.
use super::{io, mpsc, thread, Arc, CancelToken, Duration, Instant, SocketAddr, ToSocketAddrs};
use std::collections::HashMap;
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard};

const CAPACITY: usize = 256;
const POSITIVE: Duration = Duration::from_secs(60);
const NEGATIVE: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct Answer(Result<Arc<[SocketAddr]>, Arc<io::Error>>);

impl From<io::Result<Vec<SocketAddr>>> for Answer {
    fn from(result: io::Result<Vec<SocketAddr>>) -> Self {
        Self(result.and_then(|addresses| {
            if addresses.is_empty() { Err(io::Error::from(io::ErrorKind::NotFound)) } else { Ok(addresses.into()) }
        }).map_err(Arc::new))
    }
}

impl Answer {
    fn addresses(&self, port: u16) -> io::Result<Vec<SocketAddr>> {
        let addrs = self.0.as_ref().map_err(|e| e.raw_os_error().map_or_else(
            || io::Error::new(e.kind(), e.clone()), io::Error::from_raw_os_error))?;
        Ok(addrs.iter().map(|&addr| {
            let mut addr = addr;
            addr.set_port(port);
            addr
        }).collect())
    }
}

fn wait<'a, T>(ready: &Condvar, guard: MutexGuard<'a, T>, until: Option<Instant>) -> io::Result<MutexGuard<'a, T>> {
    if let Some(at) = until {
        let left = at.saturating_duration_since(Instant::now());
        if left.is_zero() { return Err(io::Error::new(io::ErrorKind::TimedOut, "name lookup timed out")); }
        Ok(ready.wait_timeout(guard, left).unwrap().0)
    } else {
        Ok(ready.wait(guard).unwrap())
    }
}

#[derive(Default)]
struct Flight {
    answer: Mutex<Option<Answer>>,
    ready: Condvar,
}

impl Flight {
    fn wait(self: &Arc<Self>, until: Option<Instant>, cancel: Option<&CancelToken>) -> io::Result<Answer> {
        let _wake = cancel.map(|token| {
            let flight = self.clone();
            token.on_cancel(move || {
                drop(flight.answer.lock().unwrap());
                flight.ready.notify_all();
            })
        });
        let mut answer = self.answer.lock().unwrap();
        loop {
            if cancel.is_some_and(CancelToken::is_cancelled) { return Err(io::ErrorKind::Interrupted.into()); }
            if let Some(answer) = &*answer { return Ok(answer.clone()); }
            answer = wait(&self.ready, answer, until)?;
        }
    }
}

#[derive(Default)]
struct Table {
    ready: HashMap<String, (Instant, Answer)>,
    pending: HashMap<String, Arc<Flight>>,
}

impl Table {
    fn get(&mut self, host: &str, now: Instant) -> Option<Answer> {
        let (expires, answer) = self.ready.get(host)?;
        if now < *expires { return Some(answer.clone()); }
        self.ready.remove(host);
        None
    }

    fn store(&mut self, host: String, answer: Answer, now: Instant) {
        if self.ready.len() >= CAPACITY {
            // Evict the soonest expiry, including expired and negative entries first.
            if let Some((name, _)) = self.ready.iter().min_by_key(|(_, (expires, _))| *expires) {
                self.ready.remove(&name.clone());
            }
        }
        let ttl = if answer.0.is_ok() { POSITIVE } else { NEGATIVE };
        self.ready.insert(host, (now + ttl, answer));
    }
}

// getaddrinfo can outlive the caller's deadline. A small group of long-lived
// resolver threads services cold names across all tabs. Hits and coalesced
// lookups never queue work or wait for a worker slot.
type Job = Box<dyn FnOnce() + Send>;
static WORKERS: LazyLock<mpsc::Sender<Job>> = LazyLock::new(|| {
    let (send, receive) = mpsc::channel::<Job>();
    let receive = Arc::new(Mutex::new(receive));
    for _ in 0..4 {
        let inbox = receive.clone();
        let start = thread::Builder::new().name("dns-lookup".into()).spawn(move || loop {
            let job = inbox.lock().unwrap().recv();
            let Ok(run) = job else { break };
            run();
        });
        if let Err(error) = start { eprintln!("web: DNS worker unavailable: {error}"); }
    }
    send
});

#[derive(Default)]
struct Cache {
    table: Mutex<Table>,
    room: Condvar,
}

impl Cache {
    /// One reference belongs to the table. If no caller still needs a queued
    /// job, give back its slot without doing DNS for a departed page.
    fn needed(&self, host: &str) -> bool {
        let mut table = self.table.lock().unwrap();
        if Arc::strong_count(&table.pending[host]) > 1 { return true; }
        table.pending.remove(host);
        if table.pending.len() == CAPACITY - 1 { self.room.notify_all(); }
        false
    }

    fn complete(&self, host: String, result: io::Result<Vec<SocketAddr>>) {
        let answer = Answer::from(result);
        let mut table = self.table.lock().unwrap();
        let flight = table.pending.remove(&host).unwrap();
        table.store(host, answer.clone(), Instant::now());
        // Wake all callers that can now join a pending lookup, even
        // when there is only one slot for a new name.
        if table.pending.len() == CAPACITY - 1 { self.room.notify_all(); }
        drop(table);
        *flight.answer.lock().unwrap() = Some(answer);
        flight.ready.notify_all();
    }

    fn resolve(
        self: &Arc<Self>, host: &str, port: u16, until: Option<Instant>, cancel: Option<&CancelToken>,
        resolve: impl FnOnce(&str) -> io::Result<Vec<SocketAddr>> + Send + 'static,
    ) -> io::Result<Vec<SocketAddr>> {
        let key = host.to_ascii_lowercase();
        let mut wake = None;
        let (flight, start) = loop {
            let mut table = self.table.lock().unwrap();
            if cancel.is_some_and(CancelToken::is_cancelled) { return Err(io::ErrorKind::Interrupted.into()); }
            if let Some(answer) = table.get(&key, Instant::now()) {
                drop(table);
                return answer.addresses(port);
            }
            if let Some(flight) = table.pending.get(&key) { break (flight.clone(), None); }
            if until.is_some_and(|at| Instant::now() >= at) {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "name lookup timed out"));
            }
            if table.pending.len() < CAPACITY {
                let flight = Arc::new(Flight::default());
                table.pending.insert(key.clone(), flight.clone());
                break (flight, Some(key));
            }
            // Bound queued and running names separately from cached results.
            // Existing callers can always coalesce, even at capacity.
            if crate::diag::diag_enabled() {
                crate::diag::emit(format_args!("dns-wait active={}", table.pending.len()));
            }
            if let Some(token) = cancel.filter(|_| wake.is_none()) {
                drop(table);
                let cache = self.clone();
                wake = Some(token.on_cancel(move || {
                    drop(cache.table.lock().unwrap());
                    cache.room.notify_all();
                }));
            } else {
                drop(wait(&self.room, table, until)?);
            }
        };
        drop(wake);
        if let Some(key) = start {
            let (cache, name) = (self.clone(), key.clone());
            if WORKERS.send(Box::new(move || {
                if !cache.needed(&name) { return; }
                let result = resolve(&name);
                cache.complete(name, result);
            })).is_err() {
                self.complete(key, Err(io::Error::other("no DNS workers available")));
            }
        }
        flight.wait(until, cancel)?.addresses(port)
    }
}

pub(super) fn lookup(
    host: &str, port: u16, until: Option<Instant>, cancel: Option<&CancelToken>,
) -> io::Result<Vec<SocketAddr>> {
    static CACHE: LazyLock<Arc<Cache>> = LazyLock::new(Arc::default);
    CACHE.resolve(host, port, until, cancel, |name| Ok((name, 0).to_socket_addrs()?.collect()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn simultaneous_dials_share_one_answer_but_not_deadlines_or_ports() {
        let cache = Arc::new(Cache::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let (entered, live) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let token = CancelToken::new();
        let resolve = {
            let calls = calls.clone();
            move |name: &str| {
                assert_eq!(name, "example.test");
                calls.fetch_add(1, Ordering::SeqCst);
                entered.send(()).unwrap();
                gate.recv_timeout(Duration::from_secs(2)).unwrap();
                Ok(vec![SocketAddr::from(([192, 0, 2, 1], 0))])
            }
        };
        thread::scope(|scope| {
            let leader = scope.spawn(|| cache.resolve("Example.test", 80, None, Some(&token), resolve));
            live.recv_timeout(Duration::from_secs(2)).unwrap();
            let join = |port: u16, until| cache.resolve("example.test", port, until, None, |_| panic!("duplicate lookup"));
            let followers: Vec<_> = (443..451).map(|port| scope.spawn(move || join(port, None))).collect();
            let impatient = join(80, Instant::now().checked_add(Duration::from_millis(5))).unwrap_err();
            assert_eq!(impatient.kind(), io::ErrorKind::TimedOut);
            token.cancel();
            assert_eq!(leader.join().unwrap().unwrap_err().kind(), io::ErrorKind::Interrupted);
            release.send(()).unwrap();
            for (port, follower) in (443..451).zip(followers) {
                assert_eq!(follower.join().unwrap().unwrap(), [SocketAddr::from(([192, 0, 2, 1], port))]);
            }
            assert_eq!(join(80, None).unwrap(), [SocketAddr::from(([192, 0, 2, 1], 80))]);
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn saturated_resolver_coalesces_names_and_skips_abandoned_work() {
        let cache = Arc::new(Cache::default());
        let addr = SocketAddr::from(([192, 0, 2, 1], 0));
        let leader = Arc::new(Flight::default());
        {
            let mut table = cache.table.lock().unwrap();
            for i in 1..CAPACITY { table.pending.insert(format!("{i}.test"), Arc::default()); }
            table.pending.insert("current.test".into(), leader.clone());
        }
        let until = Instant::now().checked_add(Duration::from_millis(5));
        let error = cache.resolve("later.test", 80, until, None, |_| panic!("exceeded queue budget")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(cache.needed("current.test"));
        *leader.answer.lock().unwrap() = Some(Answer::from(Ok(vec![addr])));
        let join = cache.resolve("current.test", 80, None, None, |_| panic!("duplicate lookup")).unwrap();
        assert_eq!(join[0].port(), 80);
        assert!(!cache.needed("1.test"));
        let answer = cache.resolve("later.test", 443, None, None, move |_| Ok(vec![addr])).unwrap();
        assert_eq!(answer[0].port(), 443);
        assert_eq!(cache.table.lock().unwrap().pending.len(), CAPACITY - 1);
    }

    #[test]
    fn positive_and_negative_ttls_and_eviction_use_the_completion_time() {
        let mut table = Table::default();
        let now = Instant::now();
        let answer = Answer::from(Ok(vec![SocketAddr::from(([192, 0, 2, 1], 0))]));
        table.store("ok.test".into(), answer.clone(), now);
        table.store("missing.test".into(), Answer::from(Err(io::Error::from(io::ErrorKind::NotFound))), now);
        assert!(table.get("missing.test", now + Duration::from_secs(4)).is_some());
        assert!(table.get("missing.test", now + Duration::from_secs(5)).is_none());
        assert!(table.get("ok.test", now + Duration::from_secs(59)).is_some());
        assert!(table.get("ok.test", now + Duration::from_secs(60)).is_none());
        for i in 0..=CAPACITY {
            table.store(format!("{i}.test"), answer.clone(), now + Duration::from_millis(i as u64));
        }
        assert_eq!(table.ready.len(), CAPACITY);
        assert!(table.get("0.test", now + Duration::from_secs(1)).is_none());
        assert!(table.get("1.test", now + Duration::from_secs(1)).is_some());
    }
}
