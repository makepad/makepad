//! The `.maths` document: lossless text, values that do not depend on the order of the blocks, and broken input that
//! spoils only its own block.

use makepad_maths_core::cas::simplify::Verdict;
use makepad_maths_core::doc::{Block, BlockId, BlockKind, Book, Document, Outcome, Problem};
use makepad_maths_core::{Evidence, SymId};
use std::sync::Arc;

const BOOK: &str = "\n# The missing point\n\nThe quotient is $a + 1$ less one, and costs $5.\n\ny = f(3) + b\nf = |x| (x**2 - a**2)/(x - a)\n\n\
    a = slider(2, 0..5, 0.1)\nb = slider(1, -1..1)\n\n  y**2 +\n  b\n\n> f(x) == x + a\n\n\
    > (x**2 - a**2)/(x - a)\n> = (x - a)*(x + a)/(x - a) -- a difference of squares\n> = x + a\n\n\\x = not a formula\n";

fn find(book: &Book, start: &str) -> BlockId {
    let mut found = book.document().blocks().filter(|(_, b)| b.text.trim_start().starts_with(start));
    found.next().unwrap_or_else(|| panic!("no block `{start}`")).1.id
}

fn value(book: &Book, start: &str) -> String {
    match book.outcome(find(book, start)) {
        Some(Outcome::Value(v)) => v.expr.to_string(),
        other => panic!("{start}: {other:?}"),
    }
}

fn verdicts(book: &Book, start: &str) -> Vec<Option<Verdict>> {
    match book.outcome(find(book, start)) {
        Some(Outcome::Claims(c)) => c.iter().map(|v| v.clone().unwrap()).collect(),
        other => panic!("{start}: {other:?}"),
    }
}

#[test]
fn every_byte_survives() {
    let texts = [BOOK, "", "\n\n", "x", "x =", "a = 2\r\n\r\ntext\r\n", "> \n>\n", "#\n#x\n####### y", "f(x = {[\n\n b = 1", "$", "$$ $a$ $b", "  \n  x", "ä = slider(1, 0..1)\nß"];
    for text in texts {
        let d = Document::parse(text);
        assert_eq!(d.serialize(), text);
        assert_eq!(d.source(), text);
        for (at, b) in d.blocks() {
            assert_eq!(&d.source()[at..at + b.text.len()], &*b.text);
        }
    }
    let kinds: String = Document::parse(BOOK).blocks().map(|(_, b)| match b.kind {
        BlockKind::Heading { .. } => 'h',
        BlockKind::Prose { .. } => 'p',
        BlockKind::Definition(_) => 'd',
        BlockKind::Equation(_) => 'e',
        BlockKind::Claim(_) => 'c',
    }).collect();
    assert_eq!(kinds, "hpddddeccp");
    let prose = Document::parse("$a + 1$ is worked out; $f'(x)$, $> 0$, $A B$ and $x^2$ are only set.");
    assert_eq!(prose.blocks().next().unwrap().1.formulas().len(), 1);
}

#[test]
fn blocks_have_their_values_in_any_order() {
    let book = Book::new(Document::parse(BOOK));
    assert_eq!(value(&book, "y ="), "6");
    assert_eq!(value(&book, "y**2"), "37");
    let a = book.document().block(find(&book, "a =")).unwrap().1.control().unwrap();
    assert_eq!((a.min, a.max, a.step), (0.0, 5.0, Some(0.1)));
    match book.outcome(find(&book, "The quotient")) {
        Some(Outcome::Values(v)) => assert!(v.len() == 1 && v[0].as_ref().unwrap().expr.to_string() == "3"),
        other => panic!("{other:?}"),
    }
    // The blocks backwards: the same values.
    let mut pieces: Vec<Arc<Block>> = book.document().blocks().map(|(_, b)| b.clone()).collect();
    pieces.reverse();
    let backwards: String = pieces.iter().map(|b| format!("{}\n\n", b.text.trim_matches('\n'))).collect();
    let other = Book::new(Document::parse(&backwards));
    for (_, b) in book.document().blocks() {
        let start = b.text.trim();
        assert_eq!(book.outcome(b.id), other.outcome(find(&other, start)), "{start}");
    }
    assert!(other.graph().problems().is_empty());
}

