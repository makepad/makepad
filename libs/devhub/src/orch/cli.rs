//! The CLI words of the master's jobs: `job`, `live`, `show`, `shows`, `lane`, `lanes`, `verify`, `jitlegs`, `warm`, `after`, `allapps`, `push`, `state`, `watch`.
//! Answer first, terse and stable; `--json` gives the state as the master keeps it.
//!
//! Exit codes: 0 ok, 1 the command failed (or a push was refused), 2 usage or no master.

use crate::cli::{ask, control, has, jit_reads, link_cut, retry_master, RAN_NOTHING};
use crate::lease::client::infer_lan_need;
use crate::proto::{Record, Sev};
use makepad_remote::json_str;
use makepad_remote::link::Client;
use makepad_strict_json::{parse_depth, Value, TOOL_JSON_DEPTH};
use std::borrow::Cow;
use std::io::Write;
use std::time::Duration;

pub const HELP: &str = "  job submit [--kind test] [--needs k=v,..] [--node N [--series S]] [--prio P] [--lane L] [--after J1,J2] [--rev R] [--with-uncommitted] [--tree]
        [--cost small|medium|large] [--est-min N] [--cores N] [--ram-gb N] [--whole]
        [--class name] [--priority interactive|background] [--jit key] [--native <reason>] -- cmd...
                                          an async job (prefer it to holding a lease): returns its id at once; it runs
                                          at this worktree's snapshot (HEAD + its uncommitted files, as they are now;
                                          --rev: those commits alone; one naming only the makepad side
                                          gets the nested commercial checkout's HEAD) on the first free box that fits, and the box is
                                          released when the command ends. Submit lists the files it ships: never .claude
                                          or local/, and a main checkout's only with --with-uncommitted. The box
                                          ends exactly at the shared commits: whatever a job leaves outside ignored
                                          paths goes; results that outlive it belong under target/.
                                          JIT commands of kinds test, screen, gpu, long and build use overlays by default;
                                          --tree opts out. CI, gates, timed and non-JIT commands always use trees.
  job submit [common flags] --batch <file|->   one job per line (`[flags] -- cmd`, --after @1 = line 1's job):
                                          a whole plan in one call
  job wait <id..> [--any] | job result <id|L<lease>> [--tail] | job list [--all]
                                          block until they end (or pause on a panic), or exit 3 once when every
                                          process of a job's lease, or of the lease it queues behind, sat idle for
                                          10 min (the job goes on: wait again or cancel); the result: exit, duration,
                                          latency, error lines, log tail. A lane's default wait: `job submit`, then
                                          `job wait <id>` in the background (a Monitor's last stage must flush: `cut` does not)
  job cancel <id..> | job rerun <id>     cancel; run again exactly (same snapshot and command)
  job bump <job|lease id..>             the manager's unstick: a waiting job or queued lease goes to the front of its queue class
  job inspect <id> <cmd..> | job resume <id> <P1> retry|restart|unwind | job release <id>
                                          a job paused on a parked panic keeps its box: look, or resume the process
                                          (it runs on); release ends the job `panicked`, its box freed and the parked
                                          process ended with it (10 min with no action release it; a job no longer
                                          paused is refused: `job cancel` ends it)
  live start <app> [--node N|--needs k=v,..] [--avoid N,..] [--visible] [--timed] [--lane L] [--tree] [--cores N] [--ram-gb N] [--env K=V ..] [--bin B] [-- args...]
        [--cost small|medium|large] [--est-min N] [--class name] [--priority interactive|background] [--jit key] [--home <archive>|box]
        [--set <name>/<n>] [--joins <W id>]
                                          the app under the JIT on a box (headless, or visible on a screen box), held
                                          for this lane: every file saved in this worktree ships to it as it comes and
                                          hot-patches in; overlay by default (--tree opts out), small cost on a hot box. Returns its id at once.
                                          --env MAKEPAD_LAN=1 asks lan=1 by itself: a box that is not a Mac (macOS keeps devhub's children off the Local Network)
                                          THE app edit loop: live start <app> --visible, then after each save
                                          live look <id>: the edit patched, a frame drawn, a grab in
                                          local/screencap/<lane>/<id>-<n>.png (a look, not a playtest)
                                          a save during an app's start applies once it is up
                                          --home: a tar archive of files the app finds in a home of its own on
                                          its box (MAKEPAD_TEST_HOME, where an app keeps its per-user state), gone with the session;
                                          without it an app session's home is a fresh, empty one, gone the same way;
                                          --home box: the box's own home, its real app data (a demo copy kept there)
                                          every session's app gets MAKEPAD_TEST_RUN=<lane> <id>: it is a test run (an app shows
                                          that to other devices, so it is never taken for the user's own)
                                          --set <name>/<n>: one of the lane's n sessions placed and parked as one;
                                          with --joins W<k> of the set, beside that member on its box
                                          --joins W<n>: its app joins that session's app (a hidden test WM it reaches
                                          through --env MAKEPAD_WM_SOCKET=<path>): it runs on that session's box, and
                                          that session is never parked or ended idle while this one runs
                                          --timed: a session for timings: it waits for a drained box and holds it while
                                          it lives, as a timed lease does (nothing else starts there, the box's other
                                          live sessions park, a Mac drains for it); only other timed work parks it, by
                                          the rules it parks any session by, and it starts again after that
  live look <id> [timeout_s]              that one look (before any edit: the app up and drawing); default 300 s, counted
                                          from the first ask through restarts
  live start <pkg> --test [--env K=V ..] [--lib|--bin B|--test T] [-- args...]
                                          warm JIT tests: rerun after each saved edit, including restarts
                                          (--bin without --test runs that bin, not its unit tests)
  live act <id> <inspect cmd..>           any inspect command in the app (ui, key, click, grab, test hooks, stacks); a
                                          master or hub restart that cuts one goes round again if it reads, and a cut
                                          `session relaunch` is sent again only if an edit still waits for it; any
                                          other cut act exits 75: whether it reached the app isn't known.
                                          `session relaunch` lets the app postpone it (unsaved work, a turn in
                                          flight: the reply names it); `session relaunch --anyway` restarts it now,
                                          its state carried over, as the window caption's restart does.
                                          `session relaunch --fresh` quits the app for real (its exit checked),
                                          then starts a new process on the same home and lease; the reply
                                          names both pids. A cut one is not sent again.
                                          A grab's, gq's or gseq's frames come here, named as a look's:
                                          local/screencap/<lane>/<id>-<n>-f<frame>-p<patch>.png (it says where)
  live wait <id> patched|verdict|settled|frame [timeout_s]   the newest edit's patch or test verdict, the JIT idle,
                                          or a frame drawn; verdict gives save → shipped → patched → tests times; the
                                          timeout (default 120 s) counts from the first ask through restarts
  live sync <id> | live release <id> | live list [--all] | live <id>
                                          ship changes since the last ship, including deletions; end it (10 min idle, a
                                          visible one only when released; tests 30 min); the list; one, with where it runs
                                          on its box: its work dir, its app's home and its pid
  live get <id> <rel> <local-dir>         copy a running session's files back through its own lease (as `get --lease`:
                                          rel in its work, `target/..`, `tmp/..`): no lease asked, no queue
  live again <id>                         an ended session (parked: an ask needed the RAM it held idle; a visible one
                                          parks only for timed or whole-box work) starts again
                                          as it was asked: same app or tests, box, env, home and source mode
  show <app> [--on mac|<node>|quest] [--after landed <branch>] [--replace] [--pin] [-- <app args>]
  show pin <app> [--on <device> | <device>] on|off   an operation runs on the app: no edit or landing reaches it and it
                                          does not restart, while landings go on for everyone else; off: it catches up;
                                          --pin on a running one pins it. `-- <app args>`: the Mac's shows
                                          the latest landed build of an app on the user's device (the Mac: the master's
                                          own launch; a node: its dock app; quest: built on the Mac, adb install), one
                                          per app per device, tracked; a running one is replaced only with --replace
                                          (ask the user first: it may hold unsaved work); closing it ends the show
  show stop <app> [--on <device>] | shows [--all]   stop one; what runs on each device
  lane new <name> [--from work] [--no-commercial] [--with <repo>]..
                                          (flags in any order; the halves made are said on stderr)
                                          a lane worktree: <lanes root>/<name> on rc-<name> from work, with
                                          apps/commercial on rc-<name> from main, and each --with nested
                                          repository's apps/<repo> on rc-<name> from the branch its checkout is
                                          on (Fab's makepad/apps: --with apps); prints its path. Lanes never run
                                          git worktree themselves; once it lands the master cleans its node dirs
                                          after 30 min idle, its worktree and branches once its agents are idle 1 h
  lane add <name> --with <repo>..        a live lane's half in another nested repository, made as --with makes
                                          one (apps/<repo> on rc-<name> from the branch its checkout is on): a
                                          lane from before Fab's move takes an apps half so (--with apps). It
                                          ports nothing: the lane carries its own changes over
  lane drop <name>                        abandon a lane: unlanded commits (uncommitted work committed first) are
                                          bundled into ~/.makepad/devhub/dropped, then worktrees, branches, node dirs go
  lane stop <name>                        end its live and queued leases; it may take new leases at once
  lane quiet                              lanes whose last job or lease ended over 15 min ago, nothing newer from them;
                                          then the ones with nothing for 6 h and their agent gone (offered for
                                          retirement), and the parked ones in one row
  timeline <lane>                         the lane's time: thinking, queueing, gating, booting, running
  lane keep|unkeep <name>                 exempt a lane from the cleanup after landing (or not)
  lane park <name> [why]                  the lane waits (finished, or for another lane): the merge bot leaves its
                                          branches alone (said once, never a warning; its merge warnings already in
                                          the inbox are cleared), `lane quiet` lists it in one row
  lane unpark <name>                      the merge bot merges into it again
  lane retire <name>                      a lane that is over without landing: its worktree pair and node dirs go,
                                          its branches stay, its ignored local/ files are copied into the main
                                          checkout's local/ (never over a file there); refused while anything
                                          uncommitted or untracked is in it
  lane retire --clean-offers              retire offered lanes with no runs, holds or dirty files and both halves' content in work/main
  lane slot <lane> <n> [--job J]             a Codex slot of the lane (1-4): its path, made or reset at the lane's HEAD
  lane slots <lane>                          the lane's slots: base, job, changed files
  lane slot diff|take|drop <lane> <n>        review a slot's change, apply it to the lane (--commit \"<msg>\"), or drop it (diff kept)
  lane offers [--quick|--check]           lanes offered for retirement. --quick groups candidates and refusals
                                          without sizing directories. --check also counts local and remote bytes
  lane live <name> on|off                 the manager's mark: the user waits for this lane. Its landings take the
                                          fast path (clean merge + check of the changed app, ahead of the queue; the
                                          boot at `devhub show`, the tests after landing)
  lane first <name>.. on | [<name>..] off  the user's priority now: these lanes' leases go first, ahead of every
                                          other lane's and of the land queue's, at interactive priority (a box's
                                          hub build still heads its box); `lane first off` clears every lane's
  lane adopt                              register the existing live worktrees; list the landed ones (removes nothing)
  lane audit [--json]                     every worktree under the lanes root: landed (or on a retired chain),
                                          unlanded commits, uncommitted and untracked files, by class (removes nothing)
  lane dormant                            lanes with no commits, leases or jobs in 24 h (the merge bot leaves them
                                          alone), with their commits not in the tip: for the user to decide (removes nothing)
  lane remove <name>                      remove a landed lane now (adopt's list, once agreed); its own idle
                                          hidden live sessions are released first (a busy or visible one, or a
                                          process inside, keeps the lane)
  lane sweep [--dry] | lane sweep status  everything under the lanes root that is no makepad lane (other
                                          repos' worktrees, clones, no-git folders) goes, after ONE archive
                                          (~/makepad-archive/wt-noindex-<date>.tar.xz) of what is not in git;
                                          live lanes and folders a process runs in stay
  lanes [--json]                          each lane: worktree, tip, dirty files, merge state, land state, last job
  verify [--json]                         the rolling verifier: newest verified pair, the CI run, the
                                          last failure (first bad landed commit)
  verify kick [--full] | on | off         verify the newest landed pair now (--full: arm64 sweep, DIFF_SCOPE=all);
                                          rolling runs on or off; Sundays run full through the same loop
  verify skip                             give up the pair being verified (its CI stops asking for boxes);
                                          the newest landed pair is next
  verify pair <work> <main> [--dry] [--full]   verify that pair (--dry: no ledger, no bisect)
  jitlegs [status] [--json]                the newest background JIT correctness run, its legs and wall time
  jitlegs run                             run the newest landed pair now; otherwise runs after JIT input changes,
                                          one leg at a time at the lowest priority, outside verify and CI
  jitlegs wait [<run>] [--leg <name>]     wait for a run's end (its log folder's stamp or its pair; default the
                                          newest) or one leg's verdict, and print it; exit 0 nothing failed,
                                          1 a leg failed or was incomplete, 2 no such run or leg
  warm [status] [--json]                  the dev JIT/cache box plan and each active lane's spare
  after <condition> -- <devhub words>     run the words once: landed <branch> | free <node> | verified [<commit>];
                                          words: any devhub command (verify kick, job submit ...); an app on the
                                          user's display: show <app> --after landed <branch>
  after [--all] [--json] | after cancel <id>   the waiters
  upstream add <recipe path> | list | status [<name>] [--json]
                                          register a tracked sync recipe, or show its run and park report
  upstream run <name> [--pin <sha>] [--no-land] | pack <name> [--pin <sha>]
                                          start one sync, or print an input pack for a manual run
  upstream resume <name> [--accept <item>]... [--trailer <line>]... | drop <name>
                                          continue a parked sync, or preserve its work and retire its lane
  upstream handin <name> auto|hold | on <name> [--every <hours>] | off <name>
                                          automatic hand-in and the nightly timer both start off
  allapps [kick|on|off] [--json]          makepad check of every app/example/WM package, hourly when idle
  dockbuild [on|off <node> | run <node>] [--json]
                                          a Mac node's Dock apps compiled the Runner's way in its synced tree
                                          (a hidden Runner's `compile all`, yielding to timed leases); on: again
                                          after each sync to another pair
  push [--sha <work sha>] [-m <message>] [--parent <sha>]... [--dry]
                                          the newest landed tip (or that commit) to origin/work as one commit per area
                                          (the blocks of promote; -m adds to each message); refuses credential-like text
                                          in the delta; CI reports regressions after push. --dry lists the commits and
                                          every crate new since origin with who depends on it, commercial included,
                                          flagging any only commercial uses
  push remap <file>                       after a rewrite of origin's history: the push ledger's commits follow
                                          the rewrite's map (`<old sha> <new sha>` lines); refused unless the
                                          newest push then names origin/work, so the next push's credits hold
  push adopt <sha>                        a push origin/work stands on that the ledger lacks (a restart cut its
                                          record): read back from its commits' `Part n of m of work tip ..` lines,
                                          <sha> the set's last, and recorded
  state [verify|jitlegs|allapps|after|pushes]   the master's workflow state as JSON
  watch [kind,..] [--once] [--until fail] [--match <text>] [--sev err|warn] [--json]
                                          block on events of those kinds (verify jitlegs after allapps push land lanes
                                          lease ...); --once: exit 0 after the first that matches; --until fail: exit 1
                                          on a failure (show_failed: a shown app's panic, crash, compile error), 0 when
                                          a show ends
  master restart                          the master builds work's tip and execs itself in place into it (as its
                                          self-update: same pid, its launches and leases go on); a build that
                                          fails is the answer (exit 1, also in the inbox) and the master keeps running
  fuzz round [--targets a,b,..] [--minutes N] [--dry-run] [--wait]
                                          a fuzz round at the landed tip: one background job of tools/fuzz/round.sh per
                                          unit its packages declare ([package.metadata.makepad.fuzz]); --targets keeps the
                                          named (target or package.target), --minutes replaces each unit's own; --dry-run
                                          prints the batch and submits nothing; --wait waits, prints a status line per
                                          target, keeps the round under the master's home (fuzz/) and exits 3 on a finding.
                                          The fuzz bucket runs a full one at midnight on a night after a landing
  master rollback                         the master execs back into the build its last restart replaced (kept
                                          beside it): a deploy rollback when a new build misbehaves
  rolls [--node N] [n]                    the self-update's record, oldest first (default the last 30): what each box's
                                          service rolled to and why (the files that changed), and how it ended
  promote --dry | --go                    work onto main as one commit per logical block
                                          (tools/devhub/promote_blocks.txt), then work re-points at main's tip;
                                          --dry prints the blocks and the scan, --go validates, pushes and moves";

const WORDS: [&str; 21] = ["fuzz", "rolls", "promote", "job", "live", "show", "shows", "lane", "lanes", "verify", "jitlegs", "warm", "after", "allapps", "upstream", "dockbuild", "push", "state", "watch", "timeline", "master"];

fn master() -> Result<Client, String> {
    let c = control()?;
    if !has(&c, "verify") {
        return Err("the devhub here is not the master, or an older one without verify/after/allapps/push".into());
    }
    Ok(c)
}

/// `jitlegs wait [<run>] [--leg <name>]`: until that leg, or the whole run, has its verdict, through
/// master restarts, as `job wait` waits; each leg's state as it changes on stderr, the verdict on
/// stdout. Exit 0: nothing failed (a leg not run says why), 1: a leg failed or was incomplete, 2: no
/// such run or leg.
fn jitlegs_wait(c: &Client, words: &[&str], json: bool) -> i32 {
    let (run, leg) = match super::jitlegs::wait_words(words) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("makepad devhub {e}");
            return 2;
        }
    };
    let mut run = run.map(str::to_string);
    let mut told: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    loop {
        let line = format!("jitlegs wait{}{}", run.as_ref().map_or(String::new(), |r| format!(" {r}")), leg.map_or(String::new(), |l| format!(" --leg {l}")));
        let v = match retry_master(|| one(c, "jitlegs", &line)) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("makepad devhub {e}");
                return 2;
            }
        };
        // the run it named first, through runs that start meanwhile
        run = v.get("stamp").and_then(Value::as_str).map(str::to_string).or(run);
        let s = |l: &Value, k: &str| l.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let legs = v.get("runs").and_then(Value::as_arr).and_then(|a| a.last()).and_then(|r| r.get("legs")).and_then(Value::as_arr).unwrap_or(&[]);
        for l in legs.iter().filter(|l| leg.is_none_or(|name| s(l, "name") == name)) {
            let said = format!("{} {}", s(l, "state"), s(l, "node"));
            if told.insert(s(l, "name"), said.clone()).as_ref() != Some(&said) {
                eprintln!("{}: {said} {}", s(l, "name"), s(l, "summary"));
            }
        }
        if v.get("settled").and_then(Value::as_bool) == Some(true) {
            if json {
                println!("{}", v.to_json());
            } else {
                print!("{}", super::jitlegs::render_wait(&v));
            }
            return if v.get("ok").and_then(Value::as_bool) == Some(true) { 0 } else { 1 };
        }
    }
}

