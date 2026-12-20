#![forbid(unsafe_code)]

use makepad_msh_core::*;
use std::num::NonZeroUsize;
use std::sync::Arc;

fn shell(input: &[u8], bytes: usize) -> Session {
    let fs = Arc::new(MockFsProvider::new());
    fs.add_file("/input", input);
    let mut s = Session::new(fs, "/");
    s.credit.bytes = NonZeroUsize::new(bytes).unwrap();
    s
}

fn ok(s: &mut Session, src: &str) -> Arc<Block> {
    let b = s.run(src).unwrap();
    assert!(b.succeeded(), "{src}: {}", b.err);
    b
}

fn bytes(s: &mut Session, src: &str) -> Vec<u8> {
    ok(s, src).value().unwrap().bytes().unwrap().to_vec()
}

#[test]
fn one_slot_pull_stops_the_reader_and_flushes_downstream() {
    let mut s = shell(b"one\r\ntwo\nthree\nfour\n", 1);
    let b = ok(&mut s, "cat input | head -n 2 | tail -n 1");
    assert_eq!(b.value().unwrap().bytes().unwrap(), b"two\n");
    assert_eq!(b.stats.bytes_read, 9);
    assert_eq!(b.stats.peak_slots, 1);
    assert!(b.stats.enough);
    let b = ok(&mut s, "cat input | head -n0");
    assert_eq!(b.stats.bytes_read, 0);
    assert!(b.stats.enough);
    let w = ok(&mut s, "cat <input | head -n 2 | wc -l");
    assert_eq!(w.value().unwrap().field("lines").unwrap(), MshValue::U64(2));
    assert_eq!(bytes(&mut s, "cat input | tail -n1 | uniq"), b"four\n");
}

#[test]
fn cancellation_is_out_of_band_and_replacement_is_atomic() {
    let mut s = shell(b"abc\ndef\nghi\n", 2);
    ok(&mut s, "echo original >saved");
    let token = CancelToken::new();
    let job = s.submit("cat input >|saved &", &token).unwrap().pop().unwrap();
    let id = job.run.block.serial;
    assert!(!job.sealed && s.advance(id));
    let prefix = s.block(id).unwrap();
    assert_eq!(prefix.stats.bytes_read, 2);
    assert_eq!(prefix.stats.bytes_written, 2);
    token.cancel();
    assert!(!s.advance(id));
    let stopped = s.block(id).unwrap();
    assert_eq!(stopped.status, 130);
    assert_eq!(stopped.stats.bytes_read, 2);
    assert_eq!(bytes(&mut s, "cat saved"), b"original\n");
    assert!(!s.run("cat input missing >|saved").unwrap().succeeded());
    assert_eq!(bytes(&mut s, "cat saved"), b"original\n");
}

#[test]
fn byte_exact_redirects_and_diagnostics_do_not_mix() {
    let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\xff\0";
    let fs = Arc::new(MockFsProvider::new());
    fs.add_file("/photo.png", png);
    let mut s = Session::new(fs, "/");
    s.credit.bytes = NonZeroUsize::new(3).unwrap();
    let b = ok(&mut s, "cat photo.png > copy.png");
    assert_eq!(b.stats.bytes_written, png.len() as u64);
    assert!(b.pages.is_empty());
    assert!(!s.run("echo nope > copy.png").unwrap().succeeded());
    assert_eq!(bytes(&mut s, "cat copy.png"), png);
    assert!(!s.run("cat copy.png >> ./copy.png").unwrap().succeeded());
    ok(&mut s, "echo -n changed 1>|copy.png");
    ok(&mut s, "echo ! 1>>copy.png");
    assert_eq!(bytes(&mut s, "cat copy.png"), b"changed!\n");
    let bad = s.run("cat missing 2>log | wc").unwrap();
    assert_ne!(bad.status, 0);
    assert!(bad.err.is_empty() && bad.pages.is_empty());
    assert!(!bytes(&mut s, "cat log").is_empty());
}

#[test]
fn single_worker_can_freeze_follow_and_cancel_pending_jobs() {
    let mut s = shell(b"abcdef", 2);
    let first = s.run("cat input &").unwrap();
    assert_eq!(first.run.block.serial, 1);
    assert!(s.advance(1));
    assert!(!s.run("$1").unwrap().succeeded());
    let prefix = ok(&mut s, "prefix $1");
    assert_eq!(prefix.value().unwrap().bytes().unwrap(), b"ab");
    assert_eq!(bytes(&mut s, "follow $1"), b"abcdef");
    assert_eq!(prefix.value().unwrap().bytes().unwrap(), b"ab");
    let job = s.run("cat input &").unwrap();
    let jobs = ok(&mut s, "jobs");
    assert_eq!(jobs.value().unwrap().field("id").unwrap(), MshValue::U64(job.run.block.serial));
    ok(&mut s, &format!("cancel {}", job.run.block.serial));
    assert_eq!(s.block(job.run.block.serial).unwrap().status, 130);
    assert_eq!(s.job_ids().count(), 0);
}

