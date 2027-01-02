//! Registration, durable checkpoints and supervision of upstream syncs.
use super::{upstream_drive as drive, Ctx};
use crate::proto::{wall_ms, Sev};
use crate::state::{upstream_from, upstream_value, Step, Upstream, UpstreamRun};
use makepad_remote::link::Client;
use makepad_strict_json::{obj, s, Value};
use makepad_toml_parser::{parse_toml, Toml};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(super) type Result<T> = std::result::Result<T, String>;
pub(super) fn io(e: std::io::Error) -> String {
    e.to_string()
}

pub(super) struct Recipe {
    pub name: String,
    pub url: String,
    pub branch: String,
    pub lane: String,
    pub with: Vec<String>,
    pub commercial: bool,
    pub repo: String,
    pub owns: Vec<String>,
    pub installed: String,
    pub step: Vec<String>,
    pub step_needs: String,
    pub carry: String,
    pub platforms: Vec<String>,
    pub gates: Vec<String>,
    pub gates_once: Vec<String>,
}

impl Recipe {
    pub fn parse(text: &str) -> Result<Self> {
        let doc = parse_toml(text).map_err(|e| format!("recipe: {e}"))?;
        let string = |k: &str| {
            doc.root
                .get(k)
                .and_then(Toml::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| format!("recipe needs a string for {k}"))
        };
        let array = |k: &str| {
            doc.root
                .get(k)
                .and_then(Toml::as_array)
                .ok_or_else(|| format!("recipe needs an array for {k}"))?
                .iter()
                .map(|v| {
                    v.as_str()
                        .filter(|w| !w.is_empty() && !w.chars().any(char::is_control))
                        .map(str::to_owned)
                        .ok_or_else(|| format!("bad string in {k}"))
                })
                .collect::<Result<Vec<_>>>()
        };
        let r = Self {
            name: string("name")?,
            url: string("url")?,
            branch: string("branch")?,
            lane: string("lane")?,
            with: array("with")?,
            commercial: doc.root.get("commercial").and_then(Toml::as_bool).ok_or("recipe needs commercial")?,
            repo: string("repo")?,
            owns: array("owns")?,
            installed: string("installed")?,
            step: array("step")?,
            step_needs: string("step_needs")?,
            carry: string("carry")?,
            platforms: array("platforms")?,
            gates: array("gates")?,
            gates_once: array("gates_once")?,
        };
        if !super::lane::valid_name(&r.name) || !super::lane::valid_name(&r.lane) || r.with.iter().any(|n| !super::lane::valid_name(n)) {
            return Err("invalid upstream, lane or repository name".into());
        }
        if !r.url.starts_with("https://")
            || r.url.chars().any(char::is_whitespace)
            || r.branch.starts_with('-')
            || !r
                .branch
                .split('/')
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)) && !p.contains(".."))
        {
            return Err("expected an HTTPS URL and a branch name".into());
        }
        for path in [&r.repo, &r.installed, &r.carry] {
            drive::relative(path)?;
        }
        if r.owns.is_empty()
            || r.step.is_empty()
            || r.step_needs != "os=linux"
            || r.gates.is_empty()
            || !r.platforms.iter().any(|os| os == "linux")
        {
            return Err("recipe needs owners, a Linux step and test gates".into());
        }
        for prefix in &r.owns {
            drive::relative(prefix.strip_suffix('/').ok_or("owns needs directory prefixes ending in /")?)?;
        }
        if !r.owns.iter().any(|p| r.installed.starts_with(p)) {
            return Err("installed pin is outside owns".into());
        }
        let carry = Path::new(&r.carry);
        let repo = Path::new(&r.repo);
        if repo.starts_with(carry) || carry.starts_with(repo) {
            return Err("the carry must be outside the nested checkout".into());
        }
        Ok(r)
    }
}