/// One request; the answer's first line (an `err` line is the error).
pub(super) fn one(c: &Client, service: &str, line: &str) -> Result<Value, String> {
    let lines = ask(c, None, service, line)?;
    let first = lines.first().ok_or_else(|| format!("{service}: no answer"))?;
    let v = makepad_strict_json::parse_depth(first.as_bytes(), 16).map_err(|_| format!("{service}: bad answer"))?;
    match v.get("err").and_then(|e| e.as_str()) {
        Some(e) => Err(e.to_string()),
        None => Ok(v),
    }
}

fn done(r: Result<Value, String>, json: bool, render: &dyn Fn(&Value) -> String) -> i32 {
    match r {
        Ok(v) => {
            if json {
                println!("{}", v.to_json());
            } else {
                print!("{}", render(&v));
            }
            0
        }
        Err(e) => {
            eprintln!("makepad devhub: {e}");
            1
        }
    }
}

/// `key=value ...` of a flat answer.
fn flat(v: &Value) -> String {
    match v {
        Value::Obj(pairs) => {
            let words: Vec<String> = pairs
                .iter()
                .map(|(k, x)| match x {
                    Value::Str(s) => format!("{k}={}", if s.contains(' ') { json_str(s) } else { s.clone() }),
                    other => format!("{k}={}", other.to_json()),
                })
                .collect();
            format!("{}\n", words.join(" "))
        }
        other => format!("{}\n", other.to_json()),
    }
}

pub fn main(args: &[&str]) -> Option<i32> {
    let verb = *args.first()?;
    if !WORDS.contains(&verb) {
        return None;
    }
    let rest = &args[1..];
    // (its home's file: no master needed)
    if let ("upstream", ["drive", name]) = (verb, rest) {
        return Some(super::upstream_drive::main(name));
    }
    if verb == "rolls" {
        return Some(super::roll::rolls_cli(rest));
    }
    // (a dry run reads the tip here: no master needed)
    if verb == "fuzz" {
        return Some(fuzz(rest));
    }
    // `lanes now` is the merge bot's
    if verb == "lanes" && rest.iter().any(|a| *a != "--json") {
        return None;
    }
    // `show <event id>` (`mac.hub.1793637562379.4`, the inbox's `id=`): the inbox's; no package
    // name has a dot (`show 518` and `show list` each started a pre-boot on the Mac, 11-02)
    if verb == "show" && rest.len() == 1 && rest[0].contains('.') {
        return None;
    }
    let flags = rest.iter().position(|a| *a == "--").unwrap_or(rest.len());
    let json = rest[..flags].contains(&"--json");
    let submitting = verb == "job" && rest.first() == Some(&"submit") || verb == "live" && rest.first() == Some(&"start");
    if submitting {
        if let Err(e) = crate::proto::agent() {
            eprintln!("makepad devhub {verb}: {e}");
            return Some(2);
        }
    }
    let c = match if submitting { retry_master(master) } else { master() } {
        Ok(c) => c,
        Err(e) => {
            eprintln!("makepad devhub {verb}: {e}");
            return Some(2);
        }
    };
    let words: Vec<&str> = rest.iter().enumerate().filter(|(i, a)| *i >= flags || **a != "--json").map(|(_, a)| *a).collect();
    Some(match verb {
        "verify" => {
            let line = format!("verify {}", words.join(" "));
            match words.first() {
                None | Some(&"status") => done(one(&c, "verify", &line), json, &super::verify::render),
                _ => done(one(&c, "verify", &line), json, &flat),
            }
        }
        "jitlegs" => {
            let line = format!("jitlegs {}", words.join(" "));
            match words.first() {
                None | Some(&"status") => done(one(&c, "jitlegs", &line), json, &super::jitlegs::render),
                Some(&"wait") => jitlegs_wait(&c, &words[1..], json),
                _ => done(one(&c, "jitlegs", &line), json, &flat),
            }
        }
        "warm" => done(one(&c, "warm", &format!("warm {}", words.join(" "))), json, &super::warm::render),
        "after" => after(&c, &words, json),
        "upstream" => done(super::upstream::client(&c, &words), json, &super::upstream::render),
        "allapps" => {
            let line = format!("allapps {}", words.join(" "));
            match words.first() {
                None | Some(&"status") => done(one(&c, "allapps", &line), json, &super::allapps::render),
                _ => done(one(&c, "allapps", &line), json, &flat),
            }
        }
        "dockbuild" => {
            let line = format!("dockbuild {}", words.join(" "));
            match words.first() {
                None | Some(&"status") => done(one(&c, "dockbuild", &line), json, &super::dockbuild::render),
                _ => done(one(&c, "dockbuild", &line), json, &flat),
            }
        }
        "lane" => lane(&c, &words, json),
        "show" => show(&c, &words, json),
        "timeline" => match words.as_slice() {
            [lane] => done(one(&c, "lane", &format!("lane timeline {lane}")), json, &|v| v.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string()),
            _ => {
                eprintln!("makepad devhub timeline <lane>");
                2
            }
        },
        "shows" => shows(&c, words.contains(&"--all"), json),
        "master" => match words.as_slice() {
            ["restart"] => done(one(&c, "master", "master restart"), json, &|v: &Value| format!("{}\n", v.get("restart").and_then(|r| r.as_str()).unwrap_or(""))),
            ["rollback"] => done(one(&c, "master", "master rollback"), json, &|v: &Value| format!("{}\n", v.get("restart").and_then(|r| r.as_str()).unwrap_or(""))),
            _ => {
                eprintln!("makepad devhub master restart | master rollback");
                2
            }
        },
        "job" => job(&c, &words, json),
        "live" => live(&c, &words, json),
        "lanes" => lanes(&c, json),
        "push" => push(&c, &words, json),
        "promote" => super::promote::main(&words),
        "state" => match one(&c, "state", &format!("state {}", words.first().unwrap_or(&""))) {
            Ok(v) => {
                println!("{}", v.to_json());
                0
            }
            Err(e) => {
                eprintln!("makepad devhub state: {e}");
                1
            }
        },
        "watch" => watch(&c, &words, json),
        _ => 2,
    })
}

/// The worktree around the current dir (a nested `apps/commercial` counts as its parent's).
fn tree() -> Option<std::path::PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    let top = cwd.ancestors().find(|a| a.join(".git").exists())?.to_path_buf();
    if top.ends_with("apps/commercial") {
        if let Some(up) = top.parent().and_then(|p| p.parent()).filter(|p| p.join(".git").exists()) {
            return Some(up.to_path_buf());
        }
    }
    Some(top)
}

/// Words of a batch line (`"..."` and `'...'` keep their spaces).
pub fn words_of(line: &str) -> Vec<String> {
    let (mut out, mut cur, mut quote, mut any) = (Vec::new(), String::new(), None::<char>, false);
    for ch in line.chars() {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '"' | '\'') => {
                quote = Some(ch);
                any = true;
            }
            (None, c) if c.is_whitespace() => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            (None, c) => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// One job's request from its flags and command; `base` holds the common flags.
/// `job submit`'s word on the uncommitted files: every path it ships (the JSON answer has them all
/// too), a warning when they are a main checkout's and not a lane's, or that they stayed out.
pub(super) fn shipped_note(v: &Value) -> String {
    let paths = |k: &str| -> Vec<&str> { v.get(k).and_then(|a| a.as_arr()).unwrap_or(&[]).iter().filter_map(|x| x.as_str()).collect() };
    let (changed, deleted) = (paths("changed"), paths("deleted"));
    let left_out = v.get("left_out").and_then(|n| n.as_u64()).unwrap_or(0);
    if left_out > 0 {
        return format!("main checkout: commits only, its {left_out} uncommitted file(s) stay out (--with-uncommitted ships them)\n");
    }
    if changed.is_empty() && deleted.is_empty() {
        return String::new();
    }
    let tree = v.get("tree").and_then(|t| t.as_str()).unwrap_or("");
    let mut out = String::new();
    if v.get("main_checkout").and_then(|b| b.as_bool()).unwrap_or(false) {
        out += "WARNING: this is a main checkout, not a lane's worktree; these are its uncommitted files:\n";
    }
    out += &format!("ships {} uncommitted file(s) of {tree} on top of those commits, {} deletion(s):\n", changed.len(), deleted.len());
    out.extend(changed.iter().map(|p| format!("  {p}\n")));
    out.extend(deleted.iter().map(|p| format!("  deleted {p}\n")));
    out
}

pub(super) fn job_req(words: &[String], base: &[(String, String)]) -> Result<String, String> {
    let mut f: Vec<(String, String)> = base.to_vec();
    let mut i = 0;
    let mut cmd: Vec<String> = Vec::new();
    while i < words.len() {
        let w = words[i].as_str();
        if w == "--" {
            cmd = words[i + 1..].to_vec();
            break;
        }
        match (w, words.get(i + 1)) {
            ("--tree" | "--whole", _) => { f.push((w[2..].to_string(), "1".into())); i += 1; }
            ("--jit", Some(v)) => {
                f.retain(|(k, _)| k != "loader");
                f.push(("loader".into(), v.clone()));
                i += 2;
            }
            ("--kind" | "--needs" | "--node" | "--series" | "--prio" | "--lane" | "--after" | "--cost" | "--est-min" | "--cores" | "--ram-gb" | "--class" | "--priority" | "--native", v) => {
                // (`--needs -- cmd` took `--` for the needs and ran the command with none, 11-04)
                let Some(v) = v.filter(|v| !v.starts_with("--")) else { return Err(format!("{w} needs a value")) };
                // a repeated `--needs` adds to the ones before it, a second `--node` is refused
                // (crate::lease::sched::add_needs): never the last alone; a base's value gives way
                let was = words[..i].iter().any(|x| x.as_str() == w).then(|| f.iter().find(|(k, _)| k == &w[2..]).map(|(_, v)| v.clone())).flatten();
                let v = match (w, was) {
                    ("--needs", Some(was)) => {
                        let mut needs = crate::lease::sched::parse_needs(&was);
                        crate::lease::sched::add_needs(&mut needs, v)?;
                        needs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(",")
                    }
                    ("--node", Some(was)) => { crate::lease::sched::one_node(&mut Some(was), v)?; v.clone() }
                    _ => v.clone(),
                };
                f.retain(|(k, _)| k != &w[2..]);
                f.push((w[2..].to_string(), v));
                i += 2;
            }
            _ if !w.starts_with("--") => {
                cmd = words[i..].to_vec();
                break;
            }
            _ => return Err(format!("unknown flag `{w}`")),
        }
    }
    if cmd.is_empty() {
        return Err("no command (`-- cmd...`)".into());
    }
    let get = |k: &str| f.iter().rev().find(|(x, _)| x == k).map(|(_, v)| v.clone());
    // (where the lane came from goes with it: the master says it with the queued job)
    let (lane, lane_from) = match (get("lane"), std::env::var("DEVHUB_LANE").ok().filter(|l| !l.is_empty())) {
        (Some(l), _) => (l, "--lane".to_string()),
        (None, Some(l)) => (l, "DEVHUB_LANE".to_string()),
        (None, None) => match tree() {
            Some(t) => (t.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default(), format!("the worktree {}", t.display())),
            None => (String::new(), String::new()),
        },
    };
    let after: Vec<String> = get("after").map(|a| a.split(',').filter(|x| !x.is_empty()).map(|x| json_str(x)).collect()).unwrap_or_default();
    let tree = get("tree").is_some();
    let whole = get("whole").is_some();
    let priority = get("priority").unwrap_or_else(|| "background".into());
    if crate::lease::Priority::parse(&priority).is_none() { return Err("--priority is interactive or background".into()); }
    let cost = get("cost").unwrap_or_default();
    if !cost.is_empty() && crate::lease::CostClass::parse(&cost).is_none() { return Err("--cost is small, medium or large".into()); }
    let est_min = match get("est-min") {
        Some(s) => s.parse::<f64>().ok().filter(|n| n.is_finite() && *n >= 0.0).ok_or("--est-min is a nonnegative number")?.to_string(),
        None => "null".into(),
    };
    let resource = |k: &str| -> Result<String, String> {
        match get(k) {
            Some(s) => Ok(s.parse::<f64>().ok().filter(|n| n.is_finite() && *n > 0.0).ok_or_else(|| format!("--{k} is a positive number"))?.to_string()),
            None => Ok("null".into()),
        }
    };
    let cores = resource("cores")?;
    let ram_gb = resource("ram-gb")?;
    let prio = match get("prio") {
        Some(p) => p.parse::<i32>().map_err(|_| "--prio takes a number")?.to_string(),
        None => crate::lease::sched::DEFAULT_PRIO.to_string(),
    };
    // `--jit` goes with any command: the run's MAKEPAD_LOADER, held for it on its box (it went
    // only with a JIT cargo run, and a script's `--jit` was dropped here unsaid, 11-07)
    let loader = get("loader").unwrap_or_default();
    // only when given: a master from before it refuses a field it does not know
    let series = get("series").map_or(String::new(), |name| format!("\"series\":{},", json_str(&name)));
    let mut needs = Vec::new();
    for (_, value) in f.iter().filter(|(k, _)| k == "needs") {
        crate::lease::sched::add_needs(&mut needs, value)?;
    }
    infer_lan_need(&mut needs, &[], &cmd);
    let needs = needs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(",");
    Ok(format!(
        "{{\"loader\":{},\"priority\":{},\"cost\":{},\"est_min\":{est_min},\"cores\":{cores},\"ram_gb\":{ram_gb},\"whole\":{whole},\"class\":{},\"tree\":{tree},\"kind\":{},\"needs\":{},\"node\":{},{series}\"prio\":{prio},\"lane\":{},\"lane_from\":{},\"agent\":{},\"native\":{},\"cmd\":[{}],\"after\":[{}]}}",
        json_str(&loader),
        json_str(&priority),
        json_str(&cost),
        json_str(&get("class").unwrap_or_default()),
        json_str(&get("kind").unwrap_or_else(|| "test".into())),
        json_str(&needs),
        json_str(&get("node").unwrap_or_default()),
        json_str(&lane),
        json_str(&lane_from),
        json_str(&std::env::var("DEVHUB_AGENT").unwrap_or_default()),
        json_str(&get("native").unwrap_or_default()),
        cmd.iter().map(|x| json_str(x)).collect::<Vec<_>>().join(","),
        after.join(",")
    ))
}

/// The flags before the command of `job submit`: the common ones, --rev, --batch, and where they end.
fn submit_flags(rest: &[String]) -> (Vec<(String, String)>, String, Option<String>, usize, bool) {
    let (mut common, mut rev, mut batch, mut i, mut uncommitted) = (Vec::new(), String::new(), None, 0, false);
    while i < rest.len() && rest[i] != "--" {
        if matches!(rest[i].as_str(), "--tree" | "--whole") { common.push((rest[i][2..].to_string(), "1".into())); i += 1; continue; }
        if rest[i] == "--with-uncommitted" {
            uncommitted = true;
            i += 1;
            continue;
        }
        match (rest[i].as_str(), rest.get(i + 1)) {
            ("--rev", Some(v)) => rev = v.clone(),
            ("--batch", Some(v)) => batch = Some(v.clone()),
            ("--jit", Some(v)) => common.push(("loader".into(), v.clone())),
            (k @ ("--kind" | "--needs" | "--node" | "--series" | "--prio" | "--lane" | "--after" | "--cost" | "--est-min" | "--cores" | "--ram-gb" | "--class" | "--priority" | "--native"), Some(v)) if !v.starts_with("--") => common.push((k[2..].to_string(), v.clone())),
            _ => break,
        }
        i += 2;
    }
    (common, rev, batch, i, uncommitted)
}

/// `fuzz round [--targets a,b,..] [--minutes N] [--dry-run] [--wait]`: the round at the landed tip
/// of the user's checkout ([`super::fuzz`]). Exit 3: a finding came back, 1: another red unit or
/// a failed request, 2: usage.
fn fuzz(words: &[&str]) -> i32 {
    let usage = || {
        eprintln!("makepad devhub fuzz round [--targets a,b,..] [--minutes N] [--dry-run] [--wait]");
        2
    };
    let ["round", rest @ ..] = words else { return usage() };
    let (mut only, mut minutes, mut dry, mut wait) = (Vec::new(), None, false, false);
    let mut i = 0;
    while i < rest.len() {
        match (rest[i], rest.get(i + 1)) {
            ("--targets", Some(v)) => only = v.split(',').filter(|t| !t.is_empty()).map(str::to_string).collect(),
            ("--minutes", Some(v)) => match v.parse::<u32>() {
                Ok(n) if n > 0 => minutes = Some(n),
                _ => {
                    eprintln!("makepad devhub fuzz round: --minutes takes a positive whole number");
                    return 2;
                }
            },
            ("--dry-run", _) => dry = true,
            ("--wait", _) => wait = true,
            _ => return usage(),
        }
        i += if matches!(rest[i], "--targets" | "--minutes") { 2 } else { 1 };
    }
    let fail = |e: String| {
        eprintln!("makepad devhub fuzz round: {e}");
        1
    };
    let Some(tree) = tree() else { return fail("run it inside a worktree".into()) };
    // the user's checkout: it holds every nested repository the tip names, on the branch it lands on
    let repo = crate::nested::hub(&tree).unwrap_or(tree);
    let Some(tip) = super::snapshot_pin(&repo) else { return fail(format!("the landed tip of {} is not readable now (a landing moves it): run it again", repo.display())) };
    let at = match super::ci::Tree::at_pin(&repo, &tip) {
        Ok(t) => t,
        Err(e) => return fail(e),
    };
    let units = super::fuzz::units(&at, &only);
    if units.is_empty() {
        return fail(if only.is_empty() { "no package declares a fuzz target".into() } else { format!("no declared fuzz target is named {}", only.join(", ")) });
    }
    let day = super::fuzz::day_of(crate::proto::wall_ms());
    let lines = super::fuzz::batch(&units, day, minutes);
    let runs: usize = units.iter().map(|u| u.targets.len()).sum();
    let short = super::short(&tip.makepad);
    if dry {
        lines.iter().for_each(|l| println!("{l}"));
        println!("# {} unit(s), {runs} target run(s), at work {short}", units.len());
        return 0;
    }
    if let Err(e) = crate::proto::agent() {
        eprintln!("makepad devhub fuzz: {e}");
        return 2;
    }
    let c = match retry_master(master) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("makepad devhub fuzz: {e}");
            return 2;
        }
    };
    let call = |line: &str| retry_master(|| one(&c, "job", line));
    let rev = match crate::bucket::tip_rev(&repo, &tip) {
        Ok(r) => r,
        Err(e) => return fail(e),
    };
    let ids = match super::fuzz::request(&repo, &rev, &crate::proto::request_id(), &lines).and_then(|r| super::fuzz::submit(&call, &r, units.len())) {
        Ok(ids) => ids,
        Err(e) => return fail(e),
    };
    println!("{} queued: {} unit(s), {runs} target run(s), at work {short}", ids.join(" "), units.len());
    if !wait {
        return 0;
    }
    let jobs = match super::fuzz::wait(&call, &ids) {
        Ok(j) => j,
        Err(e) => return fail(e),
    };
    let said = super::fuzz::finish(&crate::proto::home(), day, &tip.makepad, &units, &jobs);
    print!("{}", said.text);
    said.reds.iter().for_each(|r| println!("red: {r}"));
    if said.findings > 0 { 3 } else if said.reds.is_empty() { 0 } else { 1 }
}

