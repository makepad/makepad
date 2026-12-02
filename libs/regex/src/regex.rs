use {
    super::{
        compile, dfa,
        error::{Error, Result},
        input::{Cursor as _, Input},
        nfa, parse,
        prog::{Inst, Prog},
    },
    std::{cell::RefCell, sync::{Arc, OnceLock}},
};

#[derive(Clone, Debug)]
pub struct Regex {
    shared: Arc<Shared>,
    dfa_cache: RefCell<dfa::Cache>,
    rev_dfa_cache: RefCell<dfa::Cache>,
    nfa_cache: RefCell<nfa::Allocs>,
}

impl Regex {
    /// Convert byte headroom to a limit on expanded nodes and program instructions.
    /// Each needs at least one slot. The three completed programs, class payloads,
    /// and their caches are charged together at their actual capacities.
    pub fn max_size_for_heap_bytes(bytes: usize) -> usize {
        let slot_bytes = size_of::<super::ast::Op>().min(size_of::<Inst>());
        crate::DEFAULT_MAX_SIZE.min(bytes / slot_bytes)
    }

    /// Heap payload of the compiled programs and their preallocated execution caches.
    /// Match-time scratch and allocator bookkeeping are outside the compile charge.
    pub fn heap_bytes(&self) -> usize {
        let shared = &self.shared;
        let programs = shared.program_bytes.get_or_init(|| {
            let mut bytes = size_of::<Shared>();
            for prog in [&shared.dfa_prog, &shared.rev_dfa_prog, &shared.nfa_prog] {
                bytes += prog.insts.capacity() * size_of::<Inst>() + prog.byte_classes.len();
            }
            // The byte-based programs encode classes in their instructions. Only
            // the NFA retains separately allocated character-class bounds.
            for inst in &shared.nfa_prog.insts {
                if let Inst::Class(inst) = inst {
                    bytes += inst.class.heap_bytes();
                }
            }
            bytes
        });
        *programs + self.dfa_cache.borrow().program_cache_bytes()
            + self.rev_dfa_cache.borrow().program_cache_bytes()
            + self.nfa_cache.borrow().program_cache_bytes()
    }

    pub fn new(pattern: &str) -> Result<Self> {
        Self::new_with_options(
            pattern,
            parse::Options {
                multiline: true,
                dot_all: true,
                ..parse::Options::default()
            },
        )
    }

    pub fn new_with_options(pattern: &str, options: parse::Options) -> Result<Self> {
        let mut parse_cache = parse::Allocs::new();
        let ast = parse::parse(pattern, options, &mut parse_cache)?;
        Self::from_ast(ast, options, pattern.len())
    }

    #[cfg(test)]
    pub(crate) fn from_test_ast(ast: Vec<super::ast::Op>) -> Self {
        Self::from_ast(ast, parse::Options::default(), 0).expect("a known-good pattern compiles")
    }

    fn from_ast(
        ast: Vec<super::ast::Op>,
        options: parse::Options,
        pattern_end: usize,
    ) -> Result<Self> {
        let too_large = || Error::too_large(pattern_end, options.max_size);
        if ast.len() > options.max_size {
            return Err(too_large());
        }
        let compile_options = compile::Options {
            ascii_word_boundary: options.ascii_word_boundary,
            max_size: options.max_size,
            ..compile::Options::default()
        };
        let mut compile_cache = compile::Allocs::new();
        let dfa_prog = compile::compile(
            &ast,
            compile::Options {
                dot_star: true,
                ignore_caps: true,
                byte_based: true,
                ..compile_options
            },
            &mut compile_cache,
        )
        .ok_or_else(too_large)?;
        let rev_dfa_prog = compile::compile(
            &ast,
            compile::Options {
                ignore_caps: true,
                byte_based: true,
                reversed: true,
                ..compile_options
            },
            &mut compile_cache,
        )
        .ok_or_else(too_large)?;
        let nfa_prog = compile::compile(&ast, compile_options, &mut compile_cache)
            .ok_or_else(too_large)?;
        let dfa_cache = dfa::Cache::new(&dfa_prog);
        let rev_dfa_cache = dfa::Cache::new(&rev_dfa_prog);
        let nfa_cache = nfa::Allocs::new(&nfa_prog);
        Ok(Self {
            shared: Arc::new(Shared {
                program_bytes: OnceLock::new(),
                dfa_prog,
                rev_dfa_prog,
                nfa_prog,
            }),
            dfa_cache: RefCell::new(dfa_cache),
            rev_dfa_cache: RefCell::new(rev_dfa_cache),
            nfa_cache: RefCell::new(nfa_cache),
        })
    }

