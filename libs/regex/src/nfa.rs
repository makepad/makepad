use super::{
    input::Cursor,
    prog::{InstPtr, Pred, Prog},
    sparse_set::SparseSet,
};

#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    pub want_first_match: bool,
    /// Stop consuming at this absolute index. Assertions still see the whole input.
    pub end: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct Allocs {
    current_threads: Threads,
    next_threads: Threads,
    add_thread_stack: Vec<AddThreadFrame>,
}

impl Allocs {
    pub(crate) fn program_cache_bytes(&self) -> usize {
        let bytes = |threads: &Threads| {
            threads.inst.heap_bytes() + threads.slots.row_of.capacity() * size_of::<u32>()
        };
        bytes(&self.current_threads) + bytes(&self.next_threads)
    }

    pub fn new(prog: &Prog) -> Self {
        Self {
            current_threads: Threads::new(prog.insts.len()),
            next_threads: Threads::new(prog.insts.len()),
            add_thread_stack: Vec::new(),
        }
    }
}

pub fn run<C: Cursor>(
    prog: &Prog,
    cursor: C,
    options: Options,
    slots: &mut [Option<usize>],
    allocs: &mut Allocs,
) -> bool {
    Nfa {
        prog,
        cursor,
        want_first_match: options.want_first_match,
        end: options.end,
        curr_threads: &mut allocs.current_threads,
        next_threads: &mut allocs.next_threads,
        add_thread_stack: &mut allocs.add_thread_stack,
    }
    .run(slots)
}

#[derive(Debug)]
struct Nfa<'a, C: Cursor> {
    prog: &'a Prog,
    cursor: C,
    want_first_match: bool,
    end: Option<usize>,
    curr_threads: &'a mut Threads,
    next_threads: &'a mut Threads,
    add_thread_stack: &'a mut Vec<AddThreadFrame>,
}

impl<'a, C: Cursor> Nfa<'a, C> {
    fn run(&mut self, slots: &mut [Option<usize>]) -> bool {
        use {super::prog::Inst, std::mem};

        let width = self.prog.slot_count.min(slots.len());
        self.curr_threads.inst.clear();
        self.curr_threads.slots.start(width);
        self.next_threads.inst.clear();
        self.next_threads.slots.start(width);
        let mut matched = false;
        loop {
            if !matched {
                AddThreadView {
                    prog: &self.prog,
                    cursor: &mut self.cursor,
                    stack: &mut self.add_thread_stack,
                }
                .add_thread(&mut self.next_threads, self.prog.start, slots);
            }
            mem::swap(&mut self.curr_threads, &mut self.next_threads);
            self.next_threads.inst.clear();
            self.next_threads.slots.clear();
            if self.curr_threads.inst.is_empty() {
                break;
            }
            let c = if self.end.is_some_and(|end| self.cursor.index() >= end) {
                None
            } else {
                self.cursor.current_char()
            };
            if c.is_some() {
                self.cursor.move_next_char();
            }
            let mut view = AddThreadView {
                prog: &self.prog,
                cursor: &mut self.cursor,
                stack: &mut self.add_thread_stack,
            };
            for &inst in self.curr_threads.inst.as_slice() {
                match &self.prog.insts[inst] {
                    Inst::Match => {
                        slots[..width].copy_from_slice(self.curr_threads.slots.get(inst));
                        if self.want_first_match {
                            return true;
                        }
                        matched = true;
                        break;
                    }
                    Inst::ByteRange(_) => panic!(),
                    Inst::Char(inst_ref) => {
                        if c.map_or(false, |c| c == inst_ref.c) {
                            view.add_thread(
                                &mut self.next_threads,
                                inst_ref.out,
                                self.curr_threads.slots.get_mut(inst),
                            );
                        }
                    }
                    Inst::Class(inst_ref) => {
                        if c.map_or(false, |c| inst_ref.class.contains(c)) {
                            view.add_thread(
                                &mut self.next_threads,
                                inst_ref.out,
                                self.curr_threads.slots.get_mut(inst),
                            );
                        }
                    }
                    _ => {}
                }
            }
            if c.is_none() {
                break;
            }
        }
        matched
    }
}

#[derive(Clone, Debug)]
struct Threads {
    inst: SparseSet,
    slots: Slots,
}

impl Threads {
    fn new(inst_count: usize) -> Self {
        Self {
            inst: SparseSet::new(inst_count),
            slots: Slots {
                rows: Vec::new(),
                row_of: vec![0; inst_count],
                count: 0,
                width: 0,
            },
        }
    }
}

#[derive(Clone, Debug)]
struct Slots {
    rows: Vec<Option<usize>>,
    // Only instructions given a row in this step have a current index.
    row_of: Vec<u32>,
    count: u32,
    width: usize,
}

impl Slots {
    fn start(&mut self, width: usize) {
        self.clear();
        self.width = width;
    }

    fn clear(&mut self) {
        self.rows.clear();
        self.count = 0;
    }

    fn add(&mut self, inst: InstPtr, from: &[Option<usize>]) {
        self.row_of[inst] = self.count;
        self.count += 1;
        self.rows.extend_from_slice(&from[..self.width]);
    }

    fn get(&self, inst: InstPtr) -> &[Option<usize>] {
        let start = self.row_of[inst] as usize * self.width;
        &self.rows[start..start + self.width]
    }

    fn get_mut(&mut self, inst: InstPtr) -> &mut [Option<usize>] {
        let start = self.row_of[inst] as usize * self.width;
        &mut self.rows[start..start + self.width]
    }
}

#[derive(Clone, Debug)]
enum AddThreadFrame {
    AddThread(InstPtr),
    UnsaveSlots(usize, Option<usize>),
}

