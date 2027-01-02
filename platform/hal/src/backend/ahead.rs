//! Pipelines made before the batch that creates them runs ([`super::Backend::work_ahead`]), on
//! the submitting session's thread, with the HAL's state free.

use crate::buffers::{CmdView, PipelineBlob};
use crate::cmds::HalCmd;
use crate::types::Id;
use std::sync::{Arc, Mutex, MutexGuard};

/// What a backend makes of the `PipelineCreate`s of its sessions' next batches: a `P` each.
pub struct PipelinesAhead<P>(Arc<Mutex<Ahead<P>>>);

struct Ahead<P> {
    /// the last plan of each session whose batch has not ended: (session, plan)
    plans: Vec<(u32, u64)>,
    next: u64,
    made: Vec<(u32, Create, P)>,
}

struct Create {
    id: Id,
    dialect: u32,
    desc: Vec<u8>,
}

impl<P> Default for PipelinesAhead<P> {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Ahead { plans: Vec::new(), next: 0, made: Vec::new() })))
    }
}

impl<P> Clone for PipelinesAhead<P> {
    /// The same list.
    fn clone(&self) -> Self { Self(self.0.clone()) }
}

impl<P> PipelinesAhead<P> {
    /// (a leaf lock: it covers no call)
    fn lock(&self) -> MutexGuard<'_, Ahead<P>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The pipeline of a create, if it was made ahead.
    pub fn take(&self, sid: u32, id: Id, dialect: u32, blob: &PipelineBlob) -> Option<P> {
        let mut ahead = self.lock();
        let i = ahead.made.iter().position(|(s, c, _)| (*s, c.id, c.dialect) == (sid, id, dialect) && c.desc == blob.raw)?;
        Some(ahead.made.swap_remove(i).2)
    }

    /// The session's batch ran, or the session ended: returns what nobody took, and what its
    /// thread still makes is `unused`.
    pub fn end(&self, sid: u32) -> Vec<P> {
        let mut ahead = self.lock();
        ahead.plans.retain(|(s, _)| *s != sid);
        ahead.made.extract_if(.., |(s, ..)| *s == sid).map(|(.., p)| p).collect()
    }

    /// [`Self::end`] for every session.
    pub fn end_all(&self) -> Vec<P> {
        let mut ahead = self.lock();
        ahead.plans.clear();
        ahead.made.drain(..).map(|(.., p)| p).collect()
    }
}

impl<P: Send + 'static> PipelinesAhead<P> {
    /// The work that makes the pipelines `view` creates, or None when it creates none. `unused`
    /// gets what no batch will take.
    pub fn plan(&self, sid: u32, view: &CmdView, mut make: impl FnMut(u32, &PipelineBlob) -> P + Send + 'static,
        mut unused: impl FnMut(P) + Send + 'static) -> Option<Box<dyn FnOnce() + Send>>
    {
        let creates: Vec<Create> = view.cmds.iter().filter_map(|cmd| match cmd.decode(view.arena)? {
            HalCmd::PipelineCreate { id, dialect, desc, .. } => Some(Create { id, dialect, desc: desc.to_vec() }),
            _ => None,
        }).collect();
        if creates.is_empty() { return None; }
        // (of a batch that was refused)
        let left = self.end(sid);
        let plan = {
            let mut ahead = self.lock();
            ahead.next += 1;
            let plan = ahead.next;
            ahead.plans.push((sid, plan));
            plan
        };
        let ahead = self.clone();
        Some(Box::new(move || {
            left.into_iter().for_each(&mut unused);
            for create in creates {
                let Some(blob) = PipelineBlob::parse(&create.desc) else { continue };
                let made = make(create.dialect, &blob);
                let mut state = ahead.lock();
                if state.plans.contains(&(sid, plan)) {
                    state.made.push((sid, create, made));
                } else {
                    drop(state);
                    return unused(made);
                }
            }
        }))
    }
}

#[test]
fn what_no_batch_takes_is_handed_back() {
    use crate::buffers::CmdWriter;
    use crate::types::{Attr, PipelineDesc};
    let (ahead, sid) = (PipelinesAhead::<u32>::default(), 1);
    let unused = Arc::new(Mutex::new(Vec::new()));
    let mut w = CmdWriter::new(sid);
    let ids = [Id::new(1, 1), Id::new(2, 1)];
    for id in ids { w.pipeline_create(id, 5, Attr::default(), &CmdWriter::pipeline_blob(PipelineDesc::default(), &[], &[], &[])); }
    let buf = w.buf();
    // SAFETY: `w` owns the slices of its buffer
    let view = unsafe { buf.view() }.unwrap();
    let plan = |first: u32| {
        let (mut next, unused) = (first, unused.clone());
        ahead.plan(sid, &view, move |_, _| { next += 1; next - 1 }, move |p| unused.lock().unwrap().push(p)).unwrap()
    };
    let HalCmd::PipelineCreate { desc, .. } = view.cmds[0].decode(view.arena).unwrap() else { panic!() };
    let blob = PipelineBlob::parse(desc).unwrap();
    plan(10)();
    assert_eq!((ahead.take(sid + 1, ids[0], 5, &blob), ahead.take(sid, ids[0], 5, &blob), ahead.take(sid, ids[0], 5, &blob)), (None, Some(10), None));
    assert_eq!(ahead.end(sid), [11]);
    // the session ends while its thread makes them
    let work = plan(20);
    ahead.end(sid);
    work();
    assert_eq!(std::mem::take(&mut *unused.lock().unwrap()), [20]);
    // a batch that never ran
    plan(30)();
    plan(40)();
    assert_eq!(std::mem::take(&mut *unused.lock().unwrap()), [30, 31]);
    assert_eq!(ahead.end_all(), [40, 41]);
}