fn jobs_of(v: &Value) -> Vec<crate::state::Job> {
    v.as_arr().unwrap_or(&[]).iter().map(crate::state::job_from).collect()
}

fn job(c: &Client, words: &[&str], json: bool) -> i32 {
    let usage = || {
        eprintln!("makepad devhub job submit [flags] -- cmd | submit [flags] --batch <file|-> | wait <id..> [--any] | result <id> [--tail] | list [--all] | cancel <id..> | rerun <id> | inspect <id> <cmd..> | resume <id> <P> <how> | release <id>");
        2
    };
    match words {
        ["submit", rest @ ..] => {
            let rest: Vec<String> = rest.iter().map(|s| s.to_string()).collect();
            let Some(tree) = tree() else {
                eprintln!("makepad devhub job submit: run it inside a worktree");
                return 2;
            };
            // common flags (and --rev, --batch) before the command
            let (common, rev, batch, i, uncommitted) = submit_flags(&rest);
            let reqs: Result<Vec<String>, String> = match &batch {
                Some(src) => {
                    let text = if src == "-" {
                        let mut s = String::new();
                        let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut s);
                        s
                    } else {
                        match std::fs::read_to_string(src) {
                            Ok(s) => s,
                            Err(e) => {
                                eprintln!("makepad devhub job submit: {src}: {e}");
                                return 2;
                            }
                        }
                    };
                    text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).enumerate().map(|(n, l)| job_req(&words_of(l), &common).map_err(|e| format!("line {}: {e}", n + 1))).collect()
                }
                None => job_req(&rest[i..], &common).map(|r| vec![r]),
            };
            let reqs = match reqs {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("makepad devhub job submit: {e}");
                    return 2;
                }
            };
            let line = format!("job submit {{\"request_id\":{},\"tree\":{},\"rev\":{},\"batch\":{},\"with_uncommitted\":{uncommitted},\"jobs\":[{}]}}", json_str(&crate::proto::request_id()), json_str(&tree.to_string_lossy()), json_str(&rev), batch.is_some(), reqs.join(","));
            done(retry_master(|| one(c, "job", &line)), json, &|v| {
                let ids: Vec<&str> = v.get("jobs").and_then(|a| a.as_arr()).unwrap_or(&[]).iter().filter_map(|x| x.as_str()).collect();
                let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
                let snap = if s("snap").is_empty() { "commits only".to_string() } else { format!("{} files={}", s("snap"), v.get("files").and_then(|x| x.as_u64()).unwrap_or(0)) };
                let queued = format!("{} queued{} rev={} {snap}\n", ids.join(" "), if s("batch").is_empty() { String::new() } else { format!(" ({})", s("batch")) }, s("rev").split(',').map(|p| { let (b, h) = p.split_once('@').unwrap_or((p, "")); format!("{b}@{}", super::short(h)) }).collect::<Vec<_>>().join(","));
                let notes: String = v.get("notes").and_then(|a| a.as_arr()).unwrap_or(&[]).iter().filter_map(|n| n.as_str()).map(|n| format!("{n}\n")).collect();
                notes + &queued + &shipped_note(v)
            })
        }
        ["wait", rest @ ..] if !rest.is_empty() => {
            let any = rest.contains(&"--any");
            let ids: Vec<&str> = rest.iter().copied().filter(|a| *a != "--any").collect();
            if let Err(e) = retry_master(|| one(c, "job", &format!("job waiting {}", ids.join(" ")))) {
                eprintln!("makepad devhub job wait: {e}"); return 1;
            }
            let mut told: std::collections::HashMap<String, String> = std::collections::HashMap::new();
            loop {
                // a master restart (its self-update) is waited out: the jobs go on under it
                let list = match retry_master(|| one(c, "job", &format!("job wait {}{}", if any { "--any " } else { "" }, ids.join(" ")))) {
                    Ok(v) => jobs_of(&v),
                    Err(e) => {
                        eprintln!("makepad devhub job wait: {e}");
                        return 1;
                    }
                };
                // what each one's lease waits for, as it changes (the wait answers each change)
                for j in &list {
                    let said = told.entry(j.id.clone()).or_default();
                    if crate::lease::client::waits_said(j, said) { eprintln!("{}: {said}", j.id); }
                }
                if let Some(u) = list.iter().find(|j| j.state == "unknown") {
                    eprintln!("makepad devhub job wait: no job {}", u.id);
                    return 2;
                }
                // (a pause is no end: the master's wait goes on through it, `job` says it)
                let settled = |j: &crate::state::Job| j.done();
                let ready = if any { list.iter().any(settled) } else { list.iter().all(settled) };
                if ready {
                    let shown: Vec<&crate::state::Job> = if any { list.iter().filter(|j| settled(j)).collect() } else { list.iter().collect() };
                    for j in &shown {
                        if json {
                            println!("{}", crate::state::job_value(j).to_json());
                        } else {
                            print!("{}", super::job::render(j, false));
                        }
                    }
                    return if shown.iter().all(|j| j.state == "ok") { 0 } else { 1 };
                }
                // an idle lease, or a timed one told to yield its box, wakes its waiter, once; the job
                // runs on and the next wait sits it out
                let told = one(c, "job", &format!("job idle {}", ids.join(" "))).unwrap_or(Value::Null);
                let told = told.as_arr().unwrap_or(&[]);
                for t in told {
                    if json {
                        println!("{}", t.to_json());
                        continue;
                    }
                    let id = t.get("id").and_then(Value::as_str).unwrap_or("");
                    // the verdict goes last: a `| tail -1` reader sees that it is idle and for how long
                    // (a 29-minute hung test was taken for an early return, 11-04)
                    if t.get("queued").is_some() {
                        println!("{id} stays queued: `devhub job cancel {id}` ends it, `devhub job wait {id}` waits on (said once a lease)");
                    } else {
                        println!("{id} runs on: `devhub job cancel {id}` ends it, `devhub job wait {id}` waits on (said once a lease)");
                    }
                    println!("{id}: {}", t.get("word").and_then(Value::as_str).unwrap_or(""));
                }
                if !told.is_empty() { return 3; }
            }
        }
        // what a lease's end kept: a failed test run's output, the last lines of an abnormal end, or
        // how far a lease something else ended got
        ["result", id, rest @ ..] if id.starts_with('L') => match one(c, "job", &format!("job lease-log {id}")) {
            Ok(v) => {
                if json {
                    println!("{}", v.to_json());
                    return 1;
                }
                let lines = |k: &str| v.get(k).and_then(Value::as_arr).unwrap_or_default().iter().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>();
                let (errors, tail) = (lines("errors"), lines("tail"));
                // its error lines, else (or with --tail) its last lines; the whole of it at its path
                let shown = if rest.contains(&"--tail") || errors.is_empty() { &tail } else { &errors };
                shown.iter().for_each(|l| println!("  {l}"));
                let omitted = v.get("errors_omitted").and_then(Value::as_u64).unwrap_or(0);
                if omitted > 0 {
                    println!("  (+{omitted} more error lines in the kept files / whole log below)");
                }
                if let Some(kept) = v.get("kept").and_then(Value::as_arr).filter(|a| !a.is_empty()) {
                    println!("  kept outputs (full, untruncated):");
                    for item in kept {
                        let field = |k| item.get(k).and_then(Value::as_str).unwrap_or("");
                        let (unit, test, path, unit_log) = (field("unit"), field("test"), field("path"), field("unit_log"));
                        if test.is_empty() { println!("    {unit}: {path}"); }
                        else { println!("    {unit} :: {test}: {path}"); }
                        if !unit_log.is_empty() { println!("      (unit log: {unit_log})"); }
                    }
                }
                if let Some(dir) = v.get("keep_dir").and_then(Value::as_str).filter(|p| !p.is_empty()) {
                    println!("  keep dir: {dir}");
                }
                println!("  whole log ({} bytes): {}", v.get("bytes").and_then(Value::as_u64).unwrap_or(0), v.get("path").and_then(Value::as_str).unwrap_or(""));
                1
            }
            Err(e) => {
                eprintln!("makepad devhub job result: {e}");
                2
            }
        },
        ["result", id, rest @ ..] => match one(c, "job", &format!("job get {id}")) {
            Ok(v) => match jobs_of(&v).into_iter().next().filter(|j| j.state != "unknown") {
                Some(j) => {
                    if json {
                        println!("{}", crate::state::job_value(&j).to_json());
                    } else {
                        print!("{}", super::job::render(&j, rest.contains(&"--tail")));
                    }
                    if j.state == "ok" { 0 } else { 1 }
                }
                None => {
                    eprintln!("makepad devhub job result: no job {id}");
                    2
                }
            },
            Err(e) => {
                eprintln!("makepad devhub job result: {e}");
                1
            }
        },
        ["list", rest @ ..] => done(one(c, "job", if rest.contains(&"--all") { "job list all" } else { "job list" }), json, &|v| {
            let list = jobs_of(v);
            if list.is_empty() {
                return "no open jobs\n".into();
            }
            list.iter().map(|j| {
                let row = super::job::render(j, false);
                let first = row.lines().next().unwrap_or("");
                // what a waiting job waits for (a lane read `leasing` for 10 min behind its own tree's lease, 11-05)
                if j.state == "leasing" && !j.note.is_empty() { format!("{first}\n  note: {}\n", j.note) } else { format!("{first}\n") }
            }).collect()
        }),
        [verb @ ("cancel" | "release" | "bump"), ids @ ..] if !ids.is_empty() => done(one(c, "job", &format!("job {verb} {}", ids.join(" "))), json, &|v| v.as_arr().unwrap_or(&[]).iter().map(flat).collect()),
        ["rerun", id] => done(one(c, "job", &format!("job rerun {id}")), json, &flat),
        ["resume", id, p, how] => done(one(c, "job", &format!("job resume {id} {p} {how}")), json, &flat),
        ["inspect", id, cmd @ ..] if !cmd.is_empty() => done(one(c, "job", &format!("job inspect {id} {}", cmd.join(" "))), json, &|v| v.get("lines").and_then(|a| a.as_arr()).unwrap_or(&[]).iter().map(|l| format!("{}\n", l.as_str().unwrap_or(""))).collect()),
        _ => usage(),
    }
}

/// One ask of a `live act`, for [`retry_master`]: a restart of the master or of the session's box's
/// hub, as each landing that rolls them does, cuts the calls they carry, and the session goes on. A lane
/// read the bare "link lost" as a lost session and released it, twice in an hour (11-09). A cut
/// call goes round again when that does nothing twice: it had only waited for room, or `read`
/// says it only reads. Any other call may have reached the app, so it is not sent again, and the
/// error says what is and isn't known.
fn cut_act<T>(asked: Result<T, String>, id: &str, read: impl FnOnce() -> bool) -> Result<T, String> {
    match asked {
        Err(e) if link_cut(&e) && !e.contains(RAN_NOTHING) && !read() => Err(format!(
            "{id}: the master or its box's hub restarted during this call, as they do when work lands. That doesn't end a session: `devhub live {id}` shows whether it still runs. {UNKNOWN}, so it was not sent again: look at the app, then ask again if it didn't (exit {CUT_EXIT})"
        )),
        asked => asked,
    }
}