#[derive(Debug)]
struct AddThreadView<'a, C: Cursor> {
    prog: &'a Prog,
    cursor: &'a mut C,
    stack: &'a mut Vec<AddThreadFrame>,
}

impl<'a, C: Cursor> AddThreadView<'a, C> {
    fn is_word_boundary(&mut self) -> bool {
        if self.prog.ascii_word_boundary {
            use super::char::CharExt;
            let prev = self.cursor.prev_byte().map_or(false, |b| (b as char).is_ascii_word());
            let next = self.cursor.current_byte().map_or(false, |b| (b as char).is_ascii_word());
            prev != next
        } else {
            self.cursor.is_word_boundary()
        }
    }

    fn add_thread(&mut self, threads: &mut Threads, inst: InstPtr, slots: &mut [Option<usize>]) {
        use super::prog::Inst;

        self.stack.push(AddThreadFrame::AddThread(inst));
        while let Some(frame) = self.stack.pop() {
            match frame {
                AddThreadFrame::AddThread(inst) => {
                    let mut inst = inst;
                    loop {
                        if !threads.inst.insert(inst) {
                            break;
                        }
                        match &self.prog.insts[inst] {
                            Inst::Match | Inst::ByteRange(_) | Inst::Char(_) | Inst::Class(_) => {
                                threads.slots.add(inst, slots);
                                break;
                            }
                            Inst::Nop(inst_ref) => {
                                inst = inst_ref.out;
                                continue;
                            }
                            Inst::Save(inst_ref) => {
                                if inst_ref.slot_index < slots.len() {
                                    self.stack.push(AddThreadFrame::UnsaveSlots(
                                        inst_ref.slot_index,
                                        slots[inst_ref.slot_index],
                                    ));
                                    slots[inst_ref.slot_index] = Some(self.cursor.index());
                                }
                                inst = inst_ref.out;
                                continue;
                            }
                            Inst::Assert(inst_ref) => {
                                if match inst_ref.pred {
                                    Pred::TextStart => self.cursor.is_start(),
                                    Pred::TextEnd => self.cursor.is_end(),
                                    Pred::LineStart => self.cursor.is_line_start(),
                                    Pred::LineEnd => self.cursor.is_line_end(),
                                    Pred::WordBoundary => self.is_word_boundary(),
                                    Pred::NotWordBoundary => !self.is_word_boundary(),
                                } {
                                    inst = inst_ref.out;
                                    continue;
                                }
                                break;
                            }
                            Inst::Split(inst_ref) => {
                                self.stack.push(AddThreadFrame::AddThread(inst_ref.out_1));
                                inst = inst_ref.out_0;
                                continue;
                            }
                        }
                    }
                }
                AddThreadFrame::UnsaveSlots(slot_index, old_pos) => slots[slot_index] = old_pos,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{run, Allocs, Options};
    use crate::{compile, parse, Input};

    #[test]
    fn a_first_match_leaves_nothing_for_the_next_run() {
        let ast = parse::parse("ab|a", parse::Options::default(), &mut parse::Allocs::new()).unwrap();
        let prog = compile::compile(&ast, compile::Options::default(), &mut compile::Allocs::new())
            .expect("a known-good pattern compiles");
        let mut allocs = Allocs::new(&prog);
        let mut matches = |subject: &str, want_first_match, slots: &mut [Option<usize>]| {
            run(&prog, subject.cursor_start(), Options { want_first_match, ..Default::default() }, slots, &mut allocs)
        };

        assert!(matches("ab", true, &mut [None; 2]), "the first run matches");
        let mut slots = [None; 2];
        assert!(!matches("zzz", false, &mut slots), "the second run matched with {slots:?}");
        let mut slots = [None; 2];
        assert!(matches("a", false, &mut slots), "the third run matches");
        assert_eq!(slots, [Some(0), Some(1)], "the third run's capture span");
    }

    #[test]
    fn capture_rows_follow_live_threads() {
        use crate::{ast::Op, Regex};

        const GROUPS: usize = 4096;
        let mut ast = vec![Op::Char('a')];
        // Wrap the literal from the innermost capture out to the whole match.
        ast.extend((0..=GROUPS).rev().map(Op::Cap));
        let prog = compile::compile(&ast, compile::Options::default(), &mut compile::Allocs::new())
            .expect("a known-good pattern compiles");
        let mut cache = Allocs::new(&prog);
        let full = prog.slot_count;
        assert_eq!(full, 2 * (GROUPS + 1));

        for (subject, width, start) in [("a", full, 0), ("ab", 0, 0), ("zza", 2, 2), ("ba!", full, 1)] {
            let options = Options { want_first_match: width == 0, ..Default::default() };
            let mut actual = vec![None; width];
            let mut expected = vec![None; width];
            let mut fresh = Allocs::new(&prog);
            let matched = run(&prog, subject.cursor_start(), options, &mut actual, &mut cache);
            let fresh_match = run(&prog, subject.cursor_start(), options, &mut expected, &mut fresh);
            assert_eq!(matched, fresh_match, "match with {width} slots on {subject:?}");
            assert!(matched, "expected a match on {subject:?}");
            assert!(actual == expected, "cached captures differ on {subject:?}");
            if width > 0 {
                assert_eq!(actual[width - 2..], [Some(start), Some(start + 1)], "last capture on {subject:?}");
            }

            for threads in [&cache.current_threads, &cache.next_threads] {
                let slots = &threads.slots;
                assert_eq!(slots.rows.len(), slots.count as usize * width, "row width on {subject:?}");
                let capacity = slots.rows.capacity();
                assert!(capacity < 8 * full, "{capacity} capture entries for {} live rows", slots.count);
            }
        }
        assert_eq!(Regex::from_test_ast(ast).earliest_match("a"), Some((0, 1)));
    }
}
