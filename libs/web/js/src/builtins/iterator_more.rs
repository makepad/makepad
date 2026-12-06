//! `Iterator.prototype.includes`, `join`, `chunks` and `windows`: two
//! consuming methods and two helpers that hand out Arrays of consecutive
//! values (the iterator includes, join and chunking proposals).

use super::iterator::{close, IteratorRecord};
use super::iterator_helpers::{data, guard, new_helper, HelperData, HelperKind, HelperState, HELPER};
use super::{arg, methods};
use crate::atom::Atom;
use crate::error::JsResult;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

/// The largest chunk or window: an Array's largest length.
const MAX_SIZE: f64 = 4_294_967_295.0;

const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

pub(super) fn install(vm: &mut Vm, proto: ObjId) {
    methods(vm, proto, &[("includes", 1, includes), ("join", 1, join), ("chunks", 1, buffered::<false>), ("windows", 1, buffered::<true>)]);
}

fn receiver(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<()> {
    if this.is_object() { Ok(()) } else { Err(cx.vm.type_error("Iterator method called on a non-object")) }
}

/// `includes(searchElement, skippedElements)`: SameValueZero against each
/// value after the first `skippedElements`; a match closes the iterator.
fn includes(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    receiver(cx, this)?;
    let (search, skipped) = (arg(args, 0), arg(args, 1));
    // No coercion: only an integral Number or an infinity counts.
    let to_skip = match skipped.as_number() {
        _ if skipped.is_undefined() => 0.0,
        Some(n) if n.is_infinite() || n.fract() == 0.0 => n,
        _ => {
            close(cx, this, true)?;
            return Err(cx.vm.type_error("skippedElements must be an integral number"));
        }
    };
    if to_skip < 0.0 || (to_skip.is_finite() && to_skip > MAX_SAFE_INTEGER) {
        close(cx, this, true)?;
        return Err(cx.vm.range_error("skippedElements is out of range"));
    }
    let next = cx.get_v(this, Atom::NEXT)?;
    let source = IteratorRecord { object: this, next: cx.root(next) };
    let mut skipped = 0.0;
    while let Some(v) = source.step(cx)? {
        if skipped < to_skip {
            skipped += 1.0;
        } else if cx.vm.same_value_zero(v, search) {
            close(cx, this, false)?;
            return Ok(JsValue::TRUE);
        }
    }
    Ok(JsValue::FALSE)
}

/// `join(separator)`: the string forms of the values, `null` and
/// `undefined` as empty strings, with `separator` (default `,`) between.
fn join(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    receiver(cx, this)?;
    let separator = match arg(args, 0) {
        s if s.is_undefined() => ",".into(),
        s => {
            let text = cx.to_string(s);
            guard(cx, this, text)?
        }
    };
    let next = cx.get_v(this, Atom::NEXT)?;
    let source = IteratorRecord { object: this, next: cx.root(next) };
    let mut out = String::new();
    let mut first = true;
    while let Some(v) = source.step(cx)? {
        if !first {
            out.push_str(&separator);
        }
        first = false;
        if !v.is_nullish() {
            let text = cx.to_string(v);
            out.push_str(&guard(cx, this, text)?);
        }
        cx.vm.check_string_len(out.len())?;
    }
    Ok(cx.vm.new_string(&out))
}

/// `chunks(size)` and `windows(size, undersized)`: the size is an
/// integral Number from 1 to 2^32 - 1, with no coercion; a refused
/// argument closes the iterator. The helper keeps the values of the open
/// chunk or window in `buffer`, its size in `remaining`, and whether a
/// short last window is handed out (`"allow-partial"`) in `counter`.
fn buffered<const WINDOWS: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    receiver(cx, this)?;
    let size = match arg(args, 0).as_number() {
        Some(n) if n.is_finite() && n.fract() == 0.0 => n,
        _ => {
            close(cx, this, true)?;
            return Err(cx.vm.type_error("The size must be an integral number"));
        }
    };
    if !(1.0..=MAX_SIZE).contains(&size) {
        close(cx, this, true)?;
        return Err(cx.vm.range_error("The size must be between 1 and 2^32 - 1"));
    }
    let mut partial = false;
    let undersized = arg(args, 1);
    if WINDOWS && !undersized.is_undefined() {
        let mode = undersized.as_str_id().map(|s| cx.vm.heap.str(s).clone());
        partial = match mode.as_deref() {
            Some("only-full") => false,
            Some("allow-partial") => true,
            _ => {
                close(cx, this, true)?;
                return Err(cx.vm.type_error("undersized must be \"only-full\" or \"allow-partial\""));
            }
        };
    }
    let next = cx.get_v(this, Atom::NEXT)?;
    let data = HelperData {
        kind: if WINDOWS { HelperKind::Windows } else { HelperKind::Chunks },
        state: HelperState::Start,
        underlying: this,
        next,
        func: JsValue::UNDEFINED,
        counter: f64::from(u8::from(partial)),
        remaining: size,
        inner: None,
        buffer: Vec::new(),
    };
    Ok(new_helper(cx, HELPER, data))
}

/// One step of a `chunks` or `windows` helper: pulls values until a chunk
/// or window is full. An exhausted source hands out what a chunk holds
/// (or a window that never filled, when partial ones are allowed) and
/// ends the helper: a size of 0 marks that the source is not asked again.
pub(super) fn step_buffered(cx: &mut JsContext<'_>, id: ObjId, source: IteratorRecord) -> JsResult<Option<JsValue>> {
    let helper = data(cx.vm, id);
    let (windows, size, partial) = (helper.kind == HelperKind::Windows, helper.remaining as usize, helper.counter != 0.0);
    if size == 0 {
        return Ok(None);
    }
    loop {
        let Some(v) = source.step(cx)? else {
            let helper = data(cx.vm, id);
            helper.remaining = 0.0;
            let rest = std::mem::take(&mut helper.buffer);
            let short = if windows { partial && rest.len() < size } else { true };
            if rest.is_empty() || !short {
                return Ok(None);
            }
            return Ok(Some(JsValue::from_obj(cx.vm.new_array(rest))));
        };
        let buffer = &mut data(cx.vm, id).buffer;
        if windows && buffer.len() == size {
            buffer.remove(0);
        }
        buffer.push(v);
        if buffer.len() == size {
            let items = if windows { buffer.clone() } else { std::mem::take(buffer) };
            cx.vm.check_alloc(items.len().saturating_mul(8))?;
            return Ok(Some(JsValue::from_obj(cx.vm.new_array(items))));
        }
    }
}
