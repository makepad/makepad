//! Fuzz target for the markdown a peer's chat and documents carry: the whole input is the
//! document (lossy UTF-8). Seeds are small documents built here; nothing is read from disk.
//!
//! - (a) The parse with `parse_options()` and offsets: every event range is inside the source and
//!   starts and ends on char boundaries.
//! - (b) `Index::new` over the lines: the blocks tile the lines in ascending order, each row sits
//!   inside its block, and the slice parse through the index has the same range property. An edit
//!   of one line applied with `Index::apply` leaves the same blocks as a fresh `Index::new`.
//! - (c) At generated carets and ranges over the slice text and its events, every `plan` command
//!   (typing, Enter, hard break, Backspace, Delete, cut, inline and block formatting, links,
//!   pictures, tasks, indent, and the table commands) returns without panicking. A `Plan` is
//!   valid: its edits are ascending, disjoint, inside the text and on char boundaries, and its
//!   caret is inside the edited text on a char boundary. A table `Step` also selects inside the
//!   resulting text on char boundaries.

use makepad_fuzz::{fnv1a64, Rng, Target};
use makepad_markdown_edit::plan::{self, BlockStyle, Mark, Plan, Step};
use makepad_markdown_edit::pulldown_cmark::{Event, Parser, Tag, TagEnd};
use makepad_markdown_edit::{parse_options, Index, LineEdit, Slice};
use std::ops::Range;

type Events<'a> = Vec<(Event<'a>, Range<usize>)>;

fn check_ranges(text: &str, events: &Events<'_>, what: &str) {
    for (event, range) in events {
        assert!(
            range.start <= range.end && range.end <= text.len() && text.is_char_boundary(range.start) && text.is_char_boundary(range.end),
            "{what}: event range {range:?} outside the source ({} bytes) or off a char boundary: {event:?}",
            text.len()
        );
    }
}

/// A task box lies inside its enclosing item and starts before every event that follows it in
/// that item: the box is the first thing on its line's paragraph, never carried to a later block.
fn check_task_boxes(events: &Events<'_>, what: &str) {
    // The open items: their range and the start of the box they hold, once seen.
    let mut items: Vec<(Range<usize>, Option<usize>)> = Vec::new();
    for (event, range) in events {
        match event {
            Event::End(_) => {
                if let Event::End(TagEnd::Item) = event {
                    items.pop();
                }
                continue;
            }
            Event::TaskListMarker(_) => {
                let (item, held) = items.last_mut().unwrap_or_else(|| panic!("{what}: task box {range:?} outside any item"));
                assert!(
                    item.start <= range.start && range.end <= item.end,
                    "{what}: task box {range:?} outside its item {item:?}"
                );
                *held = Some(range.start);
                continue;
            }
            _ => {}
        }
        if let Some((_, Some(box_start))) = items.last() {
            assert!(range.start >= *box_start, "{what}: {event:?} {range:?} starts before the task box at {box_start}");
        }
        if let Event::Start(Tag::Item) = event {
            items.push((range.clone(), None));
        }
    }
}

/// A slice reads the lines as the editor does: the lines joined with `\n`, except a lone `\r`
/// (one that is not the last byte of its line) is a space; so `\r` is only ever before `\n`.
fn check_slice(slice: &Slice, lines: &[String], what: &str) {
    let expected: usize = lines.iter().map(|line| line.len() + 1).sum();
    assert_eq!(slice.text.len(), expected, "{what}: slice text length differs from the lines");
    let mut at = 0;
    for line in lines {
        let want: String = match line.strip_suffix('\r') {
            Some(body) => body.replace('\r', " ") + "\r",
            None => line.replace('\r', " "),
        };
        assert_eq!(&slice.text[at..at + line.len()], want, "{what}: slice line differs from the line read as the editor does");
        assert_eq!(slice.text.as_bytes()[at + line.len()], b'\n', "{what}: slice line does not end in a line break");
        at += line.len() + 1;
    }
    for (i, byte) in slice.text.bytes().enumerate() {
        assert!(byte != b'\r' || slice.text.as_bytes().get(i + 1) == Some(&b'\n'), "{what}: a lone CR at {i} in the slice text");
    }
}

