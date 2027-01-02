use crate::{makepad_script::*, CompactStr};

/// A widget's text. Short text lives in the value, a long literal is shared with the script heap,
/// and text that keeps changing owns a buffer it writes into again: showing a text allocates
/// nothing for the first two, changing one nothing once its buffer is large enough.
#[derive(Clone)]
pub struct ArcStringMut(Text);

#[derive(Clone)]
enum Text {
    Compact(CompactStr),
    Script(ScriptRcString),
    /// Boxed, so a text that is never edited does not pay for the buffer's three words.
    Owned(Box<String>),
}

const _: () = assert!(std::mem::size_of::<ArcStringMut>() == 24);

impl Default for ArcStringMut {
    fn default() -> Self {
        Self(Text::Compact(CompactStr::new()))
    }
}

impl std::fmt::Debug for ArcStringMut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.as_ref())
    }
}

impl From<ScriptRcString> for ArcStringMut {
    /// Shares a long text; a short one is copied into the value.
    fn from(text: ScriptRcString) -> Self {
        Self(match CompactStr::try_inline(text.as_str()) {
            Some(short) => Text::Compact(short),
            None => Text::Script(text),
        })
    }
}

impl ArcStringMut {
    pub fn as_rc(&self) -> ScriptRcString {
        match &self.0 {
            Text::Script(text) => text.clone(),
            _ => ScriptRcString::from_str(self.as_ref()),
        }
    }

    /// The text as a `String` to edit. It stays one from then on.
    pub fn as_mut(&mut self) -> &mut String {
        if !matches!(self.0, Text::Owned(_)) {
            self.0 = Text::Owned(Box::new(self.as_ref().to_string()));
        }
        let Text::Owned(text) = &mut self.0 else { unreachable!() };
        text
    }

    /// Empties the text, for `push_str`. A long text that is replaced gets a buffer of its own:
    /// it may well be replaced again.
    pub fn as_mut_empty(&mut self) -> &mut Self {
        match &mut self.0 {
            Text::Owned(text) => text.clear(),
            Text::Compact(text) if text.is_inline() => text.clear(),
            _ => self.0 = Text::Owned(Box::default()),
        }
        self
    }

    pub fn push_str(&mut self, v: &str) {
        match &mut self.0 {
            Text::Owned(text) => text.push_str(v),
            Text::Compact(text) if text.is_empty() => *text = v.into(),
            Text::Compact(text) if text.len() + v.len() <= CompactStr::INLINE => text.push_str(v),
            _ => self.as_mut().push_str(v),
        }
    }

    pub fn set(&mut self, v: &str) {
        if v.len() <= CompactStr::INLINE && !matches!(self.0, Text::Owned(_)) {
            self.0 = Text::Compact(v.into());
        } else {
            self.as_mut_empty().push_str(v);
        }
    }

    pub fn as_ref(&self) -> &str {
        match &self.0 {
            Text::Compact(text) => text,
            Text::Script(text) => text.as_str(),
            Text::Owned(text) => text,
        }
    }
}

impl ScriptHook for ArcStringMut {}
impl ScriptNew for ArcStringMut {
    fn script_new(_vm: &mut ScriptVm) -> Self {
        Default::default()
    }
    fn script_type_check(_heap: &ScriptHeap, value: ScriptValue) -> bool {
        value.is_string_like()
    }
}

impl ScriptApply for ArcStringMut {
    fn script_apply(
        &mut self,
        vm: &mut ScriptVm,
        apply: &Apply,
        _scope: &mut Scope,
        value: ScriptValue,
    ) {
        // Same rationale as `String::script_apply` (see `prims.rs`):
        // text-bearing fields are canonically mutated by imperative setters
        // (`Label::set_text`, `Button::set_text`, etc.), so a re-walk that
        // carries no authored change should not clobber the runtime value with
        // the stale DSL literal. Only `Apply::Reload` gets to win, because
        // there the DSL itself changed.
        if apply.preserves_runtime_state() {
            return;
        }
        *self = match vm.heap().shared_string(value) {
            Some(text) => text.into(),
            // An inline string, or a number or other value as text.
            None => {
                let mut text = Self::default();
                if value.as_inline_string(|v| text.push_str(v)).is_none() {
                    text.set(&vm.cast_to_string(value));
                }
                text
            }
        };
    }

    fn script_to_value(&self, vm: &mut ScriptVm) -> ScriptValue {
        let s = self.as_ref();
        if let Some(val) = ScriptValue::from_inline_string(s) {
            return val;
        }
        vm.new_string(s).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_alloc::measured;

    const LONG: &str = "a caption of more than twenty-three bytes";

    #[test]
    fn every_way_to_change_a_text_leaves_that_text() {
        for start in ["", "OK", LONG] {
            let shared = || ArcStringMut::from(ScriptRcString::from_str(start));
            let owned = || { let mut text = shared(); text.as_mut(); text };
            for make in [&shared as &dyn Fn() -> ArcStringMut, &owned] {
                assert_eq!((make().as_ref(), make().as_rc().as_str()), (start, start));
                for v in ["", "Save", LONG] {
                    let mut text = make();
                    text.push_str(v);
                    assert_eq!(text.as_ref(), format!("{start}{v}"));
                    text.set(v);
                    assert_eq!(text.as_ref(), v);
                    text.as_mut().push('!');
                    assert_eq!(text.as_ref(), format!("{v}!"));
                    assert_eq!(text.as_mut_empty().as_ref(), "");
                }
            }
        }
    }

    #[test]
    fn a_text_from_a_script_does_not_allocate() {
        let mut cx = crate::Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            let mut text = ArcStringMut::default();
            let apply = |vm: &mut ScriptVm, text: &mut ArcStringMut, value: ScriptValue| {
                measured(|| text.script_apply(vm, &Apply::New, &mut Scope::empty(), value))
            };
            for literal in ["", "OK", "Cancel it", LONG] {
                let value = vm.new_string(literal);
                assert_eq!(apply(vm, &mut text, value), 0, "{literal:?}");
                assert_eq!(text.as_ref(), literal);
            }
            assert!(matches!(text.0, Text::Script(_)), "a long literal is the heap's own text");
            apply(vm, &mut text, ScriptValue::from_f64(1.5));
            assert_eq!(text.as_ref(), "1.5");
        });
    }

    #[test]
    fn a_changing_text_reuses_its_buffer() {
        let mut text = ArcStringMut::default();
        assert_eq!(measured(|| for v in ["Save", "", "exactly 23 bytes long!!"] { text.set(v) }), 0);
        assert_eq!(measured(|| text.set(LONG)), 1, "a long text set once");
        text.set(LONG);
        assert_eq!(measured(|| for v in ["OK", LONG, ""] { text.set(v) }), 0);
    }
}