    /// The match that ends first: its end is the earliest position where any
    /// match completes, its start the leftmost start of a match ending there.
    /// A scan resumes after it; `run` reports the match that ends last.
    pub fn earliest_match<'a, I: Input<'a>>(&self, input: I) -> Option<(usize, usize)> {
        match dfa::run(
            &self.shared.dfa_prog,
            input.cursor_start(),
            dfa::Options { want_first_match: true, ..Default::default() },
            &mut self.dfa_cache.borrow_mut(),
        ) {
            Ok(None) => return None,
            Ok(Some(end)) => {
                if let Some(start) = self.reverse_start(&input, end) {
                    return Some((start, end));
                }
            }
            Err(_) => {}
        }
        let mut slots = [None; 2];
        let found = nfa::run(
            &self.shared.nfa_prog,
            input.cursor_start(),
            nfa::Options { want_first_match: true, ..Default::default() },
            &mut slots,
            &mut self.nfa_cache.borrow_mut(),
        );
        if found {
            slots[0].zip(slots[1])
        } else {
            None
        }
    }

    fn reverse_start<'a, I: Input<'a>>(&self, input: &I, end: usize) -> Option<usize> {
        let result = dfa::run(
            &self.shared.rev_dfa_prog,
            input.cursor_at(end).rev(),
            dfa::Options { want_last_match: true, ..Default::default() },
            &mut self.rev_dfa_cache.borrow_mut(),
        );
        match result {
            Ok(Some(start)) => Some(start),
            Ok(None) => {
                debug_assert!(false, "forward DFA match has no reverse start");
                None
            }
            Err(_) => None,
        }
    }

    pub fn run<'a, I: Input<'a>>(&self, input: I, slots: &mut [Option<usize>]) -> bool {
        match dfa::run(
            &self.shared.dfa_prog,
            input.cursor_start(),
            dfa::Options { want_first_match: slots.is_empty(), ..Default::default() },
            &mut self.dfa_cache.borrow_mut(),
        ) {
            Ok(None) => return false,
            Ok(Some(end)) => {
                if slots.is_empty() {
                    return true;
                }
                if let Some(start) = self.reverse_start(&input, end) {
                    if slots.len() > 2 {
                        return nfa::run(
                            &self.shared.nfa_prog,
                            input.cursor_at(start),
                            nfa::Options { end: Some(end), ..Default::default() },
                            slots,
                            &mut self.nfa_cache.borrow_mut(),
                        );
                    }
                    if slots.len() == 2 {
                        slots[0] = Some(start);
                        slots[1] = Some(end);
                    }
                    return true;
                }
            }
            Err(_) => {}
        }
        nfa::run(
            &self.shared.nfa_prog,
            input.cursor_start(),
            nfa::Options { want_first_match: slots.is_empty(), ..Default::default() },
            slots,
            &mut self.nfa_cache.borrow_mut(),
        )
    }
}

#[derive(Debug)]
struct Shared {
    program_bytes: OnceLock<usize>,
    dfa_prog: Prog,
    rev_dfa_prog: Prog,
    nfa_prog: Prog,
}

#[cfg(test)]
mod tests {
    use super::{nfa, Input, Regex};
    use crate::{Cursor, ParseOptions};

