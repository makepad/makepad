//! `JSON.rawJSON`, `JSON.isRawJSON`, and the source text `JSON.parse` shows a
//! reviver (ES2026 §25.5: JSON.parse source text access).
//!
//! With a reviver, the parser keeps the tree of `Source` records beside the
//! values it builds: the text span of each primitive and the identity of
//! each array and object. A reviver call then gets `{ source }` for a
//! primitive that is still the value its text stands for, so a number too
//! large or too precise for a double can be read back exactly. Without a
//! reviver no record is made.

use super::arg;
use super::json::parse_whole;
use crate::atom::Atom;
use crate::error::{ErrorKind, JsResult};
use crate::js_string::StrBuf;
use crate::object::{ObjectKind, PropFlags, SlotValue};
use crate::value::{JsValue, ObjId};
use crate::vm::JsContext;
use std::ops::Range;

/// What `JSON.parse` read a value from. Children are indices in `Sources`.
pub(super) enum Source {
    /// A primitive: where its text is.
    Leaf(Range<usize>, JsValue),
    Array(ObjId, Vec<u32>),
    /// The entries are sorted by key, and a repeated key keeps its last one.
    Object(ObjId, Vec<(Atom, u32)>),
}

/// The records of one text, children before their parent.
#[derive(Default)]
pub(super) struct Sources {
    nodes: Vec<Source>,
    /// The values read that no closed array or object contains yet.
    loose: Vec<u32>,
}

impl Sources {
    pub(super) fn push(&mut self, source: Source) {
        self.loose.push(self.nodes.len() as u32);
        self.nodes.push(source);
    }

    /// The last `count` values read, which become one container's.
    pub(super) fn take(&mut self, count: usize) -> Vec<u32> {
        self.loose.split_off(self.loose.len() - count)
    }

    /// The record of the whole text.
    pub(super) fn whole(&self) -> Option<u32> {
        self.loose.last().copied()
    }

    pub(super) fn get(&self, id: u32) -> &Source {
        &self.nodes[id as usize]
    }

    pub(super) fn element(&self, id: u32, index: usize) -> Option<u32> {
        match self.get(id) {
            Source::Array(_, items) => items.get(index).copied(),
            _ => None,
        }
    }

    /// O(log entries).
    pub(super) fn entry(&self, id: u32, key: Atom) -> Option<u32> {
        let Source::Object(_, entries) = self.get(id) else { return None };
        entries.binary_search_by_key(&key.0, |entry| entry.0 .0).ok().map(|at| entries[at].1)
    }

    /// Roots every object and key until the calling native returns. The
    /// reviver can drop them from the result, and an id that was reused
    /// would pass for the parsed value.
    pub(super) fn root(&self, cx: &mut JsContext<'_>) {
        for node in &self.nodes {
            match node {
                Source::Leaf(_, value) => { cx.root(*value); }
                Source::Array(o, _) => {
                    cx.root(JsValue::from_obj(*o));
                }
                Source::Object(o, entries) => {
                    cx.root(JsValue::from_obj(*o));
                    for (key, _) in entries {
                        cx.root_atom(*key);
                    }
                }
            }
        }
    }
}

impl Source {
    pub(super) fn object(obj: ObjId, keys: Vec<Atom>, values: Vec<u32>) -> Self {
        let mut entries: Vec<(Atom, u32)> = keys.into_iter().zip(values).collect();
        // Stable, then reversed: the first of each run is the last one read.
        entries.sort_by_key(|entry| entry.0 .0);
        entries.reverse();
        entries.dedup_by_key(|entry| entry.0);
        entries.reverse();
        Source::Object(obj, entries)
    }

    /// Whether `value` is still what was parsed here: the same object, or a
    /// primitive that is `SameValue` to what the text stands for.
    pub(super) fn is(&self, cx: &JsContext<'_>, value: JsValue) -> bool {
        match self {
            Source::Array(o, _) | Source::Object(o, _) => value.as_obj() == Some(*o),
            Source::Leaf(_, parsed) => cx.vm.same_value(*parsed, value),
        }
    }
}

/// The third argument of a reviver call: `{ source }` for an unchanged
/// primitive, and an empty object for anything else.
pub(super) fn context(cx: &mut JsContext<'_>, source: Option<&Source>, text: &str, surrogates: &[(usize, u16)]) -> JsValue {
    let context = cx.vm.new_object();
    if let Some(Source::Leaf(span, _)) = source {
        let key = cx.vm.atoms.intern("source");
        let value = if surrogates.is_empty() {
            cx.vm.new_string(&text[span.clone()])
        } else {
            let mut out = crate::wtf16::Utf16Builder::new();
            out.push_source(text, surrogates, span.start, span.end);
            out.finish_value(cx.vm)
        };
        cx.vm.define_value(context, key, value, PropFlags::DEFAULT);
    }
    JsValue::from_obj(context)
}

/// `JSON.rawJSON(text)`: a frozen, prototype-less object that `stringify`
/// writes as `text` itself. The text is one JSON primitive with no white
/// space around it.
pub(super) fn raw_json(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let text = cx.to_string(arg(args, 0))?;
    let blank = |b: Option<&u8>| matches!(b, None | Some(b'\t' | b'\n' | b'\r' | b' '));
    let bytes = text.as_bytes();
    if blank(bytes.first()) || blank(bytes.last()) {
        return Err(cx.vm.throw_error(ErrorKind::SyntaxError, "Raw JSON text is empty or has white space around it"));
    }
    if matches!(bytes[0], b'{' | b'[') {
        return Err(cx.vm.throw_error(ErrorKind::SyntaxError, "Raw JSON text is not a primitive value"));
    }
    parse_whole(cx, &text)?;
    let raw = cx.vm.alloc_object(None, ObjectKind::RawJson);
    let key = cx.vm.atoms.intern("rawJSON");
    let value = cx.vm.new_string(&text);
    cx.vm.define_value(raw, key, value, PropFlags(PropFlags::ENUMERABLE));
    cx.vm.heap.obj_mut(raw).set_extensible(false);
    Ok(JsValue::from_obj(raw))
}

/// The text of the raw JSON object `v`, and `None` for any other value.
pub(super) fn raw_text(cx: &mut JsContext<'_>, v: JsValue) -> Option<StrBuf> {
    let o = v.as_obj().filter(|o| matches!(cx.vm.heap.obj(*o).kind, ObjectKind::RawJson))?;
    let key = cx.vm.atoms.intern("rawJSON");
    match cx.vm.get_own(o, key) {
        Some((SlotValue::Data(text), _)) => text.as_str_id().map(|id| cx.vm.heap.str_buf(id)),
        _ => None,
    }
}

pub(super) fn is_raw_json(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    Ok(JsValue::from_bool(raw_text(cx, arg(args, 0)).is_some()))
}