/// What a cut call's error says when nobody can tell whether it was applied ([`cut_act`]).
const UNKNOWN: &str = "Whether this call reached the app isn't known";

/// The exit of a call cut by a restart whose effect isn't known ([`cut_act`]): not 1, so a
/// script stops on it rather than read it as one more failed call. A lane's script went on past
/// it, and grabbed the code before its relaunch (W11772, 11-17).
pub(crate) const CUT_EXIT: i32 = 75;

/// One ask of a `live act` that goes on through a cut: a call devhub can look at itself
/// ([`super::live::RESENT`]) goes again after the cut with [`super::live::RESEND`], and the
/// master does it only if its effect is not there; any other goes through [`cut_act`]. `resent`
/// says whether the cut one is being sent again.
fn act_once<T>(ask: &mut dyn FnMut(bool) -> Result<T, String>, observed: bool, resent: &mut bool, id: &str, read: impl FnOnce() -> bool) -> Result<T, String> {
    match ask(*resent) {
        Err(e) if observed && link_cut(&e) && !e.contains(RAN_NOTHING) => {
            if !*resent { eprintln!("{id}: a restart cut this call: devhub looks whether it was applied, and sends it again if not"); }
            *resent = true;
            Err(e)
        }
        asked => cut_act(asked, id, read),
    }
}

/// An explicit millisecond wait in a `live act` command. Capture commands take `timeout`,
/// and other commands can specify `timeout_ms`. An omitted timeout stays with the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ActTimeout {
    key: &'static str,
    total_ms: u64,
}

impl ActTimeout {
    fn parse(body: &str) -> Option<Self> {
        let body = body.trim();
        if body.starts_with('{') {
            return Self::parse_json(body, None);
        }
        let mut words = body.split_whitespace();
        let first = words.next()?;
        if first == "call" {
            let (head, json) = body.split_at(body.find('{')?);
            let cap = head.split_whitespace().nth(1).is_some_and(|tool| tool.starts_with("inspect.cap_"));
            return Self::parse_json(json, Some(cap));
        }

        let (mut timeout_ms, mut timeout) = (None, None);
        for word in words {
            match word.trim_start_matches("--").split_once('=') {
                Some(("timeout_ms", value)) => timeout_ms = Some(("timeout_ms", value)),
                Some(("timeout", value)) if first == "cap" => timeout = Some(("timeout", value)),
                _ => {}
            }
        }
        let (key, value) = timeout_ms.or(timeout)?;
        Some(Self { key, total_ms: value.parse().ok()? })
    }

    fn parse_json(json: &str, cap_tool: Option<bool>) -> Option<Self> {
        let obj = parse_depth(json.trim().as_bytes(), TOOL_JSON_DEPTH).ok()?;
        let cap = cap_tool.unwrap_or_else(|| {
            obj.get("cmd").and_then(Value::as_str).and_then(|cmd| cmd.split_whitespace().next()) == Some("cap")
        });
        let (key, value) = match obj.get("timeout_ms") {
            Some(value) => ("timeout_ms", value),
            None if cap => ("timeout", obj.get("timeout")?),
            None => return None,
        };
        let total_ms = match value {
            Value::Str(value) => value.parse().ok()?,
            value => value.as_u64()?,
        };
        Some(Self { key, total_ms })
    }

    fn rewrite(self, body: &str, left_ms: u64) -> String {
        let body = body.trim();
        if body.starts_with('{') {
            return self.rewrite_json(body, left_ms).expect("parsed live act timeout");
        }
        if body.split_whitespace().next() == Some("call") {
            let (head, json) = body.split_at(body.find('{').expect("parsed call arguments"));
            let json = self.rewrite_json(json, left_ms).expect("parsed live act timeout");
            return format!("{head}{json}");
        }

        let mut words = body.split_whitespace();
        let mut out = String::from(words.next().expect("parsed live act command"));
        let left = left_ms.to_string();
        for word in words {
            out.push(' ');
            if let Some((key, _)) = word.split_once('=') {
                if key.trim_start_matches("--") == self.key {
                    out.push_str(key);
                    out.push('=');
                    out.push_str(&left);
                    continue;
                }
            }
            out.push_str(word);
        }
        out
    }

    fn rewrite_json(self, json: &str, left_ms: u64) -> Option<String> {
        let Value::Obj(mut pairs) = parse_depth(json.trim().as_bytes(), TOOL_JSON_DEPTH).ok()? else { return None };
        let (_, value) = pairs.iter_mut().find(|(key, _)| key == self.key)?;
        match value {
            Value::Int(n) => *n = i64::try_from(left_ms).ok()?,
            Value::Str(s) => *s = left_ms.to_string(),
            _ => return None,
        }
        Some(Value::Obj(pairs).to_json())
    }
}

/// Drives the app call and its manifest lookup through restarts on one clock. A re-ask
/// gets the time left from the first ask. A cut call waits for proof that it can be repeated.
fn act_retry<T>(
    id: &str,
    body: &str,
    observed: bool,
    start_ms: u64,
    now_ms: impl Fn() -> u64,
    mut ask: impl FnMut(&str, bool) -> Result<T, String>,
    mut read: impl FnMut() -> Option<bool>,
    mut beat: impl FnMut() -> bool,
) -> Result<T, String> {
    fn probe_read(cached: &mut Option<bool>, read: &mut impl FnMut() -> Option<bool>) -> Option<bool> {
        if cached.is_none() { *cached = read(); }
        *cached
    }

    let budget = ActTimeout::parse(body);
    let (mut reads, mut pending_cut) = (None, None);
    let (mut first, mut resent) = (true, false);
    let up = std::cell::Cell::new(true);
    let elapsed = || now_ms().saturating_sub(start_ms);
    let spent = || {
        let b = budget?;
        let ms = elapsed();
        (ms >= b.total_ms).then_some((b, ms))
    };
    let expired = |b: ActTimeout, ms: u64| {
        let down = if up.get() { "" } else { " (the master was not reachable)" };
        format!("{id}: {}={} ms passed across master/hub restarts ({ms} ms elapsed){down}", b.key, b.total_ms)
    };

    crate::cli::retry_master_wait(|| {
        if !up.get() {
            if let Some((b, ms)) = spent() {
                return match pending_cut.take() {
                    Some(cut) => cut_act(Err(cut), id, || false),
                    None => Err(expired(b, ms)),
                };
            }
            return Err("no devhub master at control socket".into());
        }
        if let Some(cut) = pending_cut.take() {
            if spent().is_some() { return cut_act(Err(cut), id, || false); }
            match probe_read(&mut reads, &mut read) {
                Some(true) => {} // Re-ask immediately with the time left after the lookup.
                Some(false) => return cut_act(Err(cut), id, || false),
                None if spent().is_some() => return cut_act(Err(cut), id, || false),
                None => {
                    pending_cut = Some(cut.clone());
                    return Err(cut);
                }
            }
        }

        let req = if first {
            first = false;
            Cow::Borrowed(body)
        } else if let Some(b) = budget {
            let ms = elapsed();
            let left = b.total_ms.saturating_sub(ms);
            if left == 0 { return Err(expired(b, ms)); }
            Cow::Owned(b.rewrite(body, left))
        } else {
            Cow::Borrowed(body)
        };
        let mut defer_cut = false;
        let cut = match act_once(&mut |again| ask(&req, again), observed, &mut resent, id, || {
            match probe_read(&mut reads, &mut read) {
                Some(known) => known,
                None => {
                    // Keep the original cut until a lookup can classify the call.
                    defer_cut = true;
                    true
                }
            }
        }) {
            Ok(value) => return Ok(value),
            Err(e) => e,
        };
        if defer_cut {
            if spent().is_some() { return cut_act(Err(cut), id, || false); }
            pending_cut = Some(cut.clone());
        } else if cut.starts_with("no devhub master at ") || link_cut(&cut) {
            if let Some((b, ms)) = spent() { return Err(expired(b, ms)); }
        }
        Err(cut)
    }, || {
        let ok = beat();
        up.set(ok);
        ok
    })
}

/// A command's exit for `r`: [`CUT_EXIT`] when a cut left unknown whether it was applied.
fn cut_or_done(r: Result<Value, String>, json: bool, render: &dyn Fn(&Value) -> String) -> i32 {
    match r {
        Err(e) if e.contains(UNKNOWN) => {
            eprintln!("makepad devhub: {e}");
            CUT_EXIT
        }
        r => done(r, json, render),
    }
}

/// Classifies one manifest answer. A cut lookup leaves the call's risk pending in [`act_retry`].
fn read_of_tools(res: Result<Value, String>, cmd: &[&str]) -> Option<bool> {
    match res {
        Ok(v) => {
            let lines: Vec<&str> = v.get("lines").and_then(|a| a.as_arr()).unwrap_or(&[]).iter().filter_map(|l| l.as_str()).collect();
            Some(reads_by_manifest(&lines, cmd))
        }
        Err(e) if e.starts_with("no devhub master at ") || link_cut(&e) => None,
        Err(_) => Some(false),
    }
}

/// Whether the JIT's list or the app's manifest says the command only reads.
/// Asks the app once. [`act_retry`] owns retries and the deadline if the lookup is cut.
fn only_reads(c: &Client, lv: &str, id: &str, cmd: &[&str]) -> Option<bool> {
    if jit_reads(cmd) { return Some(true); }
    read_of_tools(one(c, "live", &format!("{lv} act {id} tools")), cmd)
}

/// Whether an `app` list (`tools`) gives `cmd` the risk `Read`: `call <service>.<tool>` is that
/// tool, other words its command's (`ui find` is `ui_find` of any service, and `ui` only if there
/// is none: `ui q=x`). A name two services have must read in both.
fn reads_by_manifest(list: &[&str], cmd: &[&str]) -> bool {
    let (service, names) = match cmd {
        ["call", tool, ..] => match tool.split_once('.') {
            Some((service, name)) => (Some(service), vec![name.to_string()]),
            None => return false,
        },
        [a, b, ..] => (None, vec![format!("{a}_{b}"), a.to_string()]),
        [json] if json.trim_start().starts_with('{') => {
            let Ok(v) = parse_depth(json.trim().as_bytes(), TOOL_JSON_DEPTH) else { return false };
            let Some(words) = v.get("cmd").and_then(Value::as_str) else { return false };
            let mut parts = words.split_whitespace();
            match (parts.next(), parts.next()) {
                (Some(a), Some(b)) => (None, vec![format!("{a}_{b}"), a.to_string()]),
                (Some(a), None) => (None, vec![a.to_string()]),
                _ => return false,
            }
        }
        [a] => (None, vec![a.to_string()]),
        [] => return false,
    };
    let manifests: Vec<Value> = list.iter().filter_map(|l| makepad_strict_json::parse_depth(l.as_bytes(), 16).ok()).collect();
    let risks = |name: &str| -> Vec<String> {
        manifests.iter().filter_map(|l| l.get("Instance")?.get("manifest"))
            .filter(|m| service.is_none_or(|s| m.get("id").and_then(|i| i.as_str()) == Some(s)))
            .filter_map(|m| m.get("tools")?.as_arr())
            .flatten()
            .filter(|t| t.get("name").and_then(|n| n.as_str()) == Some(name))
            .map(|t| match t.get("risk") {
                Some(Value::Obj(pairs)) => pairs.first().map_or(String::new(), |(k, _)| k.clone()),
                _ => String::new(),
            })
            .collect()
    };
    names.iter().map(|n| risks(n)).find(|r| !r.is_empty()).is_some_and(|r| r.iter().all(|k| k == "Read"))
}

fn live(c: &Client, words: &[&str], json: bool) -> i32 {
    // A live session belongs to the lane that started it: calls on one say which lane they come
    // from (`--lane L` overrides the worktree's), and the master refuses another lane's.
    if matches!(words.first(), Some(&("act" | "wait" | "sync" | "release" | "again" | "look"))) {
        let at = words.iter().position(|w| *w == "--lane");
        let explicit = at.and_then(|i| words.get(i + 1)).map(|l| l.to_string());
        let rest: Vec<&str> = words.iter().enumerate().filter(|(i, _)| at.is_none_or(|a| *i != a && *i != a + 1)).map(|(_, w)| *w).collect();
        let me = explicit.or_else(|| std::env::var("DEVHUB_LANE").ok().filter(|l| !l.is_empty())).or_else(|| tree().and_then(|t| t.file_name().map(|n| n.to_string_lossy().to_lowercase())));
        return live_as(c, &rest, json, me.filter(|m| makepad_devhub_conf::valid_name(m)));
    }
    live_as(c, words, json, None)
}