#[test]
fn file_regex_byte_regex_and_structured_search() {
    let mut s = shell("héllo\nlast".as_bytes(), 2);
    let b = ok(&mut s, "rg 'last$' input");
    let record = b.value().unwrap();
    assert_eq!(record.field("match_start").unwrap(), MshValue::U64(7));
    assert!(matches!(record.field("path").unwrap(), MshValue::Path(p) if p.display_name == "input"));
    let b = ok(&mut s, "cat input | grep '^hé'");
    assert_eq!(b.value().unwrap().field("text").unwrap(), MshValue::text("héllo"));
    let b = ok(&mut s, "ls | rg '^inp' | select .path .size");
    assert_eq!(b.value().unwrap().field("size").unwrap(), MshValue::U64(11));
    assert_eq!(bytes(&mut s, "cat $last.path"), "héllo\nlast".as_bytes());
    assert_eq!(s.run("rg never input").unwrap().status, 1);
    assert_eq!(bytes(&mut s, "rg never input || echo missing"), b"missing\n");
}

#[test]
fn command_shapes_and_structured_artifacts() {
    let mut s = shell(br#"[{"x":1,"y":2},{"x":2,"y":5}]"#, 1);
    let b = ok(&mut s, "cat input | from json | sort .y desc | table");
    assert_eq!(b.view, View::Table);
    assert_eq!(bytes(&mut s, "$1 | to csv"), b"x,y\n2,5\n1,2\n");
    let plot = ok(&mut s, "$1 | plot --bar .x .y");
    assert!(matches!(plot.value().unwrap(), MshValue::Artifact(a) if matches!(&*a, ArtifactDesc::Chart { kind: ChartKind::Bar, .. })));
    assert_eq!(bytes(&mut s, "$1 | to csv | from csv | to csv"), b"x,y\n2,5\n1,2\n");
    assert_eq!(bytes(&mut s, "echo 'x = 7' | from toml | to json"), br#"{"x":7}"#);
    assert_eq!(bytes(&mut s, "echo 'a β' | from text | to text"), "a β\n".as_bytes());
    let preview = ok(&mut s, "preview input");
    assert!(matches!(preview.value().unwrap(), MshValue::Artifact(a) if matches!(&*a, ArtifactDesc::PreviewRequest { .. })));
    for command in ["open input", "finder input", "reveal input", "clear"] {
        assert_eq!(ok(&mut s, command).requests.len(), 1);
    }
}

#[test]
fn empty_and_unterminated_byte_streams_preserve_boundaries() {
    let mut s = shell(b"z\nb\na", 2);
    assert_eq!(bytes(&mut s, "cat input | sort"), b"a\nb\nz");
    assert_eq!(bytes(&mut s, "echo 'z\nb\na' | sort -r"), b"z\nb\na\n");
    ok(&mut s, "touch empty");
    assert_eq!(bytes(&mut s, "cat empty"), b"");
    let empty = s.run("grep nowhere input").unwrap();
    assert!(empty.no_match);
    let replayed = ok(&mut s, "$last");
    assert!(matches!(replayed.value().unwrap(), MshValue::Table(t) if t.rows.is_empty()));
    let failed = s.run("cat missing 2>log").unwrap();
    assert!(failed.err.is_empty() && failed.sealed && !failed.no_match);
    assert!(!s.run("$last").unwrap().succeeded());
}

#[test]
fn cancelled_background_mutations_never_start_and_replay_is_paged() {
    let mut s = shell(b"unchanged", 2);
    let job = s.run("rm input &").unwrap();
    assert!(!job.sealed);
    ok(&mut s, "cancel $last");
    assert_eq!(bytes(&mut s, "cat input"), b"unchanged");
    assert!(!s.run("cp missing other").unwrap().succeeded());
    assert!(!s.run("stat other").unwrap().succeeded());
    let echo = ok(&mut s, "echo 123456");
    assert_eq!(echo.pages.len(), 4);
    assert_eq!(bytes(&mut s, "$last"), b"123456\n");
}

#[test]
fn sort_keeps_large_integer_identity_and_ties_in_input_order() {
    let mut s = shell(br#"[{"v":10},{"v":1.5},{"v":-9},{"v":1.5},{"v":"2"},{"v":9007199254740993},{"v":9007199254740992.0}]"#, 8);
    let b = ok(&mut s, "cat input | from json | sort .v");
    let MshValue::Table(t) = b.value().unwrap() else { panic!("table expected") };
    assert_eq!(t.rows.iter().map(|r| r.id.ordinal).collect::<Vec<_>>(), [2, 1, 3, 0, 6, 5, 4]);
}

#[test]
fn large_final_frames_obey_credit_on_every_edge() {
    let mut s = shell(b"abc\ndef\nlong final line", 2);
    let output = ok(&mut s, "cat input | tail -n 3 | head -n 2 | uniq");
    assert_eq!(output.value().unwrap().bytes().unwrap(), b"abc\ndef\n");
    assert_eq!(output.stats.peak_frame_bytes, 2);
    assert!(output.stats.enough);
    assert!(output.pages.iter().all(|p| p.bytes().unwrap().len() <= 2));
    let large = format!("n\n{}", "23\n".repeat(300));
    let mut s = shell(large.as_bytes(), 64);
    let t = ok(&mut s, "cat input | from csv | head -n 130");
    assert_eq!(t.pages.len(), 2);
    assert_eq!(t.stats.peak_batch_rows, 128);
    assert!(matches!(t.value().unwrap(), MshValue::Table(t) if t.rows.len() == 130));
    let bytes = ok(&mut s, "$last | to csv | tail -n 4");
    assert_eq!(bytes.value().unwrap().bytes().unwrap(), b"23\n23\n23\n23\n");
    assert!(bytes.stats.peak_frame_bytes <= 64);
}
