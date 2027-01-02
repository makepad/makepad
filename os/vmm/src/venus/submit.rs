//! Queue submissions and synchronization (venus-wire.md §§4.2, 4.3).
//! A submission remains at its ring head until the worker reports retirement.
//! The decoder can service other rings while the GPU is busy.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Semaphore {
    Binary(bool),
    Timeline(u64),
}

impl Semaphore {
    fn value(self) -> Result<u64> {
        match self { Self::Timeline(n) => Ok(n), _ => Err(Fatal) }
    }
}

/// A parked packet remains at the ring head. Keep elapsed time across kicks
/// without adding an untrusted timeout to the platform's monotonic clock.
#[derive(Default)]
pub(super) enum Pending {
    #[default]
    None,
    Wait(Instant, u64),
    RingFull(Instant),
    Submitted { v2: bool, bytes: usize, outcome: Arc<OnceLock<SubmitOutcome>> },
}

pub(super) struct InFlight {
    outcome: Arc<OnceLock<SubmitOutcome>>,
    changes: FastMap<u64, Semaphore>,
}

impl Pending {
    pub(super) fn delay(&self) -> Option<Duration> {
        match *self {
            Self::Wait(_, u64::MAX) | Self::None | Self::Submitted { .. } => None,
            Self::Wait(start, ns) => Some(Duration::from_nanos(ns).saturating_sub(start.elapsed())),
            // Same backpressure interval as the worker's hardware poll.
            Self::RingFull(start) => Some(Duration::from_micros(250).saturating_sub(start.elapsed())),
        }
    }

    fn elapsed(&mut self, timeout: u64) -> bool {
        if !matches!(*self, Self::Wait(_, t) if t == timeout) {
            *self = Self::Wait(Instant::now(), timeout);
        }
        self.delay().is_some_and(|delay| delay.is_zero())
    }
}

fn values(r: &mut Reader<'_>) -> Result<Vec<u64>> {
    let n = r.count()?;
    ensure(n <= r.remaining() / 8)?;
    (0..n).map(|_| r.u64()).collect()
}

struct Submission {
    commands: Vec<Handle>,
    changes: FastMap<u64, Semaphore>,
    runnable: bool,
    remaining: u64,
}

impl Submission {
    fn dependencies(&mut self, vk: &Vulkan, r: &mut Reader<'_>, v2: bool, signal: bool, values: &[u64])
        -> Result<()> {
        let n = r.count()?;
        ensure(values.is_empty() || values.len() == n)?;
        let mut unique = FastSet::default();
        for i in 0..n {
            if v2 { r.header(1000314005)?; }
            let id = r.u64()?;
            let value = if v2 {
                let value = r.u64()?;
                r.u64()?; // stage mask
                ensure(r.u32()? == 0)?;
                Some(value)
            } else { values.get(i).copied() };
            // Only stage the touched semaphores. No guest-visible changes until
            // this entire submission has passed validation and retired.
            let sem = self.changes.entry(id).or_insert(*vk.semaphores.get(&id).ok_or(Fatal)?);
            // A binary wait consumes one signal. Waiting twice in a batch
            // would park the ring forever after consuming a single signal.
            if signal || matches!(sem, Semaphore::Binary(_)) { ensure(unique.insert(id))?; }
            match sem {
                Semaphore::Binary(set) => {
                    if signal { ensure(!*set)?; } else { self.runnable &= *set; }
                    *set = signal;
                }
                Semaphore::Timeline(counter) => {
                    let value = value.ok_or(Fatal)?;
                    if signal {
                        ensure(value > *counter)?;
                        *counter = value;
                    } else { self.runnable &= *counter >= value; }
                }
            }
        }
        if !v2 && !signal {
            r.array(n)?;
            r.skip(n.checked_mul(4).ok_or(Fatal)?)?;
        }
        Ok(())
    }

    fn read(&mut self, vk: &Vulkan, r: &mut Reader<'_>, v2: bool) -> Result<()> {
        let (wait, signal) = if v2 {
            r.header(1000314004)?;
            ensure(r.u32()? == 0)?;
            (Vec::new(), Vec::new())
        } else if r.chain(4, &[1000207003])?.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            (values(r)?, values(r)?)
        };
        self.dependencies(vk, r, v2, false, &wait)?;
        for _ in 0..r.count()? {
            if v2 { r.header(1000314006)?; }
            let handle = vk.executable(r.u64()?, &mut self.remaining)?;
            if v2 { ensure(r.u32()? <= 1)?; }
            self.commands.try_reserve(1).map_err(|_| Fatal)?;
            self.commands.push(handle);
        }
        self.dependencies(vk, r, v2, true, &signal)
    }
}

