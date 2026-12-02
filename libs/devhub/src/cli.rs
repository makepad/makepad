//! `makepad observe …`: the agent's and the user's door to the local devhub (its control
//! socket). Output is token-lean text; `--json` gives the records as they travel.

use crate::proto::{self, Record, Sev};
use makepad_remote::hub;
use makepad_remote::link::{Client, Target};
use makepad_strict_json::Value;
use std::io::Write;
use std::time::Duration;
// one ask of a lines service and its answer: devhub's client crate, which a crate that only asks
// devhub depends on instead of all of devhub
pub use makepad_devhub_client::ask::{agent_seen, ask, box_link, has, link_cut, said_line, RAN_NOTHING};
use makepad_devhub_client::ask::older;

const HELP: &str = "makepad devhub (or observe): the local devhub (start it with `cargo run --release -p makepad-app-devhub`)
call $DH; a landing's CLI goes live when its rebuild finishes
  help [<command..>] | <command..> --help  that command's entry (`job result --help`); no words: all of them
  stream [--json] [--all]                 one line per event, live (--all: info lines too)
  ls [machine]                            machines and their JITs, each with what it is up to
  hot [--json]                            hot failures / hot loads, causes and apps (24h and all time)
  inspect <machine>/<pid|app> [--read-only] <cmd...>
                                          any inspect command on a JIT a devhub lease runs (master: every
                                          node); `call <service>.<tool> {json}` and `tools` are its AI tools.
                                          A JIT no lease started (a person's app, the node's WM or AI hub) is
                                          refused, and --read-only reaches it with reads only (help status log
                                          grab gseq why-hung stacks session panics events tools)
  top <node>                              CPU, GPU, RAM, disk and the busiest processes of a node
  log <node>/<pid|app> [n]                the tail of a JIT's log (its session log, or its launch log)
  reply <request-id> <status> <message>   answer an engine request (received working deployed declined note)
  inbox [--all] [--since <n>s|m|h]        what needs a look (master), newest first; --since: only entries
                                          seen in that window (by full time: a line shows its time of day only)
  show <id>                               an event with its detail (master inbox)
  clear <id|all>                          remove from the inbox (seen <id|all> marks it read)
  hubs [--json]                           the node hubs this one links to (nodes.conf + the nodes they heard)
  cache [ls|clear] [--node <n>] [--app <package>] [--dir <run dir>] [--force]
                                          the JIT cache (makepad run's compiled code): what a clear frees, or
                                          clear it (the next start is cold; --dir: that one cache); refused
                                          while JITs run on it unless --force (they keep running). `ls` with
                                          no --node adds a line per fleet machine, its dev store named
  reports [pull] [--dir <dir>]            new change reports from makepad.nl's admin inbox, kept as received in
                                          ~/.intake-quarantine/runner-reports/<id>/ (untrusted: unread until intake takes them)
  serve [--node <conf>]                   run a hub here without its app (master, or a node with that conf)
  master start                            on the Mac with its LaunchAgent (nl.makepad.devhub): the master through
                                          launchd, which starts it again after a crash (the Dock wrapper builds
                                          it first). Else a master in a session of its own, at this shell's
                                          priority, which nothing starts again; its log is master.log in
                                          devhub's home. A niced shell is refused (zsh runs `&` jobs at +5;
                                          restarts keep a level and shown apps inherit it)
  master who                              the process that answers the control socket (pid=, since_ms=: its
                                          start; an exec keeps the pid); exit 1 when none answers
  log-stamp                               stdin to stdout, each line starting with the UTC time it came in
                                          (2026-11-08T20:31:05.123Z): the master's log goes through it
  land [<branch|-> [<commercial worktree> <commercial branch>] [<nested repo>=<branch>]...]
                                          hand in for landing (no args: this worktree's branch, its nested
                                          commercial branch and each other nested repo's branch, which
                                          merges into the branch your checkout of apps/<repo> is on);
                                          pins each branch's commit now and merges exactly those onto
                                          the current tips in queue order (later commits are the next
                                          hand-in); timer buckets check the landed tips afterwards.
                                          Repository specs alone need no `-` (`land apps=<branch>`);
                                          `makepad=<branch>` or `work=<branch>` is the makepad branch
  land [...] --wire-change                a hand-in that changes the hosted wire's files (platform/studio,
                                          key_code: a WM and apps of different builds refuse each other;
                                          the AI bus's frames, libs/ai/services wire.rs: they
                                          drop each other's tool calls; micro_serde's JSON and
                                          binary encoding: they misread each other's frames);
                                          without it such a hand-in fails, naming the files
  land [...] --supersede                  re-pin this branch's hand-in that is still queued to the branch's
                                          commits now; without it a second hand-in of a queued branch is
                                          refused (each reviewed change lands on its own)
  land [...] --revert <N>                 allow undoing landing N (or a commit sha prefix of 7+ hex digits);
                                          repeat for each landing intentionally undone
  land [...] --show <app> [--on <device>] [-- <devhub words>]
                                          the chain: when it lands, show the app there, then run the words
  land status [all|<branch>] [--json]     per hand-in: queued / failed + error lines /
                                          conflict + files / waiting / landed <shas>
  land wait <id>                          recommended: wait for the ID land printed (N or '#N'), across master
                                          restarts. Exit 0 for landed, 1 for failed, conflict or an unknown ID.
  land wait <branch>                      wait for the hand-in this branch's last land queued. Exit 1 if it
                                          queued nothing, or if the master has no record and none is pending.
  land hold <branch> [reason] | unhold <branch> | retry <branch> (its pinned commits again) | drop <branch>
  bucket [status]                        the last 10 post-land bucket runs and attributed lanes; a red test's
                                          bisect probes every target of its package the run failed: `bisect of
                                          <pkg> --test a, --test b: #N .. turned it red`, then `green at its
                                          red tip, not reproduced: <targets>` for those that passed there;
                                          `flaky or not reproduced` only when all passed, and a probe that
                                          ran none of them stops at its red tip (no answer); `INTERMITTENT`:
                                          a test red again at its red tip that a later run passed, said
                                          until cleared or green in its bucket's next 3 runs of it
  bucket clear <unit key>                 closes that key's INTERMITTENT line (`test <pkg>`)
  bucket stop <run> <unit> [why]          main or the user can stop a stuck unit with a capture.
                                          Name the run by its start (ms) or <bucket>-<ms>.
                                          tests/full: quote the running unit or `step <name>`.
                                          fast/hot/mac: name the unit or step, use current for the
                                          only watched unit, or gate when none is watched.
                                          windows/windows-tests: name the active leg, step <leg>,
                                          current or gate. A manual stop records a red without a bisect.
  bucket run <fast|tests|hot|mac|ci|full> that bucket's run now, of the tip then (full: every package's tests;
                                          mac: the test targets only a Mac can fail, a package's
                                          [package.metadata.makepad.macos-tests])
  history <ask> [--json]                  the master's history of any range, as the panel reads it: `history
                                          <from_ms> <per_ms> <n> [field,..]` (each node's load reduced to n
                                          columns), `exact <from_ms> <to_ms>` (every sample), `rows|buckets|
                                          landings <from_ms> <to_ms>` (the leases, bucket runs, landings of it);
                                          one JSON line each, then the time the master took
  land pause [reason] | resume | paused  the whole train: no new round while paused (the menu bar's Pause landing)
  land rule [on | off <why>]              the land rule (gate.rs): off, no landing runs it (each says
                                          `land rule off (<why>): nothing checked`) and the master
                                          neither builds nor ticks its binary; kept across restarts";

/// The control line `land rule <rest>` sends: switching the rule off is the user's, typed at a
/// terminal (`user`: [`user_at_terminal`]), or any agent could land the paths it protects with one
/// command; switching it on, or reading it, is anyone's.
pub(crate) fn rule_line(rest: &[&str], user: impl FnOnce() -> Result<(), String>) -> Result<String, String> {
    if rest.first() == Some(&"off") {
        user()?;
    }
    Ok(format!("rule {}", rest.join(" ")))
}

/// The user at a terminal, in no agent's environment: what approves protected files (the
/// intake's `approve`) and switches the land rule off (`land rule off`). Err: why not.
pub fn user_at_terminal() -> Result<(), String> {
    use std::io::IsTerminal;
    user_at(std::env::vars().map(|(k, _)| k), std::io::stdin().is_terminal() && std::io::stdout().is_terminal())
}

/// [`user_at_terminal`] over the environment's variable names and whether stdin and stdout are a
/// terminal: an agent CLI's variable refuses it, and so does a run without a terminal.
pub fn user_at(mut names: impl Iterator<Item = String>, terminal: bool) -> Result<(), String> {
    if let Some(var) = names.find(|k| k == "DEVHUB_AGENT" || k == "CLAUDECODE" || k.starts_with("CLAUDE_CODE_") || k.starts_with("CODEX_") || k.starts_with("GROK_")) {
        return Err(format!("refused in an agent's environment ({var} is set): it is the user's, typed at a terminal"));
    }
    if !terminal {
        return Err("refused without a terminal: it is the user's, typed at one".into());
    }
    Ok(())
}

/// Who runs `devhub bucket stop` ([`crate::bucket::stop`]): main (`DEVHUB_AGENT=main`) or the user,
/// by the environment's variables, the working directory and whether stdin and stdout are a
/// terminal. Another agent, a lane (`DEVHUB_LANE`, an agent CLI's variable) or a lane's worktree
/// without a terminal is refused: a unit's stop is main's call or the user's.
#[cfg(feature = "checkout")]
pub(crate) fn stop_caller(vars: &[(String, String)], cwd: &std::path::Path, terminal: bool) -> Result<&'static str, String> {
    const WHO: &str = "only main (DEVHUB_AGENT=main) or the user may stop a bucket unit";
    let var = |k: &str| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    if let Some(agent) = var("DEVHUB_AGENT") {
        return if agent == "main" { Ok("main") } else { Err(format!("refused for agent `{agent}`: {WHO}")) };
    }
    if let Some(lane) = var("DEVHUB_LANE") {
        return Err(format!("refused for lane `{lane}`: {WHO}"));
    }
    if let Some((k, _)) = vars.iter().find(|(k, _)| k == "CLAUDECODE" || ["CLAUDE_CODE_", "CODEX_", "GROK_", "GEMINI_", "ANTIGRAVITY_"].iter().any(|p| k.starts_with(p))) {
        return Err(format!("refused in an agent's environment ({k} is set without DEVHUB_AGENT=main): {WHO}"));
    }
    let mut parts = cwd.components().map(|c| c.as_os_str().to_string_lossy().into_owned());
    let lane = parts.by_ref().find(|p| p == "wt.noindex").and(parts.next()).map(|l| l.strip_suffix(".slots").map(str::to_string).unwrap_or(l));
    match lane {
        Some(lane) if !terminal => Err(format!("refused from lane worktree `{lane}` without a terminal: {WHO}")),
        _ => Ok("user"),
    }
}

pub(crate) fn control() -> Result<Client, String> {
    let c = Client::new(Target::Unix(proto::control_socket()), "observe");
    c.set_ping_limit(CONTROL_PING_LIMIT);
    c.conn().map_err(|e| format!("no devhub master at {} (connect: {e}); `makepad devhub master start` starts one", proto::control_socket().display()))?;
    agent_seen(&c);
    Ok(c)
}

/// How long the master's connection may leave a ping unanswered before a command takes it for
/// lost and asks again ([`retry_master`]): six of the link's keepalives. The master's reader
/// answers pings whatever its services do, so only a process that holds the socket without
/// serving it is silent so long: a run that inherited a command's connection kept it open past
/// the master's exec into its next build, and a `live act` call waited on it for good (11-23).
const CONTROL_PING_LIMIT: std::time::Duration = std::time::Duration::from_secs(6 * makepad_remote::conn::KEEPALIVE.as_secs());

/// Submission waits out master restarts; application errors still stand.
pub(crate) fn retry_master<T>(call: impl FnMut() -> Result<T, String>) -> Result<T, String> {
    retry_master_wait(call, || {
        std::thread::sleep(Duration::from_secs(2));
        control().is_ok()
    })
}

/// [`retry_master`] for a call with a timeout (`live wait`, `live look`): `call` gets when the first
/// ask was made (wall ms), which every ask names (`since=`) so that the master counts the timeout
/// from it, not from each ask again: a `live wait <id> verdict 900` ran 29 min past it through
/// restarts (11-17). A master still away when the timeout is over ends the call here, with `spent`.
#[cfg(feature = "checkout")]
pub(crate) fn retry_master_until<T>(timeout: Duration, call: impl FnMut(u64) -> Result<T, String>, spent: impl Fn() -> String) -> Result<T, String> {
    asks_until(timeout, proto::wall_ms(), proto::wall_ms, call, spent, || {
        std::thread::sleep(Duration::from_secs(2));
        control().is_ok()
    })
}

/// [`retry_master_until`] from `since` on the clock `now`, with [`retry_master_wait`]'s `beat`.
#[cfg(feature = "checkout")]
pub(crate) fn asks_until<T>(timeout: Duration, since: u64, now: impl Fn() -> u64, mut call: impl FnMut(u64) -> Result<T, String>, spent: impl Fn() -> String, mut beat: impl FnMut() -> bool) -> Result<T, String> {
    let up = std::cell::Cell::new(true);
    retry_master_wait(|| {
        // a master that answers says itself whether the wait is over: what it waited for may be
        // there by now
        if !up.get() && now().saturating_sub(since) > timeout.as_millis() as u64 { return Err(spent()); }
        call(since)
    }, || {
        up.set(beat());
        up.get()
    })
}

/// `beat` waits a while and says whether the master answers now. Each change is said once, because
/// a call that stays open (`job wait`, `test --live`) can run for long after the master is back:
/// "waiting" as its last line read as a client stuck on a master that had been up for 18 min (11-05).
/// A cut call whose master answers at once (its restart in place: the dial waited on the socket it
/// kept open) is no "not reachable".
pub(crate) fn retry_master_wait<T>(mut call: impl FnMut() -> Result<T, String>, mut beat: impl FnMut() -> bool) -> Result<T, String> {
    let mut told = None;
    loop {
        match call() {
            Ok(v) => return Ok(v),
            Err(e) if e.starts_with("no devhub master at ") || link_cut(&e) => {
                let up = beat();
                if told != Some(up) {
                    eprintln!("{}", match (told, up) {
                        (_, false) => "master not reachable: waiting",
                        (None, true) => "the link was cut: asking again",
                        (Some(_), true) => "the master is back: asking again",
                    });
                    told = Some(up);
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// Asks of one node's service, one at a time, on one routed channel ([`ask`] routes each one:
/// [`makepad_remote::hub::Asking`]), opened at the first ask and again after an error.
pub struct NodeAsks {
    node: String,
    service: &'static str,
    ch: Option<hub::Asking>,
}

impl NodeAsks {
    pub fn new(node: &str, service: &'static str) -> NodeAsks {
        NodeAsks { node: node.to_string(), service, ch: None }
    }

    /// [`ask`] of the node's service through `c`, on this channel.
    pub fn ask(&mut self, c: &Client, line: &str) -> Result<Vec<String>, String> {
        let older = |e: String| older(Some(&self.node), self.service, e);
        let ch = match self.ch.take() {
            Some(ch) => ch,
            None => hub::Asking::open(c, &self.node, self.service).map_err(older)?,
        };
        let mut got = Vec::new();
        ch.ask(line, &mut |l| got.push(l.to_string())).map_err(older)?;
        self.ch = Some(ch);
        Ok(got)
    }
}

fn num(v: &Value, k: &str) -> f64 {
    match v.get(k) {
        Some(Value::Int(i)) => *i as f64,
        Some(Value::F64(f)) => *f,
        _ => 0.0,
    }
}


/// `ps` lines as the `ls` block of one machine: the machine, then each JIT with what it is up to.
pub fn render_ps(name: Option<&str>, lines: &[String], out: &mut String) {
    let mut m = crate::explorer::parse_ps("", lines);
    if let Some(n) = name {
        m.name = n.to_string();
    }
    render_machine(&m, out);
}

fn render_machine(m: &crate::explorer::MachineRow, out: &mut String) {
    if let Some(e) = &m.err {
        out.push_str(&format!("{}  error: {}\n", m.name, proto::clean(e, 200)));
        return;
    }
    let battery = m.battery.map_or(String::new(), |(level, charging)| format!("  battery {level}%{}", if charging { " charging" } else { "" }));
    out.push_str(&format!("{}  {}  load {:.1}/{}  mem {}/{} GB free{battery}  {} JITs\n", m.name, m.os, m.load1, m.cpus, m.mem_avail_mb / 1024, m.mem_total_mb / 1024, m.jits.iter().filter(|j| j.jit).count()));
    if let Some(hub) = &m.ai_hub {
        out.push_str(&format!("  {}\n", hub.line()));
    }
    for j in &m.jits {
        out.push_str(&format!("  {}\n", j.head()));
        let facts = j.facts();
        if !facts.is_empty() {
            out.push_str(&format!("      {facts}\n"));
        }
        for (kind, line, age) in j.recent.iter().take(2) {
            out.push_str(&format!("      {kind} {}s ago: {}\n", age, proto::clean(line, 160)));
        }
    }
}

/// Configured hubs that have stopped also count; unconfigured and unknown nodes do not
/// become false outage reports. Keep the denominator to hubs with a known serving status.
pub fn ai_hub_summary(machines: &[crate::explorer::MachineRow]) -> Option<String> {
    let hubs: Vec<_> = machines.iter().filter(|m| m.err.is_none() && m.ai_hub.as_ref().is_some_and(|h| h.serving.is_some())).collect();
    let down: Vec<_> = hubs.iter().filter(|m| m.ai_hub.as_ref().is_some_and(|h| h.serving == Some(false))).map(|m| proto::clean(&m.name, 64)).collect();
    if down.is_empty() {
        None
    } else {
        Some(format!("AI hub: {} of {} nodes not serving the fleet: {}", down.len(), hubs.len(), down.join(", ")))
    }
}

fn ls(c: &Client, only: Option<&str>) -> i32 {
    let mut out = String::new();
    let mut machines = Vec::new();
    if only.is_none_or(|o| o == local_name(c)) {
        match ask(c, None, "ps", "ps") {
            Ok(lines) => {
                let m = crate::explorer::parse_ps("", &lines);
                render_machine(&m, &mut out);
                machines.push(m);
            }
            Err(e) => out.push_str(&format!("this machine: {e}\n")),
        }
    }
    if has(c, "hosts") {
        for h in ask(c, None, "hosts", "hosts").unwrap_or_default() {
            let Ok(v) = makepad_strict_json::parse(h.as_bytes()) else { continue };
            if v.get("via").and_then(|x| x.as_str()) != Some("fleet") {
                continue;
            }
            let name = v.get("host").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if only.is_some_and(|o| o != name) {
                continue;
            }
            match ask(c, Some(&name), "ps", "ps") {
                Ok(lines) => {
                    let mut m = crate::explorer::parse_ps(&name, &lines);
                    m.name = name;
                    render_machine(&m, &mut out);
                    machines.push(m);
                }
                Err(e) => out.push_str(&format!("{name}  down: {}\n", proto::clean(&e, 160))),
            }
        }
        if has(c, "prof") {
            match ask(c, None, "prof", "prof --summary") {
                Ok(lines) => for line in lines {
                    if let Ok(v) = makepad_strict_json::parse(line.as_bytes()) {
                        if let Some(text) = v.get("text").and_then(|v| v.as_str()) { out.push_str(text); }
                        if let Some(e) = v.get("err").and_then(|v| v.as_str()) { out.push_str(&format!("last hour: unavailable ({e})\n")); }
                    }
                },
                Err(e) => out.push_str(&format!("last hour: unavailable ({e})\n")),
            }
        }
    }
    if let Some(summary) = ai_hub_summary(&machines) {
        println!("{summary}");
    }
    if let Ok(lines) = ask(c, None, "hot", "summary") {
        for line in lines { out.push_str(&crate::hot::render(&line, true)); }
    }
    print!("{out}");
    0
}

fn stream(c: &Client, json: bool, all: bool) -> i32 {
    let mut feed = c.watch();
    let mut stdout = std::io::stdout();
    loop {
        match feed.next(Duration::from_secs(5), 30) {
            Ok(Some((_, line))) => {
                let text = String::from_utf8_lossy(&line);
                let Some(r) = Record::parse(&text) else { continue };
                if !all && r.sev == Sev::Info {
                    continue;
                }
                let out = if json { r.to_json() } else { r.stream_line() };
                if writeln!(stdout, "{out}").and_then(|_| stdout.flush()).is_err() {
                    return 0;
                }
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("makepad devhub: {e}");
                return 1;
            }
        }
    }
}

pub(crate) fn local_name(c: &Client) -> String {
    ask(c, None, "ps", "ps")
        .ok()
        .and_then(|l| l.into_iter().next())
        .and_then(|l| makepad_strict_json::parse(l.as_bytes()).ok())
        .and_then(|v| v.get("machine").and_then(|m| m.as_str()).map(str::to_string))
        .unwrap_or_default()
}

/// The commands `devhub inspect --read-only` lets reach a JIT that no devhub lease started: they
/// read what it shows, what it logged and where it waits, and change nothing in it. No AI tool
/// call is one (a tool's risk is the app's to say, and a read tool still runs the app's code).
pub(crate) const READ_ONLY: [&str; 11] = ["help", "status", "log", "grab", "gseq", "why-hung", "stacks", "session", "panics", "events", "tools"];

/// Whether `cmd` only reads by that list. `session` does alone, or with `pending` or `view`; its other
/// words act: `session relaunch` restarts the app, `session view open` changes what it shows.
pub(crate) fn jit_reads(cmd: &[&str]) -> bool {
    match cmd {
        ["session"] | ["session", "pending" | "view"] => true,
        ["session", ..] | [] => false,
        [verb, ..] => READ_ONLY.contains(verb),
    }
}

/// One JIT of a machine as `devhub inspect` tells whose it is: the lease that started it, "" for
/// none (its discovery file's `lease`, the node hub's `ps`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Whose {
    pub pid: u32,
    pub app: String,
    pub lease: String,
}

/// The JITs of a `ps` answer (its machine line has no pid), with their leases.
pub(crate) fn whose_of_ps(lines: &[String]) -> Vec<Whose> {
    lines
        .iter()
        .filter_map(|l| makepad_strict_json::parse(l.as_bytes()).ok())
        .filter_map(|v| {
            let pid = u32::try_from(v.get("pid")?.as_u64()?).ok()?;
            let app = v.get("app")?.as_str()?.to_string();
            Some(Whose { pid, app, lease: v.get("lease").and_then(|l| l.as_str()).unwrap_or("").to_string() })
        })
        .collect()
}

/// The lease id of a run's lease mark (`<hub ledger dir>/<id>`, what `ps` and discovery files
/// carry): a WM session's hosted apps went unfound by their bare id (11-20).
#[cfg(feature = "checkout")]
pub(crate) fn lease_of_mark(mark: &str) -> &str {
    mark.rsplit('/').next().unwrap_or(mark)
}

/// The JITs of `machine` with their leases: this machine's from their discovery files (what
/// [`Client::connect`] reaches), another's from its hub's `ps`.
pub(crate) fn whose(c: &Client, machine: &str, here: bool) -> Result<Vec<Whose>, String> {
    if here {
        return Ok(makepad_remote::discovery::apps().into_iter().map(|a| Whose { pid: a.pid, lease: a.text("lease").unwrap_or_default(), app: a.app }).collect());
    }
    ask(c, Some(machine), "ps", "ps").map(|lines| whose_of_ps(&lines))
}

/// Why `devhub inspect` leaves `<machine>/<jit>` alone (None: the command goes). A JIT no devhub
/// lease started is a person's app or the machine's own (its WM, its AI hub), never a lane's, and
/// a lane's command must not reach the user's live app by a name it shares with the lane's own or
/// by a pid read off the wrong line: refused, with why. `--read-only` lets [`READ_ONLY`] reach it,
/// and holds a lease's JIT to them as well. By name, every JIT of that name must be a lease's.
pub(crate) fn leave_alone(jits: &[Whose], machine: &str, jit: &str, cmd: &[&str], read_only: bool) -> Option<String> {
    let reads = READ_ONLY.join(", ");
    if read_only && !jit_reads(cmd) {
        return Some(format!("`{}` is not a read: --read-only lets through only {reads}", cmd.join(" ")));
    }
    let named: Vec<&Whose> = jits.iter().filter(|j| j.pid.to_string() == jit || j.app == jit).collect();
    if named.is_empty() {
        return Some(format!("{machine} runs no JIT `{jit}` (`devhub ls {machine}` lists them)"));
    }
    let theirs: Vec<String> = named.iter().filter(|j| j.lease.is_empty()).map(|j| format!("{} {}", j.pid, j.app)).collect();
    if read_only || theirs.is_empty() {
        return None;
    }
    Some(format!(
        "{machine}/{jit} is no lease's ({}): no devhub lease started it, so it is a person's app or {machine}'s own, and devhub inspect leaves it alone. \
         A lane inspects what its own leases run; `--read-only` reads this one ({reads})",
        theirs.join(", ")
    ))
}

/// `devhub inspect`'s own words before its command: the target and the options `--lease L` and
/// `--read-only`, in any order (`w` without `inspect`): (target, lease, read-only, where the
/// command starts).
pub(crate) fn inspect_words<S: AsRef<str>>(w: &[S]) -> (Option<&str>, Option<&str>, bool, usize) {
    let (mut target, mut lease, mut read_only, mut i) = (None, None, false, 0);
    while i < w.len() {
        match w[i].as_ref() {
            "--lease" if i + 1 < w.len() => {
                lease = Some(w[i + 1].as_ref());
                i += 2;
            }
            "--read-only" => {
                read_only = true;
                i += 1;
            }
            t if target.is_none() => {
                target = Some(t);
                i += 1;
            }
            _ => break,
        }
    }
    (target, lease, read_only, i)
}

/// Whether `devhub inspect` answers `words` on its own client of the app (through the hub when it
/// runs elsewhere), not as a command of the app's: the app's AI tools (`tools`, `call
/// <service>.<tool> ..`, its `app` service) and a grab or another command read from its frames,
/// which the app has no command for.
pub(crate) fn answered_here(words: &[String]) -> bool {
    makepad_remote::app::app_request_of(&words.join(" ")).is_some() || makepad_remote::app::client_side(words)
}

