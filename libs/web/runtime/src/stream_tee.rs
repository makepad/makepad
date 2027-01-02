//! `ReadableStreamDefaultTee` and `ReadableByteStreamTee`: two branches over
//! one reader. A read starts only on demand, so the faster branch pulls ahead.
use super::*;

pub(super) struct Tee {
    source: u64,
    source_obj: ObjId,
    /// The reader now holding the source; byte tees swap default and BYOB readers.
    reader: JsValue,
    byte: bool,
    /// A body's `clone()` gives the second branch structured clones; `tee()` shares chunks.
    clone_second: bool,
    reading: bool,
    read_again: [bool; 2],
    /// The branch whose BYOB request the outstanding read fills.
    byob_branch: Option<usize>,
    canceled: [bool; 2],
    reasons: [JsValue; 2],
    cancel: Capability,
    // The branch wrappers may be transferred (fetch(request)). Their
    // controllers stay put and trace whichever wrapper now owns them.
    branches: [(u64, ObjId); 2],
}

impl Tee {
    pub(super) fn trace(&self, tr: &mut GcTracer<'_>) {
        tr.mark_obj(self.source_obj);
        tr.mark_value(self.reader);
        for (_, ctrl) in self.branches { tr.mark_obj(ctrl); }
        for reason in self.reasons { tr.mark_value(reason); }
        self.cancel.trace(tr);
    }
}

fn holder_id(cx: &mut JsContext, holder: ObjId) -> JsResult<u64> {
    with_host(cx, |vm, h| h.receiver_id(vm, JsValue::from_obj(holder), HostClass::ReadableStreamReader))
}

fn with_tee<R>(cx: &mut JsContext, holder: ObjId, f: impl FnOnce(&mut Tee) -> R) -> JsResult<R> {
    let id = holder_id(cx, holder)?;
    let (vm, h) = host_parts(cx)?;
    let tee = h.host_stream_readers.get_mut(&id).and_then(|r| r.tee.as_mut()).ok_or_else(|| vm.type_error("Invalid tee"))?;
    Ok(f(tee))
}

fn holder_of(cx: &mut JsContext, value: JsValue) -> JsResult<ObjId> {
    value.as_obj().ok_or_else(|| cx.vm.type_error("Invalid tee"))
}

pub(super) fn split(cx: &mut JsContext, stream: ObjId, clone_second: bool) -> JsResult<(ObjId, ObjId)> {
    let reader = acquire_reader(cx, JsValue::from_obj(stream), false)?;
    let cancel = Capability::new(cx)?;
    let (holder, source, byte) = with_host(cx, |vm, h| {
        let source = h.receiver_id(vm, JsValue::from_obj(stream), HostClass::ReadableStream)?;
        let byte = h.host_streams[&source].byte_stream;
        // An object no script sees, which keeps the tee's state alive with its branches.
        let id = h.fresh_id();
        h.host_stream_readers.insert(id, ReaderState {
            stream_id: None, byob: false, closed: CachedPromise::Settled(cancel.promise()),
            tee: Some(Box::new(Tee { source, source_obj: stream, reader, byte, clone_second, reading: false, read_again: [false; 2],
                byob_branch: None, canceled: [false; 2], reasons: [JsValue::UNDEFINED; 2], cancel, branches: [(0, stream); 2] })),
        });
        let holder = h.alloc(vm, HostClass::ReadableStreamReader, id, vec![]);
        Ok((holder.as_obj().unwrap(), source, byte))
    })?;
    cx.root(JsValue::from_obj(holder));
    let mut wrappers = [stream; 2];
    for branch in 0..2 {
        let args = [JsValue::from_obj(holder), JsValue::number(branch as f64)];
        let pull = transform::bound(cx, |cx, _, a| {
            let holder = holder_of(cx, arg(a, 0))?;
            pull_branch(cx, holder, arg(a, 1).as_number().unwrap_or(0.) as usize)?;
            Ok(JsValue::UNDEFINED)
        }, &args).as_obj();
        let cancel_fn = transform::bound(cx, cancel_branch, &args).as_obj();
        let strategy = QueueStrategy::count(if byte { 0. } else { 1. });
        let (sid, wrapper) = native_readable(cx, byte, strategy, JsValue::from_obj(holder), pull, cancel_fn, JsValue::UNDEFINED)?;
        let ctrl = with_host(cx, |_, h| {
            let signal = h.host_streams[&source].fetch_signal;
            let s = h.host_streams.get_mut(&sid).unwrap();
            // The upstream may finish while another branch still has queued data.
            s.fetch_signal = signal;
            if let Some(abort) = signal.and_then(|id| h.host_aborts.get_mut(&id)) {
                abort.response_streams.insert(sid);
            }
            Ok(s.controller_obj)
        })?;
        with_tee(cx, holder, |t| t.branches[branch] = (sid, ctrl))?;
        wrappers[branch] = wrapper;
    }
    forward_error(cx, holder, reader)?;
    state(cx, source, |_, s| s.disturbed = true)?;
    Ok((wrappers[0], wrappers[1]))
}

