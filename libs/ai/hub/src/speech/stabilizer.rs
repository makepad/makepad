//! LocalAgreement-2 for successive decodes of the same growing utterance.

/// Keeps the display's confirmed text and the last decode's unconfirmed suffix.
#[derive(Default)]
pub struct LocalAgreement2 {
    confirmed: String,
    tentative: String,
}

impl LocalAgreement2 {
    /// Feed every hypothesis, including repeats. Concatenate the slices directly
    /// to display the partial, with any intervening space on the tentative side.
    pub fn update(&mut self, hypothesis: &str) -> (&str, &str) {
        let mut tail = hypothesis.trim();
        let mut current = tokens(tail).peekable();
        // Keep confirmed spelling and punctuation even if the decoder repunctuates.
        // A conflicting word breaks agreement until the prefix matches again.
        for (word, _) in tokens(&self.confirmed) {
            if word.starts_with(punctuation) {
                if let Some((_, rest)) = current.next_if(|(s, _)| s.starts_with(punctuation)) {
                    tail = rest;
                }
                continue;
            }
            match current.find(|(s, _)| !s.starts_with(punctuation)) {
                Some((heard, rest)) if word.eq_ignore_ascii_case(heard) => tail = rest,
                _ => {
                    self.tentative.clear();
                    return (&self.confirmed, &self.tentative);
                }
            }
        }

        let mut pending = tail;
        for ((previous, _), (word, rest)) in tokens(&self.tentative).zip(current) {
            if previous != word {
                break;
            }
            pending = rest;
        }
        self.confirmed.push_str(&tail[..tail.len() - pending.len()]);
        self.tentative.clear();
        self.tentative.push_str(pending);
        (&self.confirmed, &self.tentative)
    }

    /// Start a new utterance after a final result or cancellation.
    pub fn reset(&mut self) {
        self.confirmed.clear();
        self.tentative.clear();
    }
}

fn punctuation(c: char) -> bool {
    matches!(c, '.' | ',' | ':' | ';' | '?' | '!' | '…' | '。' | '，' | '、' | '？' | '！' | '：' | '；')
}

/// Each whole word or punctuation mark paired with the exact text after it.
fn tokens(mut text: &str) -> impl Iterator<Item = (&str, &str)> {
    std::iter::from_fn(move || {
        let start = text.trim_start();
        let first = start.chars().next()?;
        let end = if punctuation(first) {
            first.len_utf8()
        } else {
            start.find(|c: char| c.is_whitespace() || punctuation(c)).unwrap_or(start.len())
        };
        let (word, rest) = start.split_at(end);
        text = rest;
        Some((word, rest))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_agreement_commits_stable_prefix_without_flicker() {
        let mut words = LocalAgreement2::default();
        assert_eq!(words.update(" Open Notes "), ("", "Open Notes"));
        assert_eq!(words.update("Open Notebook"), ("Open", " Notebook"));
        assert_eq!(words.update("Open Notebook now"), ("Open Notebook", " now"));
        assert_eq!(words.update("Close Notebook now"), ("Open Notebook", ""));
        assert_eq!(words.update("Open Notebook now"), ("Open Notebook", " now"));
        assert_eq!(words.update("Open Notebook now"), ("Open Notebook now", ""));
        assert_eq!(words.update(""), ("Open Notebook now", ""));
        words.reset();
        assert_eq!(words.update("Open Notebook now"), ("", "Open Notebook now"));
    }

    #[test]
    fn punctuation_changes_independently_of_words() {
        let mut words = LocalAgreement2::default();
        assert_eq!(words.update("Café."), ("", "Café."));
        assert_eq!(words.update("Café, please"), ("Café", ", please"));
        assert_eq!(words.update("Café, please!"), ("Café, please", "!"));
        assert_eq!(words.update("Café please now"), ("Café, please", " now"));
        words.reset();
        assert_eq!(words.update("你好。"), ("", "你好。"));
        assert_eq!(words.update("你好，世界"), ("你好", "，世界"));
    }
}