    fn nfa_match<const N: usize>(
        regex: &Regex,
        cursor: impl Cursor,
        want_first_match: bool,
    ) -> Option<[Option<usize>; N]> {
        let mut slots = [None; N];
        nfa::run(
            &regex.shared.nfa_prog,
            cursor,
            nfa::Options { want_first_match, ..Default::default() },
            &mut slots,
            &mut regex.nfa_cache.borrow_mut(),
        )
        .then_some(slots)
    }

    #[test]
    fn second_passes_read_the_whole_text() {
        let cases = [
            (r"(a)\B", "ab", Some((0, 1))),
            (r"\B(b)", "ab", Some((1, 2))),
            ("^(a)$", "a", Some((0, 1))),
            ("(a)$", "ab", None),
            (r"\b(0)", "0", Some((0, 1))),
            (r"\b(0)", " 0", Some((1, 2))),
            (r"\b(0)", "a0", None),
            (r"\b(0)", "0a", Some((0, 1))),
        ];
        for (pattern, text, span) in cases {
            let regex = Regex::new(pattern).unwrap();
            let expected = span.map(|(s, e)| [Some(s), Some(e), Some(s), Some(e)]);
            assert_eq!(nfa_match(&regex, text.cursor_start(), false), expected,
                "whole-input captures for {pattern} on {text:?}");
            let mut slots = [None; 4];
            let found = regex.run(text, &mut slots);
            assert_eq!(found.then_some(slots), expected, "captures for {pattern} on {text:?}");
        }

        let repeat = Regex::new("(a+)").unwrap();
        let mut slots = [None; 4];
        assert!(nfa::run(
            &repeat.shared.nfa_prog,
            "zaaa".cursor_at(1),
            nfa::Options { end: Some(3), ..Default::default() },
            &mut slots,
            &mut repeat.nfa_cache.borrow_mut(),
        ));
        assert_eq!(slots, [Some(1), Some(3), Some(1), Some(3)], "capture stops at the bound");
    }

    #[test]
    fn word_boundaries_agree_in_both_directions() {
        for pattern in [r"\b0", r"0\b", r"\b0\b", "^0$"] {
            let regex = Regex::new(pattern).unwrap();
            for text in ["0", " 0", "a0", "0a", "a 0 b"] {
                let expected = nfa_match::<2>(&regex, text.cursor_start(), false);
                let mut slots = [None; 2];
                let found = regex.run(text, &mut slots);
                assert_eq!(found.then_some(slots), expected, "span for {pattern} on {text:?}");
                let first = nfa_match::<2>(&regex, text.cursor_start(), true)
                    .and_then(|s| s[0].zip(s[1]));
                assert_eq!(regex.earliest_match(text), first, "earliest {pattern} on {text:?}");
                if text == "0" {
                    assert_eq!(expected, Some([Some(0), Some(1)]), "whole digit for {pattern}");
                }
            }
        }

        let boundary = Regex::new(r"\b").unwrap();
        let ascii = Regex::new_with_options(r"\b", ParseOptions {
            ascii_word_boundary: true,
            ..Default::default()
        }).unwrap();
        for (text, positions) in [
            (".", &[][..]), ("", &[]), ("a", &[0, 1]), (". ", &[]), ("a.", &[0, 1]),
            ("\u{0}0", &[1, 2]),
        ] {
            let first = positions.first().copied();
            assert_eq!(boundary.earliest_match(text), first.map(|p| (p, p)), "first boundary in {text:?}");
            for &p in positions {
                assert_eq!(boundary.reverse_start(&text, p), Some(p), "reverse boundary at {p} in {text:?}");
            }
            let mut cursor = text.cursor_start();
            loop {
                let at = cursor.index();
                let expected = positions.iter().copied().find(|&p| p >= at)
                    .map(|p| [Some(p), Some(p)]);
                let ascii_match = nfa_match(&ascii, cursor.clone(), true);
                assert_eq!(ascii_match, expected, "ASCII boundary in {text:?} from {at}");
                assert_eq!(nfa_match(&boundary, cursor.clone(), true), ascii_match,
                    "Unicode boundary in {text:?} from {at}");
                if !cursor.move_next_char() {
                    break;
                }
            }
        }
    }
}