fn forward_error(cx: &mut JsContext, holder: ObjId, reader: JsValue) -> JsResult<()> {
    let closed = with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, reader, HostClass::ReadableStreamReader)?;
        Ok(h.host_stream_readers[&id].closed.value())
    })?;
    let failed = transform::bound(cx, |cx, _, a| {
        let holder = holder_of(cx, arg(a, 0))?;
        let (current, branches, canceled, cancel) = with_tee(cx, holder, |t| (t.reader, t.branches, t.canceled, t.cancel))?;
        if current != arg(a, 1) { return Ok(JsValue::UNDEFINED); }
        for (sid, _) in branches { error_stream(cx, sid, arg(a, 2))?; }
        if canceled != [true; 2] { cancel.settle_stream(cx, Ok(JsValue::UNDEFINED))?; }
        Ok(JsValue::UNDEFINED)
    }, &[JsValue::from_obj(holder), reader]);
    transform::then(cx, closed, JsValue::UNDEFINED, failed)?;
    Ok(())
}

/// Releases the current reader and locks the source with the other kind.
fn switch_reader(cx: &mut JsContext, holder: ObjId, byob: bool) -> JsResult<()> {
    let (reader, source_obj) = with_tee(cx, holder, |t| (t.reader, t.source_obj))?;
    let current_byob = with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, reader, HostClass::ReadableStreamReader)?;
        Ok(h.host_stream_readers[&id].byob)
    })?;
    if current_byob == byob { return Ok(()); }
    release_reader(cx, reader)?;
    let reader = acquire_reader(cx, JsValue::from_obj(source_obj), byob)?;
    with_tee(cx, holder, |t| t.reader = reader)?;
    forward_error(cx, holder, reader)
}

fn pull_branch(cx: &mut JsContext, holder: ObjId, branch: usize) -> JsResult<()> {
    let (busy, source, byte, sid) = with_tee(cx, holder, |t| {
        let busy = t.reading;
        if busy { t.read_again[if t.byte { branch } else { 0 }] = true; } else { t.reading = true; }
        (busy, t.source, t.byte, t.branches[branch].0)
    })?;
    if busy { return Ok(()); }
    let request = ReadRequest::Tee(holder);
    // The view of the branch's pending BYOB request, if it has one.
    let view = if byte {
        state(cx, sid, |vm, s| s.pull_intos.front().copied().map(|d| {
            JsValue::from_obj(make_view(vm, d.buffer, d.offset + d.filled, d.length - d.filled, Some(TypedArrayKind::Uint8)))
        }))?
    } else { None };
    match view {
        Some(view) => {
            cx.root(view);
            switch_reader(cx, holder, true)?;
            with_tee(cx, holder, |t| t.byob_branch = Some(branch))?;
            read_into(cx, source, request, view)
        }
        None => {
            if byte { switch_reader(cx, holder, false)?; }
            with_tee(cx, holder, |t| t.byob_branch = None)?;
            read_stream(cx, source, request)
        }
    }
}

pub(super) fn chunk_steps(cx: &mut JsContext, holder: ObjId, chunk: JsValue) -> JsResult<()> {
    let deliver = transform::bound(cx, deliver, &[JsValue::from_obj(holder), chunk]);
    let queue = with_host(cx, |vm, h| Ok(h.realm_intrinsics(vm).queue_microtask))?;
    cx.call(JsValue::from_obj(queue), JsValue::UNDEFINED, &[deliver])?;
    Ok(())
}

/// The respond calls a branch may refuse (its own reader already moved on).
fn ignore_throw(result: JsResult<()>) -> JsResult<()> {
    match result { Err(JsException::Thrown(_)) => Ok(()), other => other }
}

fn respond_view(cx: &mut JsContext, sid: u64, view: JsValue) -> JsResult<()> {
    let parts = view_parts(cx.vm, view);
    ignore_throw(respond_stream(cx, sid, None, parts))
}