fn live_as(c: &Client, words: &[&str], json: bool, me: Option<String>) -> i32 {
    let lv = me.map_or("live".to_string(), |m| format!("live --as {m}"));
    let render = |v: &Value| super::live::render(&crate::state::live_from(v));
    match words {
        ["start", app, rest @ ..] => {
            let (mut needs, mut visible, mut lane, mut node) = (Vec::new(), false, None::<String>, String::new());
            let (mut use_tree, mut cost, mut est_min, mut class) = (false, String::new(), "null".to_string(), String::new());
            let mut timed = false;
            let (mut cores, mut ram_gb) = ("null".to_string(), "null".to_string());
            let mut priority = "interactive";
            let mut loader = None;
            let (mut test, mut test_args, mut selected) = (false, Vec::new(), false);
            let mut env = Vec::new();
            let mut home = String::new();
            let mut joins = String::new();
            let mut set = String::new();
            let mut avoid = String::new();
            let mut i = 0;
            while i < rest.len() {
                match (rest[i], rest.get(i + 1)) {
                    // files the app finds in a home of its own on its box (`MAKEPAD_TEST_HOME`)
                    ("--home", Some(a)) if *a == crate::orch::live::BOX_HOME => {
                        home = a.to_string();
                        i += 1;
                    }
                    ("--home", Some(a)) => {
                        let Some(a) = std::fs::canonicalize(a).ok().filter(|a| a.is_file()) else { eprintln!("makepad devhub live start: --home {a} is not a file (a tar archive of the files the app's home starts with)"); return 2 };
                        home = a.to_string_lossy().into_owned();
                        i += 1;
                    }
                    // (repeated, as a lease's: the needs and boxes add up, a second box is refused,
                    // crate::lease::sched::add_needs)
                    ("--needs", Some(n)) => {
                        if let Err(e) = crate::lease::sched::add_needs(&mut needs, n) { eprintln!("makepad devhub live start: {e}"); return 2; }
                        i += 1;
                    }
                    // like a lease's: that box or a wait for it, never another
                    ("--node", Some(n)) if !n.is_empty() && !n.starts_with('-') => {
                        let mut had = Some(node.clone()).filter(|n| !n.is_empty());
                        if let Err(e) = crate::lease::sched::one_node(&mut had, n) { eprintln!("makepad devhub live start: {e}"); return 2; }
                        node = n.to_string();
                        i += 1;
                    }
                    // like a lease's: boxes it never takes
                    ("--avoid", Some(n)) if !n.is_empty() && !n.starts_with('-') => {
                        let mut had = crate::lease::sched::avoid_list(&avoid);
                        crate::lease::sched::add_avoid(&mut had, n);
                        avoid = had.join(",");
                        i += 1;
                    }
                    ("--lane", Some(l)) => {
                        lane = Some(l.to_string());
                        i += 1;
                    }
                    ("--set", value) => {
                        let Some(value) = value.filter(|s| crate::lease::sched::parse_set(s).is_some()) else {
                            eprintln!("makepad devhub live start: {}", super::live::SET_USAGE);
                            return 2;
                        };
                        set = value.to_string();
                        i += 1;
                    }
                    ("--joins", Some(w)) if w.len() > 1 && w.starts_with('W') && w[1..].bytes().all(|b| b.is_ascii_digit()) => {
                        joins = w.to_string();
                        i += 1;
                    }
                    ("--env", pair) => {
                        let Some((k, v)) = pair.and_then(|p| p.split_once('=')) else { eprintln!("makepad devhub live start: --env needs K=V"); return 2 };
                        if let Err(e) = super::live::validate_env(k, v) { eprintln!("makepad devhub {e}"); return 2; }
                        env.push((k.to_string(), v.to_string()));
                        i += 1;
                    }
                    ("--jit", Some(key)) if !key.is_empty() && !key.starts_with('-') => { loader = Some(key.to_string()); i += 1; }
                    ("--visible", _) => visible = true,
                    ("--tree", _) => use_tree = true,
                    ("--timed", _) => timed = true,
                    ("--priority", Some(p)) if crate::lease::Priority::parse(p).is_some() => { priority = p; i += 1; }
                    ("--cost", Some(c)) if crate::lease::CostClass::parse(c).is_some() => { cost = c.to_string(); i += 1; }
                    ("--class", Some(c)) => { class = c.to_string(); i += 1; }
                    ("--est-min", Some(n)) => {
                        let Some(n) = n.parse::<f64>().ok().filter(|n| n.is_finite() && *n >= 0.0) else { eprintln!("--est-min is a nonnegative number"); return 2 };
                        est_min = n.to_string(); i += 1;
                    }
                    // the cores it asks, past its class's measure (a session's median: `Sched::measured_cores`)
                    ("--cores", Some(n)) => {
                        let Some(n) = n.parse::<f64>().ok().filter(|n| n.is_finite() && *n > 0.0) else { eprintln!("--cores is a positive number"); return 2 };
                        cores = n.to_string(); i += 1;
                    }
                    // the RAM it asks, past its class's measure
                    ("--ram-gb", Some(n)) => {
                        let Some(n) = n.parse::<f64>().ok().filter(|n| n.is_finite() && *n > 0.0) else { eprintln!("--ram-gb is a positive number"); return 2 };
                        ram_gb = n.to_string(); i += 1;
                    }
                    ("--test", next) if !test && next.is_none_or(|a| a.starts_with('-')) => test = true,
                    // without --test, `--bin` runs that bin: it ran the bin's unit tests, none, and
                    // looked like a success that did nothing (11-04)
                    (flag @ ("--bin" | "--test"), Some(target)) if !selected && !target.is_empty() && !target.starts_with('-') => {
                        test |= flag == "--test";
                        selected = true;
                        test_args.extend([flag, *target]);
                        i += 1;
                    }
                    ("--lib", _) if !selected => {
                        selected = true;
                        test_args.push("--lib");
                    }
                    ("--", _) => { test_args.extend_from_slice(&rest[i..]); break; }
                    (w, _) => {
                        eprintln!("makepad devhub live start <app> [--node N|--needs k=v,..] [--avoid N,..] [--visible] [--timed] [--lane L] [--tree] [--cores N] [--ram-gb N] [--env K=V ..] [--home <archive>|box] [--set <name>/<n>] [--joins W<n>] [--bin B] [--test [--lib|--bin B|--test T]] [-- args...]: invalid `{w}`");
                        return 2;
                    }
                }
                i += 1;
            }
            if !test && test_args.first() == Some(&"--lib") {
                eprintln!("makepad devhub live start: --lib needs --test");
                return 2;
            }
            let Some(tree) = tree() else {
                eprintln!("makepad devhub live start: run it inside a worktree");
                return 2;
            };
            let lane = lane.or_else(|| std::env::var("DEVHUB_LANE").ok().filter(|l| !l.is_empty())).unwrap_or_else(|| tree.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default());
            let loader = loader.unwrap_or_default();
            infer_lan_need(&mut needs, &env, &[]);
            let needs = needs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(",");
            let env = env.iter().map(|(k, v)| format!("[{},{}]", json_str(k), json_str(v))).collect::<Vec<_>>();
            let req = format!("{{\"loader\":{},\"priority\":{},\"cost\":{},\"class\":{},\"est_min\":{est_min},\"cores\":{cores},\"ram_gb\":{ram_gb},\"tree\":{use_tree},\"timed\":{timed},\"app\":{},\"repo_dir\":{},\"lane\":{},\"agent\":{},\"needs\":{},\"node\":{},\"avoid\":{},\"visible\":{visible},\"test\":{test},\"test_args\":[{}],\"env\":[{}],\"also\":[{}],\"home\":{},\"joins\":{},\"set\":{}}}", json_str(&loader), json_str(priority), json_str(&cost), json_str(&class), json_str(app), json_str(&tree.to_string_lossy()), json_str(&lane), json_str(&std::env::var("DEVHUB_AGENT").unwrap_or_default()), json_str(&needs), json_str(&node), json_str(&avoid), test_args.iter().map(|a| json_str(a)).collect::<Vec<_>>().join(","), env.join(","), std::env::var("DEVHUB_ALSO").unwrap_or_default().split_whitespace().map(json_str).collect::<Vec<_>>().join(","), json_str(&home), json_str(&joins), json_str(&set));
            done(retry_master(|| one(c, "live", &format!("live start {req}"))), json, &flat)
        }
        // goes on through a master or hub restart when asking again does nothing twice ([`cut_act`])
        ["act", id, cmd @ ..] if !cmd.is_empty() => cut_or_done({
            let body = makepad_remote::app::typed_line(&cmd.iter().map(|w| w.to_string()).collect::<Vec<_>>());
            let observed = super::live::RESENT.iter().any(|c| *c == cmd);
            let started = std::time::Instant::now();
            act_retry(id, &body, observed, 0,
                || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                |req, again| {
                    let line = if again { format!("{lv} act {id} {req} {}", super::live::RESEND) } else { format!("{lv} act {id} {req}") };
                    one(c, "live", &line)
                },
                || only_reads(c, &lv, id, cmd),
                || {
                    std::thread::sleep(Duration::from_secs(2));
                    control().is_ok()
                },
            )
        }, json, &|v| {
            let mut out: String = v.get("lines").and_then(|a| a.as_arr()).unwrap_or(&[]).iter().map(|l| format!("{}\n", l.as_str().unwrap_or(""))).collect();
            out.push_str(&format!("({} ms)\n", v.get("ms").and_then(|m| m.as_u64()).unwrap_or(0)));
            out
        }),
        ["look", id] => look(c, &lv, id, "300"),
        ["look", id, timeout] if timeout.parse::<u64>().is_ok() => look(c, &lv, id, timeout),
        // waits, syncs and looks go on through a master restart (the live job outlives it)
        ["wait", id, "verdict", rest @ ..] => match wait_until(c, &lv, id, "verdict", rest) {
            Ok(v) => {
                let x = crate::state::live_from(&v);
                if json { println!("{}", v.to_json()); } else {
                    print!("{}", room_line(&v));
                    match &x.patch {
                        Some(p) if x.state == "running" => print!("{}", super::live::verdict(p)),
                        _ => print!("{}", super::live::render(&x)),
                    }
                }
                if let Some(n) = v.get("unshipped").and_then(|n| n.as_u64()).filter(|n| *n > 0) {
                    eprintln!("makepad devhub: {n} saved file(s) are not in this verdict: `devhub live sync {id}` ships them and answers their verdict");
                }
                x.test_code()
            }
            Err(e) => { eprintln!("makepad devhub: {e}"); 1 }
        },
        ["wait", id, what, rest @ ..] => done(wait_until(c, &lv, id, what, rest), json, &|v| format!("{}{}", room_line(v), render(v))),
        [verb @ ("sync" | "release"), id] => done(retry_master(|| one(c, "live", &format!("{lv} {verb} {id}"))), json, &flat),
        // a cut one may have started its session: not sent twice
        ["again", id] => cut_or_done(cut_act(one(c, "live", &format!("{lv} again {id}")), id, || false), json, &flat),
        ["list", rest @ ..] | ["ls", rest @ ..] => done(one(c, "live", if rest.contains(&"--all") { "live list all" } else { "live list" }), json, &|v| {
            let list = v.as_arr().unwrap_or(&[]);
            if list.is_empty() {
                return "no live jobs\n".into();
            }
            list.iter().map(|x| render(x)).collect()
        }),
        [id] if id.starts_with('W') => done(retry_master(|| one(c, "live", &format!("live get {id}"))), json, &render),
        // its files, through its own lease: no lease, no queue
        ["get", id, rel, dst] if id.starts_with('W') => match retry_master(|| one(c, "live", &format!("live get {id}"))) {
            Ok(v) => {
                let x = crate::state::live_from(&v);
                if !x.active() || x.lease.is_empty() || x.node.is_empty() {
                    eprintln!("makepad devhub live get: {id} is {} and holds no lease: its files went with it", x.state);
                    return 1;
                }
                crate::lease::client::get(&x.lane, rel, dst, &["--node", &x.node, "--lease", &x.lease])
            }
            Err(e) => { eprintln!("makepad devhub live get: {e}"); 1 }
        },
        _ => {
            eprintln!("makepad devhub live start <app> [--env K=V ..] [--bin B] [--test [--lib|--bin B|--test T]] [-- args...] [..] | look <id> [timeout_s] | act <id> <cmd..> | wait <id> patched|verdict|settled|frame | sync <id> | release <id> | again <id> | list | <id> | get <id> <rel> <local-dir>");
            2
        }
    }
}

/// `live wait <id> <what> [timeout_s]` through master restarts, its timeout counted from the first
/// ask ([`crate::cli::retry_master_until`]).
fn wait_until(c: &Client, lv: &str, id: &str, what: &str, rest: &[&str]) -> Result<Value, String> {
    let timeout = rest.first().and_then(|t| t.parse::<u64>().ok()).unwrap_or(super::live::WAIT_S);
    crate::cli::retry_master_until(Duration::from_secs(timeout), |since| one(c, "live", &format!("{lv} wait {id} {what} {timeout} since={since}")), || format!("live wait {id} {what}: not within {timeout} s (the master was not reachable)"))
}

/// A call's wait for room, from its reply's `room`, as its first line (a look's, a wait's and a
/// sync's said nothing, 11-06); `live act`'s lines carry it already.
fn room_line(v: &Value) -> String {
    v.get("room").and_then(Value::as_str).map_or(String::new(), |l| format!("{l}\n"))
}

/// `live look <id> [timeout_s]`: one look after a save: the newest edit patched (before any edit:
/// the app up), a frame drawn, a grab copied to `local/screencap/<lane>/<id>-<n>.png`; prints the
/// edit's line and the file.
fn look(c: &Client, lv: &str, id: &str, timeout: &str) -> i32 {
    let fail = |e: String| { eprintln!("makepad devhub live look: {e}"); 1 };
    // A restart retries the whole look, including a fresh grab, under the new master's hold,
    // within what is left of its timeout
    let secs = timeout.parse::<u64>().unwrap_or(300);
    let v = match crate::cli::retry_master_until(Duration::from_secs(secs), |since| one(c, "live", &format!("{lv} look {id} {secs} since={since}")), || format!("{id}: no look within {secs} s (the master was not reachable)")) {
        Ok(v) => v,
        Err(e) => return fail(e),
    };
    let Some(live) = v.get("live") else { return fail("look named no session".into()) };
    let x = crate::state::live_from(live);
    print!("{}{}", room_line(&v), super::live::render(&x));
    // what the grab says about its frame: one from before an edit, or one it cannot vouch for
    for l in v.get("lines").and_then(Value::as_arr).unwrap_or(&[]).iter().filter_map(Value::as_str).filter(|l| l.starts_with("STALE:") || l.starts_with("unverified:")) {
        println!("{l}");
    }
    let Some(path) = v.get("path").and_then(Value::as_str) else { return 1 };
    println!("look: {path}");
    0
}

fn show(c: &Client, words: &[&str], json: bool) -> i32 {
    let usage = || {
        eprintln!("makepad devhub show <app> [--on mac|<node>|quest] [--after landed <branch>] [--replace] [--pin] [-- <app args>] | show <app> --on <node> --native | show stop <app> [--on <device>] | show pin <app> [--on <device>] on|off");
        2
    };
    let (mut on, mut after, mut replace, mut pin, mut native, mut pos) = (String::new(), Vec::<String>::new(), false, false, false, Vec::<&str>::new());
    // what follows `--` is the app's own
    let (words, args) = words.iter().position(|w| *w == "--").map_or((words, &[][..]), |i| (&words[..i], &words[i + 1..]));
    let mut i = 0;
    while i < words.len() {
        match (words[i], words.get(i + 1)) {
            ("--on", Some(d)) => {
                on = d.to_string();
                i += 1;
            }
            ("--after", Some(k)) => {
                after.push(k.to_string());
                i += 1;
                if let Some(v) = words.get(i + 1).filter(|v| !v.starts_with("--")) {
                    after.push(v.to_string());
                    i += 1;
                }
            }
            ("--rev", Some(r)) => {
                if *r != "landed" {
                    eprintln!("makepad devhub show: --rev landed is the only one (a show runs the latest landed build)");
                    return 2;
                }
                i += 1;
            }
            ("--replace", _) => replace = true,
            ("--pin", _) => pin = true,
            ("--native", _) => native = true,
            (w, _) if w.starts_with("--") => return usage(),
            (w, _) => pos.push(w),
        }
        i += 1;
    }
    match pos.as_slice() {
        // the WM's own launch: nothing the master keeps, so nothing to wait for, replace or pin
        [app] if native && after.is_empty() && !replace && !pin && args.is_empty() => {
            done(one(c, "show", &format!("show native {app} {}", if on.is_empty() { "mac" } else { &on })), json, &|v| format!("{}\n", v.get("line").and_then(Value::as_str).unwrap_or("")))
        }
        _ if native => usage(),
        ["stop", app] => done(one(c, "show", &format!("show stop {app} {}", if on.is_empty() { "mac" } else { &on })), json, &flat),
        ["pin", app, state @ ("on" | "off")] => done(one(c, "show", &format!("show pin {app} {} {state}", if on.is_empty() { "mac" } else { &on })), json, &flat),
        ["pin", app, dev, state @ ("on" | "off")] if on.is_empty() => done(one(c, "show", &format!("show pin {app} {dev} {state}")), json, &flat),
        ["list"] => shows(c, false, json),
        // `show <node> <app>`: the old form of a node's dock app
        [node, app] if on.is_empty() => show_add(c, app, node, &after, replace, pin, args, json),
        [app] => show_add(c, app, &on, &after, replace, pin, args, json),
        _ => usage(),
    }
}

fn show_add(c: &Client, app: &str, on: &str, after: &[String], replace: bool, pin: bool, args: &[&str], json: bool) -> i32 {
    let by = std::env::var("DEVHUB_AGENT").ok().filter(|a| !a.is_empty()).unwrap_or_else(|| "cli".into());
    let req = format!("{{\"app\":{},\"on\":{},\"after\":[{}],\"replace\":{replace},\"pin\":{pin},\"args\":[{}],\"by\":{}}}", json_str(app), json_str(on), after.iter().map(|a| json_str(a)).collect::<Vec<_>>().join(","), args.iter().map(|a| json_str(a)).collect::<Vec<_>>().join(","), json_str(&by));
    done(one(c, "show", &format!("show add {req}")), json, &flat)
}

/// The boxes that run older code than their checkout ([`crate::lease::Caps::stale`]), for
/// `shows`: what a box shows may run code older than the tip it holds. Empty: none, or no master.
fn stale_boxes(c: &Client) -> String {
    let Ok(lines) = ask(c, None, "nodes", "nodes") else { return String::new() };
    let rows: Vec<String> = lines.iter().filter_map(|l| {
        let v = makepad_strict_json::parse_depth(l.as_bytes(), 16).ok()?;
        let stale = v.get("caps")?.get("stale")?.as_str().filter(|s| !s.is_empty())?.to_string();
        Some(format!("  {}: {stale}\n", v.get("node")?.as_str()?))
    }).collect();
    if rows.is_empty() { String::new() } else { format!("boxes that run older code than their checkout:\n{}", rows.concat()) }
}

fn shows(c: &Client, all: bool, json: bool) -> i32 {
    let stale = if json { String::new() } else { stale_boxes(c) };
    done(one(c, "show", if all { "show list all" } else { "show list" }), json, &|v| {
        let list: Vec<crate::state::Show> = v.as_arr().unwrap_or(&[]).iter().map(crate::state::show_from).collect();
        if list.is_empty() {
            return format!("nothing shown\n{stale}");
        }
        let rows: String = list.iter()
            .map(|x| {
                let ran = if x.started_ms == 0 { String::new() } else { format!(" {}s", (if x.ended_ms > 0 { x.ended_ms } else { crate::proto::wall_ms() }).saturating_sub(x.started_ms) / 1000) };
                let panic = x.panic.as_ref().map_or(String::new(), |p| format!(" panic {}: {} at {}", p.id, p.message, p.location));
                let wait = if x.state == "waiting" && x.cond != crate::state::Cond::None { format!(" for {}", x.cond.describe()) } else { String::new() };
                let pinned = if x.pinned { " PINNED" } else { "" };
                let args = if x.args.is_empty() { String::new() } else { format!(" args={}", x.args.join(" ")) };
                let stages = if x.stages.is_empty() { String::new() } else { format!("\n           stages: {}", x.stages) };
                // a show that takes only proven tips: why it stays where it is
                let held = if x.held.is_empty() || !x.active() { String::new() } else { format!("\n           {}", x.held) };
                // landed edits its JIT holds for the person's restart: its sha is not all it runs
                let restart = if x.restart.is_empty() || !x.active() { String::new() } else { format!("\n           {}", x.restart) };
                format!("{:<10} {:<24} {}{}{pinned}{wait}{args} pid={} sha={}{ran}{panic}{}{held}{restart}{stages}\n", x.device, x.app, x.state, if x.held.is_empty() || !x.active() { "" } else { " HELD" }, x.pid, super::show::sha_said(x), if x.note.is_empty() { String::new() } else { format!(" ({})", x.note) })
            })
            .collect();
        format!("{rows}{stale}")
    })
}