/// A native app's refusal of the requested JIT thread command.
pub(crate) fn unknown_thread_command(verb: &str, line: &str) -> bool {
    if !line.starts_with("{\"err\":") || !matches!(verb, "why-hung" | "hang" | "stacks" | "threads") {
        return false;
    }
    let Ok(v) = makepad_strict_json::parse(line.as_bytes()) else { return false };
    v.get("err").and_then(|e| e.as_str()).and_then(|e| e.strip_prefix("unknown command `"))
        .and_then(|s| s.split_once('`')).is_some_and(|(unknown, rest)| unknown == verb && (rest.is_empty() || rest.starts_with(':')))
}

/// The inspect reply when the app has no such command. An empty or failed OS view is an error.
pub(crate) fn native_thread_view(app: &str, verb: &str, view: Result<Vec<String>, String>) -> Vec<String> {
    let mut out = vec![format!("({app} answers no {verb}: a native build, not a JIT; its threads as the OS sees them)")];
    match view {
        Ok(lines) if !lines.is_empty() => out.extend(lines),
        Ok(_) => out.push(r#"{"err":"procview gave no lines"}"#.into()),
        Err(e) => out.push(format!("{{\"err\":{}}}", makepad_remote::json_str(&e))),
    }
    out
}

fn inspect(c: &Client, args: &[String]) -> i32 {
    let (target, _, read_only, at) = inspect_words(args);
    let words = &args[at..];
    let Some((machine, app)) = target.and_then(|t| t.split_once('/')).filter(|_| !words.is_empty()) else {
        eprintln!("makepad devhub inspect: <machine>/<pid|app> [--read-only] <command...>");
        return 2;
    };
    let local = machine == local_name(c);
    let cmd: Vec<&str> = words.iter().map(String::as_str).collect();
    match whose(c, machine, local).map(|jits| leave_alone(&jits, machine, app, &cmd, read_only)) {
        Ok(None) => {}
        Ok(Some(why)) => {
            eprintln!("makepad devhub inspect: {why}");
            return 2;
        }
        Err(e) => {
            eprintln!("makepad devhub inspect: whose {machine}/{app} is: {e}");
            return 2;
        }
    }
    let line = words.join(" ");
    let verb = line.split_whitespace().next().unwrap_or("");
    let mut had_err = false;
    let mut native = false;
    let mut local_pid = None;
    let mut print = |l: &str| {
        if unknown_thread_command(verb, l) {
            native = true;
        } else {
            had_err |= l.starts_with("{\"err\":");
            println!("{l}");
        }
        true
    };
    let request = makepad_remote::app::app_request_of(&line);
    let here = answered_here(words);
    let r = if let Some(Err(usage)) = &request {
        Err(usage.clone())
    } else if local {
        // this machine: the JIT's own socket, exactly `makepad inspect`
        match Client::connect(app) {
            Ok(j) if here => makepad_remote::app::run_printed(&j, words, &mut print).map(|_| ()).map_err(|e| e.to_string()),
            Ok(j) => j.cmd(&line).map_err(|e| e.to_string()).map(|lines| {
                local_pid = j.conn().ok().map(|c| c.peer().serving_pid).filter(|p| *p != 0);
                for l in lines {
                    match l {
                        Ok(l) => {
                            print(&l);
                        }
                        Err(e) => {
                            eprintln!("makepad devhub: {e}");
                            break;
                        }
                    }
                }
            }),
            Err(e) => Err(e.to_string()),
        }
    } else if let Some(Ok(request)) = &request {
        hub::ask_app(c, &format!("{machine}:{app}"), request, &mut print).map(|_| ())
    } else if here {
        makepad_remote::app::run_printed(&Client::routed(c, &format!("{machine}:{app}")), words, &mut print).map(|_| ()).map_err(|e| e.to_string())
    } else {
        hub::ask(c, &format!("{machine}:{app}"), "cmd", "", &line, &mut print).map(|_| ())
    };
    match r {
        Ok(()) if native => {
            let who = local_pid.map(|p| p.to_string());
            let view = ask(c, (!local).then_some(machine), "procview", &format!("procview {}", who.as_deref().unwrap_or(app)));
            lines_out(Ok(native_thread_view(app, verb, view)), false) | i32::from(had_err)
        }
        Ok(()) if had_err => 1,
        Ok(()) => 0,
        Err(e) => {
            eprintln!("makepad devhub: {}", box_link((!local).then_some(machine), e));
            2
        }
    }
}

fn reply(c: &Client, id: &str, status: &str, msg: &str) -> i32 {
    // the hub routes it: the master to the machine the request came from
    lines_out(ask(c, None, "reply", &format!("{id} {status} {msg}")), false)
}

fn help_text() -> String {
    #[cfg(feature = "checkout")]
    let orch = format!("{}\n{}", crate::orch::cli::HELP, crate::orch::ci::HELP);
    #[cfg(not(feature = "checkout"))]
    let orch = String::new();
    format!("{HELP}\n{}\n{}\n{orch}\n{}\n{}\n{}", crate::lease::client::HELP, crate::sync::help(), crate::ask::HELP, crate::preview::HELP, crate::design::HELP)
}

/// The words a help request asks about: `help <words>`, `<words> --help`, `<word> help`; they end
/// at the first flag. None: no help asked. What follows `--` is the command's, and so is what
/// follows the name of a command that hands its words on (an app's own `help`).
fn help_words<'a>(a: &[&'a str]) -> Option<Vec<&'a str>> {
    match a {
        ["help", words @ ..] => return Some(words.to_vec()),
        [word, "help"] => return Some(vec![*word]),
        _ => {}
    }
    let own = &a[..a.iter().position(|w| *w == "--").unwrap_or(a.len())];
    let at = own.iter().position(|w| matches!(*w, "--help" | "-h"))?;
    let hands_on: [&[&str]; 5] = [&["inspect"], &["job", "inspect"], &["live", "act"], &["launch"], &["reply"]];
    if hands_on.iter().any(|name| own.starts_with(name) && at > name.len()) {
        return None;
    }
    Some(own[..at].iter().take_while(|w| !w.starts_with('-')).copied().collect())
}

