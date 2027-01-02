use super::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

fn fp(value: &u32) -> Fingerprint {
    Fingerprint::from_bytes(&value.to_le_bytes())
}

fn value_fp(value: &u64) -> Fingerprint {
    Fingerprint::from_bytes(&value.to_le_bytes())
}

fn no_force(query: QueryId) -> Result<(), QueryError> {
    Err(QueryError::MissingQuery(query))
}

struct Cx {
    engine: QueryEngine,
    values: [u64; 16],
    leaf: QueryTable<u32, u64>,
    sum: QueryTable<u32, u64>,
    leaf_runs: [AtomicUsize; 16],
    sum_runs: [AtomicUsize; 6],
}

impl Cx {
    fn new() -> Self {
        let mut cx = Self {
            engine: QueryEngine::new(),
            values: [10; 16],
            leaf: QueryTable::new(1, fp, value_fp),
            sum: QueryTable::new(2, fp, value_fp),
            leaf_runs: std::array::from_fn(|_| AtomicUsize::new(0)),
            sum_runs: std::array::from_fn(|_| AtomicUsize::new(0)),
        };
        for key in 0..16 {
            cx.engine.register_input(0, key, fp(&key)).unwrap();
            cx.engine.set_input(0, key, value_fp(&10)).unwrap();
        }
        cx
    }

    fn edit(&mut self, key: u32, value: u64) {
        self.values[key as usize] = value;
        self.engine.set_input(0, key, value_fp(&value)).unwrap();
    }

    fn input(&self, key: u32) -> Result<u64, QueryError> {
        self.engine.input(0, key)?;
        Ok(self.values[key as usize])
    }

    fn leaf(&self, key: u32) -> Result<u64, QueryError> {
        self.leaf.get(
            &self.engine,
            key,
            &mut |key| {
                self.leaf_runs[key as usize].fetch_add(1, Ordering::Relaxed);
                Ok(self.input(key)? / 10)
            },
            &|query| self.force(query),
        )
    }

    fn sum(&self, key: u32) -> Result<u64, QueryError> {
        self.sum.get(
            &self.engine,
            key,
            &mut |key| {
                self.sum_runs[key as usize].fetch_add(1, Ordering::Relaxed);
                match key {
                    0 => Ok(self.leaf(0)? * 2),
                    1 => {
                        let mut value = 0;
                        self.engine.with_anon_task(&mut || {
                            value += self.leaf(0)?;
                            self.engine.with_anon_task(&mut || {
                                value += self.leaf(1)?;
                                value += self.leaf(0)?;
                                Ok(())
                            }).0
                        }).0?;
                        Ok(value)
                    }
                    2 => Ok(self.sum(0)? + self.sum(1)?),
                    3 => {
                        if self.input(2)? % 2 == 0 {
                            self.leaf(0)
                        } else {
                            self.leaf(1)
                        }
                    }
                    4 => {
                        let mut value = 0;
                        for i in 0..10 {
                            value += self.leaf(i)?;
                        }
                        // Repeat reads to exercise deduplication.
                        for i in 0..10 {
                            value += self.leaf(i)?;
                        }
                        Ok(value)
                    }
                    5 => Ok(self.input(2)? + self.sum(0)?),
                    _ => unreachable!(),
                }
            },
            &|query| self.force(query),
        )
    }

    fn force(&self, query: QueryId) -> Result<(), QueryError> {
        match query.kind {
            1 => {
                self.leaf(self.leaf.key(query.key).unwrap())?;
            }
            2 => {
                self.sum(self.sum.key(query.key).unwrap())?;
            }
            _ => return Err(QueryError::MissingQuery(query)),
        }
        Ok(())
    }

    fn count(&self, kind: u16, key: usize) -> usize {
        match kind {
            1 => self.leaf_runs[key].load(Ordering::Relaxed),
            2 => self.sum_runs[key].load(Ordering::Relaxed),
            _ => unreachable!(),
        }
    }
}

// Intended concrete-query shape: plain functions plus one static table per kind.
static TOY_DOUBLE: QueryTable<u32, u64> = QueryTable::new(20, fp, value_fp);
static TOY_PLUS_ONE: QueryTable<u32, u64> = QueryTable::new(21, fp, value_fp);

fn toy_double(engine: &QueryEngine, key: u32) -> Result<u64, QueryError> {
    TOY_DOUBLE.get(engine, key, &mut |key| Ok(key as u64 * 2), &|query| toy_force(engine, query))
}

fn toy_plus_one(engine: &QueryEngine, key: u32) -> Result<u64, QueryError> {
    TOY_PLUS_ONE.get(engine, key, &mut |key| Ok(toy_double(engine, key)? + 1), &|query| toy_force(engine, query))
}

fn toy_force(engine: &QueryEngine, query: QueryId) -> Result<(), QueryError> {
    match query.kind {
        20 => {
            toy_double(engine, TOY_DOUBLE.key(query.key).unwrap())?;
        }
        21 => {
            toy_plus_one(engine, TOY_PLUS_ONE.key(query.key).unwrap())?;
        }
        _ => return Err(QueryError::MissingQuery(query)),
    }
    Ok(())
}

#[test]
fn static_toy_queries() {
    let engine = QueryEngine::new();
    assert_eq!(toy_plus_one(&engine, 10), Ok(21));
    assert_eq!(engine.dependencies(TOY_PLUS_ONE.query_id(&10).unwrap()), vec![TOY_DOUBLE.query_id(&10).unwrap()]);
}

#[test]
fn growing_query_indices_preserve_identities_and_fingerprints() {
    let mut engine = QueryEngine::new();
    for key in 0..1024u32 {
        engine.register_input(1, key, fp(&key)).unwrap();
        engine.set_input(1, key, fp(&(key % 37))).unwrap();
    }
    for key in (0..1024u32).rev() {
        let query = QueryId { kind: 1, key };
        assert_eq!(engine.dep_node(query).unwrap().key_fingerprint, fp(&key));
        assert_eq!(engine.input(1, key), Ok(fp(&(key % 37))));
    }
    let duplicate = QueryId { kind: 1, key: 1024 };
    assert_eq!(engine.register_input(1, duplicate.key, fp(&1)), Err(QueryError::IdentityConflict(duplicate)));
}

#[test]
fn memoization_and_stable_identity() {
    let cx = Cx::new();
    for _ in 0..20 {
        assert_eq!(cx.sum(0), Ok(2));
    }
    assert_eq!(cx.count(1, 0), 1);
    assert_eq!(cx.count(2, 0), 1);
    let query = cx.leaf.query_id(&0).unwrap();
    assert_eq!(cx.engine.dep_node(query), Some(DepNode { kind: DepKind(1), key_fingerprint: fp(&0) }));
    assert_eq!(fp(&123).0, crate::sip::hash_bytes(&123u32.to_le_bytes()));
    // Interning order and engine-local indices do not enter the stable identity.
    let other = Cx::new();
    other.leaf(1).unwrap();
    other.leaf(0).unwrap();
    assert_eq!(cx.engine.dep_node(query), other.engine.dep_node(other.leaf.query_id(&0).unwrap()));
}

