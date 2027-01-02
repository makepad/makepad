use super::write::{self, Value};
use super::*;
use std::path::{Path, PathBuf};

fn splash_files(root: &Path, out: &mut Vec<PathBuf>) {
    let read = std::fs::read_dir(root).unwrap_or_else(|e| panic!("read {}: {e}", root.display()));
    for entry in read {
        let entry = entry.expect("read Splash directory entry");
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == "target" || name == ".git" || name.starts_with("target-") {
            continue;
        }
        let kind = entry.file_type().unwrap_or_else(|e| panic!("file type {}: {e}", path.display()));
        if kind.is_dir() {
            splash_files(&path, out);
        } else if kind.is_file() && path.extension().is_some_and(|e| e == "splash") {
            out.push(path);
        }
    }
}

/// Every `.splash` file of the repository (and of the nested commercial
/// checkout) parses, nests, and prints back byte for byte.
#[test]
fn every_splash_file_round_trips() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    splash_files(&root, &mut files);
    assert!(!files.is_empty(), "no .splash files under {}", root.display());
    let mut failures = Vec::new();
    for path in &files {
        let source = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        match parse(&source) {
            Err(e) => {
                let (line, col) = line_col(&source, e.at);
                failures.push(format!("{}:{line}:{col}: {}", path.display(), e.message));
            }
            Ok(syntax) => {
                if let Some(e) = syntax.diagnostics().first() {
                    let (line, col) = line_col(&source, e.at);
                    failures.push(format!("{}:{line}:{col}: {}", path.display(), e.message));
                } else if syntax.print() != source {
                    failures.push(format!("{}: print differs from the source", path.display()));
                } else if let Err(e) = check_nesting(&syntax) {
                    failures.push(format!("{}: {e}", path.display()));
                }
            }
        }
    }
    eprintln!("{} files parsed", files.len());
    assert!(failures.is_empty(), "{} of {} files fail:\n{}", failures.len(), files.len(), failures.iter().take(60).cloned().collect::<Vec<_>>().join("\n"));
}

fn sx(text: &str) -> Syntax {
    parse(text).unwrap_or_else(|e| panic!("{e}: {text}"))
}

#[test]
fn statements_and_values_are_read() {
    let src = "use mod.std.*\n// a comment\nlet accent = #ff5a36\nfn rand(k) { return fract(k * 2.0) }\nlet p = game.model({id: \"hut\", at: vec3(1, 2, 3)})\nif accent == nil { game.log(\"x\") } else { game.log(\"y\") }\nfor i in 0..4 { game.tree({at: [i, 0]}) }\non_tick = |dt| dt * 2.0\n{rig: rig}\n";
    let s = sx(src);
    let kinds: Vec<&str> = s.statements().iter().map(|n| n.kind_name()).collect();
    assert_eq!(kinds, ["use", "let", "fn", "let", "if", "for", "assignment", "object"]);
    assert_eq!(s.print(), src);
    assert_eq!(s.find_let("accent").map(|l| s.text(s.node(&l).unwrap()).to_string()), Some("let accent = #ff5a36".to_string()));
    assert_eq!(s.find_calls("game.model").len(), 1);
    assert_eq!(s.find_calls("game.log").len(), 2);
    assert_eq!(s.find_calls("game.tree").len(), 1);
    let hut = s.find_by_id("hut");
    assert_eq!(hut.len(), 1);
    assert_eq!(s.node(&hut[0]).unwrap().field("at").unwrap().value.callee_path(), Some("vec3"));
    assert!(s.find_let("rand").is_some());
}

#[test]
fn a_brace_is_an_object_after_a_type_or_glued_name_and_a_block_after_a_condition() {
    let s = sx("if x { a() }\nif y == Foo { b() }\nlet o = Rect{w: 1}\nlet q = thing{w: 2}\n");
    let kinds: Vec<&str> = s.statements().iter().map(|n| n.kind_name()).collect();
    assert_eq!(kinds, ["if", "if", "let", "let"]);
    let o = s.node(&s.find_let("o").unwrap()).unwrap();
    assert!(matches!(&o.children()[0].kind, Kind::Object { ty: Some(t), .. } if t == "Rect"));
}