/// One command's entry in the help: its lines, and the names it answers to.
struct HelpEntry<'a> {
    lines: Vec<&'a str>,
    names: Vec<Vec<&'a str>>,
}

/// An entry starts two spaces in; deeper lines continue it. `makepad ci:` starts a section whose
/// entries leave out that word.
fn help_entries(text: &str) -> Vec<HelpEntry<'_>> {
    let mut entries: Vec<HelpEntry> = Vec::new();
    let (mut section, mut open) = (None, false);
    for line in text.lines() {
        match line.strip_prefix("  ") {
            Some(rest) if rest.starts_with(' ') => {
                if open { entries.last_mut().unwrap().lines.push(line); }
            }
            Some(rest) if !rest.is_empty() => {
                entries.push(HelpEntry { lines: vec![line], names: help_names(rest, section) });
                open = true;
            }
            _ => {
                open = false;
                section = line.strip_prefix("makepad ").and_then(|l| l.strip_suffix(':'));
            }
        }
    }
    entries
}

/// The names in an entry's head (up to the gap before its description): each ` | ` form's words
/// up to its first argument; a later form may leave out the first word (`land hold <b> | unhold <b>`).
fn help_names<'a>(head: &'a str, section: Option<&'a str>) -> Vec<Vec<&'a str>> {
    let mut names: Vec<Vec<&str>> = Vec::new();
    for form in head.split("  ").next().unwrap_or("").split(" | ") {
        let name: Vec<&str> = form.split_whitespace().take_while(|w| !w.starts_with(['<', '[', '-'])).collect();
        if let Some(first) = names.first().and_then(|n| n.first()).copied().filter(|f| name.first() != Some(f)) {
            names.push(std::iter::once(first).chain(name.iter().copied()).collect());
        }
        names.push(name);
    }
    if let Some(section) = section {
        for name in &mut names { name.insert(0, section); }
    }
    names
}

/// The lines of every entry that answers to the words; arguments after a command's name
/// (`test <lane> <pkg> --help`) fall away: the longest run of the words that names something.
fn help_for<'a>(text: &'a str, words: &[&str]) -> Vec<&'a str> {
    let entries = help_entries(text);
    for n in (1..=words.len()).rev() {
        let words = &words[..n];
        let lines: Vec<&str> = entries.iter()
            .filter(|e| e.names.iter().any(|name| words.len() <= name.len() && words.iter().zip(name).all(|(w, part)| part.split('|').any(|p| p == *w))))
            .flat_map(|e| e.lines.iter().copied()).collect();
        if !lines.is_empty() { return lines; }
    }
    Vec::new()
}

fn help(words: &[&str]) -> i32 {
    let text = help_text();
    if words.is_empty() {
        println!("{text}");
        return 0;
    }
    let lines = help_for(&text, words);
    if lines.is_empty() {
        eprintln!("makepad devhub: no command `{}`; `makepad devhub help` lists them all", words.join(" "));
        return 2;
    }
    println!("{}", lines.join("\n"));
    0
}