fn assert_anonymous_sum_edges(cx: &Cx) {
    let state = cx.engine.state.lock().unwrap();
    let graph = &state.graph;
    let root = graph.find(cx.sum.query_id(&1).unwrap()).unwrap();
    let edges = graph.reads(root);
    assert_eq!(edges.len(), 1);
    let outer = DepNodeIndex(edges[0]);
    assert_eq!(graph.query(outer), None);
    let reads = graph.reads(outer);
    assert_eq!(reads.len(), 2);
    assert_eq!(graph.query(DepNodeIndex(reads[0])), cx.leaf.query_id(&0));
    let inner = DepNodeIndex(reads[1]);
    assert_eq!(graph.query(inner), None);
    let reads: Vec<_> = graph.reads(inner).iter().map(|&i| graph.query(DepNodeIndex(i)).unwrap()).collect();
    assert_eq!(reads, vec![cx.leaf.query_id(&1).unwrap(), cx.leaf.query_id(&0).unwrap()]);
}

#[test]
fn anonymous_cached_read_invalidates_and_preserves_early_cutoff() {
    let mut cx = Cx::new();
    let (value, node) = cx.engine.with_anon_task(&mut || Ok::<_, QueryError>(cx.leaf(0)? + cx.leaf(1)?));
    assert_eq!(value, Ok(2));
    let table = QueryTable::new(3, fp, value_fp);
    let runs = AtomicUsize::new(0);
    let get = |cx: &Cx| table.get(&cx.engine, 0, &mut |_| {
        runs.fetch_add(1, Ordering::Relaxed);
        cx.engine.read_index(node);
        Ok(cx.leaf(0)? + cx.leaf(1)?)
    }, &|id| cx.force(id));
    assert_eq!(get(&cx), Ok(2));
    cx.edit(0, 11);
    assert_eq!(get(&cx), Ok(2));
    assert_eq!(runs.load(Ordering::Relaxed), 1);
    cx.edit(1, 20);
    assert_eq!(get(&cx), Ok(3));
    assert_eq!(runs.load(Ordering::Relaxed), 2);
    assert_eq!(cx.sum(1), Ok(4));
    cx.edit(0, 30);
    assert_eq!(cx.sum(1), Ok(8));
}

#[test]
fn anon_index_64_shards_concurrent_dedup_and_cache_padding() {
    let cx = Cx::new();
    let engine = &cx.engine;
    let inputs: Vec<_> = (0..16).map(|key| {
        engine.with_anon_task(&mut || engine.input(0, key).unwrap()).1.0
    }).collect();
    assert!(engine.anon_index.get().is_none(), "single reads allocated the index");
    let before = engine.state.lock().unwrap().graph.nodes.len();
    let mut cases = vec![inputs[..2].to_vec(), inputs[..4].to_vec(), inputs[..12].to_vec()];

    // Select two distinct three-read sequences per shard. Every worker also
    // races the same hot inline and spilled sequences at the start of its run.
    let mut counts = [0; dep_graph::ANON_SHARDS];
    for &a in &inputs {
        for &b in &inputs {
            if a == b { continue; }
            for &c in &inputs {
                if c == a || c == b { continue; }
                let reads = [a, b, c];
                let (_, hash) = dep_graph::anon_fingerprint(engine.revision(), &reads);
                let (shard, _) = AnonIndex::shard_and_bucket(hash);
                if counts[shard] < 2 {
                    cases.push(reads.to_vec());
                    counts[shard] += 1;
                }
            }
        }
    }
    assert_eq!(counts, [2; 64], "every shard must receive two distinct sets");
    let start = Barrier::new(16);
    let indices = thread::scope(|scope| {
        let workers: Vec<_> = (0..16).map(|_| scope.spawn(|| {
            start.wait();
            cases.iter().map(|reads| engine.with_anon_task(&mut || {
                for &read in reads { engine.read_index(DepNodeIndex(read)); }
            }).1).collect::<Vec<_>>()
        })).collect();
        let mut results = workers.into_iter().map(|worker| worker.join().unwrap());
        let first = results.next().unwrap();
        for other in results {
            assert_eq!(other, first, "workers disagreed on an ordered read set");
        }
        first
    });

    let anon = engine.anon_index.get().unwrap();
    assert_eq!(anon.shard_alignment(), std::mem::align_of::<crate::CachePadded<u8>>());
    assert_eq!(anon.mem_stats().0, cases.len());
    let state = engine.state.lock().unwrap();
    assert_eq!(state.graph.nodes.len() - before, cases.len(), "one graph node per distinct set");
    for (index, reads) in indices.into_iter().zip(&cases) {
        assert_eq!(state.graph.reads(index), reads.as_slice(), "wrong edges for {index:?}");
    }
}

#[test]
fn anon_index_revision_clear_preserves_empty_anon_and_skipped_revision_green_validation() {
    let mut engine = QueryEngine::new();
    engine.register_input(0, 0, fp(&0)).unwrap();
    let empty = engine.with_anon_task(&mut || ()).1;
    assert!(engine.anon_index.get().is_none(), "empty reads allocated the index");
    assert!(engine.mem_lines().iter().any(|(name, bytes)| name.starts_with("query graph anon (0)") && *bytes == 0));

    // Constant leaf queries have real graph nodes in revision 1, before the first input edit.
    let leaf = QueryTable::new(1, fp, value_fp);
    let pair = |engine: &QueryEngine| engine.with_anon_task(&mut || {
        let mut sum = 0;
        for key in [1, 2] {
            sum += leaf.get(engine, key, &mut |k| Ok(u64::from(k)), &no_force).unwrap();
        }
        sum
    });
    let (sum, original) = pair(&engine);
    let cached = QueryTable::new(2, fp, value_fp);
    assert_eq!(cached.get(&engine, 0, &mut |_| {
        engine.read_index(original);
        Ok(sum)
    }, &no_force), Ok(3));
    let query = cached.query_id(&0).unwrap();
    assert_eq!(engine.revision(), 1);
    engine.set_input(0, 0, value_fp(&1)).unwrap();
    assert_eq!(engine.anon_index.get().unwrap().mem_stats().0, 0, "obsolete entries survived the edit");
    engine.set_input(0, 0, value_fp(&2)).unwrap();
    assert_eq!(engine.revision(), 3);
    assert_eq!(engine.with_anon_task(&mut || ()).1, empty);
    let (_, fresh) = pair(&engine);
    assert_ne!(fresh, original, "multi-read nodes are revision scoped");
    engine.set_input(0, 0, value_fp(&2)).unwrap();
    assert_eq!(pair(&engine).1, fresh, "equal input cleared the index");
    assert_eq!(engine.color(query), DepNodeColor::Unknown);
    assert_eq!(cached.get(&engine, 0, &mut |_| panic!("green provider reran"), &no_force), Ok(3));
    assert_eq!(engine.color(query), DepNodeColor::Green);
    let state = engine.state.lock().unwrap();
    assert_eq!(state.graph.reads(state.graph.find(query).unwrap()), &[original.0]);
    assert_eq!(state.graph.revision(original, false), 3, "the old anon was validated");
    assert_eq!(state.graph.revision(original, true), 1, "validation preserved the change revision");
}

