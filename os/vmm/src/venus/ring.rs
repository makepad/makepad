//! Controlq and shared-memory transport (venus-wire.md §3).
use super::*;
use std::sync::atomic::{fence, AtomicU32, AtomicU64};

const IDLE: u32 = 1;
const FATAL: u32 = 2;
const ALIVE: u32 = 4;
const CREATE: u32 = 1000384000;
const MONITOR: u32 = 1000384006;
const PRIORITY: u32 = 1000384007;
/// Shortest wait between two heartbeats, or the guest could keep the host spinning.
const MIN_HEARTBEAT: Duration = Duration::from_millis(1);
/// How often an empty ring is read before it is reported idle: at first, and
/// after a long time without work. Even an endless idleTimeout costs little.
const FAST_POLL: Duration = Duration::from_micros(20);
const SLOW_POLL: Duration = Duration::from_millis(1);

struct Stream {
    memory: SharedBlob,
    offset: u64,
    size: u64,
    position: u64,
}

impl Stream {
    fn read(shared: &Shared, r: &mut Reader<'_>) -> Result<Self> {
        let memory = shared.blob(r.u32()?)?;
        let offset = r.u64()?;
        let size = r.u64()?;
        ensure((offset | size) & 3 == 0 && offset.checked_add(size).is_some_and(|end| end <= memory.len()))?;
        Ok(Self { memory, offset, size, position: 0 })
    }

    fn seek(&mut self, position: u64) -> Result<()> {
        ensure(position & 3 == 0 && position <= self.size)?;
        self.position = position;
        Ok(())
    }

    fn write(&mut self, data: &[u8]) -> Result<()> {
        ensure(data.len() as u64 <= self.size - self.position)?;
        self.memory.write(self.offset + self.position, data)?;
        self.position += data.len() as u64;
        Ok(())
    }
}

#[derive(Default)]
struct Consumer {
    reply: Option<Stream>,
    pending: submit::Pending,
    // The outer ExecuteCommandStreams packet stays at head during a wait.
    // Never replay its completed inner commands or repeat their reply seeks.
    indirect: Option<(usize, usize)>,
    progress: bool,
    /// The last command or notification, until the ring is idle.
    active: Option<Instant>,
}

pub(super) struct Ring {
    mem: SharedBlob,
    head: u64,
    tail: u64,
    status: u64,
    buffer: u64,
    capacity: u32,
    extra: u64,
    extra_len: u64,
    heartbeat: Option<Duration>,
    /// The guest notifies at most once in this time, even if the ring is idle.
    /// Reporting idle any sooner would lose the commands it wrote meanwhile.
    awake: Duration,
    notified: AtomicBool,
    // Never trust a guest write to the consumer cursor to retire a fence.
    consumed: AtomicU32,
    virtqueue: AtomicU64,
    closed: AtomicBool,
    consumer: Mutex<Consumer>,
}

impl Ring {
    fn create(shared: &Shared, r: &mut Reader<'_>) -> Result<Self> {
        r.ptr()?;
        let mut heartbeat = None;
        for ty in r.chain(CREATE, &[MONITOR, PRIORITY])?.into_iter().rev() {
            let value = r.u32()?;
            if ty == MONITOR {
                ensure(value > 0)?;
                heartbeat = Some(Duration::from_micros(u64::from(value.div_ceil(2))).max(MIN_HEARTBEAT));
            }
        }
        ensure(r.u32()? == 0)?;
        let mem = shared.blob(r.u32()?)?;
        let offset = r.u64()?;
        let size = r.u64()?;
        let awake = Duration::from_nanos(r.u64()?);
        ensure(offset & 3 == 0 && offset.checked_add(size).is_some_and(|end| end <= mem.len()))?;
        let (head, tail, status) = (r.u64()?, r.u64()?, r.u64()?);
        let (buffer, len, extra, extra_len) = (r.u64()?, r.u64()?, r.u64()?, r.u64()?);
        ensure(len.is_power_of_two() && len <= MAX_STREAM as u64)?;
        let spans = [(head, 4), (tail, 4), (status, 4), (buffer, len), (extra, extra_len)];
        for (i, &(start, bytes)) in spans.iter().enumerate() {
            ensure((start | bytes) & 3 == 0 && start <= size && bytes <= size - start)?;
            if bytes != 0 {
                for &(other, n) in &spans[..i] {
                    ensure(start >= other + n || other >= start + bytes)?;
                }
            }
        }
        let cursor = mem.word(offset + head)?.load(Ordering::Acquire);
        ensure(cursor & 3 == 0)?;
        mem.word(offset + status)?.store(IDLE, Ordering::SeqCst);
        Ok(Self {
            mem, head: offset + head, tail: offset + tail, status: offset + status,
            buffer: offset + buffer, capacity: len as u32, extra: offset + extra, extra_len,
            heartbeat, awake, notified: AtomicBool::new(false),
            consumed: AtomicU32::new(cursor), virtqueue: AtomicU64::new(0),
            closed: AtomicBool::new(false), consumer: Mutex::default(),
        })
    }

