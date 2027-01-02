//! The self-test of reads outside the store's mutex and of transfers without a copy, on the
//! machine's own SSD, and of its queue per CPU (`dev/nvme.rs` runs it after `store::mount` found the store there).

use super::*;
use crate::store::{self, WriteLog};
use crate::sched;
use makepad_os_core::store::{ExtentEntry, EXTENT_KIND_JIT_CACHE};

type TestResult = Result<(), &'static str>;

pub(super) const TESTS: [(&str, fn() -> TestResult); 6] = [
    ("store_write_log_ok", write_log),
    ("nvme_direct_prps_ok", direct_prps),
    ("nvme_direct_and_copied_transfers_ok", direct_and_copied),
    ("nvme_queue_per_cpu_ok", queue_per_cpu),
    ("store_reads_during_writes_ok", reads_during_writes),
    ("store_pin_outlives_its_key_ok", pin_outlives_key),
];

/// "MKPSNAPT": the extent these tests borrow from the store.
const EXTENT_ID: u64 = 0x4D4B_5053_4E41_5054;
const EXTENT_BLOCKS: usize = 64;
/// The blocks one write replaces and one read takes: the largest cached transfer.
const SPAN: usize = 16;
const SPAN_BYTES: usize = SPAN * STORE_BLOCK_SIZE;
const PAGE: usize = PAGE_SIZE as usize;

fn check(ok: bool, why: &'static str) -> TestResult {
    if ok { Ok(()) } else { Err(why) }
}

fn buffer(len: usize) -> Result<Vec<u8>, &'static str> {
    try_vec(len, 0u8).map_err(|_| "no memory for a test buffer")
}

fn commands(direct: bool) -> u64 {
    COMMANDS[usize::from(direct)].load(Ordering::Relaxed)
}

fn with_extent(test: impl FnOnce(&ExtentEntry) -> TestResult) -> TestResult {
    let extent = store::with(|s| {
        if s.find_extent(EXTENT_ID)?.is_some() {
            s.free_extent(EXTENT_ID)?; // left by a run that was cut short
        }
        s.alloc_extent(EXTENT_ID, (EXTENT_BLOCKS * STORE_BLOCK_SIZE) as u64, false, EXTENT_KIND_JIT_CACHE)
    })
    .map_err(|_| "no extent in the store")?;
    let result = test(&extent);
    store::with(|s| s.free_extent(EXTENT_ID)).map_err(|_| "the extent was not freed")?;
    result
}

/// A read sees exactly the writes that were in progress or came during it.
fn write_log() -> TestResult {
    let log = WriteLog::new();
    let before = log.mark();
    check(log.unchanged(before, 0, u64::MAX), "an empty log shows a write")?;
    log.begin(100, 4);
    check(!log.unchanged(before, 103, 1) && !log.unchanged(before, 96, 5), "a write in progress is not seen")?;
    check(log.unchanged(before, 96, 4) && log.unchanged(before, 104, 1), "a write covers its neighbours")?;
    let during = log.mark();
    log.end();
    check(!log.unchanged(during, 100, 1), "a write that ended during the read is not seen")?;
    check(log.unchanged(log.mark(), 100, 4), "a write that ended before the read is seen")?;
    // Around the ring: the last entries are still told apart, one more is a conflict.
    let mark = log.mark();
    for n in 1..256u64 {
        log.begin(1000 + n, 1);
        log.end();
        check(log.unchanged(mark, 100, 4) && !log.unchanged(mark, 1000 + n, 1), "an entry was lost before the log was full")?;
    }
    log.begin(5000, 1);
    log.end();
    check(!log.unchanged(mark, 100, 4), "a log that lost an entry shows no conflict")?;
    check(log.unchanged(log.mark(), 5000, 1), "a full log does not recover")
}