#[test]
fn anon_index_mem_lines_does_not_deadlock_under_contention() {
    let cx = Arc::new(Cx::new());
    let start = Arc::new(Barrier::new(9));
    let (done, completed) = mpsc::channel();
    let mut threads = Vec::new();
    for worker in 0..9 {
        let cx = Arc::clone(&cx);
        let start = Arc::clone(&start);
        let done = done.clone();
        threads.push(thread::spawn(move || {
            start.wait();
            if worker == 8 {
                for _ in 0..64 { cx.engine.mem_lines(); }
            } else {
                for offset in 0..16 {
                    for width in 2..=8 {
                        cx.engine.with_anon_task(&mut || {
                            for i in 0..width {
                                cx.engine.input(0, (worker + offset + i) % 16).unwrap();
                            }
                        });
                    }
                }
            }
            done.send(()).unwrap();
        }));
    }
    drop(done);
    for _ in &threads {
        completed.recv_timeout(Duration::from_secs(5)).expect("anon interning or memory reporting stalled");
    }
    for worker in threads { worker.join().unwrap(); }
    assert!(cx.engine.mem_lines().iter().any(|(name, bytes)| name.starts_with("query graph anon (112)") && *bytes > 0));
}

#[test]
fn cached_reads_and_anonymous_tasks_record_ordered_edges() {
    let cx = Cx::new();
    cx.leaf(0).unwrap();
    cx.leaf(1).unwrap();
    assert_eq!(cx.sum(1), Ok(3));
    assert_anonymous_sum_edges(&cx);
    assert_eq!(cx.engine.dependencies(cx.leaf.query_id(&0).unwrap()), vec![QueryId { kind: 0, key: 0 }]);
    cx.sum(4).unwrap();
    let mut expected = Vec::new();
    for key in 0..10 {
        expected.push(cx.leaf.query_id(&key).unwrap());
    }
    assert_eq!(cx.engine.dependencies(cx.sum.query_id(&4).unwrap()), expected);
}

#[test]
fn non_incremental_queries_memoize_within_a_revision_only() {
    let mut cx = Cx::new();
    assert_eq!(cx.sum(0), Ok(2));
    cx.engine.disable_incremental();
    for _ in 0..2 {
        assert_eq!(cx.sum(2), Ok(5));
    }
    assert_eq!(cx.sum_runs[1].load(Ordering::Relaxed), 1);
    assert!(cx.engine.dependencies(cx.sum.query_id(&1).unwrap()).is_empty());
    cx.edit(0, 20);
    assert_eq!(cx.sum(2), Ok(9));
    assert_eq!(cx.sum_runs[1].load(Ordering::Relaxed), 2);
}

#[test]
fn offline_compaction_rebuilds_key_indices_and_preserves_prior_graph_ids() {
    let mut engine = QueryEngine::new();
    let mut table = QueryTable::new(1, fp, value_fp);
    let read = |key| Ok(u64::from(key));
    assert_eq!(table.get(&engine, 0, &mut |k| read(k), &no_force), Ok(0));
    let prior = table.query_id(&0).unwrap();
    engine.disable_incremental();
    for key in 1..2048 {
        assert_eq!(table.get(&engine, key, &mut |k| read(k), &no_force), read(key));
    }
    let before = table.mem_stats(&|_, _| 0);
    assert_eq!(table.compact_between_waves(&mut engine, &|k, _| k % 8 == 1), 1792);
    assert!(table.mem_stats(&|_, _| 0).1 < before.1);
    assert_eq!(table.query_id(&0), Some(prior));
    assert_eq!(engine.color(prior), DepNodeColor::Unknown);
    for key in 0..2048 {
        assert_eq!(table.peek(&engine, &key), (key % 8 == 1).then_some(u64::from(key)));
        assert_eq!(table.get(&engine, key, &mut |k| read(k), &no_force), read(key));
        assert_eq!(table.key(table.query_id(&key).unwrap().key), Some(key));
    }
}

#[test]
fn offline_retirement_recomputes_inside_one_query_job() {
    let mut cx = Cx::new();
    cx.engine.disable_incremental();
    assert_eq!(cx.sum(1), Ok(3));
    assert_eq!(cx.sum.retire_between_waves(&mut cx.engine, &|_, _| false), 1);
    let id = cx.sum.query_id(&1).unwrap();
    assert_eq!(cx.engine.color(id), DepNodeColor::Unknown);
    assert_eq!(cx.sum.peek(&cx.engine, &1), None);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| assert_eq!(cx.sum(1), Ok(3)));
        }
    });
    assert_eq!(cx.count(2, 1), 2);
}

#[test]
fn edits_reexecute_dependents_and_same_input_is_noop() {
    let mut cx = Cx::new();
    assert_eq!(cx.sum(0), Ok(2));
    let revision = cx.engine.revision();
    cx.edit(0, 10);
    assert_eq!(cx.engine.revision(), revision);
    cx.edit(0, 20);
    assert_eq!(cx.engine.color(cx.sum.query_id(&0).unwrap()), DepNodeColor::Unknown);
    assert_eq!(cx.sum(0), Ok(4));
    assert_eq!(cx.count(1, 0), 2);
    assert_eq!(cx.count(2, 0), 2);
    assert_eq!(cx.engine.color(cx.sum.query_id(&0).unwrap()), DepNodeColor::Red);
    assert_eq!(cx.sum(0), Ok(4));
    assert_eq!(cx.count(2, 0), 2);
}

#[test]
fn early_cutoff_and_validation_do_not_add_transitive_edges() {
    let mut cx = Cx::new();
    assert_eq!(cx.sum(0), Ok(2));
    cx.edit(0, 11);
    assert_eq!(cx.sum(0), Ok(2));
    assert_eq!(cx.count(1, 0), 2);
    assert_eq!(cx.count(2, 0), 1);
    assert_eq!(cx.engine.color(cx.leaf.query_id(&0).unwrap()), DepNodeColor::Green);
    assert_eq!(cx.engine.color(cx.sum.query_id(&0).unwrap()), DepNodeColor::Green);
    assert_eq!(cx.engine.dependencies(cx.sum.query_id(&0).unwrap()), vec![cx.leaf.query_id(&0).unwrap()]);
    cx.edit(0, 12);
    assert_eq!(cx.sum(5), Ok(12));
    assert_eq!(cx.engine.dependencies(cx.sum.query_id(&5).unwrap()), vec![QueryId { kind: 0, key: 2 }, cx.sum.query_id(&0).unwrap()]);
}