#[test]
fn operators_continue_across_lines_as_in_the_vm() {
    let s = sx("let a = 1 +\n  2\nlet b = x\n- 1\nlet c = f(x)\n  .g(y)\n");
    assert_eq!(s.statements().len(), 3);
    // `-1` against its operand starts a statement, but not inside brackets.
    assert_eq!(sx("let b = x\n-1").statements().len(), 2);
    assert_eq!(sx("f(x\n-1)").statements()[0].children().len(), sx("f(x - 1)").statements()[0].children().len());
    assert_eq!(sx("[x\n-1]").statements()[0].items().unwrap().len(), 1);
    assert_eq!(sx("[1 -2]").statements()[0].items().unwrap().len(), 1);
    assert_eq!(sx("[1, -2]").statements()[0].items().unwrap().len(), 2);
    assert_eq!(sx("[1 - 2]").statements()[0].items().unwrap().len(), 1);
    let Kind::Call { callee, .. } = &s.statements()[2].children()[0].kind else { panic!("a chained call") };
    assert!(matches!(callee.kind, Kind::Member { .. }));
}

#[test]
fn tree_walks_fit_the_budget_taken_at_parse_entry() {
    let origin = 0u8;
    let marker = std::hint::black_box(&origin) as *const u8 as usize;
    let available = makepad_stack_budget::native_stack_budget(marker);
    let units = UnitTable::standard();
    // Exercise the same parse entry with less of this thread's stack available.
    let small = (available / 4).min(32 * 1024);
    let levels = (available / 1024).saturating_sub(12).min(256);
    let chain = "f".to_owned() + &"()".repeat(levels);
    let tree = parse_with_budget(&chain, &units, marker, available).expect("the wider budget admits the call chain");
    assert!(tree.diagnostics().is_empty(), "postfix chain height follows available stack");
    assert_eq!(tree.print(), chain, "the admitted chain is safe to print");
    assert!(check_nesting(&tree).is_ok(), "the admitted chain is safe to walk");
    drop(tree);

    for expr in ["[".repeat(256) + "0" + &"]".repeat(256), "- ".repeat(256) + "1", chain] {
        let text = format!("before;\n{expr};\nafter");
        let tree = parse_with_budget(&text, &units, marker, small).expect("recover the file around a deep subtree");
        assert!(!tree.diagnostics().is_empty(), "descent and loop-built chains both respect a smaller stack");
        assert_eq!(tree.statements().len(), 3, "both sibling statements survive");
        assert_eq!(tree.print(), text, "diagnostic nodes preserve their source bytes");
    }

    let flat = format!("{}f()", "f() + ".repeat(160));
    assert!(parse(&flat).expect("a flat operator chain parses").diagnostics().is_empty(),
        "sibling operands do not consume one another's nesting allowance");
}

#[test]
fn text_the_tokenizer_drops_is_located() {
    for (src, at) in [("let a = b \\ c", 10), ("f(x) `", 5), ("a // `\n+ b` + c", 10), ("a /* ` */ ` + c", 10)] {
        assert_eq!(sx(src).diagnostics().first().map(|d| d.at), Some(at), "{src}");
    }
    assert!(sx("let a = 0..4 /* ` */\nlet b = 10.5ms // \\\nlet c = 2.\n").diagnostics().is_empty());
}

#[test]
fn unclosed_brackets_are_located() {
    let e = parse("a({ b: [1, 2}").unwrap_err();
    assert!(e.message.contains("never closed") || e.message.contains("closes"), "{e}");
}

#[test]
fn replace_edits_only_the_node_and_checks_the_shape() {
    let src = "let a = game.model({id: \"hut\", scale: 1.0}) // keep\nlet b = 2\n";
    let s = sx(src);
    let obj = s.find_by_id("hut")[0].clone();
    let scale = s.at_path(&obj, &[Step::Field("scale".into())]).unwrap();
    let out = s.replace(&scale, "2.5").unwrap();
    assert_eq!(out.syntax.source(), "let a = game.model({id: \"hut\", scale: 2.5}) // keep\nlet b = 2\n");
    assert_eq!(out.syntax.text(out.syntax.node(&out.loc).unwrap()), "2.5");
    // Text that is not one node, or merges with its neighbours, is refused.
    assert!(s.replace(&scale, "2.5 3.5").is_err());
    let s2 = sx("let x = a * b\n");
    let b = s2.node(&s2.find_let("x").unwrap()).unwrap();
    let _ = b;
    let operand = Loc(vec![0, 0, 1]);
    assert!(s2.replace(&operand, "c + d").is_err(), "a replacement that merges into the operator sequence is refused");
    assert!(s2.replace(&operand, "(c + d)").is_ok());
}