fn push(c: &Client, words: &[&str], json: bool) -> i32 {
    if let ["remap", file] = words {
        let path = match std::fs::canonicalize(file) {
            Ok(p) => p.to_string_lossy().to_string(),
            Err(e) => {
                eprintln!("makepad devhub push remap {file}: {e}");
                return 2;
            }
        };
        return done(one(c, "push", &format!("push {{\"remap\":{}}}", json_str(&path))), json, &flat);
    }
    if let ["adopt", sha] = words {
        return done(one(c, "push", &format!("push {{\"adopt\":{}}}", json_str(sha))), json, &flat);
    }
    let (mut sha, mut msg, mut parents, mut dry) = (None, None, Vec::new(), false);
    let mut i = 0;
    while i < words.len() {
        match (words[i], words.get(i + 1)) {
            ("--sha", Some(v)) => sha = Some(v.to_string()),
            ("-m" | "--message", Some(v)) => msg = Some(v.to_string()),
            ("--parent", Some(v)) => parents.push(v.to_string()),
            ("--dry", _) => {
                dry = true;
                i += 1;
                continue;
            }
            _ => {
                eprintln!("makepad devhub push [--sha <work sha>] [-m <message>] [--parent <sha>]... [--dry]");
                return 2;
            }
        }
        i += 2;
    }
    let opt = |o: &Option<String>| o.as_deref().map_or("null".into(), json_str);
    let req = format!("{{\"sha\":{},\"message\":{},\"parents\":[{}],\"dry\":{dry}}}", opt(&sha), opt(&msg), parents.iter().map(|p| json_str(p)).collect::<Vec<_>>().join(","));
    done(one(c, "push", &format!("push {req}")), json, &push_answer)
}

/// The set of a push, one line per commit; with `--dry` also the new crates and who depends on them.
fn push_answer(v: &Value) -> String {
    let Some(commits) = v.get("commits").and_then(|a| a.as_arr()) else { return flat(v) };
    let s = |x: &Value, k: &str| x.get(k).and_then(|y| y.as_str()).unwrap_or("").to_string();
    let n = |x: &Value, k: &str| x.get(k).and_then(|y| y.as_u64()).unwrap_or(0);
    let words = |x: &Value, k: &str| -> Vec<String> { x.get(k).and_then(|a| a.as_arr()).unwrap_or(&[]).iter().filter_map(|y| y.as_str().map(str::to_string)).collect() };
    let dry = v.get("dry").and_then(|d| d.as_bool()).unwrap_or(false);
    let was = if dry { s(v, "origin") } else { s(v, "origin_was") };
    let mut out = format!("{} origin/work {} + {} commits = the tree of {}, {} files{}\n", if dry { "dry:" } else { "pushed:" }, super::short(&was), commits.len(), super::short(&s(v, "tip")), n(v, "files"), if dry { ", credential scan clean; nothing moved" } else { "" });
    for (i, c) in commits.iter().enumerate() {
        let areas = words(c, "areas");
        let shown = areas.iter().take(6).cloned().collect::<Vec<_>>().join(", ");
        let more = if areas.len() > 6 { format!(" and {} more", areas.len() - 6) } else { String::new() };
        out.push_str(&format!("{:2} {} {} [{} files, +{} -{}] {shown}{more}\n", i + 1, super::short(&s(c, "sha")), s(c, "title"), n(c, "files"), n(c, "added"), n(c, "removed")));
        let credits = words(c, "contributors");
        if !credits.is_empty() {
            out.push_str(&format!("   contributors: {}\n", credits.join(", ")));
        }
    }
    if !dry {
        return out;
    }
    let crates = v.get("new_crates").and_then(|a| a.as_arr()).unwrap_or(&[]);
    out.push_str(&format!("new crates since origin: {}\n", crates.len()));
    let only = |c: &&Value| c.get("only_commercial").and_then(|o| o.as_bool()).unwrap_or(false);
    for c in crates.iter().filter(only) {
        out.push_str(&format!("  ONLY COMMERCIAL USES IT: {} ({}): {}\n", s(c, "dir"), s(c, "name"), words(c, "users").join(", ")));
    }
    for c in crates.iter().filter(|c| !only(c) && !words(c, "users").is_empty()) {
        out.push_str(&format!("  {} ({}): {}\n", s(c, "dir"), s(c, "name"), words(c, "users").join(", ")));
    }
    let unused: Vec<String> = crates.iter().filter(|c| words(c, "users").is_empty()).map(|c| s(c, "dir")).collect();
    if !unused.is_empty() {
        out.push_str(&format!("  no users: {}\n", unused.join(", ")));
    }
    let main = s(v, "commercial");
    out.push_str(&if main.is_empty() { "no commercial checkout here: its crates aren't counted\n".to_string() } else { format!("users include the commercial checkout at {}\n", super::short(&main)) });
    let unread = words(v, "unread");
    if !unread.is_empty() {
        out.push_str(&format!("manifests that didn't parse, their dependencies aren't counted: {}\n", unread.join(", ")));
    }
    out
}

/// Ask each online worker for the offered lanes only. An older worker
/// returns all its sizes, which the report also accepts.
fn offer_sizes(c: &Client, offers: &Value) -> Vec<(String, Result<Value, String>)> {
    let names: Vec<_> = offers.get("lanes").and_then(|v| v.as_arr()).unwrap_or(&[]).iter()
        .filter_map(|v| v.get("name")?.as_str()).filter(|s| super::lane::valid_name(s)).collect();
    if names.is_empty() { return Vec::new(); }
    let request = format!("lane-dirs {}", names.join(" "));
    let nodes = match ask(c, None, "nodes", "nodes") {
        Ok(lines) => lines,
        Err(e) => return vec![("inventory".into(), Err(e))],
    };
    std::thread::scope(|scope| {
        let mut pending = Vec::new();
        for line in nodes {
            let Ok(v) = makepad_strict_json::parse(line.as_bytes()) else { continue };
            if v.get("up").and_then(|u| u.as_bool()) != Some(true) { continue; }
            let Some(name) = v.get("node").and_then(|n| n.as_str()) else { continue };
            let (node, request) = (name.to_string(), &request);
            pending.push((node.clone(), scope.spawn(move || {
                let lines = ask(c, Some(&node), "lane-dirs", request)?;
                lines.first().and_then(|x| parse_depth(x.as_bytes(), 4).ok()).ok_or_else(|| "no answer".to_string())
            })));
        }
        pending.into_iter().map(|(node, job)| (node, job.join().unwrap_or_else(|_| Err("inventory failed".into())))).collect()
    })
}

/// Check each offer in this process, then let the master re-check it at retire (11-14).
fn clean_offers(c: &Client, json: bool) -> i32 {
    let offers = match one(c, "lane", "lane offers") {
        Ok(v) => v,
        Err(e) => { eprintln!("makepad devhub lane retire --clean-offers: {e}"); return 1; }
    };
    let Some(list) = offers.get("lanes").and_then(|v| v.as_arr()) else {
        eprintln!("makepad devhub lane retire --clean-offers: lane offers: bad answer");
        return 1;
    };
    let (mut retired, mut kept): (Vec<(String, String)>, Vec<(String, String)>) = (Vec::new(), Vec::new());
    let mut code = 0;
    for offer in list {
        let name = offer.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if let Some(why) = super::lane::clean_offer_refusal(offer) {
            kept.push((name, why));
            continue;
        }
        // Keep a master's refusal distinct from a failed ask: only the latter fails the command.
        let answer = ask(c, None, "lane", &format!("lane retire {name}")).and_then(|lines| lines.first().and_then(|line| makepad_strict_json::parse_depth(line.as_bytes(), 16).ok()).ok_or_else(|| "lane retire: no answer or bad answer".to_string()));
        match answer {
            Ok(v) => {
                if let Some(why) = v.get("err").and_then(|v| v.as_str()) {
                    kept.push((name, why.to_string()));
                } else if let Some(freed) = v.get("note").and_then(|v| v.as_str()) {
                    retired.push((name, freed.to_string()));
                } else {
                    code = 1;
                    kept.push((name, "lane retire: bad answer".into()));
                }
            }
            Err(why) => { code = 1; kept.push((name, why)); }
        }
    }
    if json {
        println!("{{\"retired\":[{}],\"kept\":[{}]}}", retired.iter().map(|(name, freed)| format!("{{\"name\":{},\"freed\":{}}}", json_str(name), json_str(freed))).collect::<Vec<_>>().join(","), kept.iter().map(|(name, why)| format!("{{\"name\":{},\"why\":{}}}", json_str(name), json_str(why))).collect::<Vec<_>>().join(","));
    } else {
        for (name, freed) in &retired { println!("retired {name}: {freed}"); }
        for (name, why) in &kept { println!("kept {name}: {why}"); }
        println!("{} retired, {} kept", retired.len(), kept.len());
    }
    code
}

/// `lane new`'s words: the name and its flags in any order, each `--with <repo>` kept. A flag
/// is never taken for a name or for another flag's value, and a word nothing takes is refused,
/// so no repository asked for is left out unsaid.
#[derive(Debug, PartialEq)]
struct NewLane<'a> {
    name: &'a str,
    from: &'a str,
    commercial: bool,
    with: Vec<&'a str>,
}

impl<'a> NewLane<'a> {
    fn parse(words: &[&'a str]) -> Result<Self, String> {
        let (mut name, mut from, mut commercial, mut with) = (None, "work", true, Vec::new());
        let mut words = words.iter().copied();
        while let Some(word) = words.next() {
            let mut value = || words.next().filter(|v| !v.starts_with('-')).ok_or_else(|| format!("`{word}` needs a value"));
            match word {
                "--from" => from = value()?,
                "--no-commercial" => commercial = false,
                "--with" => with.push(value()?),
                w if !w.starts_with('-') && name.is_none() => name = Some(w),
                w => return Err(format!("unknown `{w}` (each nested repository takes its own --with)")),
            }
        }
        Ok(Self { name: name.ok_or("which lane?")?, from, commercial, with })
    }

    fn request(&self) -> String {
        let with: Vec<String> = self.with.iter().map(|r| json_str(r)).collect();
        format!("{{\"name\":{},\"from\":{},\"commercial\":{},\"with\":[{}]}}", json_str(self.name), json_str(self.from), self.commercial, with.join(","))
    }
}

fn lane(c: &Client, words: &[&str], json: bool) -> i32 {
    match words {
        ["new", rest @ ..] => {
            let new = match NewLane::parse(rest) {
                Ok(new) => new,
                Err(e) => {
                    eprintln!("makepad devhub lane new <name> [--from work] [--no-commercial] [--with <repo>]..: {e}");
                    return 2;
                }
            };
            let made = one(c, "lane", &format!("lane new {}", new.request()));
            // the halves it has, on stderr (stdout is the path alone): a `--with` left off the
            // command shows here, not at the first build
            if let Ok(v) = &made {
                let halves: Vec<String> = std::iter::once("makepad".to_string())
                    .chain(new.commercial.then(|| crate::nested::dir(crate::state::PAIRED)))
                    .chain(v.get("with").and_then(|w| w.as_arr()).unwrap_or(&[]).iter().filter_map(|n| n.as_str()).map(crate::nested::dir)).collect();
                eprintln!("halves on {}: {} (another: `devhub lane add {} --with <repo>`)", v.get("branch").and_then(|b| b.as_str()).unwrap_or(""), halves.join(", "), new.name);
            }
            done(made, json, &|v| format!("{}\n", v.get("path").and_then(|p| p.as_str()).unwrap_or("")))
        }
        ["add", name, rest @ ..] => {
            let mut with = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match (rest[i], rest.get(i + 1)) {
                    ("--with", Some(r)) => {
                        with.push(json_str(r));
                        i += 1;
                    }
                    (w, _) => {
                        eprintln!("makepad devhub lane add <name> --with <repo>..: unknown `{w}`");
                        return 2;
                    }
                }
                i += 1;
            }
            let req = format!("{{\"name\":{},\"with\":[{}]}}", json_str(name), with.join(","));
            done(one(c, "lane", &format!("lane add {req}")), json, &|v| v.get("text").and_then(Value::as_str).unwrap_or("").to_string())
        }
        ["retire", "--clean-offers"] => clean_offers(c, json),
        ["slot" | "slots", ..] => match super::slot::request(words) {
            Ok(req) => done(one(c, "lane", &format!("lane slot {req}")), json, &|v| v.get("text").and_then(Value::as_str).unwrap_or("").to_string()),
            Err(e) => { eprintln!("makepad devhub {e}"); 2 }
        },
        [verb @ ("drop" | "remove" | "retire" | "keep" | "unkeep" | "unpark"), name] => done(one(c, "lane", &format!("lane {verb} {name}")), json, &flat),
        ["park", name, why @ ..] => {
            let r = one(c, "lane", &format!("lane park {name} {}", why.join(" ")));
            // what the merge bot warned about it before goes: a parked lane says nothing more
            let cleared = r.as_ref().map_or(0, |v| clear_merge_warnings(c, v));
            done(r, json, &|v| {
                let why = v.get("why").and_then(|w| w.as_str()).unwrap_or("");
                format!("{name} parked ({why}){}\n", if cleared > 0 { format!("; {cleared} merge warning(s) of it cleared from the inbox") } else { String::new() })
            })
        }
        ["stop", name] => done(one(c, "stop", name), json, &|v| {
            let n = match v.get("ended") { Some(Value::Obj(o)) => o.len(), _ => 0 };
            format!("{name} stopped: {n} lease(s) ended\n")
        }),
        ["live", name, on @ ("on" | "off")] => done(one(c, "lane", &format!("lane live {name} {on}")), json, &flat),
        ["first", rest @ ..] if matches!(rest.last(), Some(&("on" | "off"))) => done(one(c, "lane", &format!("lane first {}", rest.join(" "))), json, &|v| {
            let names: Vec<&str> = v.get("first").and_then(|a| a.as_arr()).unwrap_or(&[]).iter().filter_map(|n| n.as_str()).collect();
            if names.is_empty() { "no lane goes first\n".to_string() } else { format!("first: {}\n", names.join(" ")) }
        }),
        ["quiet"] => done(one(c, "lane", "lane quiet"), json, &|v| v.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string()),
        ["offers"] => done(one(c, "lane", "lane offers"), json, &|v| {
            let rows: Vec<String> = v.get("lanes").and_then(|l| l.as_arr()).unwrap_or(&[]).iter().map(|l| {
                let why = l.get("refused").and_then(|r| r.as_str()).unwrap_or("");
                format!("{}{}\n", l.get("row").and_then(|r| r.as_str()).unwrap_or(""), if why.is_empty() { String::new() } else { format!(" [refused now: {why}]") })
            }).collect();
            if rows.is_empty() { "no lane is offered for retirement\n".into() } else { rows.concat() }
        }),
        // read here, in process: each worktree's status and size (the master's control thread never
        // walks 300 worktrees), and each node's lane dirs
        ["offers", mode @ ("--quick" | "--check")] => match one(c, "lane", "lane offers") {
            Ok(v) => {
                let sizes = *mode == "--check";
                let report = std::thread::scope(|scope| {
                    if !sizes { return super::lane::check_offers(&v, false, Vec::new); }
                    let inventory = scope.spawn(|| offer_sizes(c, &v));
                    super::lane::check_offers(&v, true, || inventory.join().unwrap())
                });
                print!("{report}");
                0
            }
            Err(e) => {
                eprintln!("makepad devhub lane offers: {e}");
                1
            }
        },
        ["sweep", "status"] => done(one(c, "lane", "lane sweep status"), json, &|v| v.get("report").and_then(|r| r.as_str()).unwrap_or("").to_string()),
        ["sweep", rest @ ..] if rest.is_empty() || rest == ["--dry"] => done(one(c, "lane", &format!("lane sweep {}", rest.first().unwrap_or(&""))), json, &|v| {
            format!("sweep started{}: `devhub lane sweep status` (report {})\n", if v.get("dry").and_then(|d| d.as_bool()).unwrap_or(false) { " (dry run, nothing deleted)" } else { "" }, v.get("report").and_then(|r| r.as_str()).unwrap_or(""))
        }),
        // read here, in process (no master, no git): the master's view would hold its control thread
        ["audit"] => match super::lane::audit(&super::repo(), json, &mut std::io::stdout().lock()) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("makepad devhub lane audit: {e}");
                1
            }
        },
        ["adopt"] => done(one(c, "lane", "lane adopt"), json, &|v| {
            let s = |x: &Value, k: &str| x.get(k).and_then(|y| y.as_str()).unwrap_or("").to_string();
            let reg: Vec<String> = v.get("registered").and_then(|a| a.as_arr()).unwrap_or(&[]).iter().filter_map(|x| x.as_str().map(str::to_string)).collect();
            let landed = v.get("landed").and_then(|a| a.as_arr()).unwrap_or(&[]);
            let mut out = format!("adopt: registered {} live lane(s); {} landed worktree(s) listed (nothing removed; `devhub lane remove <name>` once agreed)\n", reg.len(), landed.len());
            for l in landed {
                out.push_str(&format!("landed {} {} {}\n", s(l, "name"), s(l, "branch"), s(l, "path")));
            }
            out
        }),
        ["dormant"] => done(one(c, "lane", "lane dormant"), json, &|v| {
            let list = v.as_arr().unwrap_or(&[]);
            if list.is_empty() {
                return "no dormant lanes\n".into();
            }
            let now = crate::proto::wall_ms();
            let mut out = String::new();
            for l in list {
                let s = |k: &str| l.get(k).and_then(|y| y.as_str()).unwrap_or("").to_string();
                let n = |k: &str| l.get(k).and_then(|y| y.as_u64()).unwrap_or(0);
                let tip = if s("repo") == "commercial" { "main" } else { "work" };
                let idle = if n("active_ms") == 0 { "never used".to_string() } else { format!("last used {} d ago", now.saturating_sub(n("active_ms")) / 86_400_000) };
                out.push_str(&format!("{:<28} {:<10} {:>4} commit(s) not in {tip}, {idle}\n      {}\n", s("branch"), s("repo"), n("ahead"), s("worktree")));
            }
            out.push_str("nothing is merged into them or removed; `devhub lane drop <name>` once the user decides\n");
            out
        }),
        _ => {
            eprintln!("makepad devhub lane new <name> [--from work] [--no-commercial] [--with <repo>].. | add <name> --with <repo>.. | drop <name> | stop <name> | keep|unkeep <name> | park <name> [why] | unpark <name> | retire <name> | offers [--check] | live <name> on|off | adopt | remove <name> | sweep [--dry] | sweep status | dormant");
            2
        }
    }
}