#[test]
fn diamond_computes_shared_dependency_once_per_revision() {
    let mut cx = Cx::new();
    assert_eq!(cx.sum(2), Ok(5));
    cx.edit(0, 20);
    assert_eq!(cx.sum(2), Ok(9));
    assert_eq!(cx.count(1, 0), 2);
    assert_eq!(cx.count(1, 1), 1);
    for key in 0..3 {
        assert_eq!(cx.count(2, key), 2);
    }
    cx.edit(0, 21);
    assert_eq!(cx.sum(2), Ok(9));
    assert_eq!(cx.count(1, 0), 3);
    for key in 0..3 {
        assert_eq!(cx.count(2, key), 2);
    }
}

#[test]
fn skipped_revisions_still_notice_earlier_changes() {
    let mut cx = Cx::new();
    assert_eq!(cx.sum(0), Ok(2));
    cx.edit(0, 20);
    assert_eq!(cx.leaf(0), Ok(2));
    cx.edit(15, 30);
    assert_eq!(cx.sum(0), Ok(4));
    assert_eq!(cx.count(2, 0), 2);
    cx.edit(0, 30);
    cx.edit(15, 40);
    assert_eq!(cx.sum(0), Ok(6));
    assert_eq!(cx.count(2, 0), 3);
}

#[test]
fn validation_stops_before_obsolete_branch_and_replaces_edges() {
    let mut cx = Cx::new();
    assert_eq!(cx.sum(3), Ok(1));
    cx.edit(0, 20);
    cx.edit(2, 11);
    assert_eq!(cx.sum(3), Ok(1));
    // The old branch must not be forced after the controlling input turned red.
    assert_eq!(cx.count(1, 0), 1);
    assert_eq!(cx.count(1, 1), 1);
    assert_eq!(cx.engine.dependencies(cx.sum.query_id(&3).unwrap()), vec![QueryId { kind: 0, key: 2 }, cx.leaf.query_id(&1).unwrap()]);
    cx.edit(0, 30);
    assert_eq!(cx.sum(3), Ok(1));
    assert_eq!(cx.count(2, 3), 2);
}

#[test]
fn concurrency_same_and_different_keys_compute_once() {
    let mut cx = Cx::new();
    for revision in 0..2 {
        if revision == 1 {
            cx.edit(0, 20);
        }
        let start = Barrier::new(8);
        thread::scope(|scope| {
            let mut threads = Vec::new();
            for worker in 0..8 {
                let cx = &cx;
                let start = &start;
                threads.push(scope.spawn(move || {
                    start.wait();
                    for key in 0..8 {
                        let key = (key + worker) % 8;
                        assert_eq!(cx.leaf(key), Ok(if revision == 1 && key == 0 { 2 } else { 1 }));
                    }
                    assert_eq!(cx.sum(2), Ok(if revision == 0 { 5 } else { 9 }));
                }));
            }
            for thread in threads {
                thread.join().unwrap();
            }
        });
    }
    for key in 0..8 {
        assert_eq!(cx.count(1, key), if key == 0 { 2 } else { 1 });
    }
    for key in 0..3 {
        assert_eq!(cx.count(2, key), 2);
    }
}

struct RecursiveCx {
    engine: QueryEngine,
    table: QueryTable<u32, u64>,
    rendezvous: Option<Barrier>,
    nested: bool,
}

impl RecursiveCx {
    fn query(&self, key: u32) -> Result<u64, QueryError> {
        self.table.get(
            &self.engine,
            key,
            &mut |key| {
                if key < 2 {
                    if let Some(barrier) = &self.rendezvous {
                        barrier.wait();
                    }
                }
                let next = match (self.nested, key) {
                    (true, 0) => 2,
                    (_, 0) => 1,
                    (_, 1) => 0,
                    (_, 2) => 1,
                    _ => unreachable!(),
                };
                self.query(next)
            },
            &no_force,
        )
    }
}

fn assert_no_jobs(engine: &QueryEngine) {
    let mut lines = Vec::new();
    engine.jobs.mem_lines(&mut lines);
    assert_eq!(lines[0].0, "query jobs (0 active)");
}

fn assert_cycle(result: Result<u64, QueryError>, length: usize) {
    match result {
        Err(QueryError::Cycle(cycle)) => {
            assert_eq!(cycle.stack.len(), length);
            assert_eq!(cycle.stack.first(), cycle.stack.last());
        }
        other => panic!("expected cycle, got {other:?}"),
    }
}

#[test]
fn offline_jobs_keep_cycles_and_retry_after_unwind_without_fingerprints() {
    let mut engine = QueryEngine::new();
    engine.disable_incremental();
    let table = QueryTable::new(1, |_| panic!("offline key"), |_| panic!("offline value"));
    let cx = RecursiveCx { engine, table, rendezvous: None, nested: false };
    assert_cycle(cx.query(0), 3);
    assert_cycle(cx.query(1), 3);
    assert_eq!(cx.engine.color(cx.table.query_id(&0).unwrap()), DepNodeColor::Red);
    let cancel = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        cx.table.get(&cx.engine, 2, &mut |_| panic!("cancel"), &no_force)
    }));
    assert!(cancel.is_err());
    assert_eq!(cx.table.get(&cx.engine, 2, &mut |_| Ok(7), &no_force), Ok(7));
    assert_eq!(cx.engine.dep_node(cx.table.query_id(&2).unwrap()), None);
    assert_no_jobs(&cx.engine);
}

#[test]
fn cycle_within_one_thread() {
    let cx = RecursiveCx { engine: QueryEngine::new(), table: QueryTable::new(1, fp, value_fp), rendezvous: None, nested: false };
    assert_cycle(cx.query(0), 3);
    assert_cycle(cx.query(1), 3);
}

#[test]
fn cycle_across_two_threads_includes_synchronous_children() {
    for nested in [false, true] {
        let cx = Arc::new(RecursiveCx {
            engine: QueryEngine::new(),
            table: QueryTable::new(1, fp, value_fp),
            rendezvous: Some(Barrier::new(2)),
            nested,
        });
        let (send, recv) = mpsc::channel();
        let mut threads = Vec::new();
        for key in 0..2 {
            let cx = Arc::clone(&cx);
            let send = send.clone();
            threads.push(thread::spawn(move || send.send(cx.query(key)).unwrap()));
        }
        for _ in 0..2 {
            assert_cycle(recv.recv_timeout(Duration::from_secs(5)).expect("cycle deadlocked"), if nested { 4 } else { 3 });
        }
        for thread in threads {
            thread.join().unwrap();
        }
    }
}