    pub(super) fn fail(&self) {
        if let Ok(status) = self.mem.word(self.status) { status.fetch_or(FATAL, Ordering::SeqCst); }
    }

    fn reached(&self, seqno: u32) -> bool {
        self.consumed.load(Ordering::Acquire).wrapping_sub(seqno) < 1 << 31
    }

    fn drain(&self, vk: &mut Vulkan) -> Result<(bool, Option<Duration>)> {
        let mut consumer = self.consumer.lock().map_err(|_| Fatal)?;
        if self.closed.load(Ordering::Acquire) { return Ok((false, None)) }
        let head = self.consumed.load(Ordering::Relaxed);
        let tail = self.mem.word(self.tail)?;
        let status = self.mem.word(self.status)?;
        if self.heartbeat.is_some() { status.fetch_or(ALIVE, Ordering::Release); }
        if self.notified.swap(false, Ordering::AcqRel) { consumer.active = Some(Instant::now()); }
        let mut end = tail.load(Ordering::Acquire);
        if head == end {
            if let Some(quiet) = consumer.active.map(|at| at.elapsed()).filter(|&quiet| quiet < self.awake) {
                return Ok((false, Some((quiet / 4).clamp(FAST_POLL, SLOW_POLL))))
            }
            consumer.active = None;
            // Pair with the producer's SeqCst tail store and IDLE load.
            status.fetch_or(IDLE, Ordering::SeqCst);
            end = tail.load(Ordering::SeqCst);
            if head == end { return Ok((false, None)) }
        }
        status.fetch_and(!IDLE, Ordering::SeqCst);
        let available = end.wrapping_sub(head);
        ensure(available <= self.capacity && available & 3 == 0)?;
        let at = head & (self.capacity - 1);
        let first = available.min(self.capacity - at) as usize;
        let mut bytes = vec![0; available as usize];
        self.mem.read(self.buffer + u64::from(at), &mut bytes[..first])?;
        self.mem.read(self.buffer, &mut bytes[first..])?;
        let mut r = Reader::new(&bytes);
        consumer.progress = false;
        while r.remaining() != 0 && !vk.shared.stopped() && !self.closed.load(Ordering::Acquire) {
            if !self.packet(vk, &mut r, &mut consumer, false)? {
                let retry = if vk.in_flight.is_some() { None } else { consumer.pending.delay() };
                return Ok((consumer.progress, retry))
            }
            let cursor = end.wrapping_sub(r.remaining() as u32);
            self.mem.word(self.head)?.store(cursor, Ordering::Release);
            self.consumed.store(cursor, Ordering::Release);
        }
        consumer.active = Some(Instant::now());
        Ok((true, None))
    }