impl Vulkan {
    fn queue_submit(&mut self, r: &mut Reader<'_>, v2: bool, pending: &mut Pending) -> Result<bool> {
        if let Pending::Submitted { v2: original, bytes, outcome } = pending {
            ensure(v2 == *original)?;
            match outcome.get() {
                None => return Ok(false),
                Some(SubmitOutcome::RingFull) => {
                    *pending = Pending::RingFull(Instant::now());
                    return Ok(false)
                }
                Some(SubmitOutcome::Submitted(_)) => {
                    // Skip the validated packet without replaying guest data.
                    r.skip(*bytes)?;
                    return Ok(true)
                }
            }
        }
        let before = r.remaining();
        self.check(r.u64()?, Kind::Queue)?;
        let mut batch = Submission {
            commands: Vec::new(), changes: FastMap::default(), runnable: true, remaining: self.budget,
        };
        for _ in 0..r.count()? { batch.read(self, r, v2)?; }
        let id = r.u64()?;
        let fence = if id == 0 { None } else {
            ensure(!self.signaled.contains(&id))?;
            Some(self.get(id, Kind::Fence)?)
        };
        if !batch.runnable {
            *pending = Pending::Wait(Instant::now(), u64::MAX);
            return Ok(false)
        }
        self.upload()?;
        let op = GpuOp::Submit { commands: batch.commands.into(), fence };
        let outcome = Arc::<OnceLock<SubmitOutcome>>::default();
        self.submit_wake.thread.get_or_init(thread::current);
        self.submit_wake.armed.store(true, Ordering::Release);
        self.worker.try_enqueue(GpuRequest { id: 0, op }).map_err(|_| Fatal)?;
        self.in_flight = Some(InFlight { outcome: outcome.clone(), changes: batch.changes });
        *pending = Pending::Submitted { v2, bytes: before - r.remaining(), outcome };
        Ok(false)
    }

    pub(super) fn retire(&mut self) -> Result<()> {
        let work = self.in_flight.take().ok_or(Fatal)?;
        let GpuReply::Submit(outcome) = self.response()? else { return Err(Fatal) };
        if matches!(outcome, SubmitOutcome::Submitted(_)) {
            self.download()?;
            self.semaphores.extend(work.changes);
        }
        work.outcome.set(outcome).map_err(|_| Fatal)
    }

    fn fence_ready(&mut self, id: u64, wait: bool) -> Result<bool> {
        let fence = self.get(id, Kind::Fence)?;
        // VkExec only arms a fence on submit. A CREATE_SIGNALED fence
        // has no worker timeline sequence until reset and submitted.
        if self.signaled.contains(&id) { return Ok(true) }
        let GpuReply::FenceStatus(ready) = self.call(GpuOp::FenceStatus(fence))? else { return Err(Fatal) };
        if wait && ready { self.done(GpuOp::WaitFence(fence))?; }
        Ok(ready)
    }

    fn reset_fence(&mut self, id: u64) -> Result<()> {
        let fence = self.get(id, Kind::Fence)?;
        self.done(GpuOp::ResetFence(fence))?;
        self.signaled.remove(&id);
        Ok(())
    }

