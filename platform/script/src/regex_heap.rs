use crate::heap::*;
use crate::makepad_regex::{ErrorKind, Regex, DEFAULT_MAX_SIZE};
use crate::regex::*;
use crate::value::*;

impl ScriptHeap {
    /// Create or intern a regex. If the same (pattern, flags) was already compiled,
    /// returns the existing ScriptRegex index.
    pub fn new_regex(&mut self, pattern: &str, flags_str: &str) -> Result<ScriptValue, String> {
        let flags = RegexFlags::parse(flags_str)?;
        let key = RegexInternKey {
            pattern: pattern.to_string(),
            flags,
        };

        // Check intern table first
        if let Some(idx) = self.regex_intern.get(&key) {
            return Ok((*idx).into());
        }

        let data = if self.has_allocation_budget() {
            const OPERATION: &str = "compiling a regex";
            let remaining = self.allocation_remaining();
            let max_size = Regex::max_size_for_heap_bytes(remaining);
            let data = match ScriptRegexData::new_with_max_size(pattern, flags, max_size) {
                Ok(data) => data,
                Err(err) if err.kind == ErrorKind::TooLarge && max_size < DEFAULT_MAX_SIZE => {
                    // The reduced bound proves the compile needs more than the
                    // remaining bytes. Record the refusal through the usual meter.
                    self.charge_allocation(remaining + 1, OPERATION);
                    return Ok(NIL);
                }
                Err(err) => return Err(err.to_string()),
            };
            if !self.charge_allocation(data.inner.heap_bytes(), OPERATION) {
                return Ok(NIL);
            }
            data
        } else {
            ScriptRegexData::new(pattern, flags)?
        };

        let idx = if let Some(re) = self.regexes_free.pop() {
            // re already has the correct generation from gc sweep
            self.regexes[re] = Some(data);
            re
        } else {
            crate::heap::reserve_free_list(&mut self.regexes_free, self.regexes.len() + 1);
            let (index, generation) = self.regexes.push(Some(data));
            ScriptRegex::new(index, generation)
        };

        self.regex_intern.insert(key, idx);
        Ok(idx.into())
    }

    /// Get a reference to a regex's data
    pub fn regex(&self, ptr: ScriptRegex) -> Option<&ScriptRegexData> {
        self.regexes[ptr].as_ref()
    }

    /// Get a mutable reference to a regex's data
    pub fn regex_mut(&mut self, ptr: ScriptRegex) -> Option<&mut ScriptRegexData> {
        self.regexes[ptr].as_mut()
    }
}