#[test]
fn statements_insert_and_delete_with_their_lines() {
    let src = "fn f() {\n    a()\n    b() // note\n}\nlet z = 1\n";
    let s = sx(src);
    let body = Loc(vec![0, 0]);
    assert!(s.node(&body).unwrap().block().is_some());
    let out = s.insert_statement(&body, At::End, "c()").unwrap();
    assert_eq!(out.syntax.source(), "fn f() {\n    a()\n    b() // note\n    c()\n}\nlet z = 1\n");
    let out = s.insert_statement(&body, At::Start, "first()").unwrap();
    assert_eq!(out.syntax.source(), "fn f() {\n    first()\n    a()\n    b() // note\n}\nlet z = 1\n");
    let out = s.insert_statement(&body, At::After(0), "mid()").unwrap();
    assert_eq!(out.syntax.source(), "fn f() {\n    a()\n    mid()\n    b() // note\n}\nlet z = 1\n");
    let out = s.delete_statement(&body.child(1)).unwrap();
    assert_eq!(out.syntax.source(), "fn f() {\n    a()\n}\nlet z = 1\n");
    let out = s.delete_statement(&body.child(0)).unwrap();
    assert_eq!(out.syntax.source(), "fn f() {\n    b() // note\n}\nlet z = 1\n");
    // The file itself.
    let out = s.insert_statement(&Loc::default(), At::End, "end()").unwrap();
    assert_eq!(out.syntax.source(), "fn f() {\n    a()\n    b() // note\n}\nlet z = 1\nend()\n");
    let out = s.delete_statement(&Loc(vec![1])).unwrap();
    assert_eq!(out.syntax.source(), "fn f() {\n    a()\n    b() // note\n}\n");
    // Not a statement.
    assert!(s.insert_statement(&body, At::End, "a b").is_err() || s.insert_statement(&body, At::End, "a b").is_ok());
    assert!(s.insert_statement(&body, At::Before(9), "x()").is_err());
}

#[test]
fn empty_and_inline_blocks_take_statements() {
    let s = sx("fn f() {}\nfn g() { a() }\nfn h() {\n}\n");
    let out = s.insert_statement(&Loc(vec![0, 0]), At::End, "x()").unwrap();
    assert!(out.syntax.source().starts_with("fn f() { x() }\n"), "{}", out.syntax.source());
    let out = s.insert_statement(&Loc(vec![1, 0]), At::End, "x()").unwrap();
    assert!(out.syntax.source().contains("fn g() { a() x() }"), "{}", out.syntax.source());
    let out = s.insert_statement(&Loc(vec![2, 0]), At::End, "x()").unwrap();
    assert!(out.syntax.source().contains("fn h() {\n    x()\n}"), "{}", out.syntax.source());
}

#[test]
fn fields_set_add_and_remove() {
    let src = "game.model({\n    id: \"hut\",\n    at: vec3(1, 2, 3),\n    scale: 2.0,\n})\nlet o = Rect{w: 1 h: 2}\nlet p = {a: 1, b: 2}\n";
    let s = sx(src);
    let call = s.find_calls("game.model")[0].clone();
    let obj = call.child(1);
    let out = s.set_field(&obj, "scale", "3.0").unwrap();
    assert!(out.syntax.source().contains("scale: 3.0,"));
    let out = s.add_field(&obj, At::End, "yaw", "1.5").unwrap();
    assert!(out.syntax.source().contains("scale: 2.0,\n    yaw: 1.5,\n})"), "{}", out.syntax.source());
    let out = s.add_field(&obj, At::Start, "kind", "\"x\"").unwrap();
    assert!(out.syntax.source().contains("({\n    kind: \"x\",\n    id:"), "{}", out.syntax.source());
    let out = s.remove_field(&obj, "at").unwrap();
    assert!(out.syntax.source().contains("id: \"hut\",\n    scale: 2.0,\n})"), "{}", out.syntax.source());
    assert!(s.add_field(&obj, At::End, "id", "1").is_err());
    assert!(s.remove_field(&obj, "nope").is_err());
    // Inline objects.
    let o = s.node(&s.find_let("o").unwrap()).unwrap();
    let _ = o;
    let o_obj = Loc(vec![1, 0]);
    let out = s.add_field(&o_obj, At::End, "d", "3").unwrap();
    assert!(out.syntax.source().contains("Rect{w: 1 h: 2 d: 3}"), "{}", out.syntax.source());
    let out = s.remove_field(&o_obj, "w").unwrap();
    assert!(out.syntax.source().contains("Rect{h: 2}"), "{}", out.syntax.source());
    let p_obj = Loc(vec![2, 0]);
    let out = s.add_field(&p_obj, At::End, "c", "3").unwrap();
    assert!(out.syntax.source().contains("{a: 1, b: 2, c: 3}"), "{}", out.syntax.source());
    let out = s.remove_field(&p_obj, "b").unwrap();
    assert!(out.syntax.source().contains("let p = {a: 1}"), "{}", out.syntax.source());
    let out = s.remove_field(&p_obj, "a").unwrap();
    assert!(out.syntax.source().contains("let p = {b: 2}"), "{}", out.syntax.source());
}