    /// Return false without consuming the packet while another ring may
    /// produce a missing signal. A timeout uses the same reply as Vulkan.
    pub(super) fn wait(&mut self, op: u32, r: &mut Reader<'_>, w: &mut Writer, pending: &mut Pending)
        -> Result<bool> {
        if matches!(op, 18 | 206) {
            if matches!(pending, Pending::RingFull(_)) && pending.delay().is_some_and(|d| !d.is_zero()) {
                return Ok(false)
            }
            if !self.queue_submit(r, op == 206, pending)? { return Ok(false) }
            w.u32(0);
            return Ok(true)
        }
        self.device(r)?;
        let ready = match op {
            39 => {
                let fences = values(r)?;
                ensure(!fences.is_empty())?;
                let all = r.u32()?;
                ensure(all <= 1)?;
                let mut ready = all != 0;
                let mut seen = FastSet::default();
                for id in fences {
                    if !seen.insert(id) { continue }
                    if ready == (all != 0) { ready = self.fence_ready(id, true)?; }
                    else { self.check(id, Kind::Fence)?; }
                }
                ready
            }
            173 => {
                r.ptr()?;
                r.header(1000207004)?;
                let flags = r.u32()?;
                ensure(flags <= 1)?;
                let ids = values(r)?;
                ensure(!ids.is_empty())?;
                r.array(ids.len())?;
                let mut ready = flags == 0;
                for id in ids {
                    let met = self.semaphores.get(&id).ok_or(Fatal)?.value()? >= r.u64()?;
                    if flags == 0 { ready &= met; } else { ready |= met; }
                }
                ready
            }
            245 => {
                let Semaphore::Binary(set) = self.semaphores.get_mut(&r.u64()?).ok_or(Fatal)? else {
                    return Err(Fatal)
                };
                return Ok(std::mem::take(set))
            }
            _ => return Err(Fatal),
        };
        let timeout = r.u64()?;
        if !ready && !pending.elapsed(timeout) { return Ok(false) }
        w.u32(if ready { 0 } else { 2 }); // VK_TIMEOUT
        Ok(true)
    }

    pub(super) fn sync(&mut self, op: u32, r: &mut Reader<'_>, w: &mut Writer) -> Result<()> {
        if op == 19 { self.check(r.u64()?, Kind::Queue)?; } else { self.device(r)?; }
        match op {
            19 | 20 => w.u32(0), // the decoder waits for retirement on every submit
            35 => {
                r.ptr()?;
                r.header(8)?;
                let flags = r.u32()?;
                ensure(flags <= 1)?;
                let id = r.output()?;
                let fence = self.create(GpuOp::CreateFence)?;
                self.insert(id, Kind::Fence, Some(fence))?;
                if flags == 1 { self.signaled.insert(id); }
                w.created(id);
            }
            36 | 41 => {
                let id = r.u64()?;
                r.null()?;
                if id == 0 { return Ok(()) }
                if op == 36 {
                    let fence = self.remove(id, Kind::Fence)?.ok_or(Fatal)?;
                    self.signaled.remove(&id);
                    self.done(GpuOp::DestroyFence(fence))?;
                } else {
                    self.remove(id, Kind::Semaphore)?;
                    self.semaphores.remove(&id);
                }
            }
            37 => {
                let ids = values(r)?;
                ensure(!ids.is_empty())?;
                for id in ids { self.reset_fence(id)?; }
                w.u32(0);
            }
            38 => w.u32(u32::from(!self.fence_ready(r.u64()?, false)?)),
            40 => {
                r.ptr()?;
                let mut semaphore = Semaphore::Binary(false);
                if !r.chain(9, &[1000207002])?.is_empty() {
                    semaphore = match (r.u32()?, r.u64()?) {
                        (0, 0) => Semaphore::Binary(false),
                        (1, initial) => Semaphore::Timeline(initial),
                        _ => return Err(Fatal),
                    };
                }
                ensure(r.u32()? == 0)?;
                let id = r.output()?;
                self.insert(id, Kind::Semaphore, None)?;
                self.semaphores.insert(id, semaphore);
                w.created(id);
            }
            172 => {
                let value = self.semaphores.get(&r.u64()?).ok_or(Fatal)?.value()?;
                r.ptr()?;
                w.u32(0);
                w.u64(1);
                w.u64(value);
            }
            174 => {
                r.ptr()?;
                r.header(1000207005)?;
                let sem = self.semaphores.get_mut(&r.u64()?).ok_or(Fatal)?;
                let value = r.u64()?;
                ensure(value > sem.value()?)?;
                *sem = Semaphore::Timeline(value);
                w.u32(0);
            }
            244 => self.reset_fence(r.u64()?)?,
            246 => {
                r.ptr()?;
                r.header(1000384004)?;
                let id = r.u64()?;
                // Only an already-published, context-local resource is importable.
                self.shared.blob(r.u32()?)?;
                let Semaphore::Binary(set) = self.semaphores.get_mut(&id).ok_or(Fatal)? else {
                    return Err(Fatal)
                };
                *set = true;
            }
            _ => return Err(Fatal),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_gpu_exec::soft::{MockIsaBackend, SoftContext};

    #[test]
    fn submit2_rejects_duplicate_binary_wait_and_publishes_only_after_retirement() {
        let mut vk = Vulkan::soft().unwrap();
        vk.insert(1, Kind::Queue, None).unwrap();
        vk.semaphores.insert(2, Semaphore::Binary(true));
        vk.semaphores.insert(3, Semaphore::Timeline(3));
        let request = |waits: u32| {
            let mut r = Writer::default();
            r.u64(1);
            r.u32(1);
            r.u64(1);
            r.chain(1000314004, &[]);
            r.u32(0);
            for (id, value, count) in [(2, 0, waits), (3, 5, 1)] {
                r.u32(count);
                r.u64(count.into());
                for _ in 0..count {
                    r.chain(1000314005, &[]);
                    r.u64(id);
                    r.u64(value);
                    r.u64(0x10000);
                    r.u32(0);
                }
                if id == 2 { r.zeros(12); } // no command buffers
            }
            r.u64(0);
            r
        };
        let mut pending = Pending::None;
        let mut w = Writer::default();
        assert_eq!(vk.wait(206, &mut Reader::new(&request(2).0), &mut w, &mut pending), Err(Fatal));
        assert!(vk.in_flight.is_none() && w.0.is_empty());
        let submit = request(1);
        assert!(!vk.wait(206, &mut Reader::new(&submit.0), &mut w, &mut pending).unwrap());
        assert_eq!(vk.semaphores[&2], Semaphore::Binary(true));
        assert_eq!(vk.semaphores[&3], Semaphore::Timeline(3));
        vk.completion.recv_timeout(Duration::from_millis(800)).unwrap();
        vk.retire().unwrap();
        let mut r = Reader::new(&submit.0);
        assert!(vk.wait(206, &mut r, &mut w, &mut pending).unwrap());
        assert_eq!(r.remaining(), 0);
        assert_eq!(w.0, 0u32.to_le_bytes());
        assert_eq!(vk.semaphores[&2], Semaphore::Binary(false));
        assert_eq!(vk.semaphores[&3], Semaphore::Timeline(5));
    }

    #[test]
    fn lost_worker_marks_only_its_context() {
        let mut soft = SoftContext::new(4096);
        soft.inject_fault(Fault::Timeout);
        let mut failed = Vulkan::start(soft, Arc::new(MockIsaBackend)).unwrap();
        let mut healthy = Vulkan::soft().unwrap();
        let mut submit = Writer::default();
        submit.u64(1);
        submit.u32(0);
        submit.u64(0);
        submit.u64(0);
        for (vk, lost) in [(&mut failed, true), (&mut healthy, false)] {
            vk.insert(1, Kind::Queue, None).unwrap();
            let mut w = Writer::default();
            let mut pending = Pending::None;
            assert!(!vk.wait(18, &mut Reader::new(&submit.0), &mut w, &mut pending).unwrap());
            assert!(w.0.is_empty());
            vk.completion.recv_timeout(Duration::from_millis(800)).unwrap();
            assert_eq!(vk.retire(), if lost { Err(Fatal) } else { Ok(()) });
            if !lost {
                assert!(vk.wait(18, &mut Reader::new(&submit.0), &mut w, &mut pending).unwrap());
            }
            assert_eq!(vk.shared.fatal.load(Ordering::Acquire), lost);
            assert_eq!(w.0.len(), if lost { 0 } else { 4 });
        }
    }

    #[test]
    fn initially_signaled_reset_and_zero_timeout_wait() {
        let mut vk = Vulkan::soft().unwrap();
        vk.insert(1, Kind::Device, None).unwrap();
        let mut request = Writer::default();
        request.u64(1);
        request.u64(1);
        request.chain(8, &[]);
        request.u32(1);
        request.u64(0);
        request.u64(1);
        request.u64(2);
        let mut reply = Writer::default();
        vk.sync(35, &mut Reader::new(&request.0), &mut reply).unwrap();
        request.0.truncate(8);
        request.u32(1);
        request.u64(1);
        request.u64(2);
        request.u32(1);
        request.u64(0);
        for status in [0u32, 2] {
            let mut reply = Writer::default();
            assert!(vk.wait(39, &mut Reader::new(&request.0), &mut reply, &mut Pending::None).unwrap());
            assert_eq!(reply.0, status.to_le_bytes());
            if status == 0 {
                vk.sync(37, &mut Reader::new(&request.0[..28]), &mut Writer::default()).unwrap();
            }
        }
    }

    #[test]
    fn submit_holds_binary_wait_until_all_dependencies_are_ready() {
        let mut vk = Vulkan::soft().unwrap();
        vk.insert(1, Kind::Queue, None).unwrap();
        vk.semaphores.insert(2, Semaphore::Binary(true));
        vk.semaphores.insert(3, Semaphore::Timeline(3));
        let mut request = Writer::default();
        request.u64(1);
        request.u32(1);
        request.u64(1);
        request.chain(4, &[1000207003]);
        request.u32(2);
        request.u64(2);
        request.u64(0);
        request.u64(4);
        request.u32(1);
        request.u64(1);
        request.u64(5);
        request.u32(2);
        request.u64(2);
        request.u64(2);
        request.u64(3);
        request.array(&[1, 1]);
        request.zeros(12); // command buffers
        request.u32(1);
        request.u64(1);
        request.u64(3);
        request.u64(0);
        let mut pending = Pending::None;
        let mut reply = Writer::default();
        assert!(!vk.wait(18, &mut Reader::new(&request.0), &mut reply, &mut pending).unwrap());
        assert_eq!(vk.semaphores.get(&2), Some(&Semaphore::Binary(true)));
        assert_eq!(vk.semaphores.get(&3), Some(&Semaphore::Timeline(3)));
        vk.semaphores.insert(3, Semaphore::Timeline(4));
        assert!(!vk.wait(18, &mut Reader::new(&request.0), &mut reply, &mut pending).unwrap());
        assert_eq!(vk.semaphores.get(&3), Some(&Semaphore::Timeline(4)));
        vk.completion.recv_timeout(Duration::from_millis(800)).unwrap();
        vk.retire().unwrap();
        assert!(vk.wait(18, &mut Reader::new(&request.0), &mut reply, &mut pending).unwrap());
        assert_eq!(reply.0, 0u32.to_le_bytes());
        assert_eq!(vk.semaphores.get(&2), Some(&Semaphore::Binary(false)));
        assert_eq!(vk.semaphores.get(&3), Some(&Semaphore::Timeline(5)));
    }
}