    fn packet(&self, vk: &mut Vulkan, r: &mut Reader<'_>, consumer: &mut Consumer, indirect: bool)
        -> Result<bool> {
        let (op, respond) = r.command()?;
        ensure(consumer.indirect.is_none() || op == 180)?;
        if consumer.indirect.is_none() && matches!(consumer.pending, submit::Pending::Submitted { .. }) {
            ensure(matches!(op, 18 | 206))?;
        }
        // There is one Vulkan queue. Queries and transport operations
        // on other rings need neither its worker credit nor its readback.
        if vk.in_flight.is_some() && !matches!(op, 3..=8 | 14 | 137 | 147..=152 | 178..=180 | 192 | 252) {
            return Ok(false)
        }
        let mut w = Writer::default();
        w.u32(op);
        match op {
            178 => {
                r.ptr()?;
                consumer.reply = Some(Stream::read(&vk.shared, r)?);
            }
            179 => consumer.reply.as_mut().ok_or(Fatal)?.seek(r.u64()?)?,
            180 if !indirect => {
                let count = r.count()?;
                let mut streams = Vec::new();
                let mut total = 0u64;
                for _ in 0..count {
                    let stream = Stream::read(&vk.shared, r)?;
                    total = total.checked_add(stream.size).ok_or(Fatal)?;
                    ensure(total <= MAX_STREAM as u64)?;
                    streams.push((stream, None));
                }
                if r.optional(count)? {
                    for (_, seek) in &mut streams { *seek = Some(r.u64()?); }
                }
                for _ in 0..r.count()? {
                    let (src, dst) = (r.u32()?, r.u32()?);
                    ensure(src < dst && (dst as usize) < count)?;
                }
                ensure(r.u32()? == 0)?;
                let resume = consumer.indirect.take();
                if let Some((index, _)) = resume { ensure(index < count)?; }
                for (index, (stream, seek)) in streams.into_iter().enumerate() {
                    let mut offset = 0;
                    if let Some((active, skip)) = resume.filter(|&(i, _)| i >= index) {
                        if index < active { continue }
                        ensure(skip < stream.size as usize)?;
                        offset = skip;
                    } else if let Some(position) = seek {
                        consumer.reply.as_mut().ok_or(Fatal)?.seek(position)?;
                    }
                    let mut data = vec![0; stream.size as usize - offset];
                    stream.memory.read(stream.offset + offset as u64, &mut data)?;
                    let mut sub = Reader::new(&data);
                    while sub.remaining() != 0 {
                        ensure(!vk.shared.stopped())?;
                        let at = stream.size as usize - sub.remaining();
                        if !self.packet(vk, &mut sub, consumer, true)? {
                            consumer.indirect = Some((index, at));
                            return Ok(false)
                        }
                    }
                }
            }
            18 | 39 | 173 | 206 | 245 => {
                if !vk.wait(op, r, &mut w, &mut consumer.pending)? { return Ok(false) }
            }
            252 => {
                if self.virtqueue.load(Ordering::Acquire) < r.u64()? { return Ok(false) }
            }
            _ => vk.dispatch(op, r, &mut w)?,
        }
        if respond { consumer.reply.as_mut().ok_or(Fatal)?.write(&w.0)?; }
        consumer.progress = true;
        consumer.pending = submit::Pending::None;
        Ok(true)
    }
}

impl Vulkan {
    pub(super) fn consume(&mut self) -> Result<()> {
        while !self.shared.stopped() {
            if self.in_flight.is_some() {
                match self.completion.try_recv() {
                    Ok(()) => self.retire()?,
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => return Err(Fatal),
                }
            }
            let rings: Vec<_> = self.shared.rings.lock().map_err(|_| Fatal)?.values().cloned().collect();
            let mut active = false;
            let mut delay = None;
            for ring in &rings {
                let before = ring.consumed.load(Ordering::Acquire);
                let (progress, retry) = ring.drain(self)?;
                active |= progress;
                delay = delay.into_iter().chain(retry).chain(ring.heartbeat).min();
                fence(Ordering::SeqCst);
                if before != ring.consumed.load(Ordering::Acquire) || ring.closed.load(Ordering::Acquire) {
                    (self.wake)();
                }
            }
            if !active && !self.shared.stopped() {
                match delay {
                    Some(period) => thread::park_timeout(period),
                    None => thread::park(),
                }
            }
        }
        Ok(())
    }
}

pub(super) struct Wait {
    pub timeline: u8,
    pub fence: u64,
    goals: Vec<Goal>,
}

/// A ring and the position it must reach, or None until it has closed.
type Goal = (Arc<Ring>, Option<u32>);

impl Wait {
    pub fn ready(&self) -> bool {
        self.goals.iter().all(|(ring, goal)| match goal {
            Some(target) => ring.reached(*target),
            None => {
                // Pairs with the fence in `consume`: either the decoder has let
                // go of the ring, or it sees the close and wakes the device.
                fence(Ordering::SeqCst);
                ring.consumer.try_lock().is_ok()
            }
        })
    }
}

impl Context {
    pub(super) fn control(&mut self, timeline: u8, fence: Option<u64>, cs: &[u8]) -> Result<bool> {
        let mut r = Reader::new(cs);
        let mut goals: Vec<Goal> = Vec::new();
        // The goal of each ring. However often a stream waits for a ring, only
        // its furthest target counts.
        let mut waiting = FastMap::default();
        while r.remaining() > 0 {
            let (op, reply) = r.command()?;
            ensure(!reply)?;
            let id = r.u64()?;
            ensure(id != 0)?;
            if op == 188 {
                let ring = Arc::new(Ring::create(&self.shared, &mut r)?);
                let mut rings = self.shared.rings.lock().map_err(|_| Fatal)?;
                ensure(rings.len() < MAX_OBJECTS && !rings.contains_key(&id))?;
                rings.insert(id, ring);
                continue
            }
            let ring = self.shared.rings.lock().map_err(|_| Fatal)?.get(&id).cloned().ok_or(Fatal)?;
            match op {
                189 => {
                    ensure(!self.waits.iter().flat_map(|w| &w.goals).chain(&goals)
                        .any(|(other, target)| Arc::ptr_eq(other, &ring) && target.is_some_and(|s| !ring.reached(s))))?;
                    ring.closed.store(true, Ordering::Release);
                    self.shared.rings.lock().map_err(|_| Fatal)?.remove(&id);
                    waiting.remove(&id);
                    goals.push((ring, None));
                }
                190 => {
                    r.u32()?; // producer cursor is advisory, tail is authoritative
                    ensure(r.u32()? == 0)?;
                    ring.notified.store(true, Ordering::Release);
                }
                191 => {
                    let offset = r.u64()?;
                    ensure(offset & 3 == 0 && offset.checked_add(4).is_some_and(|end| end <= ring.extra_len))?;
                    ring.mem.word(ring.extra + offset)?.store(r.u32()?, Ordering::Release);
                }
                251 => { ring.virtqueue.fetch_max(r.u64()?, Ordering::Release); }
                253 => {
                    let target = u32::try_from(r.u64()?).map_err(|_| Fatal)?;
                    ensure(target & 3 == 0)?;
                    // Use a single observation: the consumer may pass the
                    // requested cursor between the test and the range check.
                    let head = ring.consumed.load(Ordering::Acquire);
                    if head.wrapping_sub(target) >= 1 << 31 {
                        ensure(target.wrapping_sub(head) <= ring.capacity)?;
                        match waiting.entry(id).or_insert(goals.len()) {
                            &mut n if n < goals.len() => {
                                // Both targets are ahead of the cursor by at most the capacity.
                                let furthest = goals[n].1.get_or_insert(target);
                                if target.wrapping_sub(*furthest) < 1 << 31 { *furthest = target; }
                            }
                            _ => goals.push((ring, Some(target))),
                        }
                    }
                }
                _ => return Err(Fatal),
            }
        }
        self.wake();
        let wait = Wait { timeline, fence: fence.unwrap_or(0), goals };
        if wait.ready() { return Ok(true) }
        if fence.is_some() {
            self.waits.push(wait);
        } else {
            // Linux sends the wait of a blob request without a fence. The
            // device holds that request, and all others, until this has passed.
            ensure(self.barrier.is_none())?;
            self.barrier = Some(wait);
        }
        Ok(false)
    }
}

#[cfg(test)]
mod wait_tests {
    use super::*;
    use submit::Semaphore;