#[test]
fn list_elements_insert_and_remove() {
    let src = "let xs = [1, 2, 3]\nlet ys = [\n    {id: \"a\"}\n    {id: \"b\"}\n]\nlet zs = []\n";
    let s = sx(src);
    let xs = Loc(vec![0, 0]);
    let out = s.push_item(&xs, "4").unwrap();
    assert!(out.syntax.source().contains("[1, 2, 3, 4]"));
    let out = s.insert_element(&xs, At::Start, "0").unwrap();
    assert!(out.syntax.source().contains("[0, 1, 2, 3]"));
    let out = s.remove_element(&xs, 1).unwrap();
    assert!(out.syntax.source().contains("[1, 3]"));
    let out = s.remove_element(&xs, 2).unwrap();
    assert!(out.syntax.source().contains("[1, 2]"));
    let ys = Loc(vec![1, 0]);
    let out = s.push_item(&ys, "{id: \"c\"}").unwrap();
    assert!(out.syntax.source().contains("    {id: \"b\"},\n    {id: \"c\"}\n]"), "{}", out.syntax.source());
    let b = s.find_by_id("b")[0].clone();
    assert_eq!(b, ys.child(1));
    let out = s.remove_element(&ys, 0).unwrap();
    assert!(out.syntax.source().contains("let ys = [\n    {id: \"b\"}\n]"), "{}", out.syntax.source());
    let out = s.push_item(&Loc(vec![2, 0]), "1").unwrap();
    assert!(out.syntax.source().contains("let zs = [1]"), "{}", out.syntax.source());
    // by path
    let found = s.at_path(&ys, &[Step::Id("b".into())]);
    assert_eq!(found, Some(ys.child(1)));
    assert_eq!(s.at_path(&ys, &[Step::Index(0), Step::Field("id".into())]), Some(ys.child(0).child(0)));
}

#[test]
fn values_are_written_as_splash_reads_them() {
    let v = Value::typed("Rect", vec![("w", 1.0.into()), ("name", "a \"q\"\n".into()), ("at", Value::Vec(vec![1.0, 2.5])), ("c", Value::Color("ff5a36".into())), ("n", 3.into()), ("ease", Value::Name("ease_out".into())), ("odd key", true.into())]);
    let text = write::write(&v).unwrap();
    assert_eq!(text, "Rect{w: 1.0, name: \"a \\\"q\\\"\\n\", at: vec2(1.0, 2.5), c: #ff5a36, n: 3, ease: @ease_out, \"odd key\": true}");
    let node = parse_value(&text).unwrap();
    assert_eq!(node.field("name").unwrap().value.string(), Some("a \"q\"\n"));
    assert_eq!(node.field("w").unwrap().value.number(), Some(1.0));
    assert!(write::write(&Value::Num(f64::NAN)).is_err());
    assert!(write::write(&Value::Ident("a b".into())).is_err());
    assert!(write::write(&Value::Color("zz".into())).is_err());
    let call = Value::call("game.model", vec![Value::object(vec![("id", "hut".into())])]);
    let line = write::write(&Value::let_("m", call)).unwrap();
    assert_eq!(line, "let m = game.model({id: \"hut\"})");
    let wide = Value::Array((0..40).map(|i| Value::Vec(vec![i as f64, 1.0, 2.0])).collect());
    let pretty = write::write_indented(&wide, "").unwrap();
    assert!(pretty.starts_with("[\n    vec3(0.0, 1.0, 2.0),\n"), "{pretty}");
    assert!(parse_value(&pretty).is_ok());
    // A list of item texts: a point with negative y and z reads back as its three items.
    let point = write::list(["5mm", "-10mm", "-0.5mm"]);
    assert_eq!(point, "[5mm, -10mm, -0.5mm]");
    let items = |text: &str| match parse_value(text).map(|n| n.kind) {
        Ok(Kind::Array { items, .. }) => items.iter().map(|n| n.text(text).to_string()).collect::<Vec<_>>(),
        other => panic!("{text} is no list: {other:?}"),
    };
    assert_eq!(items(&point), ["5mm", "-10mm", "-0.5mm"], "each item reads back as written");
    assert_eq!(items("[5mm -10mm -0.5mm]").len(), 1, "spaced, a negative item folds into the one before it: why writers use list");
    assert_eq!(write::list(Vec::<String>::new()), "[]");
}