/// The plan oracle; returns the edited text.
fn check_plan(text: &str, plan: &Plan, what: &str) -> String {
    let mut out = String::new();
    let mut from = 0;
    for (range, replacement) in &plan.edits {
        assert!(
            range.start >= from && range.start <= range.end && range.end <= text.len() && text.is_char_boundary(range.start) && text.is_char_boundary(range.end),
            "{what}: edit {range:?} is out of order, past the text ({} bytes) or off a char boundary (edits {:?})",
            text.len(),
            plan.edits
        );
        out.push_str(&text[from..range.start]);
        out.push_str(replacement);
        from = range.end;
    }
    out.push_str(&text[from..]);
    assert!(plan.caret <= out.len() && out.is_char_boundary(plan.caret), "{what}: caret {} outside the edited text ({} bytes) or off a char boundary", plan.caret, out.len());
    out
}

fn check_step(text: &str, step: &Step, what: &str) {
    let edited = match &step.plan {
        Some(plan) => check_plan(text, plan, what),
        None => text.to_string(),
    };
    let select = &step.select;
    assert!(
        select.start <= select.end && select.end <= edited.len() && edited.is_char_boundary(select.start) && edited.is_char_boundary(select.end),
        "{what}: selection {select:?} outside the edited text ({} bytes) or off a char boundary",
        edited.len()
    );
}

fn some_plan(text: &str, plan: Option<Plan>, what: &str) {
    if let Some(plan) = plan {
        check_plan(text, &plan, what);
    }
}

fn some_step(text: &str, step: Option<Step>, what: &str) {
    if let Some(step) = step {
        check_step(text, &step, what);
    }
}

fn boundary(text: &str, rng: &mut Rng) -> usize {
    let mut at = rng.below(text.len() + 1);
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// Runs one command; a panic in it comes back with the command, its text, caret and range.
fn at(ctx: &str, what: &str, call: impl FnOnce()) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(call)) {
        let message = payload.downcast_ref::<String>().cloned().or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
        panic!("{what}: {message} [{ctx}]");
    }
}