    fn ring(vk: &Vulkan, id: u32, bytes: &[u8]) -> Ring {
        let blob = SharedBlob::new(4096).unwrap();
        blob.write(192, bytes).unwrap();
        blob.word(64).unwrap().store(bytes.len() as u32, Ordering::SeqCst);
        vk.shared.registry.lock().unwrap().blobs.insert(id, blob);
        let mut create = Writer::default();
        create.u64(1);
        create.chain(CREATE, &[]);
        create.words(&[0, id]);
        for x in [0, 4096, 0, 0, 64, 128, 192, 1024, 1216, 4] { create.u64(x); }
        Ring::create(&vk.shared, &mut Reader::new(&create.0)).unwrap()
    }

    fn signal(w: &mut Writer, id: u64, value: u64) {
        w.words(&[174, 0]);
        w.u64(1);
        w.u64(1);
        w.chain(1000207005, &[]);
        w.u64(id);
        w.u64(value);
    }

    #[test]
    fn query_on_a_second_ring_completes_before_gpu_retirement() {
        let mut vk = Vulkan::soft().unwrap();
        vk.insert(1, Kind::Queue, None).unwrap();
        let mut submit = Writer::default();
        submit.words(&[18, 0]);
        submit.u64(1);
        submit.zeros(20); // no commands, no fence
        let first = ring(&vk, 1, &submit.0);
        let mut query = Writer::default();
        query.words(&[137, 0]);
        query.u64(1);
        let second = ring(&vk, 2, &query.0);
        assert_eq!(first.drain(&mut vk), Ok((false, None)));
        assert!(vk.in_flight.is_some());
        assert_eq!(second.drain(&mut vk), Ok((true, None)));
        assert_eq!(second.consumed.load(Ordering::Acquire), 16);
        assert_eq!(first.consumed.load(Ordering::Acquire), 0);
        vk.completion.recv_timeout(Duration::from_millis(800)).unwrap();
        vk.retire().unwrap();
        assert_eq!(first.drain(&mut vk), Ok((true, None)));
        assert_eq!(first.consumed.load(Ordering::Acquire), submit.0.len() as u32);
    }