/// Clears the inbox's merge bot entries of a parked lane's branches (`v`: `lane park`'s answer);
/// how many went.
fn clear_merge_warnings(c: &Client, v: &Value) -> usize {
    let branches: Vec<&str> = v.get("branches").and_then(|b| b.as_arr()).unwrap_or(&[]).iter().filter_map(|b| b.as_str()).collect();
    let entries = ask(c, None, "inbox", "list all").unwrap_or_default();
    let ids: Vec<String> = entries.iter().filter_map(|e| makepad_strict_json::parse(e.as_bytes()).ok()).filter(|e| {
        let line = e.get("line").and_then(|l| l.as_str()).unwrap_or("");
        branches.iter().any(|b| line.contains(&format!("lanes: {b} (")))
    }).filter_map(|e| e.get("id").and_then(|i| i.as_str()).map(str::to_string)).collect();
    ids.iter().filter(|id| ask(c, None, "inbox", &format!("clear {id}")).is_ok()).count()
}

fn lanes(c: &Client, json: bool) -> i32 {
    done(one(c, "lane", "lane list"), json, &|v| {
        let list = v.as_arr().unwrap_or(&[]);
        if list.is_empty() {
            return "no lanes registered (devhub lane new | devhub lane adopt)\n".into();
        }
        let mut out = String::new();
        for l in list {
            let s = |k: &str| l.get(k).and_then(|y| y.as_str()).unwrap_or("").to_string();
            let tip = s("tip");
            out.push_str(&format!(
                "{:<20} {}@{} dirty={} merge={} land={} job={}{}{}{}{}\n      {}\n",
                s("name"),
                s("branch"),
                super::short(&tip),
                s("dirty"),
                s("merge"),
                s("land"),
                s("job"),
                if l.get("keep").and_then(|k| k.as_bool()) == Some(true) { " keep" } else { "" },
                if l.get("waited").and_then(|k| k.as_bool()) == Some(true) { " LIVE" } else { "" },
                if s("parked").is_empty() { String::new() } else { format!(" parked ({})", s("parked")) },
                if s("note").is_empty() { String::new() } else { format!(" ({})", s("note")) },
                s("path")
            ));
        }
        out
    })
}

fn after(c: &Client, words: &[&str], json: bool) -> i32 {
    match words {
        [] | ["--all"] | ["list"] => {
            let all = words.contains(&"--all");
            done(one(c, "after", if all { "after list all" } else { "after list" }), json, &|v| {
                let list = v.as_arr().unwrap_or(&[]);
                if list.is_empty() {
                    return "after: none waiting\n".into();
                }
                list.iter()
                    .map(|w| {
                        let s = |k: &str| w.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
                        let cond = crate::state::Cond::from_value(w.get("cond")).describe();
                        let cmd: Vec<&str> = w.get("cmd").and_then(|a| a.as_arr()).unwrap_or(&[]).iter().filter_map(|x| x.as_str()).collect();
                        let exit = w.get("exit").and_then(|e| e.as_i64()).map_or(String::new(), |e| format!(" exit={e}"));
                        let note = s("note");
                        format!("{} {} {} -> {} (by {}, {} ago){exit}{}\n", s("id"), s("state"), cond, cmd.join(" "), s("by"), super::age(w.get("added_ms").and_then(|x| x.as_u64()).unwrap_or(0)), if note.is_empty() { String::new() } else { format!(": {note}") })
                    })
                    .collect()
            })
        }
        ["cancel", id] => done(one(c, "after", &format!("after cancel {id}")), json, &flat),
        _ => {
            let Some(sep) = words.iter().position(|w| *w == "--") else {
                eprintln!("makepad devhub after <condition> -- <devhub words>\n{HELP}");
                return 2;
            };
            let by = std::env::var("DEVHUB_AGENT").ok().filter(|a| !a.is_empty()).or_else(|| std::env::var("DEVHUB_LANE").ok().filter(|a| !a.is_empty())).unwrap_or_else(|| "cli".into());
            let list = |w: &[&str]| w.iter().map(|x| json_str(x)).collect::<Vec<_>>().join(",");
            let req = format!("{{\"by\":{},\"cond\":[{}],\"cmd\":[{}]}}", json_str(&by), list(&words[..sep]), list(&words[sep + 1..]));
            done(one(c, "after", &format!("after add {req}")), json, &flat)
        }
    }
}