#[test]
fn claims_carry_their_evidence() {
    let book = Book::new(Document::parse(BOOK));
    // The slider has a value, yet the claim is about every a: x = a refutes it.
    let claim = verdicts(&book, "> f(x)")[0].clone().unwrap();
    assert_eq!(claim.evidence, Evidence::Refuted);
    let (x, at) = &claim.counterexample.unwrap()[0];
    assert_eq!((x.name(), at.to_string().as_str()), ("x", "a"));
    // A derivation claims equality where both sides have a value.
    let steps = verdicts(&book, "> (x**2");
    assert!(steps[0].is_none());
    let last = steps[2].as_ref().unwrap();
    assert_eq!((last.evidence, last.conditions[0].to_string().as_str()), (Evidence::Proved, "x ≠ a"));
    let book = Book::new(Document::parse("a = slider(2, 0..5)\n\n> a > 1\n\n> x + 1 == x\n\n> (x**2 - 1)/(x - 1) == x + 1 when x != 1\n"));
    let known = Book::new(Document::parse("> sqrt(t**2) == abs(t) when element(t, \"reals\")\n"));
    assert_eq!(verdicts(&known, ">")[0].as_ref().unwrap().evidence, Evidence::Proved);
    let now = verdicts(&book, "> a > 1")[0].clone().unwrap();
    assert_eq!((now.evidence, now.conditions[0].to_string().as_str()), (Evidence::Proved, "a = 2"));
    assert_eq!(verdicts(&book, "> x + 1")[0].as_ref().unwrap().evidence, Evidence::Refuted);
    assert_eq!(verdicts(&book, "> (x**2 - 1)")[0].as_ref().unwrap().evidence, Evidence::Proved);
}

#[test]
fn an_edit_reevaluates_what_depends_on_it() {
    let mut book = Book::new(Document::parse("a = 2\n\nb = a**2\n\nc = b + 1\n\nd = 7\n\ntens = floor(a/10)\n\n  tens + 1\n"));
    let (start, a) = (book.document().clone(), find(&book, "a ="));
    let all = book.evaluations();
    let number = start.block(a).unwrap().1.formulas()[0].syntax.as_ref().unwrap().numbers()[0].occ;
    let (next, edit) = start.scrub(a, 0, number, "3").unwrap();
    assert_eq!(next.source(), "a = 3\n\nb = a**2\n\nc = b + 1\n\nd = 7\n\ntens = floor(a/10)\n\n  tens + 1\n");
    let mut changed: Vec<BlockId> = book.update(next.clone());
    changed.sort();
    // `tens` was computed again and stayed 0, so nothing after it was.
    assert_eq!(changed, [a, find(&book, "b ="), find(&book, "c =")]);
    assert_eq!(book.evaluations() - all, 4);
    assert_eq!(value(&book, "c ="), "10");
    assert_eq!(book.graph().dependents(a).len(), 4);
    // One drag, many frames, one undo.
    let id = number;
    let (last, more) = next.scrub(a, 0, id, "3.75").unwrap();
    let drag = edit.then(&more).unwrap();
    let back = last.apply(&drag.inverse()).unwrap();
    assert_eq!(back.source(), start.source());
    assert_eq!(back.apply(&drag).unwrap().source(), last.source());
    assert!(back.apply(&drag.inverse()).is_err());
    book.update(back);
    assert_eq!(value(&book, "c ="), "5");
    // Untouched blocks are shared between revisions, not copied.
    let shared = start.blocks().zip(last.blocks()).filter(|((_, x), (_, y))| Arc::ptr_eq(x, y)).count();
    assert_eq!(shared, 5);
}

#[test]
fn a_function_carries_a_change_to_its_callers() {
    let source = "a = 2\n\nfn f(x) { a*x }\n\ng = |x| f(x) + 1\n\nfn h(t) { return a*t }\n\n  f(10)\n\n  g(10)\n\n  h(10) + 0\n";
    let mut book = Book::new(Document::parse(source));
    assert_eq!((value(&book, "f(10"), value(&book, "g(10"), value(&book, "h(10")), ("20".into(), "21".into(), "20".into()));
    let next = book.document().edit(4..5, "3").unwrap().0;
    // The functions read the same as before: only the values changed.
    assert_eq!(book.update(next).len(), 4);
    assert_eq!((value(&book, "f(10"), value(&book, "g(10"), value(&book, "h(10")), ("30".into(), "31".into(), "30".into()));
}

#[test]
fn definitions_appear_and_disappear() {
    let mut book = Book::new(Document::parse("  k + 1\n\n  3*m\n"));
    assert_eq!(value(&book, "k + 1"), "k + 1");
    let edit = |book: &mut Book, range, text| {
        let (next, _) = book.document().edit(range, text).unwrap();
        book.update(next);
    };
    let end = book.document().source().len();
    edit(&mut book, end..end, "\nk = 4\n\nm = 5\n");
    // A defined name is no unit.
    assert_eq!((value(&book, "k + 1"), value(&book, "3*m")), ("5".into(), "15".into()));
    edit(&mut book, end..end + 13, "");
    assert_eq!((value(&book, "k + 1"), value(&book, "3*m")), ("k + 1".into(), "3*m".into()));
    // What a formula sets inside itself stays there.
    let book = Book::new(Document::parse("  z = 5\n\n  z + 1\n"));
    assert_eq!(value(&book, "z + 1"), "z + 1");
}