#[test]
fn a_panic_wakes_blocked_waiters_one_runs_the_query_and_the_task_stack_is_restored() {
    let engine = Arc::new(QueryEngine::new());
    let table = Arc::new(QueryTable::new(1, fp, value_fp));
    let (started_send, started_recv) = mpsc::channel();
    let (release_send, release_recv) = mpsc::channel();
    let owner = {
        let engine = Arc::clone(&engine);
        let table = Arc::clone(&table);
        thread::spawn(move || {
            table.get(
                &engine,
                0,
                &mut |_| {
                    started_send.send(()).unwrap();
                    release_recv.recv().unwrap();
                    panic!("provider panic");
                },
                &no_force,
            )
        })
    };
    started_recv.recv_timeout(Duration::from_secs(5)).unwrap();
    let (send, recv) = mpsc::channel();
    let runs = Arc::new(AtomicUsize::new(0));
    let mut waiters = Vec::new();
    for _ in 0..7 {
        let engine = Arc::clone(&engine);
        let table = Arc::clone(&table);
        let send = send.clone();
        let runs = Arc::clone(&runs);
        waiters.push(thread::spawn(move || send.send(table.get(&engine, 0, &mut |_| { runs.fetch_add(1, Ordering::Relaxed); Ok(7) }, &no_force)).unwrap()));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let id = table.query_id(&0).unwrap();
        let waiting = engine.jobs.shard(id).jobs[&id].latch.as_ref().is_some_and(|l| Arc::strong_count(l) == 8);
        if waiting {
            break;
        }
        assert!(Instant::now() < deadline, "waiter never blocked");
        thread::yield_now();
    }
    release_send.send(()).unwrap();
    assert!(owner.join().is_err());
    for _ in 0..7 {
        assert_eq!(recv.recv_timeout(Duration::from_secs(5)).unwrap(), Ok(7));
    }
    for waiter in waiters {
        waiter.join().unwrap();
    }
    assert_eq!(runs.load(Ordering::Relaxed), 1);
    assert_eq!(table.get(&engine, 0, &mut |_| panic!("computed again"), &no_force), Ok(7));
    assert_eq!(table.get(&engine, 1, &mut |_| Ok(8), &no_force), Ok(8));

    // Catch an unwind on this thread, then verify TLS has no abandoned task/job.
    let local_engine = QueryEngine::new();
    let local_table = QueryTable::new(2, fp, value_fp);
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        local_table.get(
            &local_engine,
            0,
            &mut |_| {
                local_engine.with_anon_task(&mut || -> Result<(), QueryError> { panic!("anonymous panic") }).0?;
                Ok(0)
            },
            &no_force,
        )
    }));
    assert!(panic.is_err());
    assert_eq!(local_table.get(&local_engine, 1, &mut |_| Ok(9), &no_force), Ok(9));
    assert!(local_engine.dependencies(local_table.query_id(&1).unwrap()).is_empty());
}

#[test]
fn table_ownership_and_missing_inputs_are_checked() {
    let mut engine = QueryEngine::new();
    let table = QueryTable::new(1, fp, value_fp);
    assert_eq!(table.get(&engine, 0, &mut |_| Ok(1), &no_force), Ok(1));
    let duplicate = QueryTable::new(1, fp, value_fp);
    assert_eq!(duplicate.get(&engine, 0, &mut |_| Ok(2), &no_force), Err(QueryError::KindConflict(1)));
    assert_eq!(table.get(&QueryEngine::new(), 0, &mut |_| Ok(2), &no_force), Err(QueryError::WrongEngine));
    assert_eq!(engine.register_input(1, 0, fp(&0)), Err(QueryError::KindConflict(1)));
    let input = QueryId { kind: 0, key: 0 };
    assert_eq!(engine.set_input(0, 0, value_fp(&0)), Err(QueryError::MissingInput(input)));
    engine.register_input(0, 0, fp(&0)).unwrap();
    assert_eq!(engine.input(0, 0), Err(QueryError::MissingInput(input)));
    assert_eq!(engine.register_input(0, 1, fp(&0)), Err(QueryError::IdentityConflict(QueryId { kind: 0, key: 1 })));
}

#[test]
fn edge_storage_is_bounded_across_edits() {
    let mut cx = Cx::new();
    for value in 10..500 {
        cx.edit(0, value * 10);
        cx.sum(4).unwrap();
    }
    let state = cx.engine.state.lock().unwrap();
    assert_eq!(state.graph.nodes.len(), 27);
    assert!(state.graph.edges.len() < 1100, "{} stored edges", state.graph.edges.len());
}

#[test]
fn incomplete_force_is_an_error_and_next_revision_can_retry() {
    let mut cx = Cx::new();
    assert_eq!(cx.sum(0), Ok(2));
    cx.edit(15, 20);
    let dependency = cx.leaf.query_id(&0).unwrap();
    assert_eq!(
        cx.sum.get(&cx.engine, 0, &mut |_| panic!("must not compute after force failure"), &|_| Ok(())),
        Err(QueryError::ForceDidNotComplete(dependency))
    );
    assert_eq!(cx.sum(0), Err(QueryError::ForceDidNotComplete(dependency)));
    cx.edit(15, 30);
    assert_eq!(cx.sum(0), Ok(2));
    assert_eq!(cx.count(1, 0), 1);
    assert_eq!(cx.count(2, 0), 1);
}

// Initialize cleanup before both the query context and a destructor-owning TLS
// marker. Its callback must run after the marker's storage is unavailable.
fn in_late_destructor(check: fn(&Cx)) {
    struct Marker(Arc<AtomicUsize>);
    impl Drop for Marker {
        fn drop(&mut self) { self.0.store(1, Ordering::SeqCst); }
    }
    struct Cleanup { cx: Cx, marker: Arc<AtomicUsize>, check: fn(&Cx), send: mpsc::Sender<bool> }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                assert_eq!(self.marker.load(Ordering::SeqCst), 1);
                assert!(MARKER.try_with(|_| ()).is_err());
                (self.check)(&self.cx);
                assert_eq!(dep_graph::current_job(self.cx.engine.id), None);
                assert_eq!(self.cx.leaf(15), Ok(1));
            }));
            self.send.send(result.is_ok()).unwrap();
        }
    }
    thread_local! {
        static CLEANUP: std::cell::RefCell<Option<Cleanup>> = const { std::cell::RefCell::new(None) };
        static MARKER: std::cell::RefCell<Option<Marker>> = const { std::cell::RefCell::new(None) };
    }
    let (send, recv) = mpsc::channel();
    thread::spawn(move || {
        let marker = Arc::new(AtomicUsize::new(0));
        CLEANUP.with(|slot| {
            *slot.borrow_mut() = Some(Cleanup { cx: Cx::new(), marker: marker.clone(), check, send });
            assert_eq!(slot.borrow().as_ref().unwrap().cx.leaf(0), Ok(1));
        });
        MARKER.with(|slot| *slot.borrow_mut() = Some(Marker(marker)));
    }).join().unwrap();
    assert!(recv.recv_timeout(Duration::from_secs(5)).unwrap(), "late TLS query failed");
}

