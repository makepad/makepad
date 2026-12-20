//! Bounds tests for `softvm.accel`: short reads, fuel per step, credit and
//! pending output, the DoS caps, and work that resumes at any fuel boundary
//! with the output of one go. A module of the `accel_fidelity` test binary.

use crate::common::{check, drive, falls_back, gnu_tree, rg_tree, run, Ctx, MockVfs};
use makepad_os_arm64_softvm_accel::{AccelRunner, AccelStep, AccelTool, MAX_EMIT_CHUNK, MAX_LINE_BYTES};

/// `n` one-glob ignore rules.
fn rules(n: usize) -> String {
    (0..n).map(|i| format!("r{i}\n")).collect()
}

/// Steps a runner stream until it stops for credit, collecting its stdout.
fn until_credit(runner: &mut AccelRunner, vfs: &mut MockVfs, id: u32, got: &mut Vec<u8>) -> Option<i32> {
    loop {
        let mut fuel = 1 << 20;
        match runner.step(vfs, &mut fuel) {
            Some((i, AccelStep::Stdout(b))) if i == id => got.extend_from_slice(&b),
            Some((i, AccelStep::WaitingForCredit)) if i == id => return None,
            Some((i, AccelStep::Done(code))) if i == id => return Some(code),
            Some((_, AccelStep::NeedMoreFuel)) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
}

#[test]
fn accel_short_reads_bounded_steps_and_dos_caps() {
    // 16-byte reads give byte-identical output: binary detection runs on the
    // tools' logical read windows, not on what one `read_at` returned.
    let mut nul50 = b"foo first\n".to_vec();
    nul50.extend_from_slice(&[b'y'; 40]);
    nul50.extend_from_slice(b"\0\nfoo after\n");
    let (mut g, gcwd) = gnu_tree();
    g.file("proj/nul50.txt", &nul50);
    let (mut r, rcwd) = rg_tree();
    r.file("proj/nul50.txt", &nul50);
    let (gctx, rctx) = (Ctx::new(gcwd), Ctx::new(rcwd));
    check(&mut g, &gctx, "grep -r foo @ nul50.txt", b"", b"grep: nul50.txt: binary file matches\n", 0);
    check(&mut r, &rctx, "rg -g nul50.txt foo", b"", b"", 1);
    for (gnu, line) in [(true, "grep -r foo"), (true, "grep -rI foo"), (true, "grep -rc foo"), (false, "rg foo"), (false, "rg -l foo"), (false, "rg -n -C1 foo")] {
        let (vfs, c) = if gnu { (&mut g, &gctx) } else { (&mut r, &rctx) };
        let full = run(vfs, c, line);
        vfs.max_read = 16;
        let short = run(vfs, c, line);
        vfs.max_read = 0;
        assert_eq!((&short.stdout, &short.stderr, short.code), (&full.stdout, &full.stderr, full.code), "16-byte reads: `{line}`");
    }

    // At fuel 1 a step does one unit of work: one VFS call, however many
    // operands, ignore-file bytes, context bytes or matches there are.
    let mut w = MockVfs::new();
    let wcwd = w.mkdir("w");
    let names: Vec<String> = (0..200).map(|i| format!("f{i:03}.txt")).collect();
    for n in names.iter() {
        w.file(&format!("w/{n}"), b"foo\n");
    }
    w.file("w/d/.gitignore", rules(3_000).as_bytes());
    w.file("w/d/x.txt", b"foo\n");
    let mut long_ctx = vec![b'L'; 5_000];
    long_ctx.extend_from_slice(b"\nfoo\n");
    w.file("w/c.txt", &long_ctx);
    w.file("w/many.txt", format!("{}\n", "a ".repeat(10_000)).as_bytes());
    let wctx = Ctx::new(wcwd);
    w.max_read = 16;
    let operands = format!("rg -c foo @ {}", names.join(" "));
    for line in [operands.as_str(), "rg -l foo @ d", "grep -r -B1 foo @ c.txt", "rg -o a @ many.txt"] {
        let full = run(&mut w, &wctx, line);
        let req = wctx.request(&w, line);
        let slow = drive(&mut w, req, 1, 1 << 16).expect("starts");
        assert_eq!((&slow.stdout, slow.code), (&full.stdout, full.code), "fuel 1: `{line}`");
        assert!(slow.max_ops_per_step <= 1, "`{line}`: {} VFS calls in one step", slow.max_ops_per_step);
    }
    w.max_read = 0;

    // `-o` on a line of 10,000 matches with 32 bytes of credit stops at the credit.
    let mut runner = AccelRunner::new();
    runner.open(1, wctx.request(&w, "rg -o a @ many.txt"), 32).expect("open");
    let mut got = Vec::new();
    assert_eq!(until_credit(&mut runner, &mut w, 1, &mut got), None);
    assert_eq!(got, b"a\n".repeat(16), "exactly the credit");
    runner.add_credit(1, 1 << 20);
    assert_eq!(until_credit(&mut runner, &mut w, 1, &mut got), Some(0));
    assert_eq!(got, b"a\n".repeat(10_000));

    // Parent discovery: rules counted as they load, `..` cycles, depth.
    let mut d = MockVfs::new();
    d.file("x/.ignore", rules(3_000).as_bytes());
    d.file("x/w/.ignore", rules(2_000).as_bytes());
    let dw = d.file("x/w/a.txt", b"foo\n");
    let dw = d.resolve(dw, "..");
    assert_eq!(falls_back(&mut d, &Ctx::new(dw), "rg foo"), "ignore rules exceed MAX_IGNORE_RULES");
    let mut c = MockVfs::new();
    let cx = c.mkdir("x");
    let cw = c.mkdir("x/w");
    c.file("x/w/a.txt", b"foo\n");
    c.set_parent(cx, cw);
    assert_eq!(falls_back(&mut c, &Ctx::new(cw), "rg foo"), "parent cycle during discovery");
    let mut deep = MockVfs::new();
    let path = vec!["d"; 1_025].join("/");
    let bottom = deep.mkdir(&path);
    deep.file(&format!("{path}/a.txt"), b"foo\n");
    assert_eq!(falls_back(&mut deep, &Ctx::new(bottom), "rg foo"), "walk depth exceeds MAX_WALK_DEPTH");
    let top = Ctx::new(deep.resolve(1, "d"));
    assert_eq!(falls_back(&mut deep, &top, "find . @ -name zzz"), "walk depth exceeds MAX_WALK_DEPTH");
    let out = run(&mut deep, &top, "find .");
    assert_eq!((out.code, out.stdout.iter().filter(|&&b| b == b'\n').count()), (Some(1), 1_025), "`.` and 1,024 levels, then exit 1");
    assert!(out.stderr.starts_with("find: \u{2018}./d/d/".as_bytes()) && out.stderr.ends_with("\u{2019}: directory nesting too deep\n".as_bytes()));

    // Request ingress caps, before anything is parsed.
    let (mut v, cwd) = gnu_tree();
    let ctx = Ctx::new(cwd);
    let argv = |head: Vec<String>| ctx.request_argv(&v, AccelTool::Ripgrep, head, vec!["one.txt".to_string()]);
    let start = |req| makepad_os_arm64_softvm_accel::AccelSession::start(req).err().map(|f| f.reason);
    assert_eq!(start(argv(vec!["-e".into(), "a\0b".into()])), Some("NUL in argument"));
    assert_eq!(start(argv(["-e", ""].repeat(2_049).into_iter().map(String::from).collect())), Some("arguments exceed cap"));
    assert_eq!(start(argv(vec!["-e".into(), "a".repeat(300_000)])), Some("arguments exceed cap"));
    let mut req = argv(vec!["abc".into()]);
    req.targets[0].display = "one\0.txt".into();
    assert_eq!(start(req), Some("NUL in argument"));
    let req = argv(vec!["-e".into(), String::new()]);
    let out = drive(&mut v, req, 1 << 30, 1 << 16).expect("an empty -e matches every line");
    assert_eq!((out.stdout.as_slice(), out.code), (&b"abc\n"[..], Some(0)));

    // Line, ignore-file and binary caps: a fallback before byte #1 (buffered
    // output included), exact stderr and exit 2 once a byte went out.
    let mut big = MockVfs::new();
    let bcwd = big.mkdir("w");
    big.file("w/a.txt", b"foo\n");
    big.file("w/bin.dat", b"foo\0\n");
    let mut long = vec![b'z'; MAX_LINE_BYTES + 1];
    long.extend_from_slice(b"\nfoo\n");
    big.file("w/long.txt", &long);
    big.file("w/sub/.ignore", "#\n".repeat(140_000).as_bytes());
    big.file("w/sub/s.txt", b"foo\n");
    let bctx = Ctx::new(bcwd);
    let streamed = |vfs: &mut MockVfs, line: &str, stdout: &[u8], stderr: &[u8], code: i32| {
        let req = bctx.request(vfs, line);
        let out = drive(vfs, req, 1 << 30, 1).expect("starts");
        assert_eq!((out.stdout.as_slice(), out.stderr.as_slice(), out.code, out.fallback), (stdout, stderr, Some(code), None), "`{line}`");
    };
    for (line, reason) in [("rg foo @ long.txt", "line exceeds MAX_LINE_BYTES"), ("rg foo @ sub", "ignore file exceeds MAX_IGNORE_FILE_BYTES"), ("rg foo @ a.txt long.txt", "line exceeds MAX_LINE_BYTES")] {
        assert_eq!(falls_back(&mut big, &bctx, line), reason, "`{line}`");
    }
    streamed(&mut big, "rg foo @ a.txt long.txt", b"a.txt:foo\n", b"rg: long.txt: line too long for the accelerator\n", 2);
    streamed(&mut big, "rg foo @ a.txt sub", b"a.txt:foo\n", b"rg: sub: ignore file exceeds MAX_IGNORE_FILE_BYTES\n", 2);
    let stderr_first = b"grep: bin.dat: binary file matches\ngrep: long.txt: line too long for the accelerator\n";
    check(&mut big, &bctx, "grep -r foo @ bin.dat long.txt", b"", stderr_first, 2);

    // A file that changes under the search caps the session instead of lying.
    let c_ino = big.file("w/c.txt", &long_ctx);
    big.swap = Some((c_ino, 2, b"short\n".to_vec()));
    assert_eq!(falls_back(&mut big, &bctx, "grep -r -B1 foo @ c.txt"), "VFS file shrank during reread");
    let mut same = long_ctx.clone();
    same[2_500] = b'M';
    big.write(c_ino, &long_ctx);
    big.swap = Some((c_ino, 2, same));
    assert_eq!(falls_back(&mut big, &bctx, "grep -r -B1 foo @ c.txt"), "VFS file changed during reread", "same length, other bytes");
    big.write(c_ino, &long_ctx);
    let b_ino = big.file("w/b.txt", b"foo b\n");
    big.swap = Some((b_ino, 2, b"foo\0b\n".to_vec()));
    streamed(&mut big, "rg foo @ a.txt b.txt", b"a.txt:foo\n", b"rg: b.txt: binary file\n", 2);

    // The runner drops a session that fell back, and holds at most 64.
    let mut runner = AccelRunner::new();
    runner.open(9, bctx.request(&big, "rg foo @ long.txt"), 1 << 10).expect("starts");
    let mut fuel = 1 << 30;
    assert_eq!(runner.step(&mut big, &mut fuel).map(|(id, s)| (id, matches!(s, AccelStep::Fallback(_)))), Some((9, true)));
    assert!(runner.is_empty(), "a fallen-back session is removed");
    for id in 0..64 {
        runner.open(id, bctx.request(&big, "rg foo @ a.txt"), 0).expect("64 sessions");
    }
    assert_eq!(runner.open(64, bctx.request(&big, "rg foo @ a.txt"), 0).err().map(|f| f.reason), Some("too many concurrent sessions"));
}

#[test]
fn accel_token_budget_resumable_rule_checks_and_find_visits() {
    // Glob tokens are bounded in aggregate (MAX_IGNORE_TOKENS = 65,536) before
    // a rule is kept: 512 alternatives of 9 tokens make 4,608 tokens a line.
    let lines = |n: usize| format!("{}\n", "{a,b}".repeat(9)).repeat(n);
    let mut t = MockVfs::new();
    let tw = t.mkdir("w");
    let gi = t.file("w/.gitignore", lines(14).as_bytes());
    t.file("w/a.txt", b"foo\n");
    let tctx = Ctx::new(tw);
    check(&mut t, &tctx, "rg foo", b"a.txt:foo\n", b"", 0);
    t.write(gi, lines(15).as_bytes());
    assert_eq!(falls_back(&mut t, &tctx, "rg foo"), "glob tokens exceed MAX_IGNORE_TOKENS", "one file");
    t.write(gi, lines(14).as_bytes());
    let globs = format!("-g {} ", "{a,b}".repeat(9)).repeat(14);
    assert_eq!(falls_back(&mut t, &tctx, &format!("rg {globs}foo")), "glob tokens exceed MAX_IGNORE_TOKENS", "-g globs share the quota");
    assert_eq!(falls_back(&mut t, &tctx, &format!("rg {globs}{globs}foo")), "glob tokens exceed MAX_IGNORE_TOKENS", "-g alone");
    let mut d = MockVfs::new();
    d.file("x/.ignore", lines(8).as_bytes());
    let wi = d.file("x/w/.ignore", lines(7).as_bytes());
    let dw = d.file("x/w/a.txt", b"foo\n");
    let dw = d.resolve(dw, "..");
    assert_eq!(falls_back(&mut d, &Ctx::new(dw), "rg foo"), "glob tokens exceed MAX_IGNORE_TOKENS", "parent discovery");
    d.file("x/w/a/.ignore", lines(8).as_bytes());
    d.file("x/w/a/b/.ignore", lines(7).as_bytes());
    d.write(wi, b"");
    d.write(d.resolve(dw, "../.ignore"), b"");
    assert_eq!(falls_back(&mut d, &Ctx::new(dw), "rg foo"), "glob tokens exceed MAX_IGNORE_TOKENS", "nested walk scopes");

    // 500 rules against long paths at fuel 1: each step tries one rule (one
    // glob DP row), at most one VFS call, with the output of one go.
    let mut big = MockVfs::new();
    let bw = big.mkdir("w");
    big.mkdir("w/.git");
    big.file("w/.gitignore", (0..500).map(|i| format!("*/x{i}*/*.log\n")).collect::<String>().as_bytes());
    let deep = "d".repeat(200);
    big.file(&format!("w/{deep}/{deep}/{deep}/hit.txt"), b"foo\n");
    let bctx = Ctx::new(bw);
    let one_go = run(&mut big, &bctx, "rg foo");
    assert_eq!(one_go.stdout, format!("{deep}/{deep}/{deep}/hit.txt:foo\n").into_bytes());
    let req = bctx.request(&big, "rg foo");
    let slow = drive(&mut big, req, 1, 1 << 20).expect("starts");
    assert_eq!((&slow.stdout, slow.code), (&one_go.stdout, one_go.code), "fuel 1");
    assert!(slow.need_fuel > 4 * 500, "{} steps: one per rule tried", slow.need_fuel);
    assert!(slow.max_ops_per_step <= 1, "{} VFS calls in one step", slow.max_ops_per_step);

    // find: the root's getattr and `-empty`'s readdir land in separate steps.
    let mut f = MockVfs::new();
    let fw = f.mkdir("w");
    f.mkdir("w/e");
    let fctx = Ctx::new(fw);
    let req = fctx.request(&f, "find e @ -maxdepth 0 -empty");
    let o = drive(&mut f, req, 1, 1 << 20).expect("starts");
    assert_eq!((o.stdout.as_slice(), o.code, o.max_ops_per_step), (&b"e\n"[..], Some(0), 1));

    // Repeated `-print`s of a 5 KB path under 1- and 16-byte credit: pending
    // output stays within one chunk, with the output of one go.
    let long = vec!["n".repeat(250); 20].join("/");
    f.file(&format!("w/{long}/z"), b"");
    let line = format!("find n{} @ -name z {}", &long[1..], ["-print"; 20].join(" "));
    let want = format!("{long}/z\n").repeat(20).into_bytes();
    for credit in [1, 16] {
        let req = fctx.request(&f, &line);
        let o = drive(&mut f, req, 1 << 20, credit).expect("starts");
        assert_eq!((o.stdout == want, o.code), (true, Some(0)), "credit {credit}");
        assert!(o.max_pending <= MAX_EMIT_CHUNK, "{} bytes pending at credit {credit}", o.max_pending);
    }
}