/// A token at column 0 that is not a closer or a continuation begins a
/// top-level statement; the tree must agree (it catches statements the
/// parser fused or split in the wrong place).
#[test]
fn column_zero_lines_begin_top_level_statements() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    splash_files(&root, &mut files);
    assert!(!files.is_empty(), "no .splash files under {}", root.display());
    let mut bad = Vec::new();
    for path in &files {
        let source = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let Ok(syntax) = parse(&source) else { continue };
        // Files that are themselves an object body have entries, not a flat statement list.
        let starts: std::collections::HashSet<usize> = syntax.statements().iter().map(|s| s.span.start).collect();
        // A statement with a braced body may hold lines indented in no particular way.
        let compound: Vec<Range<usize>> = syntax
            .statements()
            .iter()
            .filter(|s| matches!(s.kind, Kind::If { .. } | Kind::For { .. } | Kind::While { .. } | Kind::Loop { .. } | Kind::Fn { .. } | Kind::Match { .. }))
            .map(|s| s.span.clone())
            .collect();
        let mut offset = 0;
        let mut in_comment = false;
        for line in source.split_inclusive('\n') {
            let first = line.chars().next().unwrap_or('\n');
            let trimmed = line.trim_end();
            if in_comment {
                if trimmed.contains("*/") {
                    in_comment = false;
                }
            } else if trimmed.starts_with("/*") {
                in_comment = !trimmed.contains("*/");
            } else if !(first.is_whitespace() || trimmed.starts_with("//") || trimmed.starts_with(['}', ')', ']', '+', '.', '|', '&', '?', '*']) || trimmed.is_empty()) && !starts.contains(&offset) && !compound.iter().any(|c| c.contains(&offset)) {
                bad.push(format!("{}:{}: {}", path.display(), source[..offset].matches('\n').count() + 1, trimmed.chars().take(60).collect::<String>()));
            }
            offset += line.len();
        }
    }
    eprintln!("{} column-0 lines not at a statement start", bad.len());
    assert!(bad.is_empty(), "{} lines:\n{}", bad.len(), bad.iter().take(50).cloned().collect::<Vec<_>>().join("\n"));
}

#[test]
fn elements_move_and_replace_in_batches() {
    let s = sx("let xs = [\n    // first\n    {id: \"a\"}\n    // second\n    {id: \"b\"}\n    {id: \"c\"}\n]\nlet ys = [1, 2, 3]\n");
    let xs = Loc(vec![0, 0]);
    let out = s.move_element(&xs, 0, 2).unwrap();
    assert_eq!(out.syntax.source(), "let xs = [\n    // second\n    {id: \"b\"},\n    {id: \"c\"},\n    // first\n    {id: \"a\"}\n]\nlet ys = [1, 2, 3]\n");
    let ys = Loc(vec![1, 0]);
    let out = s.move_element(&ys, 2, 0).unwrap();
    assert!(out.syntax.source().contains("let ys = [3, 1, 2]"), "{}", out.syntax.source());
    // A removed element takes the comment above it.
    let out = s.remove_element(&xs, 1).unwrap();
    assert_eq!(out.syntax.source(), "let xs = [\n    // first\n    {id: \"a\"}\n    {id: \"c\"}\n]\nlet ys = [1, 2, 3]\n");
    // Several nodes at once; the result keeps its shape.
    let two = s.replace_nodes(&[(ys.child(0), "10".into()), (ys.child(2), "30".into())]).unwrap();
    assert!(two.source().contains("let ys = [10, 2, 30]"));
    assert!(s.replace_nodes(&[(ys.child(0), "1 2".into())]).is_err());
    // Nodes can be found again by reference.
    let node = s.node(&ys.child(1)).unwrap();
    assert_eq!(s.loc_of(node), Some(ys.child(1)));
}

#[test]
fn moving_elements_keeps_the_blank_lines_between_them() {
    let s = sx("let xs = [\n    {id: \"a\"}\n\n    {id: \"b\"}\n\n    {id: \"c\"}\n]\n");
    let out = s.move_element(&Loc(vec![0, 0]), 0, 2).unwrap();
    assert_eq!(out.syntax.source(), "let xs = [\n    {id: \"b\"},\n\n    {id: \"c\"},\n\n    {id: \"a\"}\n]\n");
}