/// `makepad observe <args>`; returns the exit code.
pub fn main(args: &[String]) -> i32 {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    if a.is_empty() {
        println!("{}", help_text());
        return 2;
    }
    if let Some(words) = help_words(&a) {
        return help(&words);
    }
    if a.first() == Some(&"serve") {
        return serve(&a[1..]);
    }
    #[cfg(all(unix, feature = "checkout"))]
    if a == ["master", "start"] {
        return master_start();
    }
    if a == ["master", "who"] {
        return master_who();
    }
    if a == ["log-stamp"] {
        return crate::logstamp::log_stamp();
    }
    // the master's jobs first: `lanes` (the lane view) is theirs, `lanes now` the merge bot's
    #[cfg(feature = "checkout")]
    if let Some(code) = crate::orch::cli::main(&a) {
        return code;
    }
    #[cfg(feature = "checkout")]
    if let Some(code) = crate::orch::ci::cli(&a) {
        return code;
    }
    if let Some(code) = crate::sync::cli(&a) {
        return code;
    }
    if let Some(code) = crate::lease::cli(&a) {
        return code;
    }
    if a.first() == Some(&"cache") {
        return cache(&a[1..]);
    }
    if a.first() == Some(&"reports") {
        return crate::reports::cli(&a[1..]);
    }
    if a.first() == Some(&"ask") {
        return crate::ask::cli(&a[1..]);
    }
    if a.first() == Some(&"preview") {
        return crate::preview::cli(&a[1..]);
    }
    if a.first() == Some(&"design") {
        return crate::design::cli(&a[1..]);
    }
    if a.first() == Some(&crate::gate::WORD) {
        return crate::gate::forward(&a[1..]);
    }
    if a.first() == Some(&"serial") {
        return crate::serial::cli(&a[1..]);
    }
    let c = match if matches!(a.as_slice(), ["land", "wait", _]) { retry_master(control) } else { control() } {
        Ok(c) => c,
        Err(e) => {
            eprintln!("makepad devhub: {e}");
            return 2;
        }
    };
    match a.as_slice() {
        ["land", rest @ ..] => land(&c, rest),
        #[cfg(feature = "checkout")]
        ["bucket", rest @ ..] => bucket(&c, rest),
        ["history", rest @ ..] if matches!(rest.first(), Some(&("history" | "exact" | "rows" | "buckets" | "landings"))) => {
            let t = std::time::Instant::now();
            let line = rest.iter().filter(|w| **w != "--json").copied().collect::<Vec<_>>().join(" ");
            match ask(&c, None, crate::lease::panel::SERVICE, &line) {
                Ok(lines) => {
                    let err = lines.iter().any(|l| l.starts_with("{\"err\""));
                    for l in &lines { println!("{l}"); }
                    if !rest.contains(&"--json") { eprintln!("{} lines in {} ms", lines.len(), t.elapsed().as_millis()); }
                    i32::from(err)
                }
                Err(e) => { eprintln!("makepad devhub history: {e}"); 2 }
            }
        }
        ["ls", rest @ ..] => ls(&c, rest.first().copied()),
        ["hot", rest @ ..] if rest.is_empty() || *rest == ["--json"] => match ask(&c, None, "hot", "summary") {
            Ok(lines) => {
                for line in lines { if rest.contains(&"--json") { println!("{line}"); } else { print!("{}", crate::hot::render(&line, false)); } }
                0
            }
            Err(e) => { eprintln!("makepad devhub hot: {e}"); 2 }
        },
        ["stream", rest @ ..] => stream(&c, rest.contains(&"--json"), rest.contains(&"--all")),
        ["inspect", _, _, ..] => inspect(&c, &args[1..]),
        ["reply", id, status, msg @ ..] => reply(&c, id, status, &msg.join(" ")),
        ["inbox", rest @ ..] => match inbox_window(rest) {
            Ok(window) => lines_out(ask(&c, None, "inbox", if rest.contains(&"--all") { "list all" } else { "list" }).map(|l| seen_within(l, window, proto::wall_ms())), true),
            Err(e) => {
                eprintln!("makepad devhub inbox: {e}");
                2
            }
        },
        ["show", id] => lines_out(ask(&c, None, "inbox", &format!("show {}", id.trim_start_matches("id="))), false),
        ["clear", id] => lines_out(ask(&c, None, "inbox", &format!("clear {id}")), false),
        ["seen", id] => lines_out(ask(&c, None, "inbox", &format!("seen {id}")), false),
        ["top", node, rest @ ..] => match ask(&c, if *node == local_name(&c) { None } else { Some(node) }, "top", &format!("top {}", rest.first().unwrap_or(&"12"))) {
            Ok(lines) => {
                let mut out = String::new();
                crate::top::render(&lines, &mut out);
                print!("{out}");
                0
            }
            Err(e) => {
                eprintln!("makepad devhub top: {node}: {e}");
                2
            }
        },
        ["log", target, rest @ ..] => {
            let Some((node, who)) = target.split_once('/') else {
                eprintln!("makepad devhub log <node>/<pid|app> [n]");
                return 2;
            };
            let who = who.rsplit('#').next().unwrap_or(who);
            match ask(&c, Some(node), "jitlog", &format!("jitlog {who} {}", rest.first().unwrap_or(&"40"))) {
                Ok(lines) => {
                    let mut code = 0;
                    for l in lines {
                        let Ok(v) = makepad_strict_json::parse(l.as_bytes()) else { continue };
                        if let Some(t) = v.get("line").and_then(|x| x.as_str()) {
                            println!("{t}");
                        } else if let Some(p) = v.get("log").and_then(|x| x.as_str()) {
                            eprintln!("== {node}:{p}");
                        } else if let Some(e) = v.get("err").and_then(|x| x.as_str()) {
                            eprintln!("makepad devhub log: {node}: {e}");
                            code = 1;
                        }
                    }
                    code
                }
                Err(e) => {
                    eprintln!("makepad devhub log: {node}: {e}");
                    2
                }
            }
        }
        ["hubs", rest @ ..] if has(&c, "hosts") => match ask(&c, None, "hosts", "hosts") {
            Ok(l) => {
                for l in &l {
                    match makepad_strict_json::parse(l.as_bytes()).ok().filter(|_| !rest.contains(&"--json")) {
                        Some(v) => {
                            let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
                            let tail = match s("state").as_str() {
                                "up" => format!("up  {:.1} ms", num(&v, "rtt_ms")),
                                st => format!("{st}  {}", proto::clean(&s("err"), 120)),
                            };
                            println!("{:<10} {:<22} {tail}", s("host"), s("addr"));
                        }
                        None => println!("{l}"),
                    }
                }
                0
            }
            Err(e) => {
                eprintln!("makepad devhub: {e}");
                2
            }
        },
        ["hubs", ..] => match ask(&c, None, "peers", "peers") {
            Ok(l) => {
                l.iter().for_each(|l| println!("{l}"));
                0
            }
            Err(e) => {
                eprintln!("makepad devhub: {e}");
                2
            }
        },
        _ => {
            eprintln!("{HELP}");
            2
        }
    }
}

/// Prints a lines answer (`text`: inbox rows as their stream line).
/// `inbox`'s `--since <n>s|m|h`: the window in ms (None: every entry).
fn inbox_window(args: &[&str]) -> Result<Option<u64>, String> {
    let Some(at) = args.iter().position(|a| *a == "--since") else { return Ok(None) };
    let arg = args.get(at + 1).ok_or("--since needs a window: 20m, 2h, 90s")?;
    let (n, unit) = arg.split_at(arg.find(|c: char| !c.is_ascii_digit()).unwrap_or(arg.len()));
    let n: u64 = n.parse().map_err(|_| format!("--since {arg}: not <n>s|m|h"))?;
    let ms = match unit {
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        _ => return Err(format!("--since {arg}: not <n>s|m|h")),
    };
    Ok(Some(n * ms))
}

/// The inbox lines last seen within `window` ms of `now_ms` (an entry's `last_ms`, a full time:
/// its line's time of day cannot tell yesterday from today).
fn seen_within(lines: Vec<String>, window: Option<u64>, now_ms: u64) -> Vec<String> {
    let Some(window) = window else { return lines };
    lines.into_iter().filter(|l| makepad_strict_json::parse(l.as_bytes()).ok().and_then(|v| v.get("last_ms").and_then(|t| t.as_u64())).is_some_and(|t| t + window >= now_ms)).collect()
}

fn lines_out(r: Result<Vec<String>, String>, text: bool) -> i32 {
    match r {
        Ok(lines) => {
            let mut code = 0;
            for l in lines {
                code |= l.starts_with("{\"err\":") as i32;
                let shown = text
                    .then(|| makepad_strict_json::parse(l.as_bytes()).ok())
                    .flatten()
                    .and_then(|v| Some(format!("{}{}", v.get("line")?.as_str()?, match v.get("count").and_then(|c| c.as_u64()) { Some(n) if n > 1 => format!("  x{n}"), _ => String::new() })));
                println!("{}", shown.unwrap_or(l));
            }
            code
        }
        Err(e) => {
            eprintln!("makepad devhub: {e}");
            2
        }
    }
}

/// `serve [--node <conf>]`: the hub core without a window or tray (tests, ssh sessions).
fn serve(args: &[&str]) -> i32 {
    // before it starts anything: a run gets the handles it is given, never one of the hub's (the
    // app's start does the same)
    crate::os::keep_handles_to_self();
    // (no process the hub starts shows an error window on the box's desktop)
    crate::os::quiet_errors();
    crate::procinfo::reap_inherited();
    let log: crate::trust::Log = std::sync::Arc::new(|l: &str| eprintln!("{l}"));
    let trust = |name: &str| -> Option<std::sync::Arc<dyn crate::trust::Trust>> {
        match crate::trust::FleetTrust::load(name) {
            Ok(t) => Some(std::sync::Arc::new(t)),
            Err(e) => {
                eprintln!("devhub: {e}: this machine's JITs only");
                None
            }
        }
    };
    // the conf is read before the hub settles in its home (a relative path names the caller's dir)
    let conf = match args {
        ["--node", conf] => Some(makepad_devhub_conf::NodeConf::load(std::path::Path::new(conf))),
        _ => None,
    };
    if let Err(e) = proto::settle_cwd() {
        eprintln!("devhub: {e}");
        return 1;
    }
    match args {
        ["--node", _] => {
            let conf = conf.expect("read above");
            // (a node's start says where its time went)
            crate::node::start_timing();
            let t = crate::node::start_step("its trust", || trust(&conf.name));
            match crate::node::Node::start(conf, t, log) {
                Ok(n) => {
                    eprintln!("devhub: node {} up; {}", n.conf.name, crate::node::lan_said(&n.lan));
                    loop {
                        std::thread::park();
                    }
                }
                Err(e) => {
                    eprintln!("devhub: {e}");
                    1
                }
            }
        }
        [] => {
            #[cfg(all(unix, feature = "checkout"))]
            if let Err(e) = crate::logstamp::stamp_output(crate::logstamp::stamper, &proto::home().join("master.log")) {
                eprintln!("devhub: the master's log goes on without times: {e}");
            }
            let name = std::env::var("MAKEPAD_DEVHUB_NAME").ok().filter(|n| makepad_devhub_conf::valid_name(n)).unwrap_or_else(|| "mac".into());
            match crate::master::Master::start(&name, makepad_devhub_conf::HITCH_MS, trust(&name), std::sync::Arc::new(|_r| {})) {
                Ok(_m) => {
                    eprintln!("devhub: master {name} up; control {}", proto::control_socket().display());
                    loop {
                        std::thread::park();
                    }
                }
                Err(e) => {
                    eprintln!("devhub: {e}");
                    1
                }
            }
        }
        _ => {
            eprintln!("devhub serve [--node <conf>]");
            2
        }
    }
}

/// `cache [ls|clear] [--node <n>] [--app <package>] [--force]`: a machine's JIT cache, through
/// its hub's `jitcache` service (this machine's runs in this process when no hub runs here).
fn cache(args: &[&str]) -> i32 {
    let (mut verb, mut node, mut app, mut force, mut dir) = ("plan", None, None, false, None);
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "ls" | "plan" => verb = "plan",
            "clear" => verb = "clear",
            "--force" => force = true,
            "--node" if i + 1 < args.len() => {
                node = Some(args[i + 1]);
                i += 1;
            }
            "--app" if i + 1 < args.len() => {
                app = Some(args[i + 1]);
                i += 1;
            }
            "--dir" if i + 1 < args.len() => {
                dir = Some(args[i + 1]);
                i += 1;
            }
            _ => {
                eprintln!("makepad devhub cache [ls|clear] [--node <n>] [--app <package>] [--dir <run dir>] [--force]");
                return 2;
            }
        }
        i += 1;
    }
    let line = format!("jitcache {verb}{}{}{}", app.map_or(String::new(), |a| format!(" app={a}")), dir.map_or(String::new(), |d| format!(" dir={d}")), if force { " force" } else { "" });
    let answer = match control() {
        Ok(c) => {
            let target = node.filter(|n| *n != local_name(&c));
            ask(&c, target, "jitcache", &line)
        }
        Err(e) if node.is_some() => Err(e),
        Err(_) => {
            let mut out = Vec::new();
            crate::jitcache::service(&makepad_devhub_conf::default_machine_name(), &line, &mut out, &|_| {});
            Ok(out)
        }
    };
    let who = node.unwrap_or("this machine");
    let lines = match answer {
        Ok(l) => l,
        Err(e) => {
            eprintln!("makepad devhub cache: {who}: {e}");
            return 2;
        }
    };
    let mut code = 0;
    for l in &lines {
        let Ok(v) = makepad_strict_json::parse(l.as_bytes()) else { continue };
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let n = |k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
        if let Some(e) = v.get("err").and_then(|x| x.as_str()) {
            eprintln!("makepad devhub cache: {who}: {e}");
            code = 1;
        } else if v.get("kept_bytes").is_some() {
            let users: Vec<String> = v
                .get("users")
                .and_then(|u| u.as_arr())
                .map(|u| u.iter().filter_map(|x| Some(format!("{}#{}", x.get("app")?.as_str()?, x.get("pid")?.as_u64()?))).collect())
                .unwrap_or_default();
            let busy = match (users.is_empty(), n("held")) {
                (false, _) => format!("  in use by {}", users.join(", ")),
                (true, h) if h > 0 => "  in use (a makepad run/check/test process)".to_string(),
                _ => String::new(),
            };
            println!("{}/{{{}}}  {} in {} files ({} kept){busy}", s("dir"), crate::jitcache::CLEARED.join(","), crate::jitcache::human(n("bytes")), n("files"), crate::jitcache::human(n("kept_bytes")));
        } else if v.get("total_bytes").is_some() {
            println!("{who}: a clear removes only those folders (never ~/.cargo, target/ builds, downloaded packages or sources)");
            println!("{who}: a clear frees {} in {} cache{}; the next start is cold{}", crate::jitcache::human(n("total_bytes")), n("caches"), if n("caches") == 1 { "" } else { "s" }, if v.get("in_use").and_then(|x| x.as_bool()) == Some(true) { " (in use: clear needs --force)" } else { "" });
        } else if v.get("removed_files").is_some() {
            println!("{}  removed {} files, {}{}", s("dir"), n("removed_files"), crate::jitcache::human(n("freed")), if n("skipped") > 0 { format!(", {} skipped (in use)", n("skipped")) } else { String::new() });
        } else if v.get("freed").is_some() {
            println!("{who}: {}", s("line"));
        }
    }
    #[cfg(feature = "checkout")]
    if verb == "plan" && node.is_none() && app.is_none() && dir.is_none() {
        if let Ok(c) = control() {
            cache_fleet(&c);
        }
    }
    code
}