/// One page, two, and a list; and which buffers are transferred to directly.
fn direct_prps() -> TestResult {
    let list = KDma.alloc(PAGE, false).map_err(|_| "no memory for a PRP list")?;
    let result = (|| {
        const BUS: u64 = 0x12_3456_7000;
        let prps = |len| contiguous_prps(BUS, len, &list).map_err(|_| "PRPs refused");
        check(prps(512)? == (BUS, 0) && prps(PAGE)? == (BUS, 0), "one page is not PRP1 alone")?;
        check(prps(PAGE + 512)? == (BUS, BUS + PAGE_SIZE) && prps(2 * PAGE)? == (BUS, BUS + PAGE_SIZE), "PRP2 is not the second page")?;
        for pages in [3, COMMAND_BYTES / PAGE] {
            list.write(0, &[0; PAGE]);
            check(prps(pages * PAGE)? == (BUS, list.bus()), "PRP2 is not the list")?;
            check((1..pages).all(|n| list.r64((n - 1) * 8) == BUS + (n * PAGE) as u64), "a list entry names another page")?;
            check(list.r64((pages - 1) * 8) == 0, "the list has an entry too many")?;
        }
        check(contiguous_prps(BUS, COMMAND_BYTES + 1, &list).is_err(), "a command above the limit was built")?;
        check(contiguous_prps(BUS + 1, PAGE, &list).is_err() && contiguous_prps(BUS, 0, &list).is_err(), "an unaligned or empty transfer was built")?;

        let heap = buffer(SPAN_BYTES)?;
        let at = heap.as_ptr();
        check(direct_bus(at, SPAN_BYTES).is_some_and(|bus| mm::phys_to_virt(bus).cast_const() == at), "a 64 KiB heap block is not used directly")?;
        check(direct_bus(at.wrapping_add(8), PAGE).is_none(), "an unaligned buffer is used directly")?;
        let paged = buffer(2 * COMMAND_BYTES)?;
        check(direct_bus(paged.as_ptr(), paged.len()).is_none(), "a demand-paged buffer is used directly")?;
        let end = mm::phys_to_virt(mm::hhdm_limit()).cast_const();
        check(direct_bus(end.wrapping_sub(PAGE), 2 * PAGE).is_none(), "a buffer past the direct map is used directly")
    })();
    KDma.free(list);
    result
}

/// The same bytes through both paths, in both directions.
fn direct_and_copied() -> TestResult {
    with_extent(|extent| {
        let mut disk = PartitionBlk::Store;
        for blocks in [1, 2, 3, SPAN] {
            let len = blocks * STORE_BLOCK_SIZE;
            for (write_at, read_at) in [(0, 0), (0, 24), (24, 0), (24, 24)] {
                let mut out = buffer(len + 24)?;
                for (n, byte) in out.iter_mut().enumerate() {
                    *byte = (n * 31 + (n >> 8) * 7 + blocks + write_at + read_at) as u8;
                }
                let mut back = buffer(len + 24)?;
                let aligned = |buf: &[u8], at: usize| direct_bus(buf[at..].as_ptr(), len).is_some();
                let expected = u64::from(aligned(&out, write_at)) + u64::from(aligned(&back, read_at));
                let (direct, copied) = (commands(true), commands(false));
                disk.write_blocks(extent.start_block, &out[write_at..write_at + len]).map_err(|_| "a write failed")?;
                disk.read_blocks(extent.start_block, &mut back[read_at..read_at + len]).map_err(|_| "a read failed")?;
                check(out[write_at..write_at + len] == back[read_at..read_at + len], "the bytes read are not those written")?;
                check(back[..read_at].iter().chain(&back[read_at + len..]).all(|&b| b == 0), "a read wrote outside its buffer")?;
                // Other threads may use the disk meanwhile: at least these commands were sent.
                check(commands(true) >= direct + expected && commands(false) >= copied + 2 - expected, "a transfer took the other path")?;
                check(blocks == SPAN || write_at + read_at != 0 || expected == 2, "whole pages of the heap were copied")?;
            }
        }
        store::with(|s| { s.device().invalidate_all(); Ok(()) }).map_err(|_| "the cache was not dropped")
    })
}