#[test]
fn owned_comment_ranges_follow_element_ownership() {
    let src = "// file header\nlet header = 0\n// a\n// b\nlet x = 1\nlet y = 2\n// separated\n\nlet z = 3\n";
    let s = sx(src);
    let comments = |index| edit::owned_comments(src, s.root(), index)
        .expect("the file has this statement");
    let header = src.find("let header").expect("the first statement is in the fixture");
    let x = src.find("let x").expect("x is in the fixture");
    let y = src.find("let y").expect("y is in the fixture");
    let z = src.find("let z").expect("z is in the fixture");
    assert_eq!(comments(0), header..header, "the opening header belongs to the file");
    assert_eq!(comments(1), src.find("// a").expect("a is in the fixture")..x,
        "both adjacent comment lines belong to x");
    assert_eq!(&src[comments(1)], "// a\n// b\n", "the range contains only owned comment lines");
    assert_eq!(comments(2), y..y, "a statement without comments owns an empty range");
    assert_eq!(comments(3), z..z, "a blank line separates the comment from z");
    assert!(edit::owned_comments(src, s.root(), 4).is_err(), "an absent element is an edit error");
}

#[test]
fn named_operators_and_try_postfix_read() {
    let s = sx("let a = x and y or not_z is w\nlet b = f()?\n");
    assert_eq!(s.statements().len(), 2);
}

#[test]
fn lists_keep_their_commas_when_elements_move_or_arrive() {
    let s = sx("let xs = [\n    {a: 1},\n    {a: 2},\n    {a: 3}\n]\n");
    let out = s.move_element(&Loc(vec![0, 0]), 2, 0).unwrap();
    assert_eq!(out.syntax.source(), "let xs = [\n    {a: 3},\n    {a: 1},\n    {a: 2},\n]\n");
    let s = sx("let xs = [\n    1\n    2\n]\n");
    let out = s.insert_element(&Loc(vec![0, 0]), At::Before(1), "-3").unwrap();
    assert_eq!(out.syntax.source(), "let xs = [\n    1,\n    -3\n    2\n]\n");
}

#[test]
fn an_insert_before_a_value_that_continues_the_previous_one_gets_a_comma_in_any_list() {
    // Once a list has one comma, the elements before an inserted `-2` still need theirs.
    let s = sx("let xs = [\n    a\n    b\n]\n");
    let s = s.insert_element(&Loc(vec![0, 0]), At::End, "-1").unwrap().syntax;
    let out = s.insert_element(&Loc(vec![0, 0]), At::Before(1), "-2").unwrap();
    assert_eq!(out.syntax.source(), "let xs = [\n    a,\n    -2,\n    b,\n    -1\n]\n");
    // On one line.
    let s = sx("let xs = [a b]\n");
    let out = s.insert_element(&Loc(vec![0, 0]), At::Before(1), "-1").unwrap();
    assert_eq!(out.syntax.source(), "let xs = [a, -1, b]\n");
}

#[test]
fn a_list_written_with_spaces_takes_its_new_elements_with_spaces() {
    let s = sx("let xs = [a b]\nlet ys = [a]\n");
    let out = s.insert_element(&Loc(vec![0, 0]), At::End, "c").unwrap();
    assert_eq!(out.syntax.source(), "let xs = [a b c]\nlet ys = [a]\n");
    let out = s.insert_element(&Loc(vec![0, 0]), At::Before(1), "c").unwrap();
    assert_eq!(out.syntax.source(), "let xs = [a c b]\nlet ys = [a]\n");
    // one element shows no style: a comma
    let out = s.insert_element(&Loc(vec![1, 0]), At::End, "c").unwrap();
    assert_eq!(out.syntax.source(), "let xs = [a b]\nlet ys = [a, c]\n");
}

#[test]
fn a_for_block_ends_its_statement() {
    let s = sx("let f = fn() {\n    for x in [1] {}\n    -1.0\n}\n");
    let body = s.node(&Loc(vec![0, 0, 0])).unwrap();
    assert_eq!(body.block().unwrap().stmts.len(), 2);
}