    #[test]
    fn an_empty_ring_is_idle_only_after_its_timeout() {
        let mut vk = Vulkan::soft().unwrap();
        let mut ring = ring(&vk, 1, &[]);
        ring.awake = Duration::from_secs(3600);
        // A slow machine may read a little later than the test expects.
        let polls = |ring: &Ring, vk: &mut Vulkan, first: Duration|
            matches!(ring.drain(vk), Ok((false, Some(period))) if (first..=SLOW_POLL).contains(&period));
        let idle = |ring: &Ring| ring.mem.word(ring.status).unwrap().load(Ordering::SeqCst) & IDLE != 0;
        assert_eq!((ring.drain(&mut vk), idle(&ring)), (Ok((false, None)), true));

        // The guest sends no second notification, so its next command must be seen without one.
        let mut query = Writer::default();
        query.words(&[252, 0]);
        query.u64(0);
        for n in 1..3 {
            ring.mem.write(ring.buffer + 16 * (n - 1), &query.0).unwrap();
            ring.mem.word(ring.tail).unwrap().store(16 * n as u32, Ordering::SeqCst);
            assert_eq!((ring.drain(&mut vk), idle(&ring)), (Ok((true, None)), false));
            assert!(polls(&ring, &mut vk, FAST_POLL) && !idle(&ring));
        }
        // It takes ever fewer looks at a quiet ring, but never too few.
        ring.consumer.lock().unwrap().active = Instant::now().checked_sub(Duration::from_secs(1));
        assert!(polls(&ring, &mut vk, SLOW_POLL) && !idle(&ring));
        ring.awake = Duration::ZERO;
        assert_eq!((ring.drain(&mut vk), idle(&ring)), (Ok((false, None)), true));
        // A notification alone starts the time again.
        ring.awake = Duration::from_secs(3600);
        ring.notified.store(true, Ordering::Release);
        assert!(polls(&ring, &mut vk, FAST_POLL));
    }

    #[test]
    fn cumulative_wait_cannot_pass_an_earlier_wait_on_another_ring() {
        let vk = Vulkan::soft().unwrap();
        let a = Arc::new(ring(&vk, 1, &[]));
        let b = Arc::new(ring(&vk, 2, &[]));
        let mut backend = VenusBackend::soft(4096);
        let wait = |ring: &Arc<Ring>, timeline, fence| Wait {
            timeline, fence, goals: vec![(ring.clone(), Some(16))],
        };
        backend.contexts.insert(1, Context {
            shared: vk.shared.clone(), decoder: None, barrier: None, reported: false,
            waits: vec![wait(&a, 1, 7), wait(&b, 1, 8), wait(&b, 2, 9)],
        });
        b.consumed.store(16, Ordering::Release);
        assert_eq!(backend.service(), [(1, 2, 9)]);
        a.consumed.store(16, Ordering::Release);
        assert_eq!(backend.service(), [(1, 1, 7), (1, 1, 8)]);
    }

    #[test]
    fn repeated_waits_for_a_ring_keep_one_goal() {
        let vk = Vulkan::soft().unwrap();
        let mut context = Context { shared: vk.shared.clone(), decoder: None, barrier: None, reported: false, waits: Vec::new() };
        for id in [1, 2] {
            let ring = Arc::new(ring(&vk, id, &[]));
            vk.shared.rings.lock().unwrap().insert(id.into(), ring);
        }
        let wait = |cs: &mut Writer, id: u64, target: u64| {
            cs.words(&[253, 0]);
            cs.u64(id);
            cs.u64(target);
        };
        let mut cs = Writer::default();
        for n in 0..5000 {
            wait(&mut cs, 1, [16, 64, 32][n % 3]);
            wait(&mut cs, 2, 8);
        }
        assert_eq!(context.control(0, Some(1), &cs.0), Ok(false));
        let targets: Vec<_> = context.waits[0].goals.iter().map(|(_, target)| *target).collect();
        assert_eq!(targets, [Some(64), Some(8)]);

        // A stream cannot close a ring that it still waits for.
        let mut cs = Writer::default();
        wait(&mut cs, 1, 16);
        cs.words(&[189, 0]);
        cs.u64(1);
        context.waits.clear();
        assert_eq!(context.control(0, Some(2), &cs.0), Err(Fatal));
        assert!(vk.shared.rings.lock().unwrap().contains_key(&1));
    }

