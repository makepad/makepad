#![forbid(unsafe_code)]

use makepad_msh_core::*;
use std::path::Path;
use std::sync::Arc;

#[test]
fn broken_paste_rejects_all_lines_including_unchosen_branches() {
    let fs = Arc::new(MockFsProvider::new());
    let mut s = Session::new(fs.clone(), "/");
    for command in ["ls | | head", "ls -Q", "oops", "rm", "ls | cat", "echo ok || bad",
        "cat input > output | wc", "rg '['", "cat [z-a]", "cd somewhere | head", "kill 42",
        "cat a >>a", "ls | select .missing", "ls | select .size | sort .name", "find . '[bad'"] {
        let input = format!("mkdir work; {command}");
        assert!(s.run(&input).is_err(), "{input}");
        assert!(fs.stat(Path::new("/work")).is_err());
        assert!(s.history().is_empty());
    }
    let b = s.run("explain mkdir work").unwrap();
    assert!(b.value().unwrap().scalar_text().unwrap().contains("Write"));
    assert!(fs.stat(Path::new("/work")).is_err());
}

#[test]
fn block_identity_survives_view_sort_paging_expiry_and_mount_change() {
    let fs = Arc::new(MockFsProvider::new());
    for n in 0..132 { fs.add_file(format!("/f{n:03}"), [n]); }
    let mut s = Session::new(fs.clone(), "/");
    let first = s.run("let files = ls --grid").unwrap();
    assert_eq!(first.view, View::Grid);
    assert!(first.pages.len() > 1);
    let sorted = s.run("$last | sort .name desc").unwrap();
    let MshValue::Table(t) = sorted.value().unwrap() else { panic!("table expected") };
    assert_eq!(t.rows[0].id.origin, first.run);
    assert_eq!(t.rows[0].id.ordinal, 131);
    assert_eq!(s.history()[1].resolved, [first.run.block]);
    for src in ["cat $1.rows[0].path", "cat $files.rows[131].path", "cat $2.rows[131].path"] {
        let b = s.run(src).unwrap();
        let data = b.value().unwrap();
        assert_eq!(data.bytes().unwrap(), if src.contains("files") { &[131] } else { &[0] });
    }
    fs.remount();
    let stale = s.run("rm $files.rows[0].path").unwrap();
    assert!(!stale.succeeded() && fs.trash_list().unwrap().is_empty());
    s.store.release(1);
    assert!(s.run("$files").unwrap().err.contains("expired"));
    assert_eq!(first.pages.len(), 2);
}

#[test]
fn session_effects_conditionals_and_secret_redaction() {
    let fs = Arc::new(MockFsProvider::new());
    let mut s = Session::new(fs.clone(), "/");
    let results = s.submit("mkdir sub && cd sub && touch file || rm file", &CancelToken::new()).unwrap();
    assert_eq!(results.len(), 3);
    assert_eq!(s.cwd(), Path::new("/sub"));
    for src in ["cp file new", "mv new copy", "stat copy", "diff file copy", "cd -", "cd sub", "cd ~"] {
        let b = s.run(src).unwrap();
        assert!(b.succeeded(), "{src} {}", b.err);
    }
    assert_eq!(s.cwd(), Path::new("/"));
    assert!(fs.stat(Path::new("/sub/copy")).is_ok());
    let b = s.run("cat missing && touch bad || echo $?").unwrap();
    assert_eq!(b.value().unwrap().bytes().unwrap(), b"1\n");
    assert!(fs.stat(Path::new("/bad")).is_err());
    for src in ["export API_TOKEN=private-value", "export name=hello", "echo \"Greek $name\"",
        "env", "history", "type ls", "man rm", "help", "ps", "kill --confirm 42"] {
        let b = s.run(src).unwrap();
        assert!(b.succeeded(), "{src} {}", b.err);
        assert!(!format!("{:?}", b.pages).contains("private-value"));
    }
    assert!(!format!("{:?}", s.history()).contains("private-value"));
    assert_eq!(s.run("echo $name").unwrap().value().unwrap().bytes().unwrap(), b"hello\n");
}