/// The other machines' JIT caches, one line each, with the dev store of their overlay leases:
/// what grows on the boxes, without asking them one by one.
#[cfg(feature = "checkout")]
fn cache_fleet(c: &Client) {
    let Ok(nodes) = crate::sync::fleet_nodes(c) else { return };
    let local = local_name(c);
    let answers: Vec<(String, Result<Vec<String>, String>)> = std::thread::scope(|s| {
        let asks: Vec<_> = nodes.into_iter().filter(|n| *n != local).map(|n| s.spawn(move || {
            let a = ask(c, Some(&n), "jitcache", "jitcache plan");
            (n, a)
        })).collect();
        asks.into_iter().filter_map(|a| a.join().ok()).collect()
    });
    let human = crate::jitcache::human;
    for (n, a) in answers {
        let sum = a.as_ref().ok().and_then(|l| l.iter().filter_map(|l| makepad_strict_json::parse(l.as_bytes()).ok()).find(|v| v.get("total_bytes").is_some()));
        match (sum, a) {
            (Some(v), _) => {
                let bytes = |k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
                println!("{n}: {} in {} caches, of it the dev store {}", human(bytes("total_bytes")), bytes("caches"), human(bytes("dev_bytes")));
            }
            (None, Err(e)) => println!("{n}: {e}"),
            (None, Ok(_)) => println!("{n}: no answer"),
        }
    }
}

#[cfg(feature = "checkout")]
fn bucket(c: &Client, args: &[&str]) -> i32 {
    let asked = match args {
        ["run", name] => Some(format!("run {name}")),
        // a human or a lane closes an intermittent red `devhub bucket` says
        ["clear", key @ ..] if !key.is_empty() => Some(format!("clear {}", key.join(" "))),
        ["stop", run, unit, why @ ..] => {
            use std::io::IsTerminal;
            let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
            let by = match stop_caller(&std::env::vars().collect::<Vec<_>>(), &std::env::current_dir().unwrap_or_default(), terminal) {
                Ok(by) => by,
                Err(e) => { eprintln!("makepad devhub bucket stop: {e}"); return 2; }
            };
            Some(format!("stop {}", makepad_strict_json::obj(vec![("run", makepad_strict_json::s(*run)), ("unit", makepad_strict_json::s(*unit)), ("why", makepad_strict_json::s(why.join(" "))), ("by", makepad_strict_json::s(by))]).to_json()))
        }
        _ => None,
    };
    if let Some(asked) = asked {
        let lines = match ask(c, None, "bucket", &asked) {
            Ok(lines) => lines,
            Err(e) => { eprintln!("makepad devhub bucket: {e}"); return 2; }
        };
        let v = lines.first().and_then(|l| makepad_strict_json::parse(l.as_bytes()).ok());
        return match v.as_ref().and_then(|v| v.get("said")).and_then(Value::as_str) {
            Some(said) => { println!("{said}"); 0 }
            None => { eprintln!("makepad devhub bucket: {}", v.as_ref().and_then(|v| v.get("error")).and_then(Value::as_str).unwrap_or("no answer")); 2 }
        };
    }
    if !matches!(args, [] | ["status"]) {
        eprintln!("makepad devhub bucket [status] | bucket run <bucket> | bucket clear <unit key> | bucket stop <run> <unit> [why]");
        return 2;
    }
    let lines = match ask(c, None, "bucket", "status") {
        Ok(lines) => lines,
        Err(e) => { eprintln!("makepad devhub bucket: {e}"); return 2; }
    };
    let ago = crate::orch::age;
    for line in lines {
        let Ok(v) = makepad_strict_json::parse(line.as_bytes()) else { continue };
        let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let since = |units: Option<&Value>| match units {
            Some(Value::Obj(units)) => units.iter().map(|(unit, who)| format!("{unit} ({})", crate::bucket::still_since(who.as_str().unwrap_or("?")))).collect::<Vec<_>>().join(", "),
            _ => String::new(),
        };
        // what a bucket is at now: running or queued since when, and what it waits for
        if let Some(now) = v.get("now").and_then(Value::as_str) {
            println!("{now}");
            continue;
        }
        if let Some(name) = v.get("still_failing").and_then(Value::as_str) {
            // each with the log of its last look, the failure's own lines in it; what says the
            // red may be old comes first, before the landings it is laid to
            let units = match v.get("units") {
                Some(Value::Obj(units)) => units.iter().map(|(unit, who)| {
                    let log = v.get("logs").and_then(|l| l.get(unit)).and_then(Value::as_str).filter(|l| !l.is_empty()).map_or(String::new(), |l| format!("; log {l}"));
                    let ms = |p: &Value, k: &str| p.get(k).and_then(Value::as_u64).unwrap_or(0);
                    let mut marks = Vec::new();
                    // its package changed after the run that said it
                    if let Some(c) = v.get("changed").and_then(|l| l.get(unit)) {
                        let more = match ms(c, "n") { 0 | 1 => String::new(), n => format!(", {n} landings in all") };
                        marks.push(format!("{} changed since that run: {} {} ago{more}", text(c, "package"), text(c, "first"), ago(ms(c, "first_ms"))));
                    }
                    let marks = if marks.is_empty() { String::new() } else { format!("[{}] ", marks.join("; ")) };
                    format!("{unit} {marks}({}{log})", crate::bucket::few(&crate::bucket::still_since(who.as_str().unwrap_or("?")), 3))
                }).collect::<Vec<_>>().join(", "),
                _ => String::new(),
            };
            println!("{name} STILL FAILING: {units}");
            if let Some(Value::Obj(outputs)) = v.get("outputs") {
                for file in outputs.iter().flat_map(|(_, files)| files.as_arr().unwrap_or_default()) {
                    let test = text(file, "test");
                    let named = if test.is_empty() { String::new() } else { format!(" :: {test}") };
                    println!("    {}{named}: {}", text(file, "unit"), text(file, "path"));
                }
            }
            continue;
        }
        // a test red again at its red tip that a later run passed: until cleared or green again
        if let Some(name) = v.get("intermittent").and_then(Value::as_str) {
            let ms = v.get("ms").and_then(Value::as_u64).unwrap_or(0);
            println!("{name} INTERMITTENT: {} (reproduced at {}, passed at {}; {} ago; tip log {}; `makepad devhub bucket clear {}` when it is understood)",
                text(&v, "key"), text(&v, "at"), text(&v, "passed"), ago(ms), text(&v, "log"), text(&v, "key"));
            continue;
        }
        // when each bucket's last run ended, and how
        if let Some(Value::Obj(last)) = v.get("last_runs") {
            // (a run after its last verdict that had none: said first, so "27h ago" is not read as
            // the bucket not running, 11-20)
            let runs = last.iter().map(|(name, r)| {
                // a failed run's reds since: passed by a later run of another bucket, or their
                // package changed after it (as a STILL FAILING line marks an open one)
                let ms = |v: &Value, k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
                let reds = match r.get("reds") {
                    Some(Value::Obj(reds)) => reds.iter().map(|(unit, m)| {
                        let mut marks = Vec::new();
                        if let Some(by) = m.get("passed").and_then(Value::as_str) { marks.push(format!("passed since in {by} {} ago", ago(ms(m, "passed_ms")))); }
                        if let Some(c) = m.get("changed") { marks.push(format!("{} changed since that run: {} {} ago", text(c, "package"), text(c, "first"), ago(ms(c, "first_ms")))); }
                        format!("{unit} {}", marks.join(", "))
                    }).collect::<Vec<_>>(),
                    _ => Vec::new(),
                };
                let reds = if reds.is_empty() { String::new() } else { format!(" ({})", reds.join("; ")) };
                let verdict = r.get("ended_ms").and_then(Value::as_u64).map(|ms| format!("{} ago {}{}", ago(ms), if r.get("ok").and_then(Value::as_bool) == Some(true) { "ok" } else { "FAILED" }, reds));
                match (r.get("no_verdict"), verdict) {
                    (Some(n), verdict) => format!("{name} {} ago no verdict ({}){}", ago(n.get("ended_ms").and_then(Value::as_u64).unwrap_or(0)),
                        crate::proto::clean(n.get("why").and_then(Value::as_str).unwrap_or(""), 60), verdict.map_or(String::new(), |v| format!(", its last verdict {v}"))),
                    (None, verdict) => format!("{name} {}", verdict.unwrap_or_default()),
                }
            }).collect::<Vec<_>>();
            println!("last runs: {}", runs.join(", "));
            continue;
        }
        let tip = v.get("tip").map(|p| crate::state::Pair::new(&text(p, "work"), &text(p, "main")).short()).unwrap_or_default();
        let ok = v.get("ok").and_then(Value::as_bool) == Some(true);
        let failing = v.get("failing").and_then(Value::as_arr).map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")).unwrap_or_default();
        let labels = v.get("landings").and_then(Value::as_arr).map(|a| a.iter()
            .filter(|l| l.get("units").and_then(Value::as_arr).is_some_and(|u| !u.is_empty()))
            .map(|l| text(l, "label")).collect::<Vec<_>>().join(", ")).unwrap_or_default();
        let still = since(v.get("still"));
        let still = if still.is_empty() { still } else { format!("; not rerun: {still}") };
        println!("{} {tip} {} {failing}{}{still}", text(&v, "bucket"), if ok { "ok" } else { "FAILED" }, if labels.is_empty() { String::new() } else { format!(": {labels}") });
        // a failing unit's own lines (its errors, its tests' panics, the tests a hung one still
        // ran), then its command
        let errors: &[(String, Value)] = match v.get("errors") { Some(Value::Obj(units)) => units, _ => &[] };
        let panics: &[(String, Value)] = match v.get("panics") { Some(Value::Obj(units)) => units, _ => &[] };
        if let Some(Value::Obj(units)) = v.get("repro") {
            for (unit, cmd) in units {
                for l in errors.iter().chain(panics).filter(|(e, _)| crate::bucket::unit_key(e) == *unit).flat_map(|(_, l)| l.as_arr().unwrap_or_default()).filter_map(Value::as_str).take(3) {
                    println!("    {unit}: {l}");
                }
                if let Some(cmd) = cmd.as_str() { println!("    {}", crate::bucket::repro_said(unit, cmd)); }
            }
        }
        let keys: std::collections::BTreeSet<_> = v.get("failing").and_then(Value::as_arr).unwrap_or_default()
            .iter().filter_map(Value::as_str).map(crate::bucket::unit_key).collect();
        for key in keys {
            for (unit, test, path) in crate::bucket::kept_for_key(&v, &key) {
                let named = if test.is_empty() { String::new() } else { format!(" :: {test}") };
                println!("    {unit}{named} full output: {path}");
            }
        }
        // its slowest part's slowest tests, and those at its highest look
        if let Some(said) = crate::bucket::slowest_tests(&v) { println!("    slowest tests: {said}"); }
    }
    0
}

pub(crate) fn land_reply(reply: Result<Vec<String>, String>) -> Result<Vec<String>, i32> {
    match reply {
        Ok(lines) => match lines.iter().find_map(|x| makepad_strict_json::parse(x.as_bytes()).ok().and_then(|v| v.get("err").and_then(|e| e.as_str()).map(str::to_string))) {
            Some(e) => {
                eprintln!("makepad devhub land: {e}");
                Err(1)
            }
            None => Ok(lines),
        },
        Err(e) => {
            eprintln!("makepad devhub land: {e} (an older master without the train? restart devhub)");
            Err(2)
        }
    }
}

// Main's ruling: "undo the 'a refusal waits for the master' change. When the master is down,
// it comes back with an empty in-memory record anyway, so the report it waited to send is lost,
// and `land wait <branch>` already exits 1 when there's no record and nothing is pending. So the
// wait buys nothing and makes a local refusal hang. Make the refusal report a single try: if the
// master is reachable, record it; if not, print the refusal and exit 1 at once."
fn refusal_report(ask: impl FnOnce() -> Result<Vec<String>, String>) -> Option<String> {
    let error = match ask() {
        Err(error) => error,
        Ok(lines) => {
            let reply = lines.first().and_then(|line| makepad_strict_json::parse(line.as_bytes()).ok());
            if reply.as_ref().and_then(|v| v.get("ok")).and_then(Value::as_u64) == Some(1) {
                return None;
            }
            reply.as_ref().and_then(|v| v.get("err")).and_then(Value::as_str)
                .unwrap_or("missing acknowledgement from master").to_string()
        }
    };
    Some(format!("makepad devhub land: refusal was not recorded: {}", error.lines().next().unwrap_or("unknown error")))
}