/// Every command at `caret`, and over the range `a..b`.
fn commands(text: &str, events: &Events<'_>, caret: usize, range: Range<usize>) {
    let ctx = format!("text {text:?} caret {caret} range {range:?}");
    for typed in ["a", "\n", "*", "`", "|", "é", "$", "  "] {
        check_plan(text, &plan::type_text(text, events, caret, typed), "type_text");
    }
    at(&ctx, "text, plan::enter(text, events, caret), 'enter'", || some_plan(text, plan::enter(text, events, caret), "enter"));
    at(&ctx, "text, plan::hard_break(text, events, caret), 'hard_break'", || some_plan(text, plan::hard_break(text, events, caret), "hard_break"));
    at(&ctx, "text, plan::backspace(text, events, caret), 'backspace'", || some_plan(text, plan::backspace(text, events, caret), "backspace"));
    at(&ctx, "text, plan::delete_forward(text, events, caret), 'delete_for", || some_plan(text, plan::delete_forward(text, events, caret), "delete_forward"));
    let _ = plan::formula_in(events, caret);
    let _ = plan::formulas(events).count();
    let (cut, _) = plan::cut(text, events, range.clone());
    check_plan(text, &cut, &format!("cut {range:?}"));
    for mark in [Mark::Emphasis, Mark::Strong, Mark::Strikethrough, Mark::Code] {
        at(&ctx, "text, plan::toggle_inline(text, events, range.clone(), mark)", || some_plan(text, plan::toggle_inline(text, events, range.clone(), mark), "toggle_inline"));
    }
    for style in [BlockStyle::Paragraph, BlockStyle::Heading(2), BlockStyle::Heading(7), BlockStyle::Bullet, BlockStyle::Numbered, BlockStyle::Task, BlockStyle::Quote, BlockStyle::Code] {
        at(&ctx, "text, plan::set_block(text, events, range.clone(), style), '", || some_plan(text, plan::set_block(text, events, range.clone(), style), "set_block"));
    }
    at(&ctx, "text, plan::set_link(text, events, range.clone(), Some('http", || some_plan(text, plan::set_link(text, events, range.clone(), Some("http://192.0.2.1/a b")), "set_link"));
    at(&ctx, "text, plan::set_link(text, events, range.clone(), None), 'se", || some_plan(text, plan::set_link(text, events, range.clone(), None), "set_link none"));
    at(&ctx, "text, plan::set_picture(text, events, range.clone(), 'alt', ", || some_plan(text, plan::set_picture(text, events, range.clone(), "alt", "pic (1).png"), "set_picture"));
    at(&ctx, "text, plan::toggle_task(text, events, caret), 'toggle_task'", || some_plan(text, plan::toggle_task(text, events, caret), "toggle_task"));
    at(&ctx, "text, plan::indent_items(text, events, range.clone(), false)", || some_plan(text, plan::indent_items(text, events, range.clone(), false), "indent_items"));
    at(&ctx, "text, plan::indent_items(text, events, range.clone(), true),", || some_plan(text, plan::indent_items(text, events, range.clone(), true), "outdent_items"));
    let _ = plan::link_at(text, events, caret);
    let _ = plan::picture_at(events, caret);

    let _ = plan::cell_at(text, events, caret);
    at(&ctx, "text, plan::table_step(text, events, caret, false), 'table_s", || some_step(text, plan::table_step(text, events, caret, false), "table_step"));
    at(&ctx, "text, plan::table_step(text, events, caret, true), 'table_st", || some_step(text, plan::table_step(text, events, caret, true), "table_step back"));
    at(&ctx, "text, plan::cell_below(text, events, caret), 'cell_below'", || some_step(text, plan::cell_below(text, events, caret), "cell_below"));
    at(&ctx, "text, plan::insert_row(text, events, caret, true), 'insert_r", || some_step(text, plan::insert_row(text, events, caret, true), "insert_row above"));
    at(&ctx, "text, plan::insert_row(text, events, caret, false), 'insert_", || some_step(text, plan::insert_row(text, events, caret, false), "insert_row below"));
    at(&ctx, "text, plan::delete_row(text, events, caret), 'delete_row'", || some_step(text, plan::delete_row(text, events, caret), "delete_row"));
    at(&ctx, "text, plan::insert_column(text, events, caret, true), 'inser", || some_step(text, plan::insert_column(text, events, caret, true), "insert_column left"));
    at(&ctx, "text, plan::insert_column(text, events, caret, false), 'inse", || some_step(text, plan::insert_column(text, events, caret, false), "insert_column right"));
    at(&ctx, "text, plan::delete_column(text, events, caret), 'delete_colu", || some_step(text, plan::delete_column(text, events, caret), "delete_column"));
    at(&ctx, "text, plan::table_from_header(text, events, caret), 'table_f", || some_step(text, plan::table_from_header(text, events, caret), "table_from_header"));
    at(&ctx, "text, plan::insert_table(text, events, caret, 3, 2), 'insert", || some_step(text, plan::insert_table(text, events, caret, 3, 2), "insert_table"));
    at(&ctx, "text, plan::insert_table(text, events, caret, 1, 0), 'insert", || some_step(text, plan::insert_table(text, events, caret, 1, 0), "insert_table 1x0"));
    if let Some(block) = plan::cell_block(text, events, range.start, range.end) {
        let _ = plan::block_text(text, events, &block);
        at(&ctx, "text, plan::clear_block(text, events, &block), 'clear_block'", || some_step(text, plan::clear_block(text, events, &block), "clear_block"));
        at(&ctx, "text, plan::delete_block(text, events, &block), 'delete_bloc", || some_step(text, plan::delete_block(text, events, &block), "delete_block"));
    }
}