#[test]
fn late_tls_cached_hit() {
    in_late_destructor(|cx| {
        assert_eq!(cx.leaf(0), Ok(1));
        assert_eq!(cx.count(1, 0), 1);
    });
}

#[test]
fn late_tls_provider_execution() {
    in_late_destructor(|cx| {
        assert_eq!(cx.leaf(1), Ok(1));
        assert_eq!(cx.count(1, 1), 1);
        assert_eq!(cx.engine.dependencies(cx.leaf.query_id(&1).unwrap()), vec![QueryId { kind: 0, key: 1 }]);
    });
}

#[test]
fn late_tls_nested_reads() {
    in_late_destructor(|cx| {
        assert_eq!(cx.sum(1), Ok(3));
        assert_anonymous_sum_edges(cx);
        let table = QueryTable::new(3, fp, value_fp);
        assert_eq!(table.get(&cx.engine, 0, &mut |_| {
            for key in 0..16 { cx.input(key)?; cx.leaf(key)?; }
            Ok(0)
        }, &no_force), Ok(0));
        assert_eq!(cx.engine.dependencies(table.query_id(&0).unwrap()).len(), 32);
    });
}

#[test]
fn late_tls_cycle() {
    in_late_destructor(|_| {
        let cx = RecursiveCx { engine: QueryEngine::new(), table: QueryTable::new(1, fp, value_fp), rendezvous: None, nested: true };
        assert_cycle(cx.query(0), 4);
    });
}

#[test]
fn late_tls_provider_panic() {
    in_late_destructor(|cx| {
        let table = QueryTable::new(3, fp, value_fp);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            table.get(&cx.engine, 0, &mut |_| {
                cx.engine.with_anon_task(&mut || -> Result<(), QueryError> { cx.leaf(1)?; panic!("provider panic in TLS cleanup"); }).0?;
                Ok(0)
            }, &no_force)
        }));
        assert!(result.is_err());
        assert_eq!(table.get(&cx.engine, 0, &mut |_| Ok(0), &no_force), Ok(0));
        assert_eq!(table.get(&cx.engine, 1, &mut |_| Ok(9), &no_force), Ok(9));
        assert!(cx.engine.dependencies(table.query_id(&1).unwrap()).is_empty());
    });
}

#[test]
fn spilled_task_reads_preserve_order_and_deduplicate() {
    let mut engine = QueryEngine::new();
    for key in 0..40 {
        engine.register_input(0, key, fp(&key)).unwrap();
        engine.set_input(0, key, value_fp(&0)).unwrap();
    }
    let table = QueryTable::new(1, fp, value_fp);
    table.get(&engine, 0, &mut |_| {
        engine.with_anon_task(&mut || {
            for _ in 0..2 { for key in 0..40 { engine.input(0, key)?; } }
            Ok::<_, QueryError>(())
        }).0?;
        Ok(0)
    }, &no_force).unwrap();
    let mut expected = Vec::new();
    for key in 0..40 { expected.push(QueryId { kind: 0, key }); }
    {
        let state = engine.state.lock().unwrap();
        let root = state.graph.find(table.query_id(&0).unwrap()).unwrap();
        let edges = state.graph.reads(root);
        assert_eq!(edges.len(), 1);
        let anon = DepNodeIndex(edges[0]);
        assert_eq!(state.graph.query(anon), None);
        let reads: Vec<_> = state.graph.reads(anon).iter().map(|&i| state.graph.query(DepNodeIndex(i)).unwrap()).collect();
        assert_eq!(reads, expected);
    }
    table.get(&engine, 1, &mut |_| {
        for key in 20..40 { engine.input(0, key)?; }
        Ok(0)
    }, &no_force).unwrap();
    assert_eq!(engine.dependencies(table.query_id(&1).unwrap()), expected[20..]);
}

#[test]
fn independent_context_restores_enclosing_query_after_unwind() {
    let outer = Cx::new();
    let inner = Cx::new();
    let table = QueryTable::new(3, fp, value_fp);
    let value = table.get(&outer.engine, 0, &mut |_| {
        outer.input(0)?;
        assert_eq!(inner.engine.enter_context(|| inner.leaf(1)), Ok(1));
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            inner.engine.enter_context(|| {
                inner.input(2).unwrap();
                panic!("nested compilation failed");
            });
        }));
        assert!(panic.is_err());
        outer.engine.enter_context(|| outer.input(3))
    }, &no_force).unwrap();
    assert_eq!(value, 10);
    assert_eq!(outer.engine.dependencies(table.query_id(&0).unwrap()),
        vec![QueryId { kind: 0, key: 0 }, QueryId { kind: 0, key: 3 }]);
    assert_eq!(inner.engine.dependencies(inner.leaf.query_id(&1).unwrap()),
        vec![QueryId { kind: 0, key: 1 }]);
}

#[test]
fn round42_nested_cancellation_discards_reads_and_retries_after_edit() {
    let mut engine = QueryEngine::new();
    for key in 0..32 {
        engine.register_input(0, key, fp(&key)).unwrap();
        engine.set_input(0, key, value_fp(&10)).unwrap();
    }
    let parent = QueryTable::new(1, fp, value_fp);
    let child = QueryTable::new(2, fp, value_fp);
    let cancelled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        parent.get(&engine, 0, &mut |_| {
            engine.input(0, 0)?;
            child.get(&engine, 0, &mut |_| {
                // Exercise both inline and pooled read frames, including an anonymous task.
                engine.with_anon_task(&mut || {
                    for key in 0..32 { engine.input(0, key).unwrap(); }
                    std::panic::resume_unwind(Box::new(crate::preempt::Preempted));
                });
                Ok(0)
            }, &no_force)
        }, &no_force)
    }));
    assert!(cancelled.is_err_and(|p| crate::preempt::is_preempted(&*p)));
    for query in [parent.query_id(&0).unwrap(), child.query_id(&0).unwrap()] {
        assert_eq!(engine.color(query), DepNodeColor::Unknown);
        assert!(engine.dependencies(query).is_empty());
        {
            let state = engine.state.lock().unwrap();
            let index = state.graph.find(query).unwrap().0 as usize;
            assert!(state.graph.fingerprint(DepNodeIndex(index as u32)).is_none());
        }
        let shard = engine.jobs.shard(query);
        assert!(!shard.errors.contains_key(&query) && !shard.jobs.contains_key(&query));
    }
    let mut published = 0;
    parent.for_each(&mut |_, _, _| published += 1);
    child.for_each(&mut |_, _, _| published += 1);
    assert_eq!(published, 0);
    assert!(dep_graph::current_job(engine.id).is_none());
    engine.set_input(0, 31, value_fp(&20)).unwrap();
    assert_eq!(parent.get(&engine, 0, &mut |_| child.get(&engine, 0, &mut |_| {
        engine.input(0, 31)?;
        Ok(20)
    }, &no_force), &no_force), Ok(20));
    assert_eq!(engine.dependencies(child.query_id(&0).unwrap()), vec![QueryId { kind: 0, key: 31 }]);
    assert_eq!(engine.dependencies(parent.query_id(&0).unwrap()), vec![child.query_id(&0).unwrap()]);
}