fn tracked(repo: &Path, path: &str) -> Result<String> {
    let path = Path::new(path).strip_prefix(repo).unwrap_or(Path::new(path));
    let p = drive::safe_path(repo, path.to_str().ok_or("non-UTF8 recipe path")?)?;
    let dir = p.parent().ok_or("recipe has no directory")?;
    // Use the tracked revision, including when the recipe is in a nested repository.
    super::git(dir, &["show", &format!("HEAD:./{}", p.file_name().and_then(|n| n.to_str()).ok_or("bad recipe name")?)])
}

pub(super) fn dir(home: &Path, run: &UpstreamRun) -> PathBuf {
    home.join("upstream").join(&run.name).join(run.at_ms.to_string())
}

pub(super) fn words(args: &[&str]) -> Value {
    Value::Arr(args.iter().map(|w| s(*w)).collect())
}

pub(super) fn rpc(c: &Client, args: &[&str]) -> Result<Value> {
    super::cli::one(c, "upstream", &format!("upstream {}", words(args).to_json()))
}

pub fn client(c: &Client, args: &[&str]) -> Result<Value> {
    if !matches!(args.first(), Some(&("add" | "list" | "status" | "run" | "resume" | "drop" | "pack" | "handin" | "on" | "off"))) {
        return Err("see devhub upstream --help".into());
    }
    let value = rpc(c, args)?;
    if args.first() != Some(&"pack") {
        return Ok(value);
    }
    let id = value.get("run").and_then(Value::as_u64).ok_or("missing pack run id")?;
    loop {
        let u = upstream_from(&crate::cli::retry_master(|| rpc(c, &["status", args[1]]))?);
        let r = u.running.filter(|r| r.at_ms == id).ok_or("pack run was replaced")?;
        if r.step == Step::Parked {
            return Err(format!("pack parked: {:?}", r.stop));
        }
        if r.step == Step::Done {
            return Ok(obj(vec![("path", value.get("path").cloned().ok_or("missing pack path")?)]));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

pub fn render(v: &Value) -> String {
    if let Some(path) = v.get("path").and_then(Value::as_str) {
        return format!("{path}\n");
    }
    fn summary(name: &str, value: &Value) -> String {
        let u = upstream_from(value);
        let schedule = if u.on { format!("every {}h", u.every_h) } else { "off".into() };
        let handin = if u.handin_auto { "auto" } else { "hold" };
        let stage = match u.running {
            Some(r) => {
                let reason = r.stop.map(|(class, report)| format!(" {class} {report}")).unwrap_or_default();
                format!("{} round {}{reason}", r.step.word(), r.round)
            }
            None => "idle".into(),
        };
        format!("{name} {stage}  schedule {schedule}, hand-in {handin}  {}\n", u.recipe)
    }
    if v.get("recipe").and_then(Value::as_str).is_some() {
        let name = v.get("running").and_then(|r| r.get("name")).and_then(Value::as_str).unwrap_or("");
        return summary(name, v);
    }
    if let Value::Obj(rows) = v {
        if !rows.is_empty() && rows.iter().all(|(_, u)| u.get("recipe").and_then(Value::as_str).is_some()) {
            return rows.iter().map(|(name, u)| summary(name, u)).collect();
        }
    }
    format!("{}\n", v.to_json())
}

fn record(ctx: &Ctx, name: &str) -> Result<Upstream> {
    ctx.store.read(|d| d.upstream.get(name).cloned()).ok_or_else(|| format!("unknown upstream {name}"))
}

// Serializes launch with the first driver's claim, including a start concurrent with a tick.
static CONTROL: Mutex<()> = Mutex::new(());

fn driver_command(repo: &Path, name: &str) -> Command {
    let mut cmd = Command::new(super::roll::MasterBin::Cli.live(repo));
    cmd.current_dir(repo).args(["upstream", "drive", name]).env("DEVHUB_AGENT", format!("upstream-{name}")).stdin(Stdio::null());
    cmd
}

fn alive(r: &UpstreamRun) -> bool {
    r.driver_pid.is_some_and(crate::procinfo::alive)
}

pub(super) fn ticket(home: &Path, name: &str) -> PathBuf {
    home.join("upstream").join(name).join("driver.key")
}

fn launch(ctx: &Ctx, r: &UpstreamRun) -> Result<()> {
    if alive(r) {
        return Err(format!("{} already has a live driver", r.name));
    }
    fs::create_dir_all(dir(&ctx.home, r)).map_err(io)?;
    let log = fs::OpenOptions::new().create(true).append(true).open(&r.log).map_err(io)?;
    // The status word publishes the pid. Only the locally spawned driver gets checkpoint authority.
    let mut bytes = [0u8; 32];
    makepad_network::tls::os_random(&mut bytes).map_err(io)?;
    let secret = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let key = ticket(&ctx.home, &r.name);
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    std::io::Write::write_all(&mut opts.open(&key).map_err(io)?, secret.as_bytes()).map_err(io)?;
    let mut cmd = driver_command(&ctx.repo, &r.name);
    cmd.env("DEVHUB_UPSTREAM_TICKET", key);
    cmd.stdout(log.try_clone().map_err(io)?).stderr(log);
    let (mut child, hold) = crate::os::lease_spawn(&mut cmd, None).map_err(io)?;
    let pid = child.id();
    // A driver can do work only after it claims this persisted pid through this service.
    let store = ctx.store.clone();
    let name = r.name.clone();
    let started = r.at_ms;
    std::thread::spawn(move || {
        let _hold = hold;
        if child.wait().is_ok() {
            let _one = CONTROL.lock().unwrap_or_else(|e| e.into_inner());
            let _ = store.update(|d| {
                if let Some(r) = d.upstream.get_mut(&name).and_then(|u| u.running.as_mut()) {
                    if r.at_ms == started && r.driver_pid == Some(pid) {
                        r.driver_pid = None;
                    }
                }
            });
        }
    });
    ctx.store.try_update(|d| {
        let run = d.upstream.get_mut(&r.name).and_then(|u| u.running.as_mut()).ok_or("run disappeared")?;
        run.driver_pid = Some(pid);
        Ok(())
    })
}

fn begin(ctx: &Ctx, name: &str, pin: &str, no_land: bool, pack_only: bool) -> Result<String> {
    let u = record(ctx, name)?;
    if u.running.as_ref().is_some_and(|r| r.step != Step::Done || alive(r)) {
        return Err(format!("{name} has an active run"));
    }
    if !pin.is_empty() && !drive::sha(pin) {
        return Err("expected a full commit SHA".into());
    }
    let text = tracked(&ctx.repo, &u.recipe)?;
    let recipe = Recipe::parse(&text)?;
    if recipe.name != name {
        return Err("registered recipe changed name".into());
    }
    let now = wall_ms().max(u.running.as_ref().map_or(0, |r| r.at_ms + 1));
    let mut r = UpstreamRun {
        name: name.into(),
        recipe: text,
        old: String::new(),
        new: pin.to_ascii_lowercase(),
        lane: recipe.lane,
        step: Step::Fetch,
        round: 1,
        stop: None,
        accepted: vec![],
        review_items: vec![],
        stopped_at: None,
        trailers: vec![],
        jobs: vec![],
        landing: None,
        at_ms: now,
        log: String::new(),
        driver_pid: None,
        pack_only,
        no_land,
        commit_parent: String::new(),
        gated_tree: String::new(),
        sync_commit: String::new(),
        same_pin_base: String::new(),
    };
    r.log = dir(&ctx.home, &r).with_extension("log").display().to_string();
    ctx.store.try_update(|d| {
        if !pack_only
            && d.upstream.values().filter_map(|u| u.running.as_ref()).any(|other| other.lane == r.lane && other.step != Step::Done)
        {
            return Err(format!("{} belongs to another run", r.lane));
        }
        // Even a first round that parks before receiving an outbox has an empty write set.
        let run_dir = dir(&ctx.home, &r);
        fs::create_dir_all(&run_dir).map_err(io)?;
        fs::write(run_dir.join("applied.txt"), []).map_err(io)?;
        d.upstream.get_mut(name).ok_or("upstream disappeared")?.running = Some(r.clone());
        Ok(())
    })?;
    launch(ctx, &r)?;
    let mut reply = vec![("run", Value::Int(now as i64))];
    if pack_only {
        reply.push(("path", s(dir(&ctx.home, &r).join("pack.tar").display().to_string())));
    }
    Ok(obj(reply).to_json())
}

fn resume(ctx: &Ctx, name: &str, args: &[&str]) -> Result<String> {
    let next = resume_record(ctx, name, args)?;
    launch(ctx, &next)?;
    Ok(obj(vec![("resumed", s(name))]).to_json())
}

pub(super) fn resume_record(ctx: &Ctx, name: &str, args: &[&str]) -> Result<UpstreamRun> {
    let mut u = record(ctx, name)?;
    let r = u.running.as_mut().ok_or("no run to resume")?;
    if r.step != Step::Parked || alive(r) {
        return Err("resume needs a parked run whose driver exited".into());
    }
    let class = r.stop.as_ref().ok_or("missing stop")?.0.clone();
    let run_dir = dir(&ctx.home, r);
    if run_dir.join("merge-paths.txt").try_exists().map_err(io)? {
        let recipe = Recipe::parse(&r.recipe)?;
        let lane = crate::lease::wt::root_of(&ctx.repo).join(&r.lane);
        drive::check_markers(&drive::safe_path(&lane, &recipe.repo)?, &run_dir, &recipe, None)?;
    }
    for pair in args.chunks(2) {
        match pair {
            ["--accept", key] if !key.is_empty() && !key.chars().any(char::is_control) => {
                if !r.review_items.iter().any(|item| item == key) {
                    return Err(format!("{key} is not an acceptance requested by this stop"));
                }
                if !r.accepted.iter().any(|item| item == key) {
                    r.accepted.push(key.to_string());
                }
            }
            ["--trailer", line]
                if line.split_once(": ").is_some_and(|(key, v)| {
                    !key.is_empty() && key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-') && !v.is_empty()
                }) && !line.chars().any(char::is_control) =>
            {
                r.trailers.push(line.to_string())
            }
            _ => return Err("resume takes --accept <item> or --trailer <line>".into()),
        }
    }
    if matches!(class.as_str(), "handin" | "land") && !args.is_empty() {
        return Err("the sync is already committed".into());
    }
    // Lane unparks and merges before either handing in or starting a new round.
    r.step = match r.stopped_at.ok_or("missing stopped step")? {
        step @ (Step::Fetch | Step::Pack | Step::Clean) => step,
        _ => Step::Lane,
    };
    r.round += 1;
    r.review_items.clear();
    if class != "handin" && r.stopped_at != Some(Step::Land) {
        r.gated_tree.clear();
        r.commit_parent.clear();
    }
    if class == "handin" {
        r.no_land = false;
    }

    let next = r.clone();
    ctx.store.update(|d| d.upstream.insert(name.into(), u))?;
    Ok(next)
}

pub fn serve(ctx: &Ctx, line: &str) -> Result<String> {
    let v =
        makepad_strict_json::parse(line.strip_prefix("upstream ").ok_or("bad upstream request")?.as_bytes()).map_err(|e| e.to_string())?;
    let args: Vec<_> = v
        .as_arr()
        .ok_or("expected upstream words")?
        .iter()
        .map(|x| x.as_str().ok_or("expected a word"))
        .collect::<std::result::Result<_, _>>()?;
    let _one = CONTROL.lock().unwrap_or_else(|e| e.into_inner());
    match args.as_slice() {
        ["list" | "status"] => {
            Ok(ctx.store.read(|d| Value::Obj(d.upstream.iter().map(|(n, u)| (n.clone(), upstream_value(u))).collect()).to_json()))
        }
        ["status", n] => Ok(upstream_value(&record(ctx, n)?).to_json()),
        ["add", path] => {
            let recipe = Recipe::parse(&tracked(&ctx.repo, path)?)?;
            ctx.store.try_update(|d| {
                let u = d.upstream.entry(recipe.name.clone()).or_default();
                if u.running.as_ref().is_some_and(|r| r.step != Step::Done) {
                    return Err("upstream is busy".into());
                }
                u.recipe = path.to_string();
                Ok(())
            })?;
            Ok(obj(vec![("added", s(recipe.name))]).to_json())
        }
        [op @ ("pack" | "run"), n, rest @ ..] => {
            let (mut pin, mut hold) = ("", false);
            let mut it = rest.iter().copied();
            while let Some(k) = it.next() {
                match k {
                    "--pin" if pin.is_empty() => pin = it.next().ok_or("--pin needs a SHA")?,
                    "--no-land" if *op == "run" && !hold => hold = true,
                    _ => return Err(format!("unexpected {k}")),
                }
            }
            begin(ctx, n, pin, hold, *op == "pack")
        }
        ["resume", n, rest @ ..] => resume(ctx, n, rest),
        ["drop", n] => drop_run(ctx, n),
        ["handin", n, "auto" | "hold"] | ["off" | "on", n] | ["on", n, "--every", _] => {
            let mut u = record(ctx, n)?;
            match args[0] {
                "handin" => u.handin_auto = args[2] == "auto",
                "off" => u.on = false,
                _ => {
                    if let Some(hours) = args.get(3) {
                        u.every_h = hours.parse().ok().filter(|h| *h > 0).ok_or("expected positive hours")?;
                    }
                    u.on = true;
                }
            }
            let reply = upstream_value(&u).to_json();
            ctx.store.update(|d| d.upstream.insert(n.to_string(), u))?;
            Ok(reply)
        }
        ["claim", name, pid, key] => {
            let u = record(ctx, name)?;
            let r = u.running.as_ref().ok_or("missing run")?;
            authorize(ctx, r, pid, key)?;
            let lane = ctx.store.read(|d| d.lanes.iter().rev().find(|l| l.name == r.lane && l.state == "live").cloned());
            Ok(obj(vec![
                ("upstream", upstream_value(&u)),
                ("repo", s(ctx.repo.display().to_string())),
                ("home", s(ctx.home.display().to_string())),
                ("lane", lane.as_ref().map(crate::state::lane_value).unwrap_or(Value::Null)),
            ])
            .to_json())
        }
        ["save", name, pid, key, encoded, event] => {
            let v = makepad_strict_json::parse(encoded.as_bytes()).map_err(|e| e.to_string())?;
            let next = upstream_from(&v).running.ok_or("missing checkpoint")?;
            ctx.store.try_update(|d| {
                let u = d.upstream.get_mut(*name).ok_or("unknown upstream")?;
                let r = u.running.as_mut().ok_or("no current run")?;
                authorize(ctx, r, pid, key)?;
                if r.name != next.name
                    || r.at_ms != next.at_ms
                    || r.log != next.log
                    || r.recipe != next.recipe
                    || r.lane != next.lane
                    || r.driver_pid != next.driver_pid
                {
                    return Err("stale or inconsistent checkpoint".into());
                }
                *r = next.clone();
                if matches!(r.step, Step::Done | Step::Parked) && !r.pack_only {
                    u.last_at_ms = wall_ms();
                    if !r.new.is_empty() {
                        u.last_pin = r.new.clone();
                    }
                }
                Ok(())
            })?;
            if !event.is_empty() {
                ctx.store.event(
                    "upstream",
                    if next.step == Step::Parked { Sev::Warn } else { Sev::Info },
                    event.to_string(),
                    next.stop.map(|p| p.1),
                );
            }
            Ok("{}".into())
        }
        _ => Err("unknown upstream request".into()),
    }
}

fn authorize(ctx: &Ctx, r: &UpstreamRun, pid: &str, key: &str) -> Result<()> {
    if pid.parse::<u32>().ok().filter(|p| *p > 0) != r.driver_pid
        || r.driver_pid.is_none()
        || matches!(r.step, Step::Parked | Step::Done)
        || key.is_empty()
        || fs::read_to_string(ticket(&ctx.home, &r.name)).map_err(io)? != key
    {
        Err("driver does not own an active run".into())
    } else {
        Ok(())
    }
}

fn drop_run(ctx: &Ctx, name: &str) -> Result<String> {
    let mut u = record(ctx, name)?;
    let r = u.running.as_mut().ok_or("no run")?;
    if r.step != Step::Parked || alive(r) {
        return Err("drop needs an idle parked run".into());
    }
    let recipe = Recipe::parse(&r.recipe)?;
    if let Some(l) =
        ctx.store.read(|d| d.lanes.iter().rev().find(|l| l.name == r.lane && l.state == "live" && l.created_ms >= r.at_ms).cloned())
    {
        let repo = drive::safe_path(Path::new(l.path.as_str()), &recipe.repo)?;
        let run_dir = dir(&ctx.home, r);
        drive::take_back(&repo, &run_dir, &recipe)?;
        drive::carry_over(&repo, &run_dir, &recipe, &run_dir.join(format!("merge-stop-{}.txt", r.round)))?;
        let carry = drive::safe_path(Path::new(l.path.as_str()), &recipe.carry)?;
        let mut backup = None;
        if carry.try_exists().map_err(io)? {
            let saved = ctx.repo.join("local/agent_state").join(&r.lane).join(r.at_ms.to_string());
            fs::create_dir_all(&saved).map_err(io)?;
            // Retire owns removal. If it refuses dirty work or an open lease, the lane
            // and its carry must still be usable together on resume.
            let copy = saved.join(format!("carry-{}", crate::proto::request_id()));
            fs::create_dir(&copy).map_err(io)?;
            drive::archive_carry(&carry, &copy)?;
            backup = Some(copy);
        }
        if let Err(e) = super::lane::serve(ctx, &format!("lane retire {}", r.lane)) {
            if let Some(kept) = backup {
                return Err(format!("{e}; carry preserved at {}", kept.display()));
            }
            return Err(e);
        }
    }
    drive::remove_run_products(&dir(&ctx.home, r))?;
    r.step = Step::Done;
    r.stop = None;
    u.last_at_ms = wall_ms();
    ctx.store.update(|d| d.upstream.insert(name.into(), u))?;
    ctx.store.event("upstream", Sev::Info, format!("upstream {name}: dropped"), None);
    Ok("{}".into())
}

fn needs_driver(r: &UpstreamRun) -> bool {
    !matches!(r.step, Step::Parked | Step::Done) && !alive(r)
}

pub(super) fn tick(ctx: &Ctx) {
    tick_at(ctx, wall_ms());
}

fn tick_at(ctx: &Ctx, now: u64) {
    let _one = CONTROL.lock().unwrap_or_else(|e| e.into_inner());
    let states = ctx.store.read(|d| d.upstream.clone());
    for (name, u) in states {
        let result = match u.running.as_ref() {
            Some(r) if needs_driver(r) => launch(ctx, r),
            // An exec restart loses the old wait thread. Drop an ended driver's pid before
            // the OS reuses it for an unrelated process and blocks the next manual start.
            Some(r) if matches!(r.step, Step::Parked | Step::Done) && r.driver_pid.is_some() && !alive(r) => {
                ctx.store.update(|d| {
                    if let Some(r) = d.upstream.get_mut(&name).and_then(|u| u.running.as_mut()) {
                        r.driver_pid = None;
                    }
                })
            }
            Some(r) if r.step != Step::Done || alive(r) => continue,
            _ if u.on && now.saturating_sub(u.last_at_ms) >= u64::from(u.every_h) * 3_600_000 => {
                begin(ctx, &name, "", false, false).map(|_| ())
            }
            _ => continue,
        };
        if let Err(e) = result {
            ctx.store.event("upstream", Sev::Err, format!("upstream {name}: {e}"), None);
        }
    }
}

pub fn start(ctx: Arc<Ctx>) {
    std::thread::spawn(move || loop {
        tick(&ctx);
        std::thread::sleep(Duration::from_secs(15));
    });
}

#[cfg(all(test, unix))]
mod tests {
    use super::drive::tests::{run_record, test_ctx, Fixture};
    use super::*;

    #[test]
    fn the_driver_starts_from_the_paired_cli() {
        let repo = Path::new("checkout");
        let cmd = driver_command(repo, "sample");
        assert_eq!(cmd.get_program(), super::super::roll::MasterBin::Cli.live(repo).as_os_str());
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["upstream", "drive", "sample"]);
        assert_eq!(cmd.get_current_dir(), Some(repo));
    }

    #[test]
    fn one_driver_per_upstream() {
        let base = std::env::temp_dir().join(format!("upstream-{}", crate::proto::request_id()));
        let ctx = test_ctx(&base);
        let run = run_record();
        ctx.store.update(|d| d.upstream.insert(run.name.clone(), Upstream { running: Some(run), ..Default::default() })).unwrap();
        assert!(begin(&ctx, "source", "", false, false).unwrap_err().contains("active run"));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_parked_run_blocks_the_timer() {
        let base = std::env::temp_dir().join(format!("upstream-{}", crate::proto::request_id()));
        let mut ctx = test_ctx(&base);
        ctx.store = crate::state::Store::open(&ctx.home, "", Arc::new(|r| panic!("parked timer emitted {}", r.line))).unwrap();
        let parked = UpstreamRun {
            step: Step::Parked,
            stopped_at: Some(Step::Box),
            stop: Some(("patch".into(), "report.md".into())),
            driver_pid: None,
            log: base.join("run.log").display().to_string(),
            ..run_record()
        };
        let source = Upstream { on: true, every_h: 1, last_at_ms: 100, running: Some(parked), ..Default::default() };
        ctx.store.update(|d| d.upstream.insert("source".into(), source.clone())).unwrap();

        tick_at(&ctx, 3_600_101);
        assert_eq!(record(&ctx, "source").unwrap(), source, "the parked run must stay available for resume");
        assert!(!ticket(&ctx.home, "source").exists(), "the timer relaunched the parked driver");
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn the_timer_waits_its_interval() {
        let mut f = Fixture::new();
        f.ctx.repo = f.marker("sync-source");
        let repo = f.ctx.repo.join("apps/apps");
        fs::write(repo.join("recipe.toml"), run_record().recipe).unwrap();
        super::super::git(&repo, &["add", "recipe.toml"]).unwrap();
        super::super::git(&repo, &["-c", "commit.gpgsign=false", "commit", "-qm", "recipe"]).unwrap();
        // The fixture CLI records its arguments and exits. A timer test needs only its launch.
        let cli = super::super::roll::MasterBin::Cli.live(&f.ctx.repo);
        fs::create_dir_all(cli.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&f.control_bin, cli).unwrap();

        let done = UpstreamRun { step: Step::Done, driver_pid: None, ..run_record() };
        let last = 50_000_000;
        let due = last + 2 * 3_600_000;
        let source = Upstream {
            recipe: "apps/apps/recipe.toml".into(),
            every_h: 2,
            last_at_ms: last,
            running: Some(done.clone()),
            ..Default::default()
        };
        let ctx = &f.ctx;
        ctx.store.update(|d| d.upstream.insert("source".into(), source)).unwrap();

        let current = || record(ctx, "source").unwrap().running.unwrap();
        tick_at(ctx, due);
        assert_eq!(current(), done, "the timer is off");
        ctx.store.update(|d| d.upstream.get_mut("source").unwrap().on = true).unwrap();
        tick_at(ctx, due - 1);
        assert_eq!(current(), done, "the interval still has one millisecond to run");
        tick_at(ctx, due);
        assert_eq!(current().step, Step::Fetch, "the full two hours are due");
        while current().driver_pid.is_some() {
            ctx.store.wait(Duration::from_millis(50));
        }
        let calls = f.calls();
        assert_eq!(calls.lines().count(), 1, "expected one driver launch: {calls}");
        assert!(calls.trim_end().ends_with("\tupstream drive source"), "{calls}");
    }
}