fn run(bytes: &[u8]) {
    let text = String::from_utf8_lossy(bytes);
    let text: &str = &text;
    let mut rng = Rng::new(fnv1a64(bytes));

    // (a) the raw parse
    let raw: Events<'_> = Parser::new_ext(text, parse_options()).into_offset_iter().collect();
    check_ranges(text, &raw, "parse");
    check_task_boxes(&raw, "parse");

    // (b) the index
    let lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    let index = Index::new(&lines);
    let mut next = 0;
    for (i, block) in index.blocks().iter().enumerate() {
        let span = index.block_lines(i);
        assert!(span.start == next && span.start < span.end && span.end <= lines.len(), "block {i} lines {span:?} do not tile the {} lines", lines.len());
        next = span.end;
        for row in index.block_rows(i) {
            let row = index.row(row);
            assert!(row.block == i && span.start <= row.lines.start && row.lines.start <= row.lines.end && row.lines.end <= span.end, "row {row:?} outside block {i} lines {span:?} ({})", block.start);
        }
    }
    assert!(next == lines.len(), "blocks end at line {next} of {}", lines.len());
    let slice = Slice::new(&lines, 0..lines.len());
    check_slice(&slice, &lines, "whole slice");
    let events = index.parse_slice(&slice);
    check_ranges(&slice.text, &events, "parse_slice");

    // one line replaced: the incremental index equals a fresh one
    let line = rng.below(lines.len());
    let mut edited = lines.clone();
    edited[line] = edited[rng.below(lines.len())].clone();
    if rng.one_in(2) {
        edited[line].push_str(["> ", "- ", "`", "|", "[", "***", "<div>", "```"][rng.below(8)]);
    }
    let mut moved = index.clone();
    moved.apply(&edited, &[LineEdit { line, removed: 0, added: 0 }]);
    assert!(moved.same_blocks(&Index::new(&edited)), "apply of a one-line edit at line {line} differs from a fresh index");

    // (c) the commands, over the whole slice and over the block at a caret
    let stext = slice.text.as_str();
    for _ in 0..3 {
        let (a, b) = (boundary(stext, &mut rng), boundary(stext, &mut rng));
        commands(stext, &events, a, a.min(b)..a.max(b));
    }
    let at = rng.below(lines.len());
    let block = index.block_lines(index.block_at_line(at));
    let part = Slice::new(&lines, block.clone());
    check_slice(&part, &lines[block], "block slice");
    let part_events = index.parse_slice(&part);
    check_ranges(&part.text, &part_events, "parse_slice block");
    let (a, b) = (boundary(&part.text, &mut rng), boundary(&part.text, &mut rng));
    commands(&part.text, &part_events, a, a.min(b)..a.max(b));
    // the whole slice again at one more caret and range, from a fresh parse through the index
    let again = Slice::new(&lines, 0..lines.len());
    let again_events = index.parse_slice(&again);
    let (a, b) = (boundary(&again.text, &mut rng), boundary(&again.text, &mut rng));
    commands(&again.text, &again_events, b, a.min(b)..a.max(b));
}

const FRAGMENTS: &[&str] = &[
    "> ", "> > ", "- ", "* ", "+ ", "1. ", "2) ", "- [ ] ", "- [x] ", "    ", "\t", "  ", "[", "]", "](", ")", "![", "[^1]", "[^1]: note\n", "[ref]: http://192.0.2.1/x \"t\"\n", "[ref]", "*", "**", "_", "~~", "`", "``", "```\n", "~~~\n", "|", "| a | b |\n", "|---|:-:|\n",
    "| 1 | 2 |\n", "<div>\n", "</div>\n", "<!-- ", " -->", "<b>", "---\n", "===\n", "# ", "## ", "$", "$$", "$$\n", "\\", "\n", "\n\n", "\r\n", "\r", "é", "日本", "😀", "e\u{301}", "\u{200d}", "\u{feff}", "a", "word ", "x", "http://192.0.2.1/", "<http://192.0.2.1>",
];

fn generate(rng: &mut Rng, out: &mut Vec<u8>) {
    let pieces = 4 + rng.below(60);
    let mut text = String::new();
    if rng.one_in(8) {
        text.push_str("---\ntitle: x\n---\n");
    }
    for _ in 0..pieces {
        if rng.one_in(24) {
            // a deep run of one container marker
            let mut nested = Vec::new();
            let depth = 1 + rng.below(40);
            makepad_fuzz::gen::nest(["> ", "- ", "[", "*", "`", "1. "][rng.below(6)].as_bytes(), b"", b"x", depth, &mut nested);
            text.push_str(&String::from_utf8_lossy(&nested));
        } else {
            text.push_str(FRAGMENTS[rng.below(FRAGMENTS.len())]);
        }
    }
    out.extend_from_slice(text.as_bytes());
}