/// A panic records nothing in the queries it crosses, nested ones too: their next caller runs them.
/// A caller whose own run panics gets its own panic, not a leftover of the first.
#[test]
fn a_panic_records_nothing_and_the_next_caller_runs_the_query() {
    let mut engine = QueryEngine::new();
    engine.register_input(0, 0, fp(&0)).unwrap();
    engine.set_input(0, 0, value_fp(&1)).unwrap();
    let parent = QueryTable::new(1, fp, value_fp);
    let child = QueryTable::new(2, fp, value_fp);
    let panics_with = |message: &'static str| {
        let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            parent.get(&engine, 0, &mut |_| {
                engine.input(0, 0)?;
                child.get(&engine, 0, &mut |_| -> Result<u64, QueryError> { panic!("{message}") }, &no_force)
            }, &no_force)
        }));
        run.unwrap_err().downcast_ref::<String>().cloned().unwrap()
    };
    assert_eq!(panics_with("the check's panic"), "the check's panic");
    for query in [parent.query_id(&0).unwrap(), child.query_id(&0).unwrap()] {
        {
            let state = engine.state.lock().unwrap();
            let index = state.graph.find(query).unwrap();
            assert!(state.graph.fingerprint(index).is_none());
        }
        let shard = engine.jobs.shard(query);
        assert!(!shard.errors.contains_key(&query) && !shard.jobs.contains_key(&query));
    }
    assert_eq!(panics_with("the compile's own panic"), "the compile's own panic");
    assert_eq!(parent.get(&engine, 0, &mut |_| child.get(&engine, 0, &mut |_| Ok(7), &no_force), &no_force), Ok(7));
}

/// The post-boot loader's NeedsLoad (a constant waiting for a skipped module) crosses
/// nested queries like a preemption: neither caches a value or an error, and
/// the same key computes normally on the next request, in the same revision.
#[test]
fn needs_load_cancels_nested_queries_without_caching() {
    let mut engine = QueryEngine::new();
    engine.register_input(0, 0, fp(&0)).unwrap();
    engine.set_input(0, 0, value_fp(&1)).unwrap();
    let parent = QueryTable::new(1, fp, value_fp);
    let child = QueryTable::new(2, fp, value_fp);
    let cancelled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        parent.get(&engine, 0, &mut |_| {
            engine.input(0, 0)?;
            child.get(&engine, 0, &mut |_| -> Result<u64, QueryError> {
                std::panic::resume_unwind(Box::new(crate::preempt::NeedsLoad));
            }, &no_force)
        }, &no_force)
    }));
    assert!(cancelled.is_err_and(|p| p.is::<crate::preempt::NeedsLoad>()));
    for query in [parent.query_id(&0).unwrap(), child.query_id(&0).unwrap()] {
        {
            let state = engine.state.lock().unwrap();
            let index = state.graph.find(query).unwrap().0 as usize;
            assert!(state.graph.fingerprint(DepNodeIndex(index as u32)).is_none());
        }
        let shard = engine.jobs.shard(query);
        assert!(!shard.errors.contains_key(&query) && !shard.jobs.contains_key(&query));
    }
    let mut published = 0;
    parent.for_each(&mut |_, _, _| published += 1);
    child.for_each(&mut |_, _, _| published += 1);
    assert_eq!(published, 0);
    assert_eq!(parent.get(&engine, 0, &mut |_| child.get(&engine, 0, &mut |_| Ok(7), &no_force), &no_force), Ok(7));
}

#[test]
fn round42_cancelled_owner_wakes_foreground_and_preempts_background_waiters() {
    let engine = Arc::new(QueryEngine::new());
    let table = Arc::new(QueryTable::new(1, fp, value_fp));
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let owner = {
        let engine = engine.clone(); let table = table.clone();
        thread::spawn(move || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| table.get(&engine, 0, &mut |_| {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                std::panic::resume_unwind(Box::new(crate::preempt::Preempted));
            }, &no_force)))
        })
    };
    started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let (background_tx, background_rx) = mpsc::channel();
    let background = {
        let engine = engine.clone(); let table = table.clone();
        thread::spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _p = crate::preempt::Preemptible::on();
                table.get(&engine, 0, &mut |_| panic!("background must not compute"), &no_force)
            }));
            background_tx.send(r.is_err_and(|p| crate::preempt::is_preempted(&*p))).unwrap();
        })
    };
    let runs = Arc::new(AtomicUsize::new(0));
    let mut foreground = Vec::new();
    for _ in 0..3 {
        let engine = engine.clone(); let table = table.clone(); let runs = runs.clone();
        foreground.push(thread::spawn(move || table.get(&engine, 0, &mut |_| {
            runs.fetch_add(1, Ordering::Relaxed); Ok(42)
        }, &no_force)));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let id = table.query_id(&0).unwrap();
        let waiting = engine.jobs.shard(id).jobs[&id].latch.as_ref().is_some_and(|l| Arc::strong_count(l) == 5);
        if waiting { break; }
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    let writer = crate::preempt::WriterWaiting::new();
    // The background waiter must unwind on a timed wait, before the owner finishes.
    assert!(background_rx.recv_timeout(Duration::from_secs(5)).unwrap());
    background.join().unwrap();
    release_tx.send(()).unwrap();
    assert!(owner.join().unwrap().is_err_and(|p| crate::preempt::is_preempted(&*p)));
    for waiter in foreground { assert_eq!(waiter.join().unwrap(), Ok(42)); }
    assert_eq!(runs.load(Ordering::Relaxed), 1);
    drop(writer);
    assert_eq!(table.get(&engine, 0, &mut |_| panic!("must reuse completed retry"), &no_force), Ok(42));
}