/// Writes a span of its own from its CPU and reads it back until `STOP`, and `ROUNDS` times at
/// least. With `RESETS` a transfer may fail; one that says it worked has to have worked.
fn cpu_worker(arg: usize) {
    // All of them start together.
    DONE.fetch_add(1, Ordering::AcqRel);
    while DONE.load(Ordering::Acquire) < EXPECTED.load(Ordering::Acquire) {
        sched::yield_now();
    }
    let (cpu, blocks) = (arg & 0xFF, arg >> 8);
    let start = START.load(Ordering::Acquire) + (cpu * blocks) as u64;
    let mut disk = PartitionBlk::Store;
    let len = blocks * STORE_BLOCK_SIZE;
    // Both paths: pages of the heap, and a buffer that has to be copied.
    let ok = try_vec(len, 0u8).is_ok_and(|mut whole| try_vec(len + 8, 0u8).is_ok_and(|mut shifted| {
        let mut round = 0;
        while round < ROUNDS || !STOP.load(Ordering::Acquire) {
            let value = |at: usize| (at / STORE_BLOCK_SIZE + at + cpu * 41 + round * 7) as u8;
            let (out, back) = if round % 2 == 0 { (&mut whole[..], &mut shifted[8..]) } else { (&mut shifted[8..], &mut whole[..]) };
            out.iter_mut().enumerate().for_each(|(at, b)| *b = value(at));
            back.fill(0);
            match disk.write_blocks(start, out).and_then(|()| disk.read_blocks(start, back)) {
                Ok(()) if out != back => return false,
                Err(_) if !RESETS.load(Ordering::Acquire) => return false,
                _ => {}
            }
            round += 1;
        }
        true
    }));
    FAILED.fetch_add(u32::from(!ok), Ordering::AcqRel);
}

/// One read from the CPU it is pinned to.
fn cpu_reader(_: usize) {
    let ok = buffer(PAGE).is_ok_and(|mut buf| PartitionBlk::Store.read_blocks(START.load(Ordering::Acquire), &mut buf).is_ok());
    FAILED.fetch_add(u32::from(!ok), Ordering::AcqRel);
    DONE.store(1, Ordering::Release);
    futex_wake(&DONE, 1);
}

const ROUNDS: usize = 100;
/// Never woken: for a sleep.
static PAUSE: AtomicU32 = AtomicU32::new(0);
static EXPECTED: AtomicU32 = AtomicU32::new(0);
static RESETS: AtomicBool = AtomicBool::new(false);

/// Every CPU uses the queue that is its own, all at the same time; one queue does not wait for
/// another's lock or for the controllers'; and a reset takes all of them and gives them back.
fn queue_per_cpu() -> TestResult {
    let disk = selected().map_err(|_| "no store partition")?;
    let queues = disk.running.load(Ordering::Acquire);
    let cpus: Vec<u32> = (0..percpu::cpu_count()).filter(|&cpu| sched::thread_cores() & 1 << cpu != 0).collect();
    let live = || disk.queues.iter().take(queues).all(|queue| queue.state.lock().pair.as_ref().is_some_and(|queue| queue.is_live()));
    check(queues == disk.queues.len() && live(), "a queue is missing after boot")?;
    with_extent(|extent| {
        START.store(extent.start_block, Ordering::Release);
        FAILED.store(0, Ordering::Release);

        // Every CPU at once; `during` runs meanwhile.
        let everywhere = |during: &dyn Fn() -> TestResult| -> TestResult {
            let blocks = EXTENT_BLOCKS / percpu::cpu_count() as usize;
            STOP.store(false, Ordering::Release);
            DONE.store(0, Ordering::Release);
            EXPECTED.store(cpus.len() as u32, Ordering::Release);
            let workers: Vec<_> = cpus.iter().map(|&cpu| sched::spawn(cpu_worker, cpu as usize | blocks << 8, Some(cpu))).collect();
            let missing = workers.iter().filter(|worker| worker.is_none()).count();
            EXPECTED.fetch_sub(missing as u32, Ordering::AcqRel); // the others do not wait for them
            let result = during();
            STOP.store(true, Ordering::Release);
            workers.into_iter().flatten().for_each(|worker| worker.join());
            result?;
            check(missing == 0, "a worker did not start on its CPU")?;
            check(FAILED.load(Ordering::Acquire) == 0, "a transfer failed or read other bytes than it wrote")
        };
        let sent = |queue: usize| disk.queues[queue].sent.load(Ordering::Relaxed);
        let before: Vec<u64> = (0..queues).map(sent).collect();
        everywhere(&|| Ok(()))?;
        for queue in 0..queues {
            let users = cpus.iter().filter(|&&cpu| nvme::queue_of_cpu(cpu, queues) == queue).count();
            check(sent(queue) - before[queue] >= (users * 2 * ROUNDS) as u64, "a CPU used another CPU's queue")?;
        }
        kprintln!("[nvme] self-test: {} CPUs at once on {} queues", cpus.len(), queues);

        // Another CPU reads while this thread holds the first queue, then the controllers.
        if let Some(&cpu) = cpus.iter().find(|&&cpu| nvme::queue_of_cpu(cpu, queues) != 0) {
            let read = || {
                DONE.store(0, Ordering::Release);
                let reader = sched::spawn(cpu_reader, 0, Some(cpu));
                for _ in 0..500 {
                    if reader.is_none() || DONE.load(Ordering::Acquire) != 0 { break; }
                    futex_wait(&DONE, 0, Some(nvme::POLL_NS));
                }
                (reader, DONE.load(Ordering::Acquire) != 0)
            };
            let finish = |(reader, finished): (Option<sched::JoinHandle>, bool)| {
                reader.ok_or("a reader thread did not start")?.join();
                check(finished, "a read waited for a lock that is not its queue's")
            };
            let held = disk.queues[0].state.lock();
            let reader = read();
            drop(held);
            finish(reader)?;
            let held = NVME.lock();
            let reader = read();
            drop(held);
            finish(reader)?;
            check(FAILED.load(Ordering::Acquire) == 0, "a read failed")?;
        }

        // Resets under load: transfers fail or work, none hangs, and all queues come back.
        RESETS.store(true, Ordering::Release);
        let result = everywhere(&|| {
            for _ in 0..8 {
                futex_wait(&PAUSE, 0, Some(nvme::POLL_NS / 2));
                let mut guard = NVME.lock();
                let c = guard.as_mut().and_then(|ctrls| ctrls.get_mut(disk.part.ctrl)).ok_or("no controller")?;
                disk.recover(c);
            }
            Ok(())
        });
        RESETS.store(false, Ordering::Release);
        result?;
        check(disk.running.load(Ordering::Acquire) == queues && live(), "a queue did not come back from a reset")?;
        everywhere(&|| Ok(()))
    })?;
    store::with(|s| { s.device().invalidate_all(); Ok(()) }).map_err(|_| "the cache was not dropped")
}

