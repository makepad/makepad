//! Input stream preprocessing, shared by network chunks and document.write.

use super::Tokenizer;

/// WHATWG HTML §13.2.3.5. A CR is emitted immediately, even at a chunk
/// boundary. Only an immediately following LF is suppressed.
fn append_normalized(output: &mut String, mut text: &str, pending_cr: &mut bool) {
    if text.is_empty() {
        return;
    }
    if *pending_cr {
        text = text.strip_prefix('\n').unwrap_or(text);
    }
    *pending_cr = text.ends_with('\r');
    while let Some((before, after)) = text.split_once('\r') {
        output.push_str(before);
        output.push('\n');
        text = after.strip_prefix('\n').unwrap_or(after);
    }
    output.push_str(text);
}

impl Tokenizer {
    /// Appends decoded input. May be mixed with [`Self::push_bytes`].
    pub fn feed(&mut self, text: &str) {
        if self.partial_len != 0 {
            self.push_bytes(text.as_bytes());
        } else {
            self.append_decoded(text);
        }
    }

    /// Input is already newline-normalized. Count each byte at most once,
    /// on script start tags and when discarding consumed chunks.
    pub(crate) fn source_line(&mut self) -> u32 {
        let lines = self.input.as_bytes()[self.line_cursor..self.pos].iter().filter(|&&b| b == b'\n').count();
        self.line = self.line.saturating_add(lines as u32);
        self.line_cursor = self.pos;
        self.line
    }

    fn append_decoded(&mut self, mut text: &str) {
        if self.strip_bom && !text.is_empty() {
            self.strip_bom = false;
            text = text.strip_prefix('\u{feff}').unwrap_or(text);
        }
        // Positions always refer to UTF-8 boundaries. Rebase pending writes
        // too, so a paused script does not retain already parsed chunks.
        if self.pos != 0 && self.pos >= self.input.len() - self.pos
            && self.insertion_points.last().is_none_or(|&(point, _)| point >= self.pos)
        {
            self.source_line();
            self.line_cursor = 0;
            self.input.drain(..self.pos);
            for (at, _) in &mut self.insertion_points {
                *at -= self.pos;
            }
            self.pos = 0;
        }
        append_normalized(&mut self.input, text, &mut self.pending_cr);
    }

    /// Accepts any UTF-8 byte split, retaining at most three undecoded bytes.
    /// Each malformed subsequence produces one replacement character.
    pub fn push_bytes(&mut self, mut bytes: &[u8]) {
        if self.partial_len != 0 {
            // Complete the one scalar straddling this boundary. On a bad
            // continuation the offending byte starts the next subsequence.
            let mut scalar = self.partial;
            while let Some((&next, rest)) = bytes.split_first() {
                scalar[self.partial_len] = next;
                match std::str::from_utf8(&scalar[..=self.partial_len]) {
                    Ok(text) => {
                        self.partial_len = 0;
                        self.append_decoded(text);
                        bytes = rest;
                        break;
                    }
                    Err(e) if e.error_len().is_some() => {
                        self.partial_len = 0;
                        self.append_decoded("\u{fffd}");
                        break;
                    }
                    Err(_) => {
                        self.partial_len += 1;
                        bytes = rest;
                    }
                }
            }
            self.partial = scalar;
        }
        while !bytes.is_empty() {
            match std::str::from_utf8(bytes) {
                Ok(text) => {
                    self.append_decoded(text);
                    break;
                }
                Err(e) => {
                    let (valid, tail) = bytes.split_at(e.valid_up_to());
                    self.append_decoded(std::str::from_utf8(valid).expect("validated UTF-8 prefix"));
                    let Some(len) = e.error_len() else {
                        self.partial[..tail.len()].copy_from_slice(tail);
                        self.partial_len = tail.len();
                        break;
                    };
                    self.append_decoded("\u{fffd}");
                    bytes = &tail[len..];
                }
            }
        }
    }

    /// Finishes decoding. The caller drains tokens through [`Self::next_token`].
    pub fn finish(&mut self) {
        if self.partial_len != 0 {
            self.partial_len = 0;
            self.append_decoded("\u{fffd}");
        }
        self.eof = true;
    }

    /// Declares the end of the input.
    pub fn set_eof(&mut self) {
        self.finish();
    }

    /// Inserts text at the innermost script's insertion point. Later calls
    /// insert after earlier ones, as `document.write` does.
    pub fn insert_at_cursor(&mut self, text: &str) {
        let (at, cr) = match self.insertion_points.last_mut() {
            Some((at, cr)) => (*at, cr),
            None => (self.pos, &mut self.pending_write_cr),
        };
        let mut normalized = String::new();
        let text = if *cr || text.contains('\r') {
            append_normalized(&mut normalized, text, cr);
            normalized.as_str()
        } else {
            text
        };
        self.input.insert_str(at, text);
        // Every outer insertion point lies at or after the innermost one.
        for (point, _) in &mut self.insertion_points {
            *point += text.len();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokenizer::Token;

    #[test]
    fn numeric_references_release_consumed_digits_on_every_chunk() {
        let mut tokenizer = Tokenizer::new();
        tokenizer.push_bytes(b"&#x");
        assert_eq!(tokenizer.next_token(), None);
        let zeros = [b'0'; 1024];
        for _ in 0..128 {
            tokenizer.push_bytes(&zeros);
            assert_eq!(tokenizer.next_token(), None);
            assert_eq!(tokenizer.pos, tokenizer.input.len());
            assert!(tokenizer.input.len() <= zeros.len() + 3);
        }
        tokenizer.push_bytes(b"41;");
        tokenizer.finish();
        assert_eq!(tokenizer.next_token(), Some(Token::Text("A".into())));
        assert_eq!(tokenizer.next_token(), Some(Token::Eof));
    }
}