fn deliver(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let holder = holder_of(cx, arg(a, 0))?;
    let chunk = arg(a, 1);
    let (byte, source, byob_branch, canceled, branches, cancel) = with_tee(cx, holder, |t| {
        if t.byte { t.read_again = [false; 2]; } else { t.read_again[0] = false; }
        (t.byte, t.source, t.byob_branch, t.canceled, t.branches, t.cancel)
    })?;
    // A byte branch may transfer its buffer, so the second gets its own copy.
    let mut chunks = [chunk; 2];
    let copy_for = if byte { byob_branch.map_or(1, |b| 1 - b) } else { 0 };
    if byte && !canceled[copy_for] && (byob_branch.is_some() || !canceled[1 - copy_for]) {
        let Some(bytes) = cx.vm.as_bytes_view(chunk).map(<[u8]>::len) else { return Ok(JsValue::UNDEFINED) };
        if let Err(e) = cx.vm.check_alloc(bytes) {
            let e = thrown(e)?;
            for (sid, _) in branches { error_stream(cx, sid, e)?; }
            let result = cancel_stream(cx, source, e)?;
            cancel.settle_stream(cx, Ok(result))?;
            return Ok(JsValue::UNDEFINED);
        }
        let data = cx.vm.as_bytes_view(chunk).unwrap().to_vec();
        let copy = JsValue::from_obj(cx.vm.new_uint8_array(data));
        chunks[copy_for] = cx.root(copy);
    }
    let mut skip = [false; 2];
    // The second branch of a body clone or of an owning stream gets its own copy, or the
    // reason it has none.
    let clone_second = with_tee(cx, holder, |t| t.clone_second)?;
    if !byte && !canceled[1] && (clone_second || state(cx, source, |_, s| s.owning)?) {
        match owned_copy(cx, chunk, JsValue::UNDEFINED) {
            Ok(copy) => chunks[1] = copy,
            Err(JsException::Thrown(e)) => {
                cx.root(e);
                skip[1] = true;
                error_stream(cx, branches[1].0, e)?;
            }
            Err(e) => return Err(e),
        }
    }
    match byob_branch {
        Some(b) => {
            let other = 1 - b;
            if !canceled[b] { respond_view(cx, branches[b].0, chunk)?; }
            if !canceled[other] { enqueue_chunk(cx, branches[other].0, chunks[other])?; }
        }
        None => for i in 0..2 {
            if !canceled[i] && !skip[i] { enqueue_chunk(cx, branches[i].0, chunks[i])?; }
        },
    }
    let again = with_tee(cx, holder, |t| {
        t.reading = false;
        if t.read_again[0] { Some(0) } else if t.read_again[1] { Some(1) } else { None }
    })?;
    if let Some(mut branch) = again {
        if !byte {
            // Either branch still open asks for the next chunk.
            with_tee(cx, holder, |t| t.read_again[0] = false)?;
            branch = 0;
        }
        pull_branch(cx, holder, branch)?;
    }
    Ok(JsValue::UNDEFINED)
}

pub(super) fn close_steps(cx: &mut JsContext, holder: ObjId, view: JsValue) -> JsResult<()> {
    let (byte, byob_branch, canceled, branches, cancel) = with_tee(cx, holder, |t| {
        t.reading = false;
        (t.byte, t.byob_branch, t.canceled, t.branches, t.cancel)
    })?;
    for i in 0..2 {
        if !canceled[i] { ignore_throw(close_stream_if_open(cx, branches[i].0))?; }
    }
    if byte {
        for i in 0..2 {
            let sid = branches[i].0;
            if canceled[i] || !state(cx, sid, |_, s| !s.pull_intos.is_empty())? { continue; }
            if byob_branch == Some(i) && !view.is_undefined() {
                respond_view(cx, sid, view)?;
            } else {
                ignore_throw(respond_stream(cx, sid, Some(0), None))?;
            }
        }
    }
    if canceled != [true; 2] { cancel.settle_stream(cx, Ok(JsValue::UNDEFINED))?; }
    Ok(())
}

fn close_stream_if_open(cx: &mut JsContext, sid: u64) -> JsResult<()> {
    if state(cx, sid, |_, s| s.can_close_or_enqueue())? { close_stream(cx, sid)?; }
    Ok(())
}

pub(super) fn error_steps(cx: &mut JsContext, holder: ObjId) -> JsResult<()> {
    with_tee(cx, holder, |t| t.reading = false)
}

fn cancel_branch(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let holder = holder_of(cx, arg(a, 0))?;
    let branch = arg(a, 1).as_number().unwrap_or(0.) as usize;
    let (cancel, source, both) = with_tee(cx, holder, |t| {
        t.canceled[branch] = true;
        t.reasons[branch] = arg(a, 2);
        (t.cancel, t.source, (t.canceled == [true; 2]).then_some(t.reasons))
    })?;
    cancel.root(cx);
    if let Some(reasons) = both {
        let reasons = JsValue::from_obj(cx.vm.new_array(reasons.to_vec()));
        cx.root(reasons);
        let result = cancel_stream(cx, source, reasons)?;
        cancel.settle_stream(cx, Ok(result))?;
    }
    Ok(cancel.value())
}