fn seeds(out: &mut Vec<Vec<u8>>) {
    for text in [
        "# Title\n\nA paragraph with *emphasis*, **strong**, ~~strike~~ and `code`.\n\n- one\n- two\n  - nested\n\n1. a\n2. b\n",
        "> quote\n> > deeper\n>\n> - item in a quote\n",
        "| a | b |\n|---|:-:|\n| 1 | 2 |\n| 3 | é |\n\nafter\n",
        "```rust\nfn main() {}\n```\n\n    indented code\n\n<div>\nhtml\n</div>\n",
        "---\ntitle: x\n---\n\nbody with a [link](http://192.0.2.1/x) and ![pic](a.png \"t\") and [ref] and [^1].\n\n[ref]: http://192.0.2.1/r\n[^1]: the note\n",
        "- [ ] task\n- [x] done\n\nInline $x^2$ math and\n\n$$\nx = 1\n$$\n",
        // A task paragraph can open a table: what the marker does then.
        "- [ ] a | b\n  - | -\n",
        "win\r\nlines\r\n\r\n- a\r\n- b\r\n",
        "日本語 😀 e\u{301} *é*\n\n> 日本\n",
        "",
    ] {
        out.push(text.as_bytes().to_vec());
    }
}

const DICT: &[&[u8]] = &[b"> ", b"- ", b"* ", b"1. ", b"```", b"~~~", b"| --- |", b"<!--", b"<div>", b"![", b"](", b"[^", b"$$", b"---\n", b"\r\n", "é".as_bytes(), "😀".as_bytes()];

static MARKDOWN: Target = Target { name: "markdown", run, seeds, dict: DICT, generate: Some(generate), max_len: 2048, smoke_execs: MARKDOWN_EXECS, ..Target::BASE };
const MARKDOWN_REGRESS: &[(&str, &[u8])] = &[
    ("a tab-only line after a link definition opened an empty paragraph", b"[\x00]:0\n\t\n\x00"),
    ("an edit below the text after a link definition reparsed that text as a list", b"[\x00]:0\n0) \x00\n- \x00"),
    // A lone CR is a soft break to the parser but no line end to the editor: a heading over it
    // built an inverted join edit and `finish` panicked slicing it.
    ("heading over a lone CR soft break", b"\0\r\0"),
    // A task box followed by a list marker opened a nested list after the box; choosing a list
    // style on that line built an inverted range and `finish` panicked.
    ("task box then a list marker", b"- [ ] -"),
    // An edit that put an earlier `[f]:` definition on the first line left a later paragraph
    // holding the definition it shadowed; `apply` and a fresh index disagreed.
    // A cut inside an unclosed fence with a NUL clipped to an inverted range, and `fragment`
    // panicked slicing it.
    ("a cut in an unclosed fence with a NUL", b"~~~\x00\n\n\n\n"),
    // A tab-indented ordered marker left `item_at` reading a marker from an empty source.
    ("a tab-indented ordered marker", b"-\n\t0."),
    // An item the parser places where no marker is written: setting a block style read it.
    ("a nested item with no marker of its own", b"- \x00\x00\x00\x00\n\t- 0"),
    ("a new first definition shadows a later one", b"\nt\x00x\x00\x00\x00it0a[k]\x00\x00\x000\x00.\x00!g\x000$\x00 an\x7f0f]\x00\x00\x00d 01.\n\n[f]: htt:20.2.1/r\n:e"),
];
/// Each run parses, indexes and runs about forty commands at four carets; the 300 take under a second.
const MARKDOWN_EXECS: u32 = 300;

#[test]
fn fuzz_markdown() {
    makepad_fuzz::run(&MARKDOWN, MARKDOWN_REGRESS)
}