static START: AtomicU64 = AtomicU64::new(0);
static STOP: AtomicBool = AtomicBool::new(false);
static DONE: AtomicU32 = AtomicU32::new(0);
static FAILED: AtomicU32 = AtomicU32::new(0);

/// Reads one span at a time until `STOP`; every write filled a whole span with one value, never
/// lower than the one before.
fn span_reader(id: usize) {
    let start = START.load(Ordering::Acquire);
    let mut last = [0u8; EXTENT_BLOCKS / SPAN];
    let ok = try_vec(SPAN_BYTES, 0u8).is_ok_and(|mut buf| {
        let mut span = id % last.len();
        loop {
            if store::read_blocks(start + (span * SPAN) as u64, &mut buf).is_err() || buf.iter().any(|&b| b != buf[0]) || buf[0] < last[span] {
                return false;
            }
            last[span] = buf[0];
            if STOP.load(Ordering::Acquire) {
                return true;
            }
            span = (span + 1) % last.len();
        }
    });
    FAILED.fetch_add(u32::from(!ok), Ordering::AcqRel);
}

/// One read the cache does not hold, one that it does and one that goes around it.
fn single_reader(_: usize) {
    let start = START.load(Ordering::Acquire);
    let ok = try_vec(2 * SPAN_BYTES, 0u8).is_ok_and(|mut buf| {
        store::read_blocks(start, &mut buf[..SPAN_BYTES]).is_ok() && store::read_blocks(start, &mut buf[..SPAN_BYTES]).is_ok()
            && store::read_blocks(start, &mut buf).is_ok()
    });
    FAILED.fetch_add(u32::from(!ok), Ordering::AcqRel);
    DONE.store(1, Ordering::Release);
    futex_wake(&DONE, 1);
}