#[test]
fn contradictions_name_their_blocks() {
    let book = Book::new(Document::parse("a = 1\n\na = 2\n\n  a + 1\n\nx = y + 1\n\ny = z\n\nz = 2*x\n\n  x\n\ns = s + 1\n\nfree = 3\n"));
    let id = |s| find(&book, s);
    let duplicate = Problem::Duplicate { name: SymId::new("a"), blocks: vec![id("a = 1"), id("a = 2")] };
    let cycle = Problem::Cycle { blocks: vec![id("x ="), id("y ="), id("z =")] };
    assert_eq!(book.graph().problems(), [duplicate.clone(), cycle.clone(), Problem::Cycle { blocks: vec![id("s =")] }]);
    assert_eq!(book.outcome(id("a = 2")), Some(&Outcome::Contradiction(duplicate)));
    assert_eq!(book.outcome(id("y =")), Some(&Outcome::Contradiction(cycle)));
    assert_eq!(book.outcome(id("a + 1")), Some(&Outcome::Blocked(id("a = 1"))));
    assert_eq!(book.outcome(find(&book, "x\n")), Some(&Outcome::Blocked(id("x ="))));
    assert_eq!(value(&book, "free"), "3");
    // A function may use itself.
    let book = Book::new(Document::parse("fn fib(k) {\n    if k < 2 { k } else { fib(k - 1) + fib(k - 2) }\n}\n\n  fib(12)\n"));
    assert_eq!(value(&book, "fib(12)"), "144");
    let book = Book::new(Document::parse("fn f(x) { x }\n\nf = |t| t**2\n"));
    assert!(matches!(book.graph().problems(), [Problem::Duplicate { blocks, .. }] if blocks.len() == 2));
}

#[test]
fn own_variables_are_no_dependencies() {
    let book = Book::new(Document::parse("x = 3\n\nxs = solve(|x| x**2 == 4)\n\ng = |x| x + 1\n\nsquares = sum(|j| j**2, 1..=x)\n\nj = squares\n"));
    assert!(book.graph().problems().is_empty(), "{:?}", book.graph().problems());
    assert_eq!(value(&book, "j ="), "14");
    assert_eq!(value(&book, "xs ="), "[-2, 2]");
    // Each of these names its variables in a way of its own; what `x` and `y` are elsewhere does not matter to it.
    for (formula, uses) in [
        ("fit(pts, |x| [1, x, x**2])", "pts"), ("linear_model_fit(pts, |x| [x])", "pts"), ("find_fit(pts, |x, p, y| p*x + y)", "pts"), ("find_fit(pts, |x, p| k*p*x, [1])", "k pts"),
        ("find_minimum(|x| (x - 1)**2, k)", "k"), ("find_maximum(|x, y| -(x - k)**2 - y**2, 1, 2)", "k"), ("audio_generate(|x| k*sin(x), 0..1)", "k"),
    ] {
        let book = Book::new(Document::parse(&format!("x = 3\n\ny = x\n\np = 5\n\nk = 2\n\npts = [[0, 1], [1, 2], [2, 5], [3, 9]]\n\nmade = {formula}\n")));
        let names: Vec<&str> = book.graph().uses(find(&book, "made =")).iter().map(|n| n.name()).collect();
        assert_eq!(names.join(" "), uses, "{formula}");
        assert!(!value(&book, "made =").starts_with(formula.split_once('(').unwrap().0), "{formula}: {}", value(&book, "made ="));
    }
}

#[test]
fn broken_text_spoils_one_block() {
    let book = Book::new(Document::parse("a = (1 + \n\nb = 2\n\nsin = 3\n\nc = a + 1\n\nk = slider(1, 5..0)\n\np = slider(2)\n\nw = 1/0\n"));
    assert!(matches!(book.outcome(find(&book, "a =")), Some(Outcome::Failed(_))));
    assert_eq!(value(&book, "b ="), "2");
    for failed in ["sin =", "k =", "p =", "w ="] {
        assert!(matches!(book.outcome(find(&book, failed)), Some(Outcome::Failed(_))), "{failed}");
    }
    assert_eq!(book.outcome(find(&book, "c =")), Some(&Outcome::Blocked(find(&book, "a ="))));
}

#[test]
fn no_text_panics() {
    // The book as it is typed, and with each of its bytes gone.
    let boundaries: Vec<usize> = (0..=BOOK.len()).filter(|i| BOOK.is_char_boundary(*i)).collect();
    for &i in boundaries.iter().step_by(5) {
        Book::new(Document::parse(&BOOK[..i]));
        let mut without = BOOK.to_string();
        if i < BOOK.len() {
            without.remove(i);
        }
        assert_eq!(Document::parse(&without).serialize(), without);
    }
    let mut hostile = vec!["(".repeat(5000), "f(".repeat(3000), "a = ".repeat(2000), "> = \n".repeat(100), "$x".repeat(999), "a = slider(".into(), "a = slider(1, ..)".into(), "a = |".into()];
    hostile.push((0..400).map(|i| format!("v{i}x = v{}x + 1\n", i + 1)).collect());
    for text in &hostile {
        let book = Book::new(Document::parse(text));
        assert_eq!(book.document().serialize(), *text);
    }
    let d = Document::parse("ä = 1");
    assert!(d.edit(1..2, "").is_err() && d.edit(3..99, "").is_err());
}