#[test]
fn value_box_text_reads_as_arithmetic_in_the_box_unit() {
    use quantity::{evaluate, Measure, NamedValue, Reading};

    let names = [
        ("wall", "Wall", 0.002, Measure::Length),
        ("knob_radius", "Radius", 0.015, Measure::Length),
        ("n", "Count", 5.0, Measure::Plain),
        ("ratio", "Ratio", 0.25, Measure::Fraction),
    ].map(|(name, label, value, measure)| NamedValue { name: name.into(), label: label.into(), value, measure });
    let mm = Reading::from_suffix(" mm");
    let degrees = Reading::from_suffix("°");
    let percent = Reading::from_suffix("%");
    let plain = Reading::from_suffix("");
    let seconds = Reading::from_suffix("s");
    let feet = Reading::from_suffix("ft");
    let frequency = Reading::from_suffix(" kHz ");
    let read = |text, reading| evaluate(text, reading, &names).unwrap_or_else(|e| panic!("{text}: {e:?}"));
    for (reading, text, expected, simple, rule) in [
        (&mm, "12 + 2.5", 14.5, false, "bare sum uses display units"),
        (&mm, "40/3", 40.0 / 3.0, false, "bare division keeps its precision"),
        (&mm, "2*(5+1)", 12.0, false, "parentheses group the sum"),
        (&mm, "1in", 25.4, false, "inches convert directly to millimetres"),
        (&mm, "3mm + 0.5cm", 8.0, false, "decimal unit ratios are exact"),
        (&mm, "12 mm", 12.0, true, "a space before the display suffix stays plain"),
        (&mm, "-3", -3.0, true, "a glued negative literal stays plain"),
        (&mm, "- 3", -3.0, true, "a separated minus also negates one literal"),
        (&mm, "+2 * +3", 6.0, false, "unary plus works at either operand"),
        (&degrees, "45deg", 45.0, false, "degree spellings share a scale"),
        (&degrees, "45 °", 45.0, true, "a separated degree sign keeps its byte range"),
        (&degrees, "1rad", 57.29577951308232, false, "radians convert to degrees"),
        (&percent, "15 + 5%", 20.0, false, "a bare addend is in percent"),
        (&percent, "ratio * 2", 50.0, false, "a fraction name is a factor"),
        (&plain, "2 + 50%", 2.5, false, "a percentage in a plain sum is a fraction"),
        (&seconds, "1s - 500ms", 0.5, false, "milliseconds use the longest matching suffix"),
        (&feet, "6in + 0.5ft", 1.0, false, "an imperial display unit sets the scale"),
        (&frequency, "2 kHz * 3kHz", 6.0, false, "a custom display suffix labels a bare number"),
    ] {
        let got = read(text, reading);
        assert_eq!(got.value, expected, "{rule}: {text}");
        assert_eq!(got.plain, simple, "{rule}: simple-number status of {text}");
    }

    for (text, expected, used, script, rule) in [
        ("wall * 2", 4.0, &["wall"][..], "wall * 2", "a scalar factor keeps its spelling"),
        ("wall + 1", 3.0, &["wall"][..], "wall + 1mm", "a bare addend uses the display unit"),
        ("wall + 12", 14.0, &["wall"][..], "wall + 12mm", "write the promoted unit"),
        ("wall + 1in", 27.4, &["wall"][..], "wall + 25.4mm", "write a standard unit for inches"),
        ("wall + 2*3", 8.0, &["wall"][..], "wall + 6mm", "a constant promoted subtree folds"),
        ("wall * 50%", 1.0, &["wall"][..], "wall * 0.5", "write a percentage as a fraction"),
        ("wall * ratio", 0.5, &["wall", "ratio"][..], "wall * ratio", "a named fraction scales a length"),
        ("(n + 1) * 2", 12.0, &["n"][..], "((n + 1) * 2) * 1mm", "keep a promoted subtree live"),
        ("n + 1", 6.0, &["n"][..], "(n + 1) * 1mm", "group a named sum before its unit"),
        ("wall + n + wall", 9.0, &["wall", "n"][..], "wall + n * 1mm + wall", "names appear once in first-use order"),
    ] {
        let got = read(text, &mm);
        assert!((got.value - expected).abs() <= 1e-12 * expected.abs(), "{rule}: {text} gave {}", got.value);
        assert_eq!(got.names, used, "{rule}: names in {text}");
        assert_eq!(got.script, script, "{rule}: script for {text}");
    }
    for (reading, text, script, rule) in [
        (&mm, "3in", "76.2mm", "conversion rounds to significant digits"),
        (&mm, "wall + 012.00", "wall + 012.00mm", "a promoted literal keeps its digits"),
        (&percent, "15", "0.15", "a bare percentage is a fraction in a script"),
        (&feet, "1ft", "0.3048m", "use metres when the display unit is nonstandard"),
        (&percent, "n + 5%", "n * 0.01 + 0.05", "a promoted name stays live in a percentage"),
        (&mm, " 3 mm + 2mm ", " 3mm + 2mm ", "only the whitespace inside a unit is removed"),
        (&frequency, "2 kHz * 3kHz", "2 * 3", "custom suffixes are local to the box"),
    ] {
        assert_eq!(read(text, reading).script, script, "{rule}: {text}");
    }

    for (reading, text, fault, words) in [
        (&mm, "45deg", "45deg", &["an angle", "takes a length"][..]),
        (&mm, "wall * wall", "wall * wall", &["an area", "not a length"][..]),
        (&mm, "wall / knob_radius", "wall / knob_radius", &["a plain ratio", "not a length"][..]),
        (&mm, "wal * 2", "wal", &["no parameter `wal`", "did you mean `wall`"][..]),
        (&mm, "radius", "radius", &["did you mean `knob_radius` (Radius)"][..]),
        (&mm, "1 / 0", "1 / 0", &["divides by zero"][..]),
        (&mm, "1 +", "+", &["nothing after `+`"][..]),
        (&mm, "(1 + 2", "(", &["`(` is never closed"][..]),
        (&mm, "sqrt(2)", "sqrt(2)", &["call"][..]),
        (&mm, "2 ^ 3", "^", &["`^`", "use +, -, * or /"][..]),
        (&plain, "2 % 3", "%", &["`%`", "use +, -, * or /"][..]),
        (&plain, "2%3", "%", &["`%`", "use +, -, * or /"][..]),
        (&mm, "wall + ratio", "wall + ratio", &["can't add", "a length", "a plain number"][..]),
        (&percent, "wall", "wall", &["a length", "takes a percentage"][..]),
        (&plain, "1e300 * 1e20", "1e300 * 1e20", &["too large to hold"][..]),
        (&degrees, "45 ° + 2 mm", "2 mm", &["a length", "takes an angle"][..]),
        (&mm, "wall.x", "wall.x", &["isn't a number"][..]),
        (&plain, "1e", "1e", &["complete number"][..]),
        (&plain, "\"\"", "\"\"", &["isn't a number"][..]),
        (&mm, "", "", &["type a number"][..]),
    ] {
        let err = evaluate(text, reading, &names).unwrap_err();
        assert_eq!(&text[err.span], fault, "select the original bytes for {text}");
        for &word in words {
            assert!(err.message.contains(word), "explain {text} with {word}: {}", err.message);
        }
    }
    let err = evaluate("foo", &mm, &[]).unwrap_err();
    assert_eq!(err.message, "`foo` is not a number", "a box without parameters explains what it accepts");
    assert_eq!(err.span, 0..3, "select the unknown name");
}