    #[test]
    fn heartbeat_period_has_a_floor() {
        let vk = Vulkan::soft().unwrap();
        vk.shared.registry.lock().unwrap().blobs.insert(1, SharedBlob::new(4096).unwrap());
        for (micros, period) in [(1, MIN_HEARTBEAT), (3_000_000, Duration::from_millis(1500))] {
            let mut create = Writer::default();
            create.u64(1);
            create.chain(CREATE, &[MONITOR]);
            create.words(&[micros, 0, 1]);
            for x in [0, 4096, 0, 0, 64, 128, 192, 1024, 1216, 4] { create.u64(x); }
            let ring = Ring::create(&vk.shared, &mut Reader::new(&create.0)).unwrap();
            assert_eq!(ring.heartbeat, Some(period));
        }
    }

    #[test]
    fn malformed_layout_overrun_and_truncated_stream_never_publish_progress() {
        let mut vk = Vulkan::soft().unwrap();
        let ring = ring(&vk, 1, &[137, 0, 0, 0]);
        assert_eq!(ring.drain(&mut vk), Err(Fatal));
        ring.mem.word(64).unwrap().store(1028, Ordering::SeqCst);
        assert_eq!(ring.drain(&mut vk), Err(Fatal));
        assert_eq!(ring.mem.word(0).unwrap().load(Ordering::Acquire), 0);
        for (index, bad) in [(0, u64::MAX - 3), (3, 64), (4, 192), (5, 6), (7, 0),
            (7, 384), (8, 1024), (9, u64::MAX)] {
            let mut offsets = [0, 4096, 0, 0, 64, 128, 192, 1024, 1216, 4];
            offsets[index] = bad;
            let mut create = Writer::default();
            create.u64(1);
            create.chain(CREATE, &[]);
            create.words(&[0, 1]);
            for value in offsets { create.u64(value); }
            assert!(Ring::create(&vk.shared, &mut Reader::new(&create.0)).is_err());
        }
    }

    #[test]
    fn resume_indirect_wait_without_replaying_a_completed_signal() {
        let mut vk = Vulkan::soft().unwrap();
        vk.insert(1, Kind::Device, None).unwrap();
        vk.semaphores.insert(2, Semaphore::Timeline(0));
        vk.semaphores.insert(3, Semaphore::Timeline(0));
        let mut inner = Writer::default();
        signal(&mut inner, 2, 1);
        inner.words(&[173, 0]);
        inner.u64(1);
        inner.u64(1);
        inner.chain(1000207004, &[]);
        inner.words(&[0, 1]);
        inner.u64(1);
        inner.u64(3);
        inner.u64(1);
        inner.u64(1);
        inner.u64(u64::MAX);
        signal(&mut inner, 2, 2);
        let stream = SharedBlob::new(4096).unwrap();
        stream.write(0, &inner.0).unwrap();
        vk.shared.registry.lock().unwrap().blobs.insert(3, stream);
        let mut outer = Writer::default();
        outer.words(&[180, 0, 1]);
        outer.u64(1);
        outer.u32(3);
        outer.u64(0);
        outer.u64(inner.0.len() as u64);
        outer.zeros(24); // no reply positions, dependencies or flags
        let first = ring(&vk, 1, &outer.0);
        let mut release = Writer::default();
        signal(&mut release, 3, 1);
        let second = ring(&vk, 2, &release.0);

        assert_eq!(first.drain(&mut vk), Ok((true, None)));
        assert_eq!(first.consumed.load(Ordering::Acquire), 0);
        assert_eq!(vk.semaphores.get(&2), Some(&Semaphore::Timeline(1)));
        assert_eq!(first.drain(&mut vk), Ok((false, None)));
        assert_eq!(second.drain(&mut vk), Ok((true, None)));
        assert_eq!(first.drain(&mut vk), Ok((true, None)));
        assert_eq!(first.consumed.load(Ordering::Acquire), outer.0.len() as u32);
        assert_eq!(vk.semaphores.get(&2), Some(&Semaphore::Timeline(2)));
    }
}