/// `watch [kind,..] [--once] [--match S] [--sev S]`: the master's events of those kinds, live.
fn watch(c: &Client, words: &[&str], json: bool) -> i32 {
    let (mut kinds, mut once, mut pat, mut sev, mut until_fail) = (Vec::<String>::new(), false, None::<String>, None::<Sev>, false);
    let mut i = 0;
    while i < words.len() {
        match (words[i], words.get(i + 1)) {
            ("--once", _) => once = true,
            ("--until", Some(&"fail")) => {
                until_fail = true;
                i += 1;
            }
            ("--match", Some(p)) => {
                pat = Some(p.to_string());
                i += 1;
            }
            ("--sev", Some(s)) => {
                sev = Some(Sev::parse(s));
                i += 1;
            }
            (w, _) if !w.starts_with('-') => kinds.extend(w.split(',').filter(|k| !k.is_empty()).map(str::to_string)),
            (w, _) => {
                eprintln!("makepad devhub watch: unknown flag `{w}`");
                return 2;
            }
        }
        i += 1;
    }
    let rank = |s: Sev| match s {
        Sev::Err => 0,
        Sev::Warn => 1,
        Sev::Req => 2,
        Sev::Info => 3,
    };
    let mut feed = c.watch();
    let mut out = std::io::stdout();
    loop {
        match feed.next(Duration::from_secs(5), 30) {
            Ok(Some((_, line))) => {
                let text = String::from_utf8_lossy(&line);
                let Some(r) = Record::parse(&text) else { continue };
                // `show` also hears `show_failed`
                if !kinds.is_empty() && !kinds.iter().any(|k| *k == r.kind || r.kind.strip_prefix(k.as_str()).is_some_and(|x| x.starts_with('_'))) {
                    continue;
                }
                if sev.is_some_and(|s| rank(r.sev) > rank(s)) {
                    continue;
                }
                if pat.as_ref().is_some_and(|p| !r.line.contains(p.as_str())) {
                    continue;
                }
                let l = if json { r.to_json() } else { r.stream_line() };
                if writeln!(out, "{l}").and_then(|_| out.flush()).is_err() {
                    return 0;
                }
                if once {
                    return 0;
                }
                // a failure (1), or a show that ended (0)
                if until_fail {
                    if r.sev == Sev::Err || r.kind.ends_with("_failed") {
                        return 1;
                    }
                    if r.kind == "show" && (r.line.contains(" closed after ") || r.line.ends_with(" stopped")) {
                        return 0;
                    }
                }
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("makepad devhub watch: {e}");
                return 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `lane new` keeps every `--with`, whatever the order of its flags, and refuses what it
    /// would otherwise drop or misread.
    #[test]
    fn lane_new_takes_its_flags_in_any_order() {
        let want = NewLane { name: "n", from: "base", commercial: false, with: vec!["apps", "extra"] };
        for words in [
            "n --no-commercial --with apps --with extra --from base",
            "n --with apps --from base --with extra --no-commercial",
            "n --from base --with apps --no-commercial --with extra",
            "--no-commercial --with apps n --with extra --from base",
        ] {
            let words: Vec<&str> = words.split(' ').collect();
            assert_eq!(NewLane::parse(&words).as_ref(), Ok(&want), "{words:?}");
        }
        assert_eq!(want.request(), r#"{"name":"n","from":"base","commercial":false,"with":["apps","extra"]}"#);
        assert_eq!(NewLane::parse(&["n"]), Ok(NewLane { name: "n", from: "work", commercial: true, with: Vec::new() }));
        for words in ["n --from --with apps", "n --with --no-commercial", "n --with", "n --with apps extra", "n --nope", "--no-commercial"] {
            let words: Vec<&str> = words.split(' ').collect();
            assert!(NewLane::parse(&words).is_err(), "{words:?}");
        }
    }

    /// A master restart doesn't lose a session's call: one that can't do a thing twice goes round
    /// again, and one that may have reached the app isn't sent twice and says so, in words that
    /// don't read as a lost session.
    #[test]
    fn a_call_cut_by_a_master_restart_asks_again_only_if_nothing_happens_twice() {
        let cut = "link lost: connection closed by the peer".to_string();
        let run = |answers: Vec<Result<u32, String>>, read: bool| {
            let (mut left, mut asked, mut looked) = (answers.into_iter(), 0, 0);
            let got = crate::cli::retry_master_wait(|| {
                asked += 1;
                cut_act(left.next().unwrap(), "W1", || {
                    looked += 1;
                    read
                })
            }, || true);
            (got, asked, looked)
        };
        // a read: asked again
        assert_eq!(run(vec![Err(cut.clone()), Ok(7)], true), (Ok(7), 2, 1));
        // cut again on its way: still asked
        assert_eq!(run(vec![Err(cut.clone()), Err(cut.clone()), Ok(7)], true), (Ok(7), 3, 2));
        // an act: sent once, and the error says what is known
        let (got, asked, _) = run(vec![Err(cut.clone())], false);
        let e = got.unwrap_err();
        assert_eq!(asked, 1);
        assert!(e.contains("devhub live W1") && e.contains("not sent again") && !link_cut(&e), "{e}");
        // an act cut while it waited for room had done nothing: its risk needn't be asked
        assert_eq!(run(vec![Err(format!("{cut}: {RAN_NOTHING}")), Ok(7)], false), (Ok(7), 2, 0));
        // a master not up yet was sent nothing
        assert_eq!(run(vec![Err("no devhub master at /x".to_string()), Ok(7)], false), (Ok(7), 2, 0));
        // what the master answers stands
        assert_eq!(run(vec![Err("W1: parked".to_string())], true), (Err("W1: parked".to_string()), 1, 0));
    }

    /// A relaunch cut by a restart goes again after it, marked so the master does it only if an
    /// edit still waits for it, and stays marked if the resend is cut too; any other act cut that
    /// way exits 75, which a script stops on (W11772's went on past exit 1, 11-17).
    /// A `live wait` cut by master restarts keeps its first ask's deadline: each ask again names
    /// when the first was made and the master waits only what is left (a `verdict 900` ran 29 min
    /// past it, 11-17). A master that answers past it still says what it has; one still away then
    /// ends the call here.
    #[test]
    fn a_wait_cut_by_restarts_keeps_its_first_asks_deadline() {
        use std::cell::{Cell, RefCell};
        let clock = Cell::new(1_000_000u64);
        let left = RefCell::new(Vec::new());
        let spent = || "live wait W1 verdict: not within 900 s (the master was not reachable)".to_string();
        // the master waits 10 min, a restart cuts it; asked again, 5 min more and another cut, and
        // the master stays away past the 15 min
        let (mut asks, mut beats) = (0, [true, false].into_iter());
        let got: Result<(), String> = crate::cli::asks_until(Duration::from_secs(900), clock.get(), || clock.get(), |since| {
            asks += 1;
            let arg = format!("verdict 900 since={since}");
            let (what, timeout, l, asked) = crate::orch::live::wait_args(&arg, clock.get());
            assert_eq!((what, timeout, asked), ("verdict", Duration::from_secs(900), 1_000_000));
            left.borrow_mut().push(l.as_secs());
            clock.set(clock.get() + if asks == 1 { 600_000 } else { l.as_millis() as u64 + 1 });
            Err("link lost: the master restarted".to_string())
        }, spent, || beats.next().unwrap());
        assert_eq!((got, asks, left.take()), (Err(spent()), 2, vec![900, 300]), "asked for the rest, then ended here");
        // a master back past the deadline is asked: what it waited for may be there
        let (start, mut first) = (clock.get(), true);
        let got = crate::cli::asks_until(Duration::from_secs(900), start, || clock.get(), |since| {
            let (_, _, l, _) = crate::orch::live::wait_args(&format!("verdict 900 since={since}"), clock.get());
            if std::mem::take(&mut first) {
                clock.set(start + 901_000);
                return Err("the hub connection ended".to_string());
            }
            Ok(l)
        }, spent, || true);
        assert_eq!(got, Ok(Duration::ZERO), "the master answered with nothing left to wait");
        // an old client names no first ask: the whole timeout; a since ahead of the clock is no ask
        assert_eq!(crate::orch::live::wait_args("frame", 5_000).1, Duration::from_secs(crate::orch::live::WAIT_S));
        assert_eq!(crate::orch::live::wait_args("verdict 60 since=9000", 5_000).2, Duration::from_secs(60));
    }

    #[test]
    fn a_cut_relaunch_is_sent_again_marked_and_another_cut_act_exits_75() {
        let cut = "link lost: connection closed by the peer".to_string();
        let run = |answers: Vec<Result<Value, String>>, observed: bool| {
            let (mut left, mut sent, mut resent) = (answers.into_iter(), Vec::new(), false);
            let got = crate::cli::retry_master_wait(|| act_once(&mut |again| { sent.push(again); left.next().unwrap() }, observed, &mut resent, "W1", || false), || true);
            (got, sent)
        };
        let ok = || Ok(Value::Null);
        assert_eq!(run(vec![Err(cut.clone()), ok()], true), (ok(), vec![false, true]), "sent again, marked");
        assert_eq!(run(vec![Err(cut.clone()), Err(format!("{cut}: {RAN_NOTHING}")), ok()], true).1, vec![false, true, true], "the resend's own cut keeps the mark");
        assert_eq!(run(vec![Err(format!("{cut}: {RAN_NOTHING}")), ok()], true).1, vec![false, false], "a cut while it waited for room did nothing: sent as it was");
        let (got, sent) = run(vec![Err(cut.clone())], false);
        assert_eq!(sent, vec![false], "another act is not sent twice");
        let e = got.clone().unwrap_err();
        assert!(e.contains(UNKNOWN) && e.contains("exit 75"), "{e}");
        assert_eq!(cut_or_done(got, false, &|_| String::new()), CUT_EXIT);
        assert_eq!(cut_or_done(Err("W1: parked".into()), false, &|_| String::new()), 1, "an answer's error stays 1");
    }

    #[test]
    fn a_live_act_cut_by_restarts_keeps_its_timeout_ms_deadline() {
        use makepad_remote::Req;
        use std::cell::Cell;

        // An ask finishes at its absolute time. Lookups and beats add their own durations.
        // Consuming each script exactly also checks the number of asks, lookups and beats.
        fn run(
            body: &str,
            answers: &[(u64, Result<u32, &str>)],
            lookups: &[(u64, Option<bool>)],
            beats: &[(u64, bool)],
        ) -> (Result<u32, String>, Vec<String>) {
            let clock = Cell::new(0u64);
            let mut sent = Vec::new();
            let mut answers = answers.iter();
            let mut lookups = lookups.iter();
            let mut beats = beats.iter();
            let result = act_retry("W27269", body, false, 0, || clock.get(), |req, _| {
                let &(at, answer) = answers.next().expect("unexpected app ask");
                assert!(at >= clock.get(), "{body}: ask started past its scripted finish");
                sent.push(req.to_string());
                clock.set(at);
                answer.map_err(str::to_string)
            }, || {
                let &(ms, risk) = lookups.next().expect("unexpected manifest lookup");
                clock.set(clock.get() + ms);
                risk
            }, || {
                let &(ms, up) = beats.next().expect("unexpected beat");
                clock.set(clock.get() + ms);
                up
            });
            assert_eq!((answers.len(), lookups.len(), beats.len()), (0, 0, 0), "{body}: unused asks, lookups, beats");
            assert_eq!(sent.first().map(String::as_str), Some(body), "first ask is verbatim");
            (result, sent)
        }

        fn unknown(result: Result<u32, String>) {
            let e = result.unwrap_err();
            assert!(e.contains(UNKNOWN) && !link_cut(&e), "{e}");
            assert_eq!(cut_or_done(Err(e), false, &|_| String::new()), CUT_EXIT);
        }

        fn timeout(result: Result<u32, String>, field: &str) -> String {
            let e = result.unwrap_err();
            assert!(e.contains("W27269") && e.contains(field) && e.contains("passed across master/hub restarts"), "{e}");
            assert!(!link_cut(&e) && !e.contains(UNKNOWN), "{e}");
            assert_eq!(cut_or_done(Err(e.clone()), false, &|_| String::new()), 1);
            e
        }

        let cut = Err("link lost: hub restarted");
        let read = (0, Some(true));
        let lookup_cut = (0, None);
        let up = (2_000, true);
        let down = (2_000, false);
        let body = makepad_remote::app::typed_line(&["ui", "wait", "q=Block architecture", "timeout_ms=1500000"].map(str::to_string));
        let (result, sent) = run(&body, &[(400_000, cut), (820_000, cut), (1_250_000, cut), (1_500_000, cut)], &[read], &[up; 3]);
        timeout(result, "timeout_ms=1500000");
        assert_eq!(sent.len(), 4);
        for (line, left) in sent.iter().zip(["1500000", "1098000", "678000", "248000"]) {
            let req = Req::parse(line);
            assert_eq!(req.get("timeout_ms"), Some(left));
            assert_eq!(req.get("q"), Some("Block architecture"));
            assert_eq!(parse_depth(line.as_bytes(), TOOL_JSON_DEPTH).unwrap().get("timeout_ms").and_then(Value::as_str), Some(left));
        }

        let wait = "ui wait q=Save timeout_ms=60000";
        let (result, sent) = run(wait, &[(20_000, cut), (55_000, cut)], &[read], &[up, down, down, down]);
        assert_eq!(sent, [wait, "ui wait q=Save timeout_ms=38000"]);
        assert!(timeout(result, "timeout_ms=60000").contains("(the master was not reachable)"));

        let json = r#"{"cmd":"ui wait","q":"\"timeout_ms\":5","timeout_ms":10000}"#;
        let (result, sent) = run(json, &[(4_000, cut), (5_000, Ok(7))], &[read], &[(1_000, true)]);
        assert_eq!(result, Ok(7));
        assert_eq!(sent[1], r#"{"cmd":"ui wait","q":"\"timeout_ms\":5","timeout_ms":5000}"#);
        let req = Req::parse(&sent[1]);
        assert_eq!((req.get("timeout_ms"), req.get("q")), (Some("5000"), Some(r#""timeout_ms":5"#)));
        let call = r#"call ui.ui_wait {"q":"Block architecture","timeout_ms":10000}"#;
        let (result, sent) = run(call, &[(6_000, cut), (7_000, Ok(9))], &[read], &[(1_000, true)]);
        assert_eq!(result, Ok(9));
        assert_eq!(sent[1], r#"call ui.ui_wait {"q":"Block architecture","timeout_ms":3000}"#);

        let zero = "ui wait count=0 timeout_ms=0";
        assert_eq!(run(zero, &[(0, Ok(1))], &[], &[]).0, Ok(1));
        timeout(run(zero, &[(0, cut)], &[read], &[]).0, "timeout_ms=0");
        for default in ["ui wait q=Save", "ui find q=Save"] {
            let (result, sent) = run(default, &[(10_000, cut), (12_000, Ok(1))], &[read], &[up]);
            assert_eq!(result, Ok(1));
            assert_eq!(sent, [default, default]);
        }

        let act = "ui act press q=Save timeout_ms=5000";
        unknown(run(act, &[(6_000, cut)], &[(0, Some(false))], &[]).0);
        let before_dispatch = format!("link lost: {RAN_NOTHING}");
        let (result, sent) = run(act, &[(2_000, Err(&before_dispatch)), (2_500, Ok(1))], &[], &[(500, true)]);
        assert_eq!(result, Ok(1));
        assert_eq!(sent[1], "ui act press q=Save timeout_ms=2500");

        let (result, sent) = run("cap grab timeout=10000", &[(3_000, cut), (4_000, Ok(1))], &[read], &[(1_000, true)]);
        assert_eq!(result, Ok(1));
        assert_eq!(sent[1], "cap grab timeout=6000");
        for body in [
            r#"{"cmd":"eval","expr":"let timeout_ms=5;"}"#, "ui wait q=timeout_ms=5",
            r#"call demo.wait {"timeout":30}"#, "ui wait q=Save timeout=10000", "ui wait q=Save timeout_ms=-5",
        ] {
            assert_eq!(ActTimeout::parse(body), None, "{body}");
        }
        let repeated = "ui wait q=Save timeout_ms=1000 timeout_ms=9000";
        let budget = ActTimeout::parse(repeated).unwrap();
        assert_eq!(budget.total_ms, 9_000);
        let line = budget.rewrite(repeated, 4_000);
        assert_eq!(line, "ui wait q=Save timeout_ms=4000 timeout_ms=4000");
        assert_eq!(Req::parse(&line).get("timeout_ms"), Some("4000"));
        for (body, expected) in [
            ("cap grab --timeout=9000", "cap grab --timeout=4000"),
            (r#"{"cmd":"cap grab","timeout":9000}"#, r#"{"cmd":"cap grab","timeout":4000}"#),
            (r#"call inspect.cap_grab view {"timeout":9000,"nested":{"timeout":9}}"#,
             r#"call inspect.cap_grab view {"timeout":4000,"nested":{"timeout":9}}"#),
        ] {
            let budget = ActTimeout::parse(body).unwrap();
            assert_eq!(budget.rewrite(body, 4_000), expected);
        }

        // A cut lookup cannot establish risk. Stop when a beat or the lookup itself
        // crosses the deadline, including while the master still answers.
        unknown(run(wait, &[(59_000, cut)], &[lookup_cut], &[up]).0);
        unknown(run(wait, &[(58_000, cut)], &[lookup_cut, (2_000, None)], &[(1_000, true)]).0);
        unknown(run(wait, &[(55_000, Err("link lost: master restarted"))], &[lookup_cut], &[down; 3]).0);

        // A recovered lookup allows an immediate re-ask, then its verdict is cached.
        let (result, sent) = run(wait, &[(20_000, cut), (50_000, cut), (52_000, Ok(11))], &[lookup_cut, read], &[up; 2]);
        assert_eq!(result, Ok(11));
        assert_eq!(sent, [wait, "ui wait q=Save timeout_ms=38000", "ui wait q=Save timeout_ms=8000"]);
        unknown(run("ui act press q=Save timeout_ms=60000", &[(20_000, cut)], &[lookup_cut, (0, Some(false))], &[up]).0);
        timeout(run(wait, &[(57_000, cut)], &[lookup_cut, (1_500, Some(true))], &[up]).0, "timeout_ms=60000");

        for e in ["link lost: hub restarted", "the hub connection ended", "no devhub master at /x"] {
            assert_eq!(read_of_tools(Err(e.into()), &["ui", "wait"]), None, "{e}");
        }
        assert_eq!(read_of_tools(Err("W1: parked".into()), &["ui", "wait"]), Some(false));
        let ui = r#"{"Instance":{"manifest":{"id":"ui","tools":[{"name":"ui_wait","risk":{"Read":[]}},{"name":"ui_act","risk":{"Act":[]}}]}}}"#;
        let tools = || Ok(Value::Obj(vec![("lines".into(), Value::Arr(vec![Value::Str(ui.into())]))]));
        assert_eq!(read_of_tools(tools(), &["ui", "wait"]), Some(true));
        assert_eq!(read_of_tools(tools(), &[json]), Some(true), "the manifest has an explicit ui_wait");
        assert_eq!(read_of_tools(tools(), &["ui", "act"]), Some(false));
    }

    /// The app's manifest says what reads; what it doesn't list or a word it can't find doesn't.
    #[test]
    fn a_commands_risk_is_read_off_the_apps_manifest() {
        let tool = |name: &str, risk: &str| format!("{{\"name\":\"{name}\",\"risk\":{{\"{risk}\":[]}}}}");
        let service = |id: &str, tools: &[String]| format!("{{\"Instance\":{{\"manifest\":{{\"id\":\"{id}\",\"tools\":[{}]}}}}}}", tools.join(","));
        let list = [
            service("ui", &[tool("ui", "Read"), tool("ui_find", "Read"), tool("ui_wait", "Read"), tool("ui_act", "Act"), tool("close", "Destructive"), tool("status", "Read")]),
            service("os", &[tool("close", "Act"), tool("list", "Read")]),
            service("edit", &[tool("tweak", "Act"), tool("tweak_state", "Read")]),
            service("fab", &[tool("inspect", "Read"), tool("slice", "Act")]),
            "{\"end\":\"list\"}".to_string(),
        ];
        let list: Vec<&str> = list.iter().map(String::as_str).collect();
        let reads = |cmd: &[&str]| reads_by_manifest(&list, cmd);
        assert!(reads(&[r#"{"cmd":"ui wait","q":"Save","timeout_ms":1000}"#]), "ui_wait reads");
        assert!(reads(&[r#"{"cmd":"ui present","timeout_ms":1000}"#]), "ui present falls back to ui");
        assert!(!reads(&[r#"{"cmd":"ui act","q":"Save","action":"press","timeout_ms":1000}"#]), "ui_act acts");
        for cmd in [&["ui"][..], &["ui", "find", "q=Save"], &["ui", "q=Save"], &["status"], &["tweak", "state"], &["call", "fab.inspect", "{}"]] {
            assert!(reads(cmd), "{cmd:?}");
        }
        for cmd in [&["ui", "act", "q=Save"][..], &["tweak", "set", "x=1"], &["close"], &["call", "fab.slice"], &["call", "os.inspect"], &["call", "fab"], &["eval", "1"], &["call"], &[]] {
            assert!(!reads(cmd), "{cmd:?}");
        }
    }

    #[test]
    fn batch_lines_become_job_requests() {
        assert_eq!(words_of(r#"--after @1 -- cargo test -p "a b" 'x y' z"#), vec!["--after", "@1", "--", "cargo", "test", "-p", "a b", "x y", "z"]);
        assert_eq!(words_of("  "), Vec::<String>::new());
        let base = vec![("kind".to_string(), "build".to_string()), ("lane".to_string(), "l1".to_string())];
        let r = job_req(&words_of("--kind test --after @1,J4 -- cargo test -p x"), &base).unwrap();
        let v = makepad_strict_json::parse(r.as_bytes()).unwrap();
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        assert_eq!((s("kind"), s("lane")), ("test".to_string(), "l1".to_string()));
        // where the lane came from goes with it (the master says it with the queued job)
        assert_eq!(s("lane_from"), "--lane");
        assert_eq!(v.get("after").unwrap().to_json(), "[\"@1\",\"J4\"]");
        assert_eq!(v.get("cmd").unwrap().to_json(), "[\"cargo\",\"test\",\"-p\",\"x\"]");
        // a line without flags is all command
        let r = job_req(&words_of("bash tools/run/fixture/x.sh"), &base).unwrap();
        assert!(r.contains("\"cmd\":[\"bash\",\"tools/run/fixture/x.sh\"]") && r.contains("\"kind\":\"build\""), "{r}");
        assert!(job_req(&words_of("--bogus 1 -- x"), &base).is_err());
        assert!(job_req(&words_of("--kind test"), &base).is_err());
        // a flag's value is never the separator or the next flag
        assert_eq!(job_req(&words_of("--node m1 --needs -- cargo test"), &base), Err("--needs needs a value".to_string()));
        assert_eq!(submit_flags(&words_of("--needs -- cargo test")).0, Vec::<(String, String)>::new());
        // `--jit` goes with a script too: its run's $MAKEPAD_LOADER
        let r = job_req(&words_of("--jit 0123456789abcdef01234567 -- bash zz/x.sh"), &base).unwrap();
        assert!(r.contains("\"loader\":\"0123456789abcdef01234567\""), "{r}");
        let (common, ..) = submit_flags(&words_of("--jit 0123456789abcdef01234567 -- bash zz/x.sh"));
        assert!(job_req(&words_of("bash zz/x.sh"), &common).unwrap().contains("\"loader\":\"0123456789abcdef01234567\""));
        // a repeated `--needs` adds to the one before it, a second `--node` is refused: never the
        // last alone (11-21); a base's value still gives way to the line's
        let r = job_req(&words_of("--needs os=linux --needs gpu=1 -- x"), &base).unwrap();
        assert!(r.contains("\"needs\":\"os=linux,gpu=1\""), "{r}");
        for (line, expected) in [
            ("--needs gpu=1 -- env MAKEPAD_LAN=1 x", "gpu=1,lan=1"),
            ("--needs lan=0 -- env MAKEPAD_LAN=1 x", "lan=0"),
            ("--needs lan=0 --needs gpu=1 -- env MAKEPAD_LAN=1 x", "lan=0,gpu=1"),
        ] {
            let words = words_of(line);
            let r = job_req(&words, &base).unwrap();
            let v = makepad_strict_json::parse(r.as_bytes()).unwrap();
            assert_eq!(v.get("needs").and_then(Value::as_str), Some(expected), "batch line: {line}");
            let (common, _, _, i, _) = submit_flags(&words);
            let r = job_req(&words[i..], &common).unwrap();
            let v = makepad_strict_json::parse(r.as_bytes()).unwrap();
            assert_eq!(v.get("needs").and_then(Value::as_str), Some(expected), "job submit {line}");
        }
        assert_eq!(job_req(&words_of("--node n1 --node n2 -- x"), &base), Err("--node n2 after --node n1: a lease names one box (--avoid keeps it off others)".to_string()));
        assert!(job_req(&words_of("--needs os=linux --needs os=macos -- x"), &base).is_err_and(|e| e.contains("os=macos after os=linux")));
        let with_node = vec![("node".to_string(), "n1".to_string())];
        assert!(job_req(&words_of("--node n2 -- x"), &with_node).unwrap().contains("\"node\":\"n2\""));
    }

    #[test]
    fn node_is_a_common_flag_beside_rev() {
        let (common, rev, _, i, _) = submit_flags(&words_of("--node n1 --rev abc -- cargo test"));
        assert_eq!((rev.as_str(), i), ("abc", 4));
        let r = job_req(&words_of("cargo test"), &common).unwrap();
        assert!(r.contains("\"node\":\"n1\""), "{r}");
    }
}