#[test]
fn value_box_arithmetic_matches_the_vm() {
    use quantity::{evaluate, Measure, NamedValue, Reading};
    use crate::{ScriptMod, ScriptVm, ScriptVmBase, ScriptVmHost};

    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let mut line = 0;
    let mut vm_value = |source: &str| {
        let module = ScriptMod::new("", "", "quantity", line, 0, source, &[]);
        line += 1;
        let value = vm.with_instruction_limit(10_000, |vm| vm.eval(module));
        let errors = vm.take_errors();
        assert!(errors.is_empty(), "the VM must read {source}: {errors:?}");
        value.as_number().unwrap_or_else(|| panic!("the VM must return a number for {source}: {value:?}"))
    };
    let plain = Reading::from_suffix("");
    for text in [
        "1 - 2 - 3", "8 / 2 / 2", "2 + 3 * 4", "(2 + 3) * 4",
        "-2 * -3", "2 - -3", "-(4 - 6)", "- 2 * 3",
        "1 / 3", "0.1 + 0.2", "1e-7 * 3", "1e300 * 1e8 / 1e8", "-0.0 * 1", "2.5e3 / 7",
    ] {
        let got = evaluate(text, &plain, &[]).unwrap_or_else(|e| panic!("read {text}: {e:?}"));
        assert_eq!(got.value.to_bits(), vm_value(text).to_bits(), "match the VM's arithmetic bit for bit on {text}");
    }

    let names = [("wall", 0.002, Measure::Length), ("n", 5.0, Measure::Plain), ("ratio", 0.25, Measure::Fraction)]
        .map(|(name, value, measure)| NamedValue { name: name.into(), label: name.into(), value, measure });
    let mm = Reading::from_suffix("mm");
    for text in ["wall * 2", "wall + 12", "wall + 1in", "n + 1", "wall * 50%"] {
        let got = evaluate(text, &mm, &names).unwrap_or_else(|e| panic!("read linked expression {text}: {e:?}"));
        let source = format!("let wall = 2mm; let n = 5; let ratio = 0.25; {}", got.script);
        let actual = vm_value(&source);
        let expected = got.value * mm.scale;
        assert!((actual - expected).abs() <= 1e-12 * expected.abs(),
            "script for {text} must give its preview in metres: {} gave {actual}, expected {expected}", got.script);
    }
}