/// Runs a hand-in's checks (`gates`, a minute or more of rustc on a node) only once the master
/// found nothing to refuse it for (`precheck`, its `land precheck` reply). Err: the refusal. No
/// refusal when the master does not answer, or is one from before `precheck` (it answers its
/// usage): its `add` still refuses what it refuses.
#[cfg(any(feature = "checkout", test))]
fn after_precheck<T>(precheck: impl FnOnce() -> Result<Vec<String>, String>, gates: impl FnOnce() -> T) -> Result<T, String> {
    let refused = precheck().ok().and_then(|lines| lines.iter().find_map(|l| makepad_strict_json::parse(l.as_bytes()).ok().and_then(|v| v.get("err").and_then(Value::as_str).map(str::to_string))));
    match refused.filter(|e| !e.starts_with("land add ")) {
        Some(why) => Err(why),
        None => Ok(gates()),
    }
}

/// `land …`: the master's landing train ([`crate::land`]).
/// A hand-in's words as the master reads them: the makepad branch (or `-`) first, then the
/// commercial pair and each nested repository's `<name>=<branch>`. Repository specs with no
/// makepad branch before them are a hand-in without one (`land apps=rc-x` is `land - apps=rc-x`),
/// and `makepad=<branch>` or `work=<branch>` names the makepad branch.
fn land_words(a: &[&str]) -> Result<Vec<String>, String> {
    let spec = |w: &str| w.split_once('=').is_some_and(|(n, _)| n == "makepad" || crate::nested::valid(n));
    let (named, others): (Vec<&str>, Vec<&str>) = a.iter().copied().partition(|w| w.split_once('=').is_some_and(|(n, _)| matches!(n, "makepad" | "work")));
    if let Some(empty) = a.iter().find(|w| spec(w) && w.ends_with('=')) {
        return Err(format!("`{empty}` names no branch: <repo>=<branch>"));
    }
    let own = |w: &[&str]| w.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let plain = others.iter().find(|w| !spec(w));
    match named.as_slice() {
        [] => match (a.first(), plain) {
            (Some(first), None) if spec(first) => Ok([vec!["-".to_string()], own(a)].concat()),
            (Some(first), Some(plain)) if spec(first) => Err(format!("`{plain}` after `{first}`: the makepad branch comes first: land <branch> <repo>=<branch>.., or repository specs alone")),
            _ => Ok(own(a)),
        },
        [one] => {
            let branch = one.split_once('=').map_or("", |(_, b)| b);
            if let Some(plain) = plain {
                return Err(format!("`{one}` names the makepad branch, and so does the place of `{plain}`: give it once: land {branch} [<repo>=<branch>..]"));
            }
            Ok([vec![branch.to_string()], own(&others)].concat())
        }
        _ => Err(format!("the makepad branch twice ({}): give it once", named.join(", "))),
    }
}

fn land(c: &Client, a: &[&str]) -> i32 {
    let show = |lines: &[String], full: bool, json: bool| {
        let now = proto::wall_ms();
        for l in lines {
            if json {
                println!("{l}");
                continue;
            }
            let Some(e) = crate::land::Entry::parse(l) else {
                println!("{l}");
                continue;
            };
            let age = crate::land::land_age(now, e.changed_ms);
            let mut line = format!("#{} {} {}", e.id, e.label(), e.state.as_str());
            if !e.landed.is_empty() {
                line += &format!(" {}", e.landed);
            }
            if !e.held.is_empty() {
                line += &format!(" HELD: {}", e.held);
            }
            if !e.job.is_empty() {
                line += &format!(" ({})", e.job);
            }
            println!("{line} {age}");
            let n = if full { usize::MAX } else { 12 };
            for d in e.detail.iter().take(n) {
                println!("  | {d}");
            }
            if e.detail.len() > n {
                println!("  | … {} more (land status {})", e.detail.len() - n, e.label());
            }
        }
    };
    let ask_land = |line: &str| land_reply(ask(c, None, "land", line));
    match a {
        ["status", rest @ ..] => {
            let json = rest.contains(&"--json");
            let which: Vec<&str> = rest.iter().copied().filter(|x| *x != "--json").collect();
            match ask_land(&format!("status {}", which.join(" "))) {
                Ok(l) => {
                    if l.is_empty() {
                        println!("nothing queued");
                    }
                    show(&l, !which.is_empty() && which[0] != "all", json);
                    0
                }
                Err(code) => code,
            }
        }
        ["wait", target] => {
            let mut line = format!("wait {target}");
            loop {
                let lines = match land_reply(retry_master(|| ask(c, None, "land", &line))) {
                    Ok(lines) => lines,
                    Err(code) => return code,
                };
                let Some(e) = lines.first().and_then(|x| crate::land::Entry::parse(x)).filter(|e| e.id != 0) else {
                    eprintln!("makepad devhub land: invalid reply to {line}");
                    return 1;
                };
                if e.state.finished() {
                    show(&lines, true, false);
                    if e.state == crate::land::St::Conflict {
                        println!("conflict: nothing landed; merge work/main into the branches and hand in again");
                    }
                    return if e.state == crate::land::St::Landed { 0 } else { 1 };
                }
                // Once selected, a new land call or a master restart cannot redirect this wait.
                line = format!("wait {}", e.id);
                std::thread::sleep(Duration::from_secs(5));
            }
        }
        [verb @ ("pause" | "resume" | "paused"), rest @ ..] => match ask_land(&format!("{verb} {}", rest.join(" "))) {
            Ok(l) => {
                let why = l.first().and_then(|x| makepad_strict_json::parse(x.as_bytes()).ok()).and_then(|v| v.get("paused").and_then(|p| p.as_str()).map(str::to_string)).unwrap_or_default();
                println!("{}", if why.is_empty() { "landing runs".to_string() } else { format!("landing paused: {why}") });
                0
            }
            Err(code) => code,
        },
        ["rule", rest @ ..] => match rule_line(rest, user_at_terminal).map(|line| ask_land(&line)) {
            Err(why) => {
                eprintln!("land rule off: {why}");
                1
            }
            Ok(Err(code)) => code,
            Ok(Ok(l)) => {
                let v = l.first().and_then(|x| makepad_strict_json::parse(x.as_bytes()).ok());
                let why = v.as_ref().and_then(|v| v.get("why").and_then(|w| w.as_str()).map(str::to_string)).unwrap_or_default();
                println!("{}", if why.is_empty() { "land rule on: every landing runs it".to_string() } else { format!("land rule off ({why}): no landing runs it") });
                0
            }
        },
        [verb @ ("hold" | "unhold" | "retry" | "drop" | "import"), rest @ ..] => match ask_land(&format!("{verb} {}", rest.join(" "))) {
            Ok(_) => {
                println!("{verb} {}: ok", rest.join(" "));
                0
            }
            Err(code) => code,
        },
        _ => {
            // the chain: `land [...] --show <app> [--on <device>] [-- <devhub words>]`: when this
            // lands, show the app on the device, then run the words; one command, nobody polls
            let (a, then) = match a.iter().position(|x| *x == "--") {
                Some(i) => (&a[..i], &a[i + 1..]),
                None => (a, &a[a.len()..]),
            };
            let flag = |w: &str| a.iter().position(|x| *x == w).and_then(|i| a.get(i + 1).copied());
            let (chain_app, chain_on) = (flag("--show"), flag("--on").unwrap_or("mac"));
            let wire = a.contains(&"--wire-change");
            let supersede = a.contains(&"--supersede");
            let mut reverts = String::new();
            let mut plain: Vec<&str> = Vec::new();
            let mut usage_error = None;
            let mut k = 0;
            while k < a.len() {
                if a[k] == "--revert" {
                    if let Some(n) = a.get(k + 1).filter(|n| !n.starts_with("--")) {
                        reverts.push_str(&format!(" revert={n}"));
                        k += 2;
                    } else {
                        usage_error = Some("--revert needs a landing number or a commit sha prefix of 7+ hex digits");
                        k += 1;
                    }
                    continue;
                }
                if a[k] == "--show" || a[k] == "--on" {
                    k += 2;
                    continue;
                }
                if a[k] != "--wire-change" && a[k] != "--supersede" {
                    plain.push(a[k]);
                }
                k += 1;
            }
            if chain_app.is_none() && !then.is_empty() {
                usage_error.get_or_insert("`-- <words>` runs after a `--show <app>`");
            }
            let a = plain.as_slice();
            let remember_refusal = |args: &str, reason: &str| {
                let line = format!("refused {args} -- {reason}");
                if let Some(message) = refusal_report(|| ask(c, None, "land", &line)) {
                    eprintln!("{message}");
                }
            };
            let words = match land_words(a) {
                Ok(words) => words,
                Err(why) => {
                    remember_refusal(&a.join(" "), &why);
                    eprintln!("makepad devhub land: {why}");
                    return 2;
                }
            };
            let words: Vec<&str> = words.iter().map(String::as_str).collect();
            let a = words.as_slice();
            // a hand-in: given, or this worktree's branch (+ its nested commercial branch when it is
            // on one, and each other nested repository's as `<name>=<branch>`: the master leaves
            // out one with nothing to land)
            let args: Vec<String> = if a.is_empty() {
                let Some(top) = crate::lease::client::makepad_top() else {
                    eprintln!("makepad devhub land: run it in a lane worktree, or name the branch");
                    return 2;
                };
                let v = match crate::land::worktree_hand_in(std::path::Path::new(&top)) {
                    Ok(v) => v,
                    Err(why) => {
                        if let Some(b) = crate::gitread::branch(std::path::Path::new(&top)) {
                            remember_refusal(&b, &why);
                        }
                        eprintln!("makepad devhub land: {why}");
                        return 2;
                    }
                };
                if v.len() == 1 && v[0] == "-" {
                    eprintln!("makepad devhub land: this worktree is on no lane branch");
                    return 2;
                }
                v
            } else {
                // a lane's makepad branch alone: every half of the lane, as its worktree hands it
                // in (`land rc-fabpick2` landed its makepad half and left its apps half, #8947)
                let lane = match a {
                    [b] if *b != "-" && !b.contains('=') => crate::lease::client::makepad_top().and_then(|top| crate::land::lane_hand_in(std::path::Path::new(&top), b)),
                    _ => None,
                };
                match lane {
                    Some(Ok(v)) => {
                        if v.len() > 1 { eprintln!("devhub land: {} is a lane worktree's branch: its halves land together: {}", a[0], v.join(" ")); }
                        v
                    }
                    Some(Err(why)) => {
                        remember_refusal(a[0], &why);
                        eprintln!("makepad devhub land: {why}");
                        return 2;
                    }
                    None => a.iter().map(|x| x.to_string()).collect(),
                }
            };
            if let Some(why) = usage_error {
                remember_refusal(&args.join(" "), why);
                eprintln!("makepad devhub land: {why}");
                return 2;
            }
            let mark = format!("{}{}", if wire { " wire-change" } else { "" }, if supersede { " supersede" } else { "" });
            // Both gates check the same hand-in, at its one merge onto the tips.
            #[cfg(feature = "checkout")]
            let gate_words = {
                let g = |dir: &str, args: &[&str]| crate::git_exec::command().arg("-C").arg(dir).args(args).output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
                let branch = if args[0] == "-" { "work" } else { args[0].as_str() };
                let com = args.get(1).zip(args.get(2)).filter(|(d, _)| !d.contains('='));
                let ms = crate::lease::client::makepad_branch_sha(std::path::Path::new("."), branch);
                let cs = com.map(|(d, b)| g(d, &["rev-parse", "--verify", &format!("refs/heads/{b}^{{commit}}")]));
                let lane = if args[0] == "-" { com.map_or(branch, |(_, b)| b.as_str()) } else { branch };
                // a branch that does not resolve here is the master's to refuse, as before
                if let (Some(ms), Some(cs)) = (ms, cs.unwrap_or(Some(String::new()))) {
                    let mut rev = if cs.is_empty() { format!("{branch}@{ms}") } else { format!("{branch}@{ms},{}={}@{cs}", crate::state::PAIRED, com.map_or("", |(_, b)| b.as_str())) };
                    // the commits the gates check are the ones that land, pinned here as the command
                    // starts: the master took each branch's head as it queued, minutes later, and a
                    // commit made during the checks landed unchecked (#8844, 11-24)
                    let mut pin = format!("pin={},{cs}", if args[0] == "-" { "" } else { ms.as_str() });
                    // its halves in the other nested repositories, merged onto their tips there
                    // (a followed one it has no half in is checked at its tip, 11-19)
                    let top = crate::lease::client::makepad_top().unwrap_or_default();
                    let here = crate::nested::names(std::path::Path::new(&top));
                    for (name, nb) in args.iter().filter_map(|a| a.split_once('=')).filter(|(n, b)| *n != crate::state::PAIRED && here.iter().any(|h| h == n) && !b.is_empty()) {
                        if let Some(sha) = g(&format!("{top}/{}", crate::nested::dir(name)), &["rev-parse", "--verify", &format!("refs/heads/{nb}^{{commit}}")]) {
                            rev.push_str(&format!(",{name}={nb}@{sha}"));
                            pin.push_str(&format!(",{name}@{sha}"));
                        }
                    }
                    // an accidental revert and the train's other refusals, before the checks
                    let precheck = format!("precheck {}{mark}{reverts} unchecked=precheck {pin}", args.join(" "));
                    // how long the hand-in waits on its gates, said to the train (`land status --json`)
                    let t0 = std::time::Instant::now();
                    let (features, dependents) = match after_precheck(|| ask(c, None, "land", &precheck), || crate::lease::client::hand_in_gates(lane, &rev)) {
                        Ok(gates) => gates,
                        Err(why) => {
                            remember_refusal(&args.join(" "), &why);
                            eprintln!("makepad devhub land: refused before its checks, nothing queued: {why}");
                            return 1;
                        }
                    };
                    let gate_ms = t0.elapsed().as_millis();
                    let mut failures = Vec::new();
                    match features {
                        Ok(notes) => for n in notes { eprintln!("devhub land: {n}"); },
                        Err(refused) => {
                            let why = "a feature set a dependent builds with, or rustc's check of a test target, fails";
                            eprintln!("makepad devhub land: refused, nothing queued: {why}");
                            for l in refused { eprintln!("  {l}"); }
                            failures.push(why);
                        }
                    }
                    let words = match dependents {
                        Ok(gate) => {
                            for n in gate.notes { eprintln!("devhub land: {n}"); }
                            gate.words
                        }
                        Err(refused) => {
                            let why = "a crate the hand-in reaches fails at its merge onto the tips";
                            eprintln!("makepad devhub land: refused, nothing queued: {why}");
                            for l in refused { eprintln!("  {l}"); }
                            failures.push(why);
                            Vec::new()
                        }
                    };
                    if !failures.is_empty() {
                        remember_refusal(&args.join(" "), &failures.join("; "));
                        return 1;
                    }
                    words.into_iter().chain([format!("gate_ms={gate_ms}"), pin]).collect()
                } else {
                    vec!["unchecked=unresolved".to_string()]
                }
            };
            #[cfg(not(feature = "checkout"))]
            let gate_words = vec!["unchecked=unresolved".to_string()];
            let agent = std::env::var("DEVHUB_AGENT").ok().filter(|x| makepad_devhub_conf::valid_name(x)).map(|x| format!(" agent={x}")).unwrap_or_default();
            match ask_land(&format!("add {}{mark}{agent}{reverts} {}", args.join(" "), gate_words.join(" "))) {
                Ok(l) => {
                    let v = l.first().and_then(|x| makepad_strict_json::parse(x.as_bytes()).ok());
                    let n = |k: &str| v.as_ref().and_then(|v| v.get(k)).and_then(|x| x.as_u64());
                    let s = |k: &str| v.as_ref().and_then(|v| v.get(k)).and_then(|x| x.as_str());
                    // (a branch: the commercial one of a `-` hand-in, never a nested `<name>=<branch>`)
                    let key = if args[0] == "-" { args.iter().rev().find(|a| !a.contains('=')).unwrap() } else { &args[0] };
                    let label = s("label").map(str::to_string).unwrap_or_else(|| args.join(" "));
                    let Some(id) = n("id").filter(|id| *id != 0) else {
                        eprintln!("makepad devhub land: the master returned no hand-in ID");
                        return 1;
                    };
                    println!("queued #{id} {label} ({} open; `makepad devhub land wait {id}`)", n("pos").unwrap_or(0));
                    for w in v.as_ref().and_then(|v| v.get("warn")).and_then(|w| w.as_arr()).into_iter().flatten().filter_map(|w| w.as_str()) {
                        eprintln!("makepad devhub land: warning: {w}");
                    }
                    let Some(app) = chain_app else { return 0 };
                    let by = std::env::var("DEVHUB_AGENT").ok().filter(|x| !x.is_empty()).unwrap_or_else(|| key.to_string());
                    let j = makepad_remote::json_str;
                    let list = |w: &[&str]| w.iter().map(|x| j(x)).collect::<Vec<_>>().join(",");
                    let shown = ask(c, None, "show", &format!("show add {{\"app\":{},\"on\":{},\"after\":[\"landed\",{}],\"replace\":false,\"by\":{}}}", j(app), j(chain_on), j(key), j(&by)));
                    match &shown {
                        Ok(l) if !l.iter().any(|x| x.starts_with("{\"err\"")) => println!("then: show {app} on {chain_on} when it lands"),
                        Ok(l) => {
                            eprintln!("makepad devhub land: the show was not queued: {}", l.join(" "));
                            return 1;
                        }
                        Err(e) => {
                            eprintln!("makepad devhub land: the show was not queued: {e}");
                            return 1;
                        }
                    }
                    if then.is_empty() {
                        return 0;
                    }
                    match ask(c, None, "after", &format!("after add {{\"by\":{},\"cond\":[\"shown\",{},{}],\"cmd\":[{}]}}", j(&by), j(app), j(chain_on), list(then))) {
                        Ok(l) if !l.iter().any(|x| x.starts_with("{\"err\"")) => {
                            println!("then: `devhub {}` once it runs", then.join(" "));
                            0
                        }
                        Ok(l) => {
                            eprintln!("makepad devhub land: the action was not queued: {}", l.join(" "));
                            1
                        }
                        Err(e) => {
                            eprintln!("makepad devhub land: the action was not queued: {e}");
                            1
                        }
                    }
                }
                Err(code) => code,
            }
        }
    }
}