fn reads_during_writes() -> TestResult {
    const READERS: usize = 6;
    with_extent(|extent| {
        START.store(extent.start_block, Ordering::Release);
        FAILED.store(0, Ordering::Release);
        DONE.store(0, Ordering::Release);
        STOP.store(false, Ordering::Release);
        let mut data = buffer(EXTENT_BLOCKS * STORE_BLOCK_SIZE)?;
        store::with(|s| s.write_extent(extent, 0, &data)).map_err(|_| "a write failed")?;

        // A reader finishes while a transaction holds the store.
        let reader = store::with(|s| {
            s.device().invalidate_all();
            let reader = sched::spawn(single_reader, 0, None);
            for _ in 0..500 {
                if reader.is_none() || DONE.load(Ordering::Acquire) != 0 { break; }
                futex_wait(&DONE, 0, Some(nvme::POLL_NS));
            }
            Ok((reader, DONE.load(Ordering::Acquire) != 0))
        });
        let (reader, finished) = reader.map_err(|_| "the store went away")?;
        reader.ok_or("a reader thread did not start")?.join();
        check(finished, "a read waited for a transaction")?;
        check(FAILED.load(Ordering::Acquire) == 0, "a read during a transaction failed")?;

        let mut readers = [const { None }; READERS];
        for (id, reader) in readers.iter_mut().enumerate() {
            *reader = sched::spawn(span_reader, id, None);
        }
        let started = readers.iter().flatten().count();
        let wrote = (1..=200u8).try_for_each(|version| {
            let span = usize::from(version) * 7 % (EXTENT_BLOCKS / SPAN);
            data[..SPAN_BYTES].fill(version);
            store::with(|s| {
                if version % 50 == 0 { s.device().invalidate_all(); }
                s.write_extent(extent, (span * SPAN) as u64, &data[..SPAN_BYTES])
            })
        });
        STOP.store(true, Ordering::Release);
        readers.into_iter().flatten().for_each(|reader| reader.join());
        wrote.map_err(|_| "a write failed")?;
        check(started == READERS, "a reader thread did not start")?;
        check(FAILED.load(Ordering::Acquire) == 0, "a read mixed two writes, went back to an older one or failed")?;

        // What the cache kept is what the disk holds.
        let mut cached = buffer(SPAN_BYTES)?;
        for at in (0..EXTENT_BLOCKS as u64).step_by(SPAN) {
            store::read_blocks(extent.start_block + at, &mut cached).map_err(|_| "a read failed")?;
            PartitionBlk::Store.read_blocks(extent.start_block + at, &mut data[..SPAN_BYTES]).map_err(|_| "a read failed")?;
            check(cached == data[..SPAN_BYTES], "the cache kept a block a write replaced")?;
        }
        Ok(())
    })
}

/// A pinned version keeps its bytes, cached or not, while its key is replaced and deleted.
fn pin_outlives_key() -> TestResult {
    const KEY: &[u8] = b"/selftest/snapshot_pin";
    const LEN: usize = 5 * STORE_BLOCK_SIZE + 9;
    let mut value = buffer(LEN)?;
    value.iter_mut().zip(0usize..).for_each(|(b, n)| *b = (n * 13 + (n >> 7)) as u8);
    let mount = store::mount_seq();
    let (snap, handle) = store::with(|s| {
        s.put_kv(KEY, &value)?;
        let snap = s.snapshot_kv(KEY)?;
        Ok((snap, store::pins().lock().open(snap, mount, KEY).ok_or(HalError::OutOfMemory)?))
    })
    .map_err(|_| "the value was not written and pinned")?;
    let unchanged = |drop_cache: bool| -> TestResult {
        if drop_cache {
            store::with(|s| { s.device().invalidate_all(); Ok(()) }).map_err(|_| "the cache was not dropped")?;
        }
        let mut buf = buffer(2 * STORE_BLOCK_SIZE)?;
        let mut extent = store::kv_extent(&snap, mount).map_err(|_| "the pinned value was not found")?;
        let mut at = 0;
        while at < LEN {
            let got = extent.read_at(at as u64, &mut buf).map_err(|_| "a pinned read failed")?;
            check(!got.is_empty() && value[at..].starts_with(&buf[got.clone()]), "a pinned value changed")?;
            at += got.len();
        }
        check(extent.read_at(LEN as u64, &mut buf) == Ok(0..0), "a pinned value has bytes past its end")
    };
    let result = (|| {
        unchanged(false)?;
        for round in 0..16u8 {
            store::with(|s| s.put_kv(KEY, &[round; LEN])).map_err(|_| "the key was not replaced")?;
            unchanged(round % 4 == 0)?;
        }
        store::with(|s| s.delete_kv(KEY)).map_err(|_| "the key was not deleted")?;
        unchanged(true)?;
        check(store::kv_extent(&snap, mount + 1).is_err(), "another mount's pin was read")
    })();
    store::pins().lock().close(handle);
    result
}