#[test]
fn round42_cancellation_during_green_validation_preserves_previous_revision() {
    let mut cx = Cx::new();
    assert_eq!(cx.sum(0), Ok(2));
    let query = cx.sum.query_id(&0).unwrap();
    let deps = cx.engine.dependencies(query);
    cx.edit(0, 20);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        cx.sum.get(&cx.engine, 0, &mut |_| panic!("validation must run first"), &|_| {
            std::panic::resume_unwind(Box::new(crate::preempt::Preempted));
        })
    }));
    assert!(result.is_err_and(|p| crate::preempt::is_preempted(&*p)));
    assert_eq!(cx.engine.color(query), DepNodeColor::Unknown);
    assert_eq!(cx.engine.dependencies(query), deps);
    assert_eq!(cx.sum(0), Ok(4));
    assert_eq!(cx.sum_runs[0].load(Ordering::Relaxed), 2);
}

/// Revisions past the inline encoding (>= 32767) go to the overflow map: a node created before the
/// boundary and validated after it, and nodes created after it, must keep red/green answers.
#[test]
fn revisions_past_the_inline_encoding_keep_red_green_answers() {
    let mut cx = Cx::new();
    let before = cx.sum(0);
    assert!(before.is_ok());
    let runs_before = cx.count(2, 0);
    for i in 0..33_000u64 {
        cx.edit(15, 100 + (i & 1));
    }
    cx.edit(15, 10);
    assert!(cx.engine.revision() > 32_767);
    assert_eq!(cx.sum(0), before);
    cx.edit(0, 20);
    let changed = cx.sum(0);
    assert!(changed.is_ok());
    assert!(cx.count(2, 0) > runs_before);
    let runs = cx.count(2, 0);
    assert_eq!(cx.sum(0), changed);
    assert_eq!(cx.count(2, 0), runs);
}

/// 16 threads ask for the same queries in different orders, each query reading others: every one
/// runs once, whoever waits for it gets its value, and no job or wait is left.
#[test]
fn sixteen_threads_compute_shared_queries_once() {
    const KEYS: u32 = 600;
    struct Shared {
        engine: QueryEngine,
        table: QueryTable<u32, u64>,
        runs: Vec<AtomicUsize>,
    }
    impl Shared {
        fn get(&self, key: u32) -> Result<u64, QueryError> {
            self.table.get(&self.engine, key, &mut |key| {
                self.runs[key as usize].fetch_add(1, Ordering::Relaxed);
                if key % 64 == 0 { thread::yield_now(); }
                if key < 2 { return Ok(1); }
                Ok(self.get(key / 2)?.wrapping_mul(3) ^ self.get(key / 3)? ^ key as u64)
            }, &no_force)
        }
    }
    let mut answers = Vec::new();
    for incremental in [false, true] {
        let mut engine = QueryEngine::new();
        if !incremental { engine.disable_incremental(); }
        let cx = Shared { engine, table: QueryTable::new(1, fp, value_fp), runs: (0..KEYS).map(|_| AtomicUsize::new(0)).collect() };
        let start = Barrier::new(16);
        thread::scope(|s| {
            for t in 0..16 {
                let (cx, start) = (&cx, &start);
                s.spawn(move || {
                    start.wait();
                    // 7 is coprime to KEYS, so each thread visits every key
                    for i in 0..KEYS { cx.get((i * 7 + t * 37) % KEYS).unwrap(); }
                });
            }
        });
        assert!(cx.runs.iter().all(|runs| runs.load(Ordering::Relaxed) == 1));
        assert_no_jobs(&cx.engine);
        answers.push((0..KEYS).map(|key| cx.get(key).unwrap()).collect::<Vec<_>>());
    }
    assert_eq!(answers[0], answers[1]);
}

/// 16 threads enter a ring of queries at different places, some through an acyclic query first: a
/// cycle over any number of threads is found, never waited out, and names real edges only.
#[test]
fn sixteen_threads_find_every_cycle() {
    struct Ring {
        engine: QueryEngine,
        table: QueryTable<u32, u64>,
        size: u32,
    }
    impl Ring {
        // 0..size: the ring; 100 + k leads into it at k; 200 + k reads nothing of it
        fn next(&self, key: u32) -> Option<u32> {
            match key {
                200.. => None,
                100.. => Some(key - 100),
                _ => Some((key + 1) % self.size),
            }
        }
        fn get(&self, key: u32) -> Result<u64, QueryError> {
            self.table.get(&self.engine, key, &mut |key| {
                if key < 100 { self.get(200 + key % 4)?; thread::yield_now(); }
                self.next(key).map_or(Ok(7), |next| self.get(next))
            }, &no_force)
        }
    }
    for round in 0..60 {
        let mut engine = QueryEngine::new();
        if round % 2 == 0 { engine.disable_incremental(); }
        let ring = Arc::new(Ring { engine, table: QueryTable::new(1, fp, value_fp), size: 1 + round % 16 });
        let start = Arc::new(Barrier::new(16));
        let (send, recv) = mpsc::channel();
        for t in 0..16 {
            let (ring, start, send) = (ring.clone(), start.clone(), send.clone());
            thread::spawn(move || {
                start.wait();
                let key = if t % 4 == 3 { 100 } else { 0 } + t % ring.size;
                let result = ring.get(key);
                drop(ring);
                send.send(result).unwrap();
            });
        }
        let key_of = |query: QueryId| ring.table.key(query.key).unwrap();
        for _ in 0..16 {
            let result = recv.recv_timeout(Duration::from_secs(20)).expect("a cycle was waited out");
            let Err(QueryError::Cycle(cycle)) = result else { panic!("expected a cycle, got {result:?}") };
            assert_eq!(cycle.stack.len() as u32, ring.size + 1);
            assert_eq!(cycle.stack.first(), cycle.stack.last());
            for edge in cycle.stack.windows(2) { assert_eq!(ring.next(key_of(edge[0])), Some(key_of(edge[1]))); }
        }
        assert_eq!(ring.get(200), Ok(7));
        assert_no_jobs(&ring.engine);
        assert_eq!(ring.engine.jobs.waiting(), 0);
    }
}

/// A thread that has not yet woken from a wait for an earlier run of a query does not wait for the
/// run after it.
#[test]
fn a_wait_for_a_finished_run_closes_no_cycle() {
    let engine = QueryEngine::new();
    let [first, second] = [0, 1].map(|key| QueryId { kind: 1, key });
    let latch = |query| match engine.jobs.shard(query).wait(query) {
        Some(Claim::Wait { latch, .. }) => latch,
        _ => panic!("no job"),
    };
    engine.jobs.shard(first).start(first, None);
    engine.jobs.shard(second).start(second, None);
    let _asleep = engine.jobs.block(first, second, &latch(second)).unwrap();
    assert!(engine.jobs.block(second, first, &latch(first)).is_err());
    engine.jobs.shard(second).jobs.remove(&second);
    engine.jobs.shard(second).start(second, None);
    latch(second);
    drop(engine.jobs.block(second, first, &latch(first)).unwrap());
}