/// `devhub master who`: the process that answers the control socket now (`pid=<pid>
/// since_ms=<ms>`, its endpoint's start); exit 1 when none answers. A script that waits for a
/// master waits on this, never on a bare connect (a listener a gone master's child kept takes one).
fn master_who() -> i32 {
    let socket = proto::control_socket();
    match crate::node::who_serves(&socket) {
        Some(who) => {
            println!("{who}");
            0
        }
        None => {
            eprintln!("devhub: no devhub answers at {}", socket.display());
            1
        }
    }
}

/// `devhub master start`: `serve` in a session of its own, so it outlives this shell, at this shell's
/// priority. It waits until the master answers or its start has failed. A `serve &` by hand in zsh
/// ran at nice 5 from then on ([`crate::master::start_level`]).
#[cfg(all(unix, feature = "checkout"))]
fn master_start() -> i32 {
    let fail = |why: String| {
        eprintln!("devhub: {why}");
        1
    };
    let socket = proto::control_socket();
    if let Some(who) = crate::node::who_serves(&socket) {
        return fail(format!("a devhub ({who}) already serves {}", socket.display()));
    }
    // through launchd when the Mac has the agent: a master started here is not started again
    // after a crash (11-17: one stayed down until a person came by)
    match crate::master::start_by_agent(&socket) {
        Some(Ok(pid)) => {
            println!("devhub: master up under {}, pid {pid}; its log is {}", crate::master::AGENT, proto::home().join("master.log").display());
            return 0;
        }
        Some(Err(why)) => return fail(why),
        None => {}
    }
    if let Err(why) = crate::master::start_level() {
        return fail(why);
    }
    let home = proto::home();
    let log = home.join("master.log");
    // (until its stamper runs: the master's own start moves the last master's log to .old and
    // starts its own, [`crate::logstamp::stamp_output`])
    let out = std::fs::create_dir_all(&home).and_then(|()| std::fs::OpenOptions::new().create(true).append(true).open(&log));
    let Ok((out, err)) = out.and_then(|o| o.try_clone().map(|e| (o, e))).map_err(|e| fail(format!("{}: {e}", log.display()))) else { return 1 };
    let own = own_argv(&crate::lease::wt::default_repo());
    let mut cmd = std::process::Command::new(&own[0]);
    cmd.args(&own[1..]).arg("serve").env_remove("DEVHUB_AGENT").env_remove("DEVHUB_LANE").stdin(std::process::Stdio::null()).stdout(out).stderr(err);
    let mut child = match crate::os::lease_spawn(&mut cmd, None) {
        Ok((child, _hold)) => child,
        Err(e) => return fail(format!("{}: {e}", own[0])),
    };
    loop {
        // (the pid that answers: the serve itself, under the cargo a first start may run it with)
        if let Some(who) = crate::node::who_serves(&socket) {
            println!("devhub: master up, pid {}; its log is {}", who.pid, log.display());
            return 0;
        }
        match child.try_wait() {
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Ok(Some(status)) => return fail(format!("the master ended at its start ({status}); see {}", log.display())),
            Err(e) => return fail(format!("the master's start: {e}")),
        }
    }
}

/// How devhub runs its own words as a child: this very binary when it is `makepad-devhub` (the
/// master, the CLI), else (devhub linked into an app) the built one in `repo` (the master swaps a
/// landing's in when its rebuild finishes); cargo only builds it when there is none yet.
pub fn own_argv(repo: &std::path::Path) -> Vec<String> {
    if let Some(exe) = std::env::current_exe().ok().filter(|e| e.file_stem().is_some_and(|s| s == "makepad-devhub")) {
        return vec![exe.display().to_string()];
    }
    let built = repo.join("target/host").join(format!("makepad-devhub{}", std::env::consts::EXE_SUFFIX));
    if built.is_file() {
        return vec![built.display().to_string()];
    }
    let mut v: Vec<String> = ["cargo", "run", "--profile", "host", "-q", "--manifest-path"].iter().map(|s| s.to_string()).collect();
    v.push(repo.join("Cargo.toml").display().to_string());
    v.extend(["-p", "makepad-devhub", "--bin", "makepad-devhub", "--"].iter().map(|s| s.to_string()));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hand-in without a makepad branch needs no `-`, and `makepad=`/`work=` name that branch;
    /// the forms the master already reads pass as they are.
    #[test]
    fn land_words_take_repository_specs_alone() {
        let words = |a: &str| land_words(&a.split_whitespace().collect::<Vec<_>>()).map(|w| w.join(" "));
        for (given, read) in [
            ("", ""),
            ("rc-x", "rc-x"),
            ("rc-x apps=rc-x", "rc-x apps=rc-x"),
            ("- apps=rc-x", "- apps=rc-x"),
            ("rc-x /opt/test/lane/apps/commercial rc-x", "rc-x /opt/test/lane/apps/commercial rc-x"),
            ("- /opt/test/a=b rc-x", "- /opt/test/a=b rc-x"),
            ("apps=rc-x", "- apps=rc-x"),
            ("apps=rc-x extra=rc-x", "- apps=rc-x extra=rc-x"),
            ("work=rc-x", "rc-x"),
            ("makepad=rc-x", "rc-x"),
            ("apps=rc-x work=rc-x", "rc-x apps=rc-x"),
        ] {
            assert_eq!(words(given), Ok(read.to_string()), "{given}");
        }
        for (refused, says) in [
            ("apps=rc-x rc-x", "the makepad branch comes first"),
            ("rc-x work=rc-y", "give it once"),
            ("- makepad=rc-x", "give it once"),
            ("work=rc-x makepad=rc-y", "twice"),
            ("apps=", "names no branch"),
            ("work=", "names no branch"),
        ] {
            let why = words(refused).unwrap_err();
            assert!(why.contains(says), "{refused}: {why}");
        }
    }

    /// `devhub land` asks the train's refusals first: an accidental revert refused the hand-in
    /// only after a minute of rustc on a node, and its second hand-in paid that minute again.
    #[test]
    fn a_hand_in_the_train_refuses_runs_no_checks() {
        let ran = std::cell::Cell::new(0);
        let asked = |reply: Result<Vec<String>, String>| after_precheck(|| reply, || ran.set(ran.get() + 1));
        let revert = "the hand-in returns 1 path(s) to the versions #7 replaced; hand in again with --revert 7";
        assert_eq!(asked(Ok(vec![format!("{{\"err\":{}}}", makepad_remote::json_str(revert))])), Err(revert.to_string()));
        assert_eq!(ran.get(), 0, "a refused hand-in dispatches no check");
        for (reply, why) in [
            (Ok(vec![r#"{"ok":1,"precheck":1}"#.to_string()]), "a passed precheck"),
            (Ok(vec![r#"{"err":"land add <branch|-> | wait <id|branch>"}"#.to_string()]), "a master from before precheck answers its usage"),
            (Err("the hub connection ended".to_string()), "no answer"),
        ] {
            assert_eq!(asked(reply), Ok(()), "{why}: the checks run");
        }
        assert_eq!(ran.get(), 3);
    }

    #[test]
    fn a_refusal_report_is_one_try_and_never_waits() {
        let mut asks = 0;
        let message = refusal_report(|| {
            asks += 1;
            assert_eq!(asks, 1, "a local refusal retried the master");
            Err("no devhub master at test socket".into())
        });
        assert_eq!(asks, 1);
        assert_eq!(message.as_deref(), Some("makepad devhub land: refusal was not recorded: no devhub master at test socket"));
        assert_eq!(refusal_report(|| Ok(vec![r#"{"err":"unknown verb\nusage follows"}"#.into()])).as_deref(),
            Some("makepad devhub land: refusal was not recorded: unknown verb"));
        assert_eq!(refusal_report(|| Ok(vec![r#"{"ok":1}"#.into()])), None);
    }

    fn jit(pid: u32, app: &str, lease: &str) -> Whose {
        Whose { pid, app: app.to_string(), lease: lease.to_string() }
    }

    /// `devhub inspect` reaches a JIT a lease runs, and leaves every other one alone, saying why:
    /// a lane's `call vis.play ..` must never reach the user's live Source Library (11-07).
    #[test]
    fn inspect_reaches_only_what_a_lease_runs() {
        let jits = [jit(41, "makepad-source-library", ""), jit(42, "makepad-source-library", "/leases/L7"), jit(43, "makepad-app-wm", "")];
        assert_eq!(leave_alone(&jits, "boxa", "42", &["call"], false), None, "the lease's own app");
        let why = leave_alone(&jits, "boxa", "41", &["call"], false).expect("a person's app is refused");
        assert!(why.contains("boxa/41 is no lease's (41 makepad-source-library)") && why.contains("--read-only"), "{why}");
        // by name, the lane's app and the user's share it: refused, never a guess between them
        let why = leave_alone(&jits, "boxa", "makepad-source-library", &["call"], false).expect("a shared name is refused");
        assert!(why.contains("41 makepad-source-library") && !why.contains("42"), "{why}");
        assert!(leave_alone(&jits, "boxa", "makepad-app-wm", &["click"], false).is_some(), "the node's own WM");
        let why = leave_alone(&jits, "boxa", "9", &["status"], false).expect("no such JIT");
        assert!(why.contains("runs no JIT `9`") && why.contains("devhub ls boxa"), "{why}");
        // --read-only: reads reach a person's app, nothing else reaches any app
        for verb in ["grab", "log", "why-hung", "stacks", "tools"] {
            assert_eq!(leave_alone(&jits, "boxa", "41", &[verb], true), None, "{verb}");
        }
        for (pid, verb) in [("41", "call"), ("41", "click"), ("41", "quit"), ("41", "gq"), ("42", "call")] {
            let why = leave_alone(&jits, "boxa", pid, &[verb], true).unwrap_or_else(|| panic!("{pid} {verb} under --read-only"));
            assert!(why.starts_with(&format!("`{verb}` is not a read")), "{why}");
        }
        // `session` reads alone; its other words act on the app
        for cmd in [&["session"][..], &["session", "pending"], &["session", "view"]] {
            assert_eq!(leave_alone(&jits, "boxa", "41", cmd, true), None, "{cmd:?}");
        }
        for cmd in [&["session", "relaunch"][..], &["session", "view", "open"], &["session", "view", "dismiss"]] {
            let why = leave_alone(&jits, "boxa", "41", cmd, true).unwrap_or_else(|| panic!("{cmd:?} under --read-only"));
            assert!(why.starts_with(&format!("`{}` is not a read", cmd.join(" "))), "{why}");
        }
    }

    /// The node hub's `ps` names each JIT's lease; its machine line is no JIT.
    #[test]
    fn whose_reads_the_lease_of_each_ps_line() {
        let lines = [
            r#"{"machine":"boxa","os":"linux","cpus":16,"jits":2}"#,
            r#"{"pid":41,"app":"makepad-source-library","lease":"","up_s":9}"#,
            r#"{"pid":42,"app":"makepad-app-calculator","lease":"/leases/L7","up_s":3}"#,
        ]
        .map(String::from);
        assert_eq!(whose_of_ps(&lines), vec![jit(41, "makepad-source-library", ""), jit(42, "makepad-app-calculator", "/leases/L7")]);
        #[cfg(feature = "checkout")]
        assert_eq!((lease_of_mark("/leases/L7"), lease_of_mark("L7"), lease_of_mark("")), ("L7", "L7", ""), "a mark's lease id");
    }

    /// Its options go before or after the target; the command's own words are left to it.
    #[test]
    fn inspect_words_take_the_options_anywhere_before_the_command() {
        let w = |line: &str| {
            let words: Vec<&str> = line.split(' ').collect();
            let (target, lease, read_only, at) = inspect_words(&words);
            (target.map(str::to_string), lease.map(str::to_string), read_only, words[at..].join(" "))
        };
        let t = |s: &str| Some(s.to_string());
        assert_eq!(w("boxa/42 call vis.play {}"), (t("boxa/42"), None, false, "call vis.play {}".into()));
        assert_eq!(w("--lease L7 boxa/42 --read-only grab"), (t("boxa/42"), t("L7"), true, "grab".into()));
        assert_eq!(w("boxa/42 --lease L7 log --read-only"), (t("boxa/42"), t("L7"), false, "log --read-only".into()));
    }

    /// The app's AI tools and its frames are answered on a client of the app; the rest are its
    /// commands, relayed (`call` relayed as one was "unknown command `call`", 11-07).
    #[test]
    fn ai_tools_and_frames_are_answered_on_a_client_of_the_app() {
        let words = |line: &str| line.split(' ').map(String::from).collect::<Vec<_>>();
        for line in ["call vis.play {\"id\":\"leaf\"}", "tools", "grab out=a.png", "gseq n=4"] {
            assert!(answered_here(&words(line)), "{line}");
        }
        for line in ["status", "why-hung", "hang", "stacks", "threads", "quit", "ui tree"] {
            assert!(!answered_here(&words(line)), "{line}");
            let err = format!(r#"{{"err":"unknown command `{line}`: the commands are help, quit"}}"#);
            assert_eq!(unknown_thread_command(line, &err), matches!(line, "why-hung" | "hang" | "stacks" | "threads"), "{line}");
        }
        for other in [r#"{"err":"unknown command `stack`: try stacks"}"#, r#"{"err":"stacks timed out"}"#,
            r#"{"line":"unknown command `stacks`"}"#, r#"{"threads":[]}"#, r#"{"err":"unknown command `stacks`"#] {
            assert!(!unknown_thread_command("stacks", other), "{other}");
        }
    }

    /// Lanes piped the whole help through grep 777 times in 36 h; `job result --help` answered
    /// "no job --help" (11-04).
    #[cfg(feature = "checkout")]
    #[test]
    fn a_commands_help_is_its_own_entry() {
        let text = help_text();
        let lines = |words: &[&str]| help_for(&text, words);
        for (words, head) in [
            (&["job", "result"][..], "  job wait <id..>"),
            (&["job", "submit"], "  job submit [--kind"),
            (&["job", "wait"], "  job wait <id..>"),
            (&["job", "cancel"], "  job cancel <id..>"),
            (&["test"], "  test <lane> <pkg>"),
            (&["run"], "  run <lane> <kind>"),
            (&["lane", "new"], "  lane new <name>"),
            (&["lane", "add"], "  lane add <name>"),
            (&["lane", "keep"], "  lane keep|unkeep"),
            (&["lane", "unkeep"], "  lane keep|unkeep"),
            (&["live", "start"], "  live start <app>"),
            (&["live", "look"], "  live look <id>"),
            (&["live", "release"], "  live sync <id>"),
            (&["land", "wait"], "  land wait <id>"),
            (&["land", "retry"], "  land hold <branch>"),
            (&["queue"], "  queue | leases"),
            (&["leases"], "  queue | leases"),
            (&["nodes"], "  nodes "),
            (&["why-queued"], "  why-queued <lease>"),
            (&["ci", "status"], "  status [--json]"),
            (&["bucket", "stop"], "  bucket stop <run> <unit>"),
            (&["fuzz", "round"], "  fuzz round [--targets"),
            // arguments after the name fall away
            (&["test", "my-lane", "my-pkg"], "  test <lane> <pkg>"),
            (&["job", "result", "J1"], "  job wait <id..>"),
        ] {
            let got = lines(words);
            assert!(got.first().is_some_and(|l| l.starts_with(head)), "{words:?}: {got:?}");
            assert!(got.len() < 40, "{words:?}: {} lines", got.len());
        }
        // an entry's continuation lines come with it, a command's every form too, and a group
        // word names its commands
        assert!(lines(&["job", "submit"]).iter().any(|l| l.contains("[--whole]")));
        assert!(lines(&["land", "wait"]).iter().any(|l| l.starts_with("  land wait <branch>")));
        assert!(lines(&["live", "start"]).iter().any(|l| l.starts_with("  live start <pkg> --test")));
        assert!(lines(&["job"]).iter().any(|l| l.starts_with("  job submit")) && lines(&["job"]).iter().any(|l| l.starts_with("  job cancel")));
        assert!(lines(&["no-such-command"]).is_empty());
    }

    /// `devhub bucket stop` is main's (DEVHUB_AGENT=main, whatever else its environment says) or
    /// the user's at a terminal or outside a lane's worktree; another agent, a lane, an agent
    /// CLI's environment or a lane's worktree without a terminal is refused, saying which.
    #[cfg(feature = "checkout")]
    #[test]
    fn bucket_stop_caller_allows_only_main_or_user() {
        let env = |kv: &[(&str, &str)]| kv.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Vec<_>>();
        let (home, lane) = (std::path::Path::new("/n/home"), std::path::Path::new("/n/wt.noindex/devhubcap/libs"));
        assert_eq!(stop_caller(&env(&[("DEVHUB_AGENT", "main"), ("CLAUDECODE", "1")]), lane, false), Ok("main"));
        assert_eq!(stop_caller(&env(&[]), lane, true), Ok("user"), "a terminal, even in a lane's worktree");
        assert_eq!(stop_caller(&env(&[]), home, false), Ok("user"));
        let refused = |vars: &[(&str, &str)], cwd: &std::path::Path| stop_caller(&env(vars), cwd, false).unwrap_err();
        assert!(refused(&[("DEVHUB_AGENT", "DEVHUBCAP")], home).contains("`DEVHUBCAP`"));
        assert!(refused(&[("DEVHUB_LANE", "devhubcap")], home).contains("`devhubcap`"));
        for var in ["CODEX_THREAD_ID", "CLAUDECODE", "GROK_SESSION", "GEMINI_CLI"] {
            assert!(refused(&[(var, "1")], home).contains(var), "{var}");
        }
        assert!(refused(&[], lane).contains("`devhubcap`"), "a lane's worktree without a terminal");
        assert!(refused(&[], std::path::Path::new("/n/wt.noindex/gfxlean.slots/2")).contains("`gfxlean`"), "a lane's slot");
    }

    #[test]
    fn help_words_leave_what_goes_to_the_command() {
        fn w(line: &str) -> Option<Vec<&str>> {
            help_words(&line.split(' ').collect::<Vec<_>>())
        }
        assert_eq!(w("--help"), Some(vec![]));
        assert_eq!(w("help"), Some(vec![]));
        assert_eq!(w("help job result"), Some(vec!["job", "result"]));
        assert_eq!(w("job result --help"), Some(vec!["job", "result"]));
        assert_eq!(w("job result J1 -h"), Some(vec!["job", "result", "J1"]));
        assert_eq!(w("job help"), Some(vec!["job"]));
        assert_eq!(w("test a-lane a-pkg --lib --help"), Some(vec!["test", "a-lane", "a-pkg"]));
        assert_eq!(w("live act --help"), Some(vec!["live", "act"]));
        assert_eq!(w("job list"), None);
        assert_eq!(w("test a-lane a-pkg -- --help"), None);
        assert_eq!(w("job submit -- cargo --help"), None);
        assert_eq!(w("inspect n1/12 help"), None);
        assert_eq!(w("inspect n1/12 --help"), None);
        assert_eq!(w("live act W1 help"), None);
        assert_eq!(w("live act W1 --help"), None);
    }

    /// A check-in's "last 20 min" compared time-of-day strings: an entry 23 h old (23:06:31Z
    /// against a window from 21:50Z) showed as recent.
    #[test]
    fn inbox_since_is_by_full_time() {
        assert_eq!(inbox_window(&["--all", "--since", "20m"]), Ok(Some(20 * 60_000)));
        assert_eq!(inbox_window(&["--since", "2h"]), Ok(Some(2 * 3_600_000)));
        assert_eq!(inbox_window(&["--all"]), Ok(None));
        assert!(inbox_window(&["--since"]).is_err() && inbox_window(&["--since", "20"]).is_err() && inbox_window(&["--since", "m"]).is_err());
        let now = 1_793_744_000_000u64;
        let entry = |id: &str, last_ms: u64| format!("{{\"id\":\"{id}\",\"count\":1,\"seen\":false,\"last_ms\":{last_ms},\"line\":\"23:06:31Z WARN x\"}}");
        let lines = vec![entry("old", now - 23 * 3_600_000), entry("new", now - 5 * 60_000), entry("edge", now - 20 * 60_000)];
        let kept: Vec<String> = seen_within(lines.clone(), Some(20 * 60_000), now).iter().map(|l| l.split('"').nth(3).unwrap().to_string()).collect();
        assert_eq!(kept, ["new", "edge"]);
        assert_eq!(seen_within(lines.clone(), None, now), lines);
    }
}
