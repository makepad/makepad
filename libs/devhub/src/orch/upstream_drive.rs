//! One process per upstream. Only this process runs the paired CLI and writes the lane.
use super::upstream::{self, io, Recipe, Result};
use crate::state::{upstream_from, upstream_value, Step, Upstream, UpstreamRun};
use makepad_strict_json::{obj, s, Value};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

pub(super) fn sha(v: &str) -> bool {
    v.len() == 40 && v.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(super) fn relative(v: &str) -> Result<()> {
    if v.split('/').any(|p| p.is_empty() || p == "." || p == ".." || p.trim_end_matches(['.', ' ']).eq_ignore_ascii_case(".git"))
        || v.contains(['\\', ':'])
        || v.chars().any(char::is_control)
    {
        return Err(format!("invalid relative path {v:?}"));
    }
    Ok(())
}

pub(super) fn safe_path(base: &Path, rel: &str) -> Result<PathBuf> {
    relative(rel)?;
    let mut path = base.to_path_buf();
    for part in rel.split('/') {
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_symlink() => return Err(format!("unexpected symlink {}", path.display())),
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(io(e)),
            _ => {}
        }
    }
    Ok(path)
}

fn files(root: &Path) -> Result<Vec<String>> {
    fn walk(root: &Path, prefix: &str, out: &mut Vec<String>) -> Result<()> {
        for e in fs::read_dir(root.join(prefix)).map_err(io)? {
            let e = e.map_err(io)?;
            let name = e.file_name().into_string().map_err(|_| "non-UTF-8 outbox name")?;
            let p = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
            relative(&p)?;
            let kind = e.file_type().map_err(io)?;
            if kind.is_file() {
                out.push(p);
            } else if kind.is_dir() {
                walk(root, &p, out)?;
            } else {
                return Err(format!("non-regular outbox entry {p}"));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    if root.try_exists().map_err(io)? {
        if !fs::symlink_metadata(root).map_err(io)?.is_dir() {
            return Err(format!("expected a directory at {}", root.display()));
        }
        walk(root, "", &mut out)?;
    }
    out.sort();
    Ok(out)
}

fn read(base: &Path, rel: &str) -> Result<String> {
    let path = safe_path(base, rel)?;
    if !fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?.is_file() {
        return Err(format!("{rel} is not a regular file"));
    }
    fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))
}

fn checked(cmd: &mut Command) -> Result<String> {
    let out = cmd.output().map_err(io)?;
    if !out.status.success() {
        return Err(format!("{:?} exited {}: {}", cmd.get_program(), out.status, combined(&out).trim()));
    }
    String::from_utf8(out.stdout).map_err(|e| e.to_string())
}

fn git_at(repo: &Path) -> Command {
    let mut cmd = crate::git_exec::command();
    cmd.arg("-C").arg(repo).env("GIT_LITERAL_PATHSPECS", "1");
    cmd
}

fn git(repo: &Path, args: &[&str]) -> Result<String> {
    checked(git_at(repo).args(args)).map(|v| v.trim_end().to_owned())
}

fn ancestor(repo: &Path, base: &str, head: &str) -> Result<bool> {
    let out = git_at(repo).args(["merge-base", "--is-ancestor", base, head]).output().map_err(io)?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(format!("check ancestry: {}", combined(&out))),
    }
}

fn only_merges_since(repo: &Path, base: &str, head: &str) -> Result<()> {
    let commits = git(repo, &["rev-list", "--first-parent", "--no-merges", &format!("{base}..{head}")])?;
    if !commits.is_empty() {
        return Err(format!("the lane has commits after the sync commit: {}", commits.lines().collect::<Vec<_>>().join(", ")));
    }
    Ok(())
}

fn digest(bytes: &[u8]) -> String {
    makepad_core_util::sha256::to_hex(&makepad_network::digest::sha256_hash(bytes))
}

fn blob_bytes(repo: &Path, tree: &str, p: &str) -> Result<Vec<u8>> {
    let out = git_at(repo).args(["cat-file", "blob", &format!("{tree}:{p}")]).output().map_err(io)?;
    if !out.status.success() {
        return Err(format!("read {tree}:{p}: {}", combined(&out)));
    }
    Ok(out.stdout)
}

fn owned_path(repo: &Path, recipe: &Recipe, name: &str) -> Result<PathBuf> {
    if !recipe.owns.iter().any(|p| name.starts_with(p)) {
        return Err(format!("path outside owns: {name}"));
    }
    safe_path(repo, name)
}

fn owned_files(repo: &Path, recipe: &Recipe, args: &[&str]) -> Result<BTreeSet<String>> {
    let output = checked(git_at(repo).args(args).arg("--").args(&recipe.owns))?;
    Ok(output.split_terminator('\0').map(str::to_owned).collect())
}

fn dirty_files(repo: &Path, recipe: &Recipe) -> Result<BTreeSet<String>> {
    let mut paths = owned_files(repo, recipe, &["diff", "--no-renames", "--name-only", "-z", "HEAD"])?;
    paths.extend(owned_files(repo, recipe, &["ls-files", "--others", "--exclude-standard", "-z"])?);
    Ok(paths)
}

fn write_record(path: &Path, data: &str) -> Result<()> {
    let part = path.with_extension("part");
    fs::write(&part, data).map_err(io)?;
    fs::rename(part, path).map_err(io)
}

// Restore tracked paths in one checkout, regardless of the size of the install.
// For additions, also remove a staged entry if the commit step had reached git add.
fn restore_head(repo: &Path, dir: &Path, head: &BTreeSet<String>, paths: &[String]) -> Result<()> {
    let spec = dir.join("restore.paths");
    let mut tracked = Vec::new();
    let mut added = Vec::new();
    for p in paths {
        let list = if head.contains(p) { &mut tracked } else { &mut added };
        list.extend_from_slice(p.as_bytes());
        list.push(0);
    }
    for (list, args) in [
        (tracked, &["checkout", "HEAD"][..]),
        (added, &["rm", "--cached", "-f", "--ignore-unmatch"][..]),
    ] {
        if !list.is_empty() {
            fs::write(&spec, list).map_err(io)?;
            checked(git_at(repo).args(args).arg("--pathspec-file-nul").arg(format!("--pathspec-from-file={}", spec.display())))?;
        }
    }
    for p in paths.iter().filter(|p| !head.contains(*p)) {
        remove_file(&safe_path(repo, p)?)?;
    }
    Ok(())
}

pub(super) fn take_back(repo: &Path, dir: &Path, recipe: &Recipe) -> Result<BTreeSet<String>> {
    let manifest = read(dir, "applied.txt")?;
    let mut matching = Vec::new();
    let mut kept = BTreeSet::new();
    for row in manifest.lines() {
        let (hash, p) = row.split_once(' ').ok_or("invalid applied.txt row")?;
        let path = owned_path(repo, recipe, p)?;
        let matches = if path.try_exists().map_err(io)? {
            hash != "-" && fs::symlink_metadata(&path).map_err(io)?.is_file() && digest(&fs::read(path).map_err(io)?) == hash
        } else {
            hash == "-"
        };
        if matches {
            matching.push(p.to_owned());
        } else {
            kept.insert(p.to_owned());
        }
    }
    if !matching.is_empty() {
        let head = owned_files(repo, recipe, &["ls-tree", "-r", "--name-only", "-z", "HEAD"])?;
        restore_head(repo, dir, &head, &matching)?;
    }
    write_record(&dir.join("applied.txt"), "")?;
    Ok(kept)
}

fn has_markers(bytes: &[u8]) -> bool {
    bytes.split(|b| *b == b'\n').any(|line| {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        [b"<<<<<<< ", b">>>>>>> "].iter().any(|mark| line.strip_prefix(&mark[..]).is_some_and(|label| !label.is_empty()))
    })
}

pub(super) fn check_markers(repo: &Path, dir: &Path, recipe: &Recipe, tree: Option<&str>) -> Result<()> {
    let records = dir.join("merge-paths.txt");
    if !records.try_exists().map_err(io)? {
        return Ok(());
    }
    for p in read(dir, "merge-paths.txt")?.lines().collect::<BTreeSet<_>>() {
        let path = owned_path(repo, recipe, p)?;
        let bytes = if let Some(tree) = tree {
            if git(repo, &["ls-tree", tree, "--", p])?.is_empty() {
                continue;
            }
            blob_bytes(repo, tree, p)?
        } else if path.is_file() {
            fs::read(path).map_err(io)?
        } else {
            continue;
        };
        if has_markers(&bytes) {
            return Err(format!("resolve the merge markers in {p}"));
        }
    }
    Ok(())
}

fn upstream_git(store: &Path) -> Command {
    let mut c = crate::git_exec::command();
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            c.env_remove(key);
        }
    }
    c.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "https")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "protocol.allow=never",
            "-c",
            "protocol.https.allow=always",
            "-c",
            "fetch.fsckObjects=true",
            "-c",
            "credential.helper=",
            "-C",
        ])
        .arg(store);
    c
}

fn pin(repo: &Path, r: &Recipe) -> Result<(String, String)> {
    let doc = makepad_toml_parser::parse_toml(&read(repo, &r.installed)?).map_err(|e| format!("installed pin: {e}"))?;
    let value = |k: &str| doc.root.get(k).and_then(|v| v.as_str()).ok_or_else(|| format!("missing {k} in installed pin"));
    let old = value("commit")?;
    if !sha(old) {
        return Err("invalid installed pin".into());
    }
    Ok((old.to_ascii_lowercase(), value("date")?.to_string()))
}

fn epoch(date: &str) -> Result<i64> {
    let bad = "invalid installed committer date";
    let (day, time) = date.split_once('T').ok_or(bad)?;
    let day = makepad_civil_time::parse_iso(day).ok_or(bad)?;
    let (clock, zone) = time.split_at_checked(8).ok_or(bad)?;
    let hms = |s: &str, upper: i32| s.parse::<i32>().ok().filter(|v| (0..upper).contains(v)).ok_or(bad);
    let parts: Vec<_> = clock.split(':').collect();
    let [h, m, sec] = parts.as_slice() else { return Err(bad.into()) };
    let offset = if zone == "Z" {
        0
    } else {
        let sign = if zone.starts_with('+') {
            1
        } else if zone.starts_with('-') {
            -1
        } else {
            return Err(bad.into());
        };
        let (h, m) = zone[1..].split_once(':').ok_or(bad)?;
        sign * (hms(h, 24)? * 3600 + hms(m, 60)? * 60)
    };
    Ok(i64::from(day) * 86400 + i64::from(hms(h, 24)? * 3600 + hms(m, 60)? * 60 + hms(sec, 60)? - offset))
}

fn tar(src: &Path, out: &Path, entries: &[&str]) -> Result<()> {
    let tmp = out.with_extension("part");
    checked(Command::new("tar").arg("-cf").arg(&tmp).arg("-C").arg(src).args(entries))?;
    fs::rename(tmp, out).map_err(io)
}

const BOX_SCRIPT: &str = r#"exec "$@" --pack "$UPSTREAM_PACK" --out "$DEVHUB_KEEP/outbox" ${UPSTREAM_CARRY:+--carry "$UPSTREAM_CARRY"}"#;

type Control<'a> = &'a (dyn Fn(&str, &str) -> Result<Value> + Sync);

// Inherited as stdin by every child word (the empty file reads as EOF). An orphaned
// lease holder keeps the lock until it exits, before another driver replays the step.
fn word_lock(home: &Path, run: &UpstreamRun) -> Result<fs::File> {
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(upstream::dir(home, run).with_extension("lock"))
        .map_err(io)?;
    lock.lock().map_err(io)?;
    Ok(lock)
}

struct Driver<'a> {
    word_lock: fs::File,
    recipe: Recipe,
    run: UpstreamRun,
    home: PathBuf,
    repo: PathBuf,
    lane: PathBuf,
    cli: PathBuf,
    control: Control<'a>,
    source: Upstream,
    key: String,
    lane_record: Value,
    #[cfg(test)]
    local_origin: Option<PathBuf>,
}

fn field<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v.get(k).and_then(Value::as_str).ok_or_else(|| format!("missing {k}"))
}

pub fn main(name: &str) -> i32 {
    let start = || -> Result<()> {
        let client = crate::cli::retry_master(crate::cli::control)?;
        let call = |service: &str, line: &str| crate::cli::retry_master(|| super::cli::one(&client, service, line));
        let pid = std::process::id().to_string();
        let key =
            fs::read_to_string(std::env::var_os("DEVHUB_UPSTREAM_TICKET").ok_or("driver was not started by the master")?).map_err(io)?;
        let claim = call("upstream", &format!("upstream {}", upstream::words(&["claim", name, &pid, &key]).to_json()))?;
        let repo = PathBuf::from(field(&claim, "repo")?);
        let source = upstream_from(claim.get("upstream").ok_or("missing upstream")?);
        let run = source.running.clone().ok_or("missing run")?;
        let lane = crate::lease::wt::root_of(&repo).join(&run.lane);
        let mut driver = Driver {
            word_lock: word_lock(Path::new(field(&claim, "home")?), &run)?,
            recipe: Recipe::parse(&run.recipe)?,
            run,
            home: field(&claim, "home")?.into(),
            cli: child_cli(&repo),
            repo,
            lane,
            source,
            key,
            control: &call,
            lane_record: claim.get("lane").cloned().unwrap_or(Value::Null),
            #[cfg(test)]
            local_origin: None,
        };
        driver.drive()
    };
    match start() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("upstream {name}: {e}");
            1
        }
    }
}

fn child_cli(repo: &Path) -> PathBuf {
    #[cfg(test)]
    if let Some(p) = std::env::var_os("DEVHUB_TEST_UPSTREAM_BIN") {
        return p.into();
    }
    super::roll::MasterBin::Cli.live(repo)
}

impl Driver<'_> {
    fn dir(&self) -> PathBuf {
        upstream::dir(&self.home, &self.run)
    }
    fn out(&self) -> PathBuf {
        self.dir().join(format!("round-{}", self.run.round)).join("outbox")
    }
    fn store(&self) -> PathBuf {
        self.home.join("upstream").join(format!("{}.git", self.run.name))
    }

    fn save(&mut self, step: Step, message: &str) -> Result<()> {
        self.run.step = step;
        self.source.running = Some(self.run.clone());
        let state = upstream_value(&self.source).to_json();
        let event = if message.is_empty() { String::new() } else { format!("upstream {}: {message}", self.run.name) };
        let args = upstream::words(&["save", &self.run.name, &std::process::id().to_string(), &self.key, &state, &event]);
        (self.control)("upstream", &format!("upstream {}", args.to_json()))?;
        Ok(())
    }

    fn drive(&mut self) -> Result<()> {
        loop {
            let step = self.run.step;
            let mut event = String::new();
            let next = match step {
                Step::Fetch => self.fetch().map(|changed| {
                    if changed {
                        Step::Pack
                    } else {
                        event = format!("pin {} already installed or attempted", self.run.new);
                        Step::Done
                    }
                }),
                Step::Pack => self.pack(&self.run.old).map(|_| {
                    if self.run.pack_only {
                        event = format!("pack {}", self.dir().join("pack.tar").display());
                        Step::Done
                    } else {
                        Step::Lane
                    }
                }),
                Step::Lane => self.prepare_lane(),
                Step::Box => self.box_round(),
                Step::Guards => self.guards().map(|_| Step::Gates),
                Step::Gates => self.gates().map(|_| Step::Commit),
                Step::Commit => self.commit().map(|_| Step::Land),
                Step::Land => self.land(),
                Step::Clean => self.clean().map(|_| {
                    event = format!(
                        "landed #{}, {} -> {}",
                        self.run.landing.as_deref().unwrap_or("?"),
                        &self.run.old[..12],
                        &self.run.new[..12]
                    );
                    Step::Done
                }),
                Step::Parked | Step::Done => return Ok(()),
            };
            match next {
                Ok(Step::Land) if step == Step::Commit && self.run.old != self.run.new
                    && (self.run.no_land || (!self.handin_auto()? && self.run.accepted.is_empty())) => {
                    return self.park("handin", "Gates passed and the sync is committed. Resume to hand it in.");
                }
                Ok(Step::Parked) => return Ok(()),
                Ok(next) => self.save(next, &event)?,
                Err(error) => {
                    let class = match step {
                        Step::Gates | Step::Guards => "gate",
                        Step::Land => "land",
                        _ => "internal",
                    };
                    return self.park(class, &error);
                }
            }
        }
    }

    fn handin_auto(&self) -> Result<bool> {
        let args = upstream::words(&["status", &self.run.name]);
        let u = (self.control)("upstream", &format!("upstream {}", args.to_json()))?;
        u.get("handin_auto").and_then(Value::as_bool).ok_or_else(|| "missing handin setting".into())
    }

    fn park(&mut self, class: &str, why: &str) -> Result<()> {
        let report = self.dir().join(format!("park-{}.md", self.run.round));
        let body = format!(
            "# Upstream {}\n\n{class} during {} on {}\n\n{} -> {}\n\n{why}\n",
            self.run.name,
            self.run.step.word(),
            self.run.lane,
            self.run.old,
            self.run.new
        );
        fs::write(&report, body).map_err(io)?;
        if self.own_lane() {
            (self.control)("lane", &format!("lane park {} upstream {class}", self.run.lane))?;
        }
        self.run.stopped_at = Some(self.run.step);
        self.run.stop = Some((class.into(), report.display().to_string()));
        self.save(Step::Parked, &format!("{class} — {}", report.display()))
    }

    fn own_lane(&self) -> bool {
        self.lane_record.get("created_ms").and_then(Value::as_u64).is_some_and(|t| t >= self.run.at_ms)
            && self.lane_record.get("path").and_then(Value::as_str).is_some_and(|p| Path::new(p) == self.lane)
    }

    fn source_git(&self) -> Command {
        let cmd = upstream_git(&self.store());
        #[cfg(test)]
        if self.local_origin.is_some() {
            let mut cmd = cmd;
            cmd.env("GIT_ALLOW_PROTOCOL", "file").args(["-c", "protocol.file.allow=always"]);
            return cmd;
        }
        cmd
    }

    fn fetch(&mut self) -> Result<bool> {
        let (old, date) = pin(&safe_path(&self.repo, &self.recipe.repo)?, &self.recipe)?;
        let store = self.store();
        fs::create_dir_all(&store).map_err(io)?;
        if !store.join("HEAD").is_file() {
            checked(self.source_git().args(["init", "--bare", "--template="]))?;
        }
        let url = self.recipe.url.as_str();
        #[cfg(test)]
        let url = self.local_origin.as_deref().and_then(Path::to_str).unwrap_or(url);
        let branch = format!("refs/heads/{}", self.recipe.branch);
        let tip = checked(self.source_git().args(["ls-remote", "--exit-code", "--refs", "--", url, &branch]))?;
        let (id, r) = tip.trim_end().split_once('\t').ok_or("invalid ls-remote reply")?;
        if !sha(id) || r != branch {
            return Err("unexpected ls-remote ref".into());
        }
        if self.run.new.is_empty() {
            self.run.new = id.to_ascii_lowercase();
        }
        self.run.old = old;
        if !self.run.pack_only && (self.run.old == self.run.new || self.source.last_pin == self.run.new && self.run.round == 1) {
            return Ok(false);
        }
        let mut fetch = self.source_git();
        fetch.args(["fetch", "--depth", "1", "--no-tags", "--no-recurse-submodules", "--", url]);
        let mut refs = std::collections::BTreeSet::new();
        for id in [&self.run.old, &self.run.new] {
            let name = format!("refs/pins/{id}");
            if crate::gitread::store_rev(&store, &name).as_deref() != Some(id) {
                refs.insert(format!("{id}:{name}"));
            }
        }
        if !refs.is_empty() {
            checked(fetch.args(refs))?;
        }
        let when = checked(self.source_git().args(["show", "-s", "--format=%ct", &self.run.new]))?;
        if self.run.old != self.run.new && when.trim().parse::<i64>().map_err(|_| "bad commit date")? <= epoch(&date)? {
            return Err("upstream's main moved backwards".into());
        }
        Ok(true)
    }

    fn pack(&self, old: &str) -> Result<()> {
        let d = self.dir();
        let stage = d.join("bundle");
        fs::create_dir_all(&stage).map_err(io)?;
        let mut cmd = self.source_git();
        cmd.args(["bundle", "create"]).arg(stage.join("pins.bundle"));
        let mut manifest = String::new();
        for (label, id) in [("old", old), ("new", self.run.new.as_str())] {
            let name = format!("refs/pins/{id}");
            let tree = checked(self.source_git().args(["rev-parse", "--verify", &format!("{name}^{{tree}}")]))?;
            if !sha(tree.trim()) {
                return Err("invalid tree hash".into());
            }
            manifest.push_str(&format!("{label} {id} {}\n", tree.trim()));
            if label == "old" || old != self.run.new {
                cmd.arg(name);
            }
        }
        checked(&mut cmd)?;
        fs::write(stage.join("pack.txt"), manifest).map_err(io)?;
        tar(&stage, &d.join("pack.tar"), &["pack.txt", "pins.bundle"])?;
        fs::remove_dir_all(stage).map_err(io)
    }

    fn prepare_lane(&mut self) -> Result<Step> {
        if self.lane_record.is_null() {
            let req = obj(vec![
                ("name", s(&self.run.lane)),
                ("from", s("work")),
                ("commercial", Value::Bool(self.recipe.commercial)),
                ("with", Value::Arr(self.recipe.with.iter().map(s).collect())),
            ]);
            let v = (self.control)("lane", &format!("lane new {}", req.to_json()))?;
            if Path::new(field(&v, "path")?) != self.lane {
                return Err("lane new returned a different worktree".into());
            }
            self.lane_record = obj(vec![("path", s(self.lane.display().to_string())), ("created_ms", Value::Int(self.run.at_ms as i64))]);
        }
        if !self.own_lane() {
            return Err(format!("{} belongs to an existing lane", self.run.lane));
        }
        if self.run.round > 1 && !self.merge_lane()? {
            return Ok(Step::Parked);
        }
        let after_commit = match (self.run.stopped_at, &self.run.stop) {
            (Some(Step::Commit), Some((class, _))) => class == "handin",
            (Some(Step::Land), _) => self.run.same_pin_base.is_empty(),
            _ => false,
        };
        if !self.run.same_pin_base.is_empty() {
            let repo = safe_path(&self.lane, &self.recipe.repo)?;
            let head = git(&repo, &["rev-parse", "HEAD"])?;
            if head != self.run.same_pin_base {
                if ancestor(&repo, &self.run.same_pin_base, &head)? {
                    if let Err(why) = only_merges_since(&repo, &self.run.same_pin_base, &head) {
                        self.park("land", &why)?;
                        return Ok(Step::Parked);
                    }
                } else {
                    // The bot carried the lane again while the round was parked.
                    self.run.same_pin_base = head.clone();
                }
            }
            if pin(&repo, &self.recipe)?.0 != self.run.new {
                return Err("installed pin changed before the same-pin round".into());
            }
            if self.run.old != self.run.new || self.run.stopped_at == Some(Step::Land) {
                // Begin with the merged files and a fresh pack, without work seeds from the previous derivation.
                let carry = safe_path(&self.lane, &self.recipe.carry)?;
                if carry.try_exists().map_err(io)? {
                    fs::remove_dir_all(carry).map_err(io)?;
                }
            }
            if self.run.old != self.run.new {
                self.pack(&self.run.new)?;
                self.run.old.clone_from(&self.run.new);
            }
            self.run.gated_tree.clear();
            self.run.commit_parent = head;
        }
        self.run.stopped_at = None;
        self.run.stop = None;
        Ok(if after_commit { Step::Land } else { Step::Box })
    }

    fn merge_lane(&mut self) -> Result<bool> {
        let repo = safe_path(&self.lane, &self.recipe.repo)?;
        let dir = self.dir();
        let stop = dir.join(format!("merge-stop-{}.txt", self.run.round));
        // A process can exit between setting files aside and checkpointing Lane.
        // Replay from the saved copies and the committed tree, never from a previous merge result.
        carry_over(&repo, &dir, &self.recipe, &stop)?;
        if !stop.try_exists().map_err(io)? {
            let kept = take_back(&repo, &dir, &self.recipe)?;
            self.set_aside(&repo, kept)?;
            let merge = (|| {
                if self.lane_record.get("parked").and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
                    (self.control)("lane", &format!("lane unpark {}", self.run.lane))?;
                }
                self.word(&["lanes", "merge", &format!("rc-{}", self.run.lane)])
            })();
            carry_over(&repo, &dir, &self.recipe, &stop)?;
            merge?;
        }
        if stop.try_exists().map_err(io)? {
            self.park("merge", &fs::read_to_string(stop).map_err(io)?)?;
            return Ok(false);
        }
        Ok(true)
    }

    fn set_aside(&self, repo: &Path, mut dirty: BTreeSet<String>) -> Result<()> {
        dirty.extend(dirty_files(repo, &self.recipe)?);
        if dirty.is_empty() {
            return Ok(());
        }
        let (_, tip) = crate::nested::branches(&self.repo).into_iter().find(|(name, _)| crate::nested::dir(name) == self.recipe.repo)
            .ok_or_else(|| format!("no landing branch for {}", self.recipe.repo))?;
        let range = format!("HEAD...refs/heads/{tip}");
        let landed = owned_files(repo, &self.recipe, &["diff", "--no-renames", "--name-only", "-z", &range])?;
        let overlap: Vec<_> = dirty.intersection(&landed).cloned().collect();
        if overlap.is_empty() {
            return Ok(());
        }
        let dir = self.dir();
        let head = owned_files(repo, &self.recipe, &["ls-tree", "-r", "--name-only", "-z", "HEAD"])?;
        let mut journal = format!("{}\n", git(repo, &["rev-parse", "HEAD"])?);
        for p in &overlap {
            let path = owned_path(repo, &self.recipe, p)?;
            let mut saved = format!("kept/{p}");
            // Preserve earlier repairs and avoid colliding with a sibling's .base or deletion record.
            if [&saved, &format!("{saved}.base"), &format!("{saved}.deleted")].iter().any(|s| dir.join(s).exists()) {
                saved = format!("kept/{}/{p}", crate::proto::request_id());
            }
            let copy = safe_path(&dir, &saved)?;
            fs::create_dir_all(copy.parent().ok_or("missing kept parent")?).map_err(io)?;
            let repair = if path.try_exists().map_err(io)? {
                if !fs::symlink_metadata(&path).map_err(io)?.is_file() {
                    return Err(format!("non-regular repair {p}"));
                }
                copy_regular(&path, &copy)?;
                "file"
            } else {
                fs::write(dir.join(format!("{saved}.deleted")), []).map_err(io)?;
                "deleted"
            };
            // Two independently added text files merge against the empty ancestor.
            let old = if head.contains(p) { blob_bytes(repo, "HEAD", p)? } else { Vec::new() };
            fs::write(dir.join(format!("{saved}.base")), old).map_err(io)?;
            journal.push_str(&format!("{repair}\t{p}\t{saved}\n"));
        }
        write_record(&dir.join("merge-pending.txt"), &journal)?;
        restore_head(repo, &dir, &head, &overlap)
    }

    fn child(&self) -> Result<Command> {
        let mut cmd = Command::new(&self.cli);
        // A devhub-supervised word follows its lease through idle notices to its final exit.
        // Interactive clients hand idle leases to a job and return exit 5.
        cmd.current_dir(&self.lane).env("DEVHUB_AGENT", format!("devhub-upstream-{}", self.run.name));
        cmd.stdin(Stdio::from(self.word_lock.try_clone().map_err(io)?));
        Ok(cmd)
    }

    fn word(&self, args: &[&str]) -> Result<String> {
        checked(self.child()?.args(args))
    }

    fn box_round(&mut self) -> Result<Step> {
        let out = self.out();
        let kept = out.parent().ok_or("no round directory")?;
        let tmp = self.dir().join("receiving");
        if !kept.exists() {
            if tmp.exists() {
                fs::remove_dir_all(&tmp).map_err(io)?;
            }
            fs::create_dir_all(&tmp).map_err(io)?;
            let mut c = self.child()?;
            c.args(["run", &self.run.lane, "build", "--needs", &self.recipe.step_needs, "--tree", "--cost", "medium", "--input"])
                .arg(format!("UPSTREAM_PACK={}", self.dir().join("pack.tar").display()));
            let carry = safe_path(&self.lane, &self.recipe.carry)?;
            if carry.try_exists().map_err(io)? {
                files(&carry)?;
                let archive = self.dir().join("carry.tar");
                tar(&carry, &archive, &["."])?;
                c.arg("--input").arg(format!("UPSTREAM_CARRY={}", archive.display()));
            }
            c.arg("--keep").arg(&tmp).args(["--", "sh", "-c", BOX_SCRIPT, "sh"]).args(&self.recipe.step);
            let result = c.output().map_err(io)?;
            let log = combined(&result);
            self.run.jobs.extend(lease_ids(&log));
            println!("{log}");
            // A stopped round exits nonzero after publishing its complete report.
            let status = read(&tmp.join("outbox"), "status").map_err(|e| format!("{e}\n{log}"))?;
            if !result.status.success() && !(result.status.code() == Some(1) && status.trim() == "stop") {
                return Err(format!("box exited {}\n{log}", result.status));
            }
            fs::rename(&tmp, kept).map_err(io)?;
        }
        let repo = safe_path(&self.lane, &self.recipe.repo)?;
        let tree = safe_path(&out, "tree")?;
        let changed = files(&tree)?;
        let deleted = read(&out, "deleted.txt")?;
        for path in changed.iter().map(String::as_str).chain(deleted.lines()) {
            if !self.recipe.owns.iter().any(|p| path.starts_with(p)) {
                return Err(format!("outbox path outside owns: {path}"));
            }
            let dst = safe_path(&repo, path)?;
            if dst.try_exists().map_err(io)? && !fs::symlink_metadata(dst).map_err(io)?.is_file() {
                return Err(format!("non-regular destination {path}"));
            }
        }
        if deleted.lines().any(|p| changed.binary_search_by(|v| v.as_str().cmp(p)).is_ok()) {
            return Err("outbox both writes and deletes a file".into());
        }
        let status = read(&out, "status")?;
        let stops = read(&out, "stops.txt")?;
        let report = read(&out, "report.md")?;
        read(&out, "guards.txt")?;
        read(&out, "commit.txt")?;
        if !matches!((status.trim(), stops.is_empty()), ("ok", true) | ("stop", false)) {
            return Err("inconsistent outbox verdict".into());
        }
        let carry = safe_path(&out, "carry")?;
        let entries = files(&carry)?;
        let mut applied = fs::File::create(self.dir().join("applied.txt")).map_err(io)?;
        for name in &changed {
            let src = tree.join(name);
            let bytes = fs::read(&src).map_err(io)?;
            let hash = digest(&bytes);
            replace_regular(&repo.join(name), &bytes[..], fs::metadata(src).map_err(io)?.permissions())?;
            writeln!(applied, "{hash} {name}").map_err(io)?;
        }
        for name in deleted.lines() {
            remove_file(&repo.join(name))?;
            writeln!(applied, "- {name}").map_err(io)?;
        }
        self.replace_carry(&carry, &entries)?;
        if status.trim() == "stop" {
            let class = stops
                .lines()
                .next()
                .and_then(|row| row.split_once('\t'))
                .map(|(class, _)| class)
                .filter(|c| !c.is_empty() && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
                .ok_or("invalid tool stop row")?;
            self.park(class, &report)?;
            return Ok(Step::Parked);
        }
        if pin(&repo, &self.recipe)?.0 != self.run.new {
            return Err("outbox did not install the requested pin".into());
        }
        if let Some(reason) = self.review(&repo, &report, &changed)? {
            self.park("review", &reason)?;
            return Ok(Step::Parked);
        }
        Ok(Step::Guards)
    }

    fn replace_carry(&self, src: &Path, entries: &[String]) -> Result<()> {
        let dest = safe_path(&self.lane, &self.recipe.carry)?;
        let parent = dest.parent().ok_or("carry needs a parent")?;
        fs::create_dir_all(parent).map_err(io)?;
        let staging = parent.join(format!(".upstream-{}-carry", self.run.at_ms));
        let previous = parent.join(format!(".upstream-{}-previous", self.run.at_ms));
        if staging.exists() {
            fs::remove_dir_all(&staging).map_err(io)?;
        }
        fs::create_dir(&staging).map_err(io)?;
        // The keep protocol transports regular files. Restore the empty work root it omits.
        fs::create_dir(staging.join("work")).map_err(io)?;
        for p in entries {
            copy_regular(&src.join(p), &staging.join(p))?;
        }
        if dest.exists() {
            if previous.exists() {
                fs::remove_dir_all(&previous).map_err(io)?;
            }
            fs::rename(&dest, &previous).map_err(io)?;
        }
        fs::rename(staging, &dest).map_err(io)?;
        if previous.exists() {
            fs::remove_dir_all(previous).map_err(io)?;
        }
        Ok(())
    }

    fn review(&mut self, repo: &Path, report: &str, changed: &[String]) -> Result<Option<String>> {
        let mut reworked = std::collections::BTreeSet::new();
        for row in report.lines().skip_while(|s| *s != "## Patch queue").skip(1).take_while(|s| !s.starts_with("## ")) {
            let cols: Vec<_> = row.trim().split('\t').collect();
            if cols.contains(&"same_change=false") {
                reworked.insert(cols[0].to_string());
            }
        }
        // Include a patch edited by a person in the lane before resume, even if the round
        // leaves the file untouched. Match against the bytes the gates will actually test.
        let diff = checked(git_at(repo).args(["diff", "HEAD", "--name-only", "-z", "--"]).args(&self.recipe.owns))?;
        let new = checked(git_at(repo).args(["ls-files", "--others", "--exclude-standard", "-z", "--"]).args(&self.recipe.owns))?;
        let candidates: std::collections::BTreeSet<_> =
            changed.iter().map(String::as_str).chain(diff.split('\0')).chain(new.split('\0')).filter(|p| p.ends_with(".patch")).collect();
        let mut required = Vec::new();
        for p in candidates {
            let path = safe_path(repo, p)?;
            let name = path.file_name().and_then(|n| n.to_str()).ok_or("invalid patch filename")?;
            let old = git_at(repo).args(["show", &format!("HEAD:{p}")]).output().map_err(io)?;
            let old_header = String::from_utf8_lossy(&old.stdout);
            let data = if path.exists() { fs::read(&path).map_err(io)? } else { Vec::new() };
            let header = String::from_utf8_lossy(&data);
            if reworked.remove(name) || patch_files(&old_header) != patch_files(&header) {
                let hash = digest(&data);
                let item = format!("{name}@{hash}");
                if !self.run.accepted.contains(&item) {
                    required.push(item);
                }
            }
        }
        if !reworked.is_empty() {
            return Err(format!("Reworked patches missing from the lane diff: {reworked:?}\n{report}"));
        }
        if !required.is_empty() {
            self.run.review_items = required.clone();
            return Ok(Some(format!(
                "Accept the reviewed patch bytes with {}\n{report}",
                required.iter().map(|i| format!("--accept {i}")).collect::<Vec<_>>().join(" ")
            )));
        }
        Ok(None)
    }

    /// The candidate commit tree. Keep the lane's real index untouched until Commit.
    fn candidate(&self, repo: &Path) -> Result<String> {
        let index = self.dir().join("candidate.index");
        let command = || {
            let mut cmd = git_at(repo);
            cmd.env("GIT_INDEX_FILE", &index);
            cmd
        };
        checked(command().args(["read-tree", "HEAD"]))?;
        checked(command().args(["add", "-A", "--"]).args(&self.recipe.owns))?;
        Ok(checked(command().arg("write-tree"))?.trim().to_owned())
    }

    fn guards(&mut self) -> Result<()> {
        let candidate = self.candidate(&safe_path(&self.lane, &self.recipe.repo)?)?;
        write_record(&self.out().with_file_name("candidate-tree"), &candidate)?;
        let guards = read(&self.out(), "guards.txt")?;
        let cases = guards.lines().filter(|l| !l.trim().is_empty()).map(|l| ("linux".to_string(), l.to_string())).collect();
        self.batch(cases, true)
    }

    fn gates(&mut self) -> Result<()> {
        self.batch(self.recipe.gates.iter().chain(&self.recipe.gates_once).map(|l| ("linux".into(), l.clone())).collect(), false)?;
        self.batch(
            self.recipe
                .platforms
                .iter()
                .filter(|os| os.as_str() != "linux")
                .flat_map(|os| self.recipe.gates.iter().map(move |l| (os.clone(), l.clone())))
                .collect(),
            false,
        )?;
        self.run.gated_tree = read(self.out().parent().ok_or("no round directory")?, "candidate-tree")?;
        Ok(())
    }

    fn batch(&mut self, cases: Vec<(String, String)>, guard: bool) -> Result<()> {
        let this = &*self;
        let results: Vec<_> = std::thread::scope(|scope| {
            let tasks: Vec<_> = cases.iter().map(|(os, line)| scope.spawn(move || this.case(os, line, guard))).collect();
            tasks.into_iter().map(|h| h.join().unwrap_or_else(|_| Err("test worker panicked".into()))).collect()
        });
        let mut errors = Vec::new();
        let mut packages = std::collections::BTreeSet::new();
        for ((_, line), result) in cases.iter().zip(results) {
            match result {
                Ok((ids, failure)) => {
                    self.run.jobs.extend(ids);
                    if let Some(e) = failure {
                        packages.insert(line.split_whitespace().next().unwrap_or(""));
                        errors.push(e);
                    }
                }
                Err(e) => errors.push(e),
            }
        }
        if errors.is_empty() {
            return Ok(());
        }
        // Each diff is named after its destination. Its Cargo manifest identifies its package.
        let diffs = self.out().join("upstream-diff");
        let repo = safe_path(&self.lane, &self.recipe.repo)?;
        for p in files(&diffs)? {
            let Some(dest) = p.strip_suffix(".diff") else { continue };
            for owner in &self.recipe.owns {
                let path = format!("{owner}{dest}/Cargo.toml");
                if !safe_path(&repo, &path)?.is_file() {
                    continue;
                }
                let doc = makepad_toml_parser::parse_toml(&read(&repo, &path)?).map_err(|e| e.to_string())?;
                if let Some(pkg) = doc.get_path(&["package", "name"]).and_then(|v| v.as_str()) {
                    if packages.contains(pkg)
                        || errors
                            .iter()
                            .any(|e| e.contains(&format!("could not compile `{pkg}`")) || e.contains(&format!("check of {pkg} ")))
                    {
                        errors.push(format!("Upstream diff for {pkg}\n{}", read(&diffs, &p)?));
                        break;
                    }
                }
            }
        }
        Err(errors.join("\n\n"))
    }

    fn case(&self, os: &str, line: &str, guard: bool) -> Result<(Vec<String>, Option<String>)> {
        let args = test_args(&self.run.lane, os, line)?;
        let run = |native: bool| -> Result<(i32, String)> {
            let mut cmd = self.child()?;
            cmd.args(&args[..3]);
            if native {
                cmd.args(["--native", "upstream sync: Relax or platform"]);
            }
            let out = cmd.args(&args[3..]).output().map_err(io)?;
            let log = combined(&out);
            println!("{os} {line}{}\n{log}", if native { " (native)" } else { "" });
            Ok((crate::os::exit_code(out.status), log))
        };
        let (code, log) = run(false)?;
        let mut ids = lease_ids(&log);
        if verdict(code, &log, guard) {
            return Ok((ids, None));
        }
        let first = format!("{os} {line}, default route exit {code}\n{}", evidence(&log));
        if code == crate::lease::client::CANCELLED_EXIT && !jit_error(&log) {
            return Ok((ids, Some(first)));
        }
        let (native, second) = run(true)?;
        ids.extend(lease_ids(&second));
        if code == 3 && jit_error(&log) && verdict(native, &second, guard) {
            println!("{os} {line}: Relax error confirmed by native pass");
            return Ok((ids, None));
        }
        Ok((ids, Some(format!("{first}\nNative rerun exit {native}\n{}", evidence(&second)))))
    }

    fn commit(&mut self) -> Result<()> {
        let repo = safe_path(&self.lane, &self.recipe.repo)?;
        if pin(&repo, &self.recipe)?.0 != self.run.new {
            return Err("installed pin changed after gates".into());
        }
        let head = git(&repo, &["rev-parse", "HEAD"])?;
        if self.run.commit_parent.is_empty() {
            self.run.commit_parent = head.clone();
            self.save(Step::Commit, "")?;
        }
        let mut message = read(&self.out(), "commit.txt")?.trim_end().to_string();
        if message.is_empty() {
            return Err("missing commit message".into());
        }
        if !self.run.same_pin_base.is_empty() {
            let (_, parents) = crate::gitread::commit_parts(&repo, &self.run.commit_parent).ok_or("missing same-pin round base")?;
            let tip = match parents.as_slice() {
                [tip] | [_, tip] => tip,
                _ => return Err("unexpected parents at the same-pin round base".into()),
            };
            let scope = self.recipe.owns.iter().find(|p| self.recipe.installed.starts_with(p.as_str())).ok_or("installed pin is outside owns")?;
            let subject = format!("{}: re-sync {} at {:.12} over {:.12}", scope.trim_end_matches('/'), self.run.name, self.run.new, tip);
            message.replace_range(..message.find('\n').unwrap_or(message.len()), &subject);
        }
        if !self.run.trailers.is_empty() {
            message.push_str("\n\n");
            message.push_str(&self.run.trailers.join("\n"));
        }
        let owned = |paths: &str| -> Result<()> {
            for p in paths.split('\0').filter(|p| !p.is_empty()) {
                if !self.recipe.owns.iter().any(|prefix| p.starts_with(prefix)) {
                    return Err(format!("commit includes unowned path {p}"));
                }
            }
            Ok(())
        };
        if !self.run.same_pin_base.is_empty() && !ancestor(&repo, &self.run.sync_commit, &self.run.same_pin_base)? {
            // Later tip merges may follow the single-parent carry while the lane is parked.
            let carried = git(&repo, &["rev-list", "--first-parent", "--no-merges", "-1", &self.run.same_pin_base])?;
            owned(&checked(git_at(&repo).args(["diff", "--no-renames", "--name-only", "-z", &format!("{carried}^"), &carried]))?)?;
        }
        if head != self.run.commit_parent {
            if git(&repo, &["rev-parse", "HEAD^{tree}"])? != self.run.gated_tree
                || git(&repo, &["rev-parse", "HEAD^"])? != self.run.commit_parent
                || git(&repo, &["log", "-1", "--format=%B"])? != message
            {
                return Err("lane HEAD changed during commit".into());
            }
            owned(&checked(git_at(&repo).args(["diff", "--no-renames", "--name-only", "-z", "HEAD^", "HEAD"]))?)?;
            if !git(&repo, &["status", "--porcelain"])?.is_empty() {
                return Err("worktree changed after sync commit".into());
            }
            self.run.sync_commit = head;
            self.run.same_pin_base.clear();
            return write_record(&self.dir().join("applied.txt"), "");
        }
        owned(&checked(git_at(&repo).args(["diff", "--cached", "--no-renames", "--name-only", "-z"]))?)?;
        checked(git_at(&repo).args(["add", "-A", "--"]).args(&self.recipe.owns))?;
        if git(&repo, &["write-tree"])? != self.run.gated_tree {
            return Err("the candidate tree changed while its guards and gates were running".into());
        }
        check_markers(&repo, &self.dir(), &self.recipe, Some(&self.run.gated_tree))?;
        let staged = checked(git_at(&repo).args(["diff", "--cached", "--no-renames", "--name-only", "-z"]))?;
        owned(&staged)?;
        if staged.is_empty() {
            if self.run.same_pin_base.is_empty() {
                return Err("sync produced no owned changes to commit".into());
            }
            self.run.commit_parent = git(&repo, &["rev-parse", &format!("{head}^")])?;
            self.run.sync_commit = head;
        } else {
            let file = self.dir().join("commit-message");
            fs::write(&file, message).map_err(io)?;
            checked(git_at(&repo).args(["commit", "-F"]).arg(file))?;
            self.run.sync_commit = git(&repo, &["rev-parse", "HEAD"])?;
        }
        self.run.same_pin_base.clear();
        write_record(&self.dir().join("applied.txt"), "")
    }

    fn land(&mut self) -> Result<Step> {
        if self.run.landing.is_none() {
            let receipt = self.dir().join(format!("handin-{}.log", self.run.round));
            let queued = |log: &str| {
                log.lines().find_map(|l| l.strip_prefix("queued #")?.split_whitespace().next()?.parse::<u64>().ok()).filter(|id| *id > 0)
            };
            let prior = if receipt.try_exists().map_err(io)? { fs::read_to_string(&receipt).map_err(io)? } else { String::new() };
            if let Some(id) = queued(&prior) {
                self.run.landing = Some(id.to_string());
                self.save(Step::Land, "")?;
            } else {
                let repo = safe_path(&self.lane, &self.recipe.repo)?;
                let sync = &self.run.sync_commit;
                if !sha(sync) || !crate::gitread::commit_parts(&repo, sync).is_some_and(|(tree, parents)| {
                    tree == self.run.gated_tree && parents.first() == Some(&self.run.commit_parent)
                }) {
                    self.park("internal", "the sync commit is not the gated tree")?;
                    return Ok(Step::Parked);
                }
                self.check_lane_at_handin(&repo)?;
                let file = fs::File::create(&receipt).map_err(io)?;
                let status = self.child()?.arg("land").stdout(file.try_clone().map_err(io)?).stderr(file).status().map_err(io)?;
                let log = fs::read_to_string(&receipt).map_err(io)?;
                if !status.success() {
                    return Err(format!("hand-in exited {status}\n{log}"));
                }
                let id = queued(&log).ok_or_else(|| format!("hand-in returned no id\n{log}"))?;
                self.run.landing = Some(id.to_string());
                self.save(Step::Land, "")?;
            }
        }
        let id = self.run.landing.as_deref().ok_or("missing landing id")?;
        let result = self.child()?.args(["land", "wait", id]).output().map_err(io)?;
        if result.status.success() {
            return Ok(Step::Clean);
        }
        let log = combined(&result);
        let prefix = format!("#{id} ");
        // A finished failure needs a new hand-in. Keep a live id across a cut wait.
        if log
            .lines()
            .filter_map(|line| line.strip_prefix(&prefix))
            .any(|row| matches!(row.split_whitespace().nth(1), Some("conflict" | "failed")))
        {
            self.run.landing = None;
        }
        Err(format!("land wait exited {}\n{log}", result.status))
    }

    fn check_lane_at_handin(&mut self, repo: &Path) -> Result<()> {
        let head = crate::gitread::rev(repo, "HEAD").ok_or("missing lane HEAD at hand-in")?;
        let sync = &self.run.sync_commit;
        if head != *sync {
            if !ancestor(repo, sync, &head)? {
                self.run.same_pin_base = head.clone();
                return Err(format!("the sync commit was carried onto a new tip: {head}; resume runs a same-pin round"));
            }
            only_merges_since(repo, sync, &head)?;
        }
        if !git(repo, &["status", "--porcelain"])?.is_empty() {
            return Err("lane has pending edits at hand-in".into());
        }
        if head == *sync {
            return Ok(());
        }
        let diff = |from: &str, to: &str| owned_files(repo, &self.recipe, &["diff", "--no-renames", "--name-only", "-z", from, to]);
        let changed = diff(&self.run.gated_tree, &head)?;
        if changed.is_empty() {
            return Ok(());
        }
        let sync_paths = diff(&self.run.commit_parent, sync)?;
        let overlap: Vec<_> = changed.intersection(&sync_paths).cloned().collect();
        // An unlanded sync cannot fast-forward to the tip. The bot's ordinary merge puts the tip second.
        // A tree diff also compares modes and counts a path absent on both sides as equal.
        let outside = diff(&format!("{head}^2"), &head)?;
        let edited: Vec<_> = changed.difference(&sync_paths).filter(|p| outside.contains(*p)).cloned().collect();
        if !edited.is_empty() {
            return Err(format!("changed outside a merge of the tip: {}", edited.join(", ")));
        }
        if !overlap.is_empty() {
            self.run.same_pin_base = head;
            return Err(format!("the sync and a landing both changed: {}; resume runs a same-pin round over the merge", overlap.join(", ")));
        }
        Ok(())
    }

    fn clean(&self) -> Result<()> {
        if self.lane.is_dir() && self.own_lane() {
            let carry = safe_path(&self.lane, &self.recipe.carry)?;
            if carry.exists() {
                fs::remove_dir_all(carry).map_err(io)?;
            }
        }
        if self.dir().exists() {
            fs::remove_dir_all(self.dir()).map_err(io)?;
        }
        Ok(())
    }
}

pub(super) fn remove_run_products(dir: &Path) -> Result<()> {
    // Keep reports and the driver log after a drop. Outboxes, packs and carry archives
    // belong exclusively to this run.
    for e in fs::read_dir(dir).map_err(io)? {
        let e = e.map_err(io)?;
        let name = e.file_name();
        let n = name.to_str().ok_or("bad run product name")?;
        if n == "bundle" || n == "receiving" || n.strip_prefix("round-").is_some_and(|n| n.parse::<u32>().is_ok()) {
            fs::remove_dir_all(e.path()).map_err(io)?;
        } else if matches!(n, "pack.tar" | "carry.tar" | "pack.part" | "carry.part" | "commit-message" |
            "applied.txt" | "restore.paths" | "merge-paths.txt" | "merge-input" | "merge-pending.txt") {
            remove_file(&e.path())?;
        }
    }
    Ok(())
}

fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io(e)),
    }
}

pub(super) fn archive_carry(src: &Path, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest.join("work")).map_err(io)?;
    for name in files(src)? {
        copy_regular(&src.join(&name), &dest.join(name))?;
    }
    Ok(())
}

fn copy_regular(from: &Path, to: &Path) -> Result<()> {
    let input = fs::File::open(from).map_err(io)?;
    let permissions = input.metadata().map_err(io)?.permissions();
    replace_regular(to, input, permissions)
}

pub(super) fn carry_over(repo: &Path, dir: &Path, recipe: &Recipe, stop: &Path) -> Result<()> {
    let pending = dir.join("merge-pending.txt");
    if !pending.try_exists().map_err(io)? {
        return Ok(());
    }
    let journal = read(dir, "merge-pending.txt")?;
    let mut rows = journal.lines();
    let unchanged = rows.next().ok_or("empty merge journal")? == git(repo, &["rev-parse", "HEAD"])?;
    let head = owned_files(repo, recipe, &["ls-tree", "-r", "--name-only", "-z", "HEAD"])?;
    let dirty = dirty_files(repo, recipe)?;
    let mut report = String::new();
    let mut marked = String::new();
    for row in rows {
        let (repair, row) = row.split_once('\t').ok_or("invalid merge journal row")?;
        let (p, saved) = row.split_once('\t').ok_or("invalid merge journal path")?;
        let path = owned_path(repo, recipe, p)?;
        let copy = safe_path(dir, saved)?;
        let deleted = dir.join(format!("{saved}.deleted"));
        let base = dir.join(format!("{saved}.base"));
        if dirty.contains(p) {
            // Already carried over, or edited after an interrupted restore. Keep those bytes.
            if unchanged || !path.is_file() || !has_markers(&fs::read(&path).map_err(io)?) {
                continue;
            }
        } else if unchanged {
            // A refused or interrupted merge leaves the repair exactly as it was.
            if repair == "deleted" {
                remove_file(&path)?;
            } else {
                copy_regular(&copy, &path)?;
            }
            continue;
        } else if head.contains(p) && repair == "file" && merge_kept(repo, p, dir, &base, &copy)? {
            continue;
        }
        marked.push_str(&format!("{p}\n"));
        let saved = if repair == "deleted" { deleted } else { copy };
        report.push_str(&format!("{p} — {}\n", saved.display()));
    }
    if !marked.is_empty() {
        fs::OpenOptions::new().create(true).append(true).open(dir.join("merge-paths.txt")).map_err(io)?
            .write_all(marked.as_bytes()).map_err(io)?;
        write_record(stop, &format!("Lead: resolve these paths using their kept copies and resume.\n\n{report}"))?;
    }
    remove_file(&pending)
}

fn merge_kept(repo: &Path, p: &str, dir: &Path, base: &Path, copy: &Path) -> Result<bool> {
    let tip = blob_bytes(repo, "HEAD", p)?;
    let text = |bytes: &[u8]| !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok();
    if !text(&tip) || !text(&fs::read(base).map_err(io)?) || !text(&fs::read(copy).map_err(io)?) {
        return Ok(false);
    }
    let input = dir.join("merge-input");
    fs::write(&input, tip).map_err(io)?;
    let result = git_at(repo)
        .args(["merge-file", "-p", "-L", "tip", "-L", "base", "-L", "kept", "--"])
        .arg(input).arg(base).arg(copy).output().map_err(io)?;
    if !matches!(result.status.code(), Some(0..=127)) {
        return Err(format!("git merge-file {p}: {}", combined(&result)));
    }
    let path = safe_path(repo, p)?;
    replace_regular(&path, &result.stdout[..], fs::metadata(&path).map_err(io)?.permissions())?;
    Ok(result.status.success())
}

fn replace_regular(to: &Path, mut input: impl std::io::Read, permissions: fs::Permissions) -> Result<()> {
    let parent = to.parent().ok_or("file needs a parent")?;
    fs::create_dir_all(parent).map_err(io)?;
    // Replace a directory entry, so an existing hard link cannot redirect a write.
    let temp = parent.join(format!(".upstream-copy-{}", crate::proto::request_id()));
    let mut output = fs::OpenOptions::new().write(true).create_new(true).open(&temp).map_err(io)?;
    let result = std::io::copy(&mut input, &mut output)
        .and_then(|_| fs::set_permissions(&temp, permissions))
        .and_then(|_| fs::rename(&temp, to));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map_err(io)
}

fn combined(o: &Output) -> String {
    format!("{}\n{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

fn test_args(lane: &str, os: &str, line: &str) -> Result<Vec<String>> {
    let mut tokens = line.split_whitespace();
    let pkg = tokens.next().filter(|p| super::lane::valid_name(p)).ok_or("missing package name")?;
    let mut args = vec!["test".into(), lane.into(), pkg.into(), "--needs".into(), format!("os={os}")];
    let rest: Vec<_> = tokens.collect();
    let split = rest.iter().position(|w| *w == "--").unwrap_or(rest.len());
    if !matches!(&rest[..split], [] | ["--lib"]) && !matches!(&rest[..split], ["--test",target] if super::lane::valid_name(target)) {
        return Err(format!("bad test line {line}"));
    }
    args.extend(rest.into_iter().map(str::to_owned));
    Ok(args)
}

fn jit_error(log: &str) -> bool {
    !log.contains("LEASE CANCELLED by user") && log.lines().any(|l| l.contains("Relax error, not your change:") || l.contains("JIT error, not your change:"))
}

fn verdict(code: i32, log: &str, guard: bool) -> bool {
    let warning = log.lines().any(|l| {
        let l = l.trim();
        l.starts_with("warning:")
            || l.starts_with("warning[")
            || l.contains(": warning:")
            || l.split_whitespace()
                .collect::<Vec<_>>()
                .windows(2)
                .any(|w| w[0].trim_end_matches(',').parse::<usize>().is_ok_and(|n| n > 0) && w[1].starts_with("warning"))
    });
    code == 0
        && !warning
        && (!guard
            || log.lines().any(|l| {
                l.trim()
                    .strip_prefix("test result: ok. ")
                    .and_then(|l| l.split_once(" passed"))
                    .and_then(|(n, _)| n.parse::<usize>().ok())
                    .is_some_and(|n| n > 0)
            }))
}

fn lease_ids(log: &str) -> Vec<String> {
    log.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| s.strip_prefix('L').is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit())))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .map(str::to_owned)
        .collect()
}

fn patch_files(header: &str) -> std::collections::BTreeSet<&str> {
    header.lines().filter_map(|l| l.strip_prefix("Files: ")?.split_once(" base=").map(|(path, _)| path)).collect()
}

fn evidence(log: &str) -> String {
    let mut lines = Vec::new();
    let mut diagnostic = false;
    for l in log.lines() {
        if l.trim_start().starts_with("error") || l.contains(": error") || l.trim_start().starts_with("warning") || l.contains(": warning")
        {
            diagnostic = true;
        } else if !l.starts_with(char::is_whitespace) {
            diagnostic = false;
        }
        if diagnostic || l.contains("devhub test:") || l.starts_with("test result:") || l.contains("panicked at") || l.contains("Relax error") || l.contains("JIT error")
        {
            lines.push(l);
        }
    }
    if lines.is_empty() {
        log.trim().into()
    } else {
        lines.join("\n")
    }
}

#[cfg(all(test, unix))]
pub(super) mod tests {
    use super::*;
    use crate::orch::Ctx;
    use crate::state::{LaneRec, Store};
    use std::sync::Arc;

    pub(crate) struct Fixture {
        pub(crate) base: PathBuf,
        pub(crate) ctx: Ctx,
        lane: PathBuf,
        pub(crate) control_bin: PathBuf,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    const RECIPE: &str = r#"name="source"
url="https://example.invalid/upstream"
branch="main"
lane="sync-source"
with=["apps"]
commercial=false
repo="apps/apps"
owns=["owned/","fab/brep/"]
installed="owned/pin.toml"
carry="target/carry"
step=["../tool", "a b", "$HOME"]
step_needs="os=linux"
platforms=["linux","macos","windows"]
gates=["part --lib"]
gates_once=["once"]
"#;

    const RULES: &str = "fab/brep/sync/rules.toml";
    const RULE_BYTES: &[u8] = b"first = 1\nmiddle = 2\nlast = 3\n";

    pub(crate) fn test_ctx(base: &Path) -> Ctx {
        let home = base.join("devhub");
        fs::create_dir_all(&home).unwrap();
        let leases = crate::lease::master::LeaseMaster::new(
            "",
            home.clone(),
            Arc::new(|_, _, _| Err("unexpected lease".into())),
            Arc::new(|_| {}),
            Arc::new(|| 1),
            None,
            true,
        );
        Ctx {
            store: Store::open_quiet(&home, "").unwrap(),
            leases: Arc::new(leases),
            machine: String::new(),
            repo: base.join("repo"),
            home,
            monitor: crate::monitor::Monitor::start(&[]),
        }
    }

    pub(crate) fn run_record() -> UpstreamRun {
        UpstreamRun {
            name: "source".into(),
            recipe: RECIPE.into(),
            old: "a".repeat(40),
            new: "b".repeat(40),
            lane: "sync-source".into(),
            step: Step::Box,
            round: 1,
            stop: None,
            accepted: vec![],
            review_items: vec![],
            stopped_at: None,
            trailers: vec![],
            jobs: vec![],
            landing: None,
            at_ms: 1,
            log: "run.log".into(),
            driver_pid: Some(std::process::id()),
            pack_only: false,
            no_land: false,
            commit_parent: String::new(),
            gated_tree: String::new(),
            sync_commit: String::new(),
            same_pin_base: String::new(),
        }
    }

    impl Fixture {
        pub(crate) fn new() -> Self {
            Self::at(std::env::temp_dir().join(format!("upstream-{}", crate::proto::request_id())))
        }
        pub(crate) fn at(base: PathBuf) -> Self {
            let ctx = test_ctx(&base);
            let lane = crate::lease::wt::root_of(&ctx.repo).join("sync-source");
            let repo = lane.join("apps/apps");
            fs::create_dir_all(repo.join("owned")).unwrap();
            git(&repo, &["init", "--quiet", "--template="]).unwrap();
            git(&repo, &["config", "user.name", "Test"]).unwrap();
            git(&repo, &["config", "user.email", "test@example.invalid"]).unwrap();
            fs::write(repo.join("owned/pin.toml"), format!("commit = \"{}\"\ndate = \"2000-01-01T00:00:00Z\"\n", "a".repeat(40))).unwrap();
            fs::create_dir_all(repo.join("fab/brep/sync")).unwrap();
            fs::write(repo.join(RULES), RULE_BYTES).unwrap();
            fs::write(repo.join("fab/brep/SYNC.md"), "initial\n").unwrap();
            git(&repo, &["add", "."]).unwrap();
            git(&repo, &["-c", "commit.gpgsign=false", "commit", "-qm", "old"]).unwrap();
            let tip = ctx.repo.join("apps/apps");
            fs::create_dir_all(tip.parent().unwrap()).unwrap();
            checked(git_at(&repo).args(["worktree", "add", "-q", "-b", "tip"]).arg(tip).arg("HEAD")).unwrap();
            let mut run = run_record();
            run.new = git(&repo, &["rev-parse", "HEAD"]).unwrap();
            fs::write(lane.parent().unwrap().join("new-pin"), &run.new).unwrap();
            let dir = upstream::dir(&ctx.home, &run);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("pack.tar"), []).unwrap();
            fs::write(upstream::ticket(&ctx.home, &run.name), "fixture").unwrap();
            run.log = dir.with_extension("log").display().to_string();
            ctx.store
                .update(|d| {
                    d.lanes.push(LaneRec {
                        name: run.lane.as_str().into(),
                        path: lane.to_string_lossy().into(),
                        branch: "rc-sync-source".into(),
                        state: "live".into(),
                        created_ms: 1,
                        ..Default::default()
                    });
                    d.upstream
                        .insert(run.name.clone(), Upstream { recipe: "recipe.toml".into(), running: Some(run), ..Default::default() });
                })
                .unwrap();
            let ctl = base.join("child");
            crate::testenv::exec_script(
                &ctl,
                r#"#!/bin/sh
set -eu
printf '%s\t%s\n' "$PWD" "$*" >> ../calls
case "$1" in
run)
    while [ "$1" != "--" ]; do
        case "$1" in
            --keep) DEVHUB_KEEP=$2; export DEVHUB_KEEP; shift;;
            UPSTREAM_PACK=*) UPSTREAM_PACK=${1#*=}; export UPSTREAM_PACK;;
            UPSTREAM_CARRY=*) UPSTREAM_CARRY=${1#*=}; export UPSTREAM_CARRY;;
        esac
        shift
    done
    shift
    exec "$@";;
test)
    if [ -p ../guard-ready ] && [ "$4" != --native ]; then
        echo ready > ../guard-ready
        read -r answer < ../guard-release
    fi
    passed=1
    if [ -f ../zero-guard ] && [ "$4" != --native ]; then passed=0; fi
    echo "test result: ok. $passed passed; 0 failed"
    echo 'devhub test: check of part (--tests): ok, 0 warnings';;
land) if [ "$#" = 1 ]; then git -C apps/apps rev-parse HEAD > ../handed-in; echo 'queued #7 sync-source'; else echo 'landed #7'; fi;;
lanes) [ "$2" = merge ]; exec git -C apps/apps merge --no-edit tip;;
*) exit 2;;
esac
"#,
            );
            crate::testenv::exec_script(
                &lane.parent().unwrap().join("tool"),
                r#"#!/bin/sh
set -eu
printf '%s\n' "$@" > ../tool-args
shift 2
[ "$1" = "--pack" ]; [ -f "$2" ]; [ "$3" = "--out" ]
out=$4
if [ -f ../read-pack ]; then tar -xOf "$2" pack.txt > ../seen-pack; fi
mkdir -p "$out/tree/owned"
echo 'sync pin' > "$out/commit.txt"
echo 'part --lib -- proof' > "$out/guards.txt"
echo 'report' > "$out/report.md"
: > "$out/deleted.txt"
: > "$out/stops.txt"
if [ -f ../add-delete ]; then
    printf 'new\n' > "$out/tree/owned/new file"
    printf 'fab/brep/SYNC.md\n' > "$out/deleted.txt"
fi
if [ -f ../render-sync ]; then
    mkdir -p "$out/tree/fab/brep"
    sed '/^<!-- sync -->$/,$d' apps/apps/fab/brep/SYNC.md > "$out/tree/fab/brep/SYNC.md"
    cat ../render-sync >> "$out/tree/fab/brep/SYNC.md"
fi
if [ -f ../a.rs ]; then mkdir -p "$out/tree/fab/brep"; cp ../a.rs "$out/tree/fab/brep/a.rs"; fi
if [ -f ../stop ]; then
    echo stop > "$out/status"; printf 'patch\tAgent\twork needed\n' > "$out/stops.txt"
    mkdir -p "$out/carry/work"; echo seed > "$out/carry/work/header"; exit 1
fi
echo ok > "$out/status"
printf 'commit = "%s"\ndate = "2001-01-01T00:00:00Z"\n' "$(cat ../new-pin)" > "$out/tree/owned/pin.toml"
if [ -f ../outside ]; then echo bad > "$out/tree/README.md"; fi
if [ -f ../zero-guard ]; then
    mkdir -p "$out/upstream-diff" "$out/tree/owned/part"
    printf '[package]\nname = "part"\n' > "$out/tree/owned/part/Cargo.toml"
    echo 'changed copied function' > "$out/upstream-diff/part.diff"
fi
"#,
            );
            Self { base, ctx, lane, control_bin: ctl }
        }

        fn run(&self) -> UpstreamRun {
            self.ctx.store.read(|d| d.upstream["source"].running.clone().unwrap())
        }
        fn run_with(&self, f: impl FnOnce(&mut Driver<'_>) -> Result<()>) -> Result<()> {
            let source = self.ctx.store.read(|d| d.upstream["source"].clone());
            let run = source.running.clone().unwrap();
            let call = |service: &str, line: &str| {
                let v = match service {
                    "lane" => crate::orch::lane::serve(&self.ctx, line),
                    "upstream" => upstream::serve(&self.ctx, line),
                    _ => panic!("{service}"),
                }?;
                makepad_strict_json::parse(v.as_bytes()).map_err(|e| e.to_string())
            };
            let mut d = Driver {
                word_lock: word_lock(&self.ctx.home, &run)?,
                recipe: Recipe::parse(&run.recipe)?,
                run,
                source,
                home: self.ctx.home.clone(),
                repo: self.ctx.repo.clone(),
                lane: self.lane.clone(),
                cli: self.control_bin.clone(),
                control: &call,
                key: "fixture".into(),
                lane_record: self.ctx.store.read(|d| crate::state::lane_value(&d.lanes[0])),
                local_origin: None,
            };
            f(&mut d)
        }
        fn drive(&self) {
            self.run_with(|d| d.drive()).unwrap();
        }
        fn land_file(&self, path: &str, bytes: &[u8]) {
            let tip = self.ctx.repo.join("apps/apps");
            fs::create_dir_all(tip.join(path).parent().unwrap()).unwrap();
            fs::write(tip.join(path), bytes).unwrap();
            git(&tip, &["add", "--", path]).unwrap();
            git(&tip, &["-c", "commit.gpgsign=false", "commit", "-qm", "landing"]).unwrap();
        }
        fn repo(&self) -> PathBuf {
            self.lane.join("apps/apps")
        }
        fn stop_line(&self, class: &str, line: &str) {
            let (actual, report) = self.run().stop.unwrap();
            let body = fs::read_to_string(report).unwrap();
            assert_eq!(actual, class, "{body}");
            assert!(body.lines().any(|s| s == line), "{body}");
            assert!(!self.marker("handed-in").exists());
        }
        fn saved_pin(&self) {
            let pin = self.run().new;
            let store = self.ctx.home.join("upstream/source.git");
            git(&self.repo(), &["init", "--quiet", "--bare", "--template=", store.to_str().unwrap()]).unwrap();
            git(&self.repo(), &["push", "-q", store.to_str().unwrap(), &format!("{pin}:refs/pins/{pin}")]).unwrap();
        }
        fn overlap(&self) -> String {
            self.saved_pin();
            let path = "fab/brep/SYNC.md";
            self.land_file(path, b"intro\nmiddle\nend\n");
            git(&self.repo(), &["merge", "--ff-only", "tip"]).unwrap();
            fs::write(self.marker("render-sync"), b"<!-- sync -->\ngenerated\n").unwrap();
            self.drive();
            assert_eq!(self.run().stop.unwrap().0, "handin");
            self.land_file(path, b"landed intro\nmiddle\nend\n");
            self.resume();
            self.stop_line("land", "the sync and a landing both changed: fab/brep/SYNC.md; resume runs a same-pin round over the merge");
            git(&self.repo(), &["rev-parse", "HEAD"]).unwrap()
        }
        fn carry(&self, unowned: bool) -> String {
            self.saved_pin();
            self.drive();
            assert_eq!(self.run().stop.unwrap().0, "handin");
            self.land_file(RULES, b"landed\n");
            let repo = self.repo();
            let tree = git(&repo, &["merge-tree", "--write-tree", "tip", "HEAD"]).unwrap();
            git(&repo, &["read-tree", "--reset", "-u", &tree]).unwrap();
            if unowned {
                fs::write(repo.join("outside"), "extra").unwrap();
                git(&repo, &["add", "outside"]).unwrap();
            }
            let tree = git(&repo, &["write-tree"]).unwrap();
            let carried = git(&repo, &["commit-tree", &tree, "-p", "tip", "-m", "carried"]).unwrap();
            git(&repo, &["reset", "--hard", &carried]).unwrap();
            self.resume();
            self.stop_line("land", &format!("the sync commit was carried onto a new tip: {carried}; resume runs a same-pin round"));
            carried
        }
        fn resume_same_pin(&self) {
            fs::write(self.marker("read-pack"), []).unwrap();
            let start = self.calls().len();
            self.resume();
            let run = self.run();
            if let Some((class, path)) = run.stop {
                panic!("{class}: {}", fs::read_to_string(path).unwrap());
            }
            assert_eq!(run.step, Step::Done);
            let pin = run.new;
            let tree = git(&self.repo(), &["rev-parse", &format!("{pin}^{{tree}}")]).unwrap();
            assert_eq!(fs::read_to_string(self.marker("seen-pack")).unwrap(), format!("old {pin} {tree}\nnew {pin} {tree}\n"));
            let calls = self.calls();
            let (_, gates) = calls[start..].split_once("\trun ").unwrap();
            let (gates, _) = gates.split_once("\tland\n").unwrap();
            for gate in ["-- proof", "--needs os=linux", "--needs os=macos", "--needs os=windows"] {
                assert!(gates.contains(gate), "{gates}");
            }
            assert_eq!(fs::read_to_string(self.marker("handed-in")).unwrap().trim(), run.sync_commit);
        }
        pub(crate) fn marker(&self, name: &str) -> PathBuf {
            self.lane.parent().unwrap().join(name)
        }
        pub(crate) fn calls(&self) -> String {
            fs::read_to_string(self.marker("calls")).unwrap_or_default()
        }
        fn resume_record(&self) -> Result<()> {
            self.ctx.store.update(|d| d.upstream.get_mut("source").unwrap().running.as_mut().unwrap().driver_pid = None).unwrap();
            upstream::resume_record(&self.ctx, "source", &[])?;
            self.ctx
                .store
                .update(|d| d.upstream.get_mut("source").unwrap().running.as_mut().unwrap().driver_pid = Some(std::process::id()))
                .unwrap();
            Ok(())
        }
        fn resume(&self) {
            self.resume_record().unwrap();
            self.drive();
        }
        fn park_round(&self) {
            fs::write(self.marker("stop"), []).unwrap();
            self.drive();
            assert_eq!(self.run().stop.unwrap().0, "patch");
        }
        fn resume_lane(&self) -> Step {
            self.resume_record().unwrap();
            let mut next = Step::Lane;
            self.run_with(|d| {
                next = d.prepare_lane()?;
                Ok(())
            }).unwrap();
            next
        }
    }

    #[test]
    fn a_tip_change_beside_the_sync_hands_in() {
        let f = Fixture::new();
        fs::write(f.marker("a.rs"), "pub struct A;\n").unwrap();
        f.drive();
        let sync = f.run().sync_commit;
        assert_eq!(git(&f.repo(), &["show", &format!("{sync}:fab/brep/a.rs")]).unwrap(), "pub struct A;");
        f.land_file("fab/brep/sync/tool/x.rs", b"pub struct X;\n");
        f.resume();
        assert_eq!(f.run().step, Step::Done);
        assert_eq!(f.run().sync_commit, sync);
        assert_eq!(f.run().landing.as_deref(), Some("7"));
    }

    #[test]
    fn a_path_both_changed_stops_and_resumes_into_a_same_pin_round() {
        let f = Fixture::new();
        let merge = f.overlap();
        let original = f.run().sync_commit;
        fs::write(f.marker("render-sync"), b"<!-- sync -->\nregenerated\n").unwrap();
        f.resume_same_pin();
        let run = f.run();
        let repo = f.repo();
        let tip = git(&repo, &["rev-parse", "tip"]).unwrap();
        assert_eq!(git(&repo, &["log", "-1", "--format=%s"]).unwrap(), format!("owned: re-sync source at {:.12} over {:.12}", run.new, tip));
        assert_eq!(git(&repo, &["rev-parse", "HEAD^"]).unwrap(), merge);
        assert_eq!(git(&repo, &["rev-parse", "HEAD^^"]).unwrap(), original);
        assert_eq!(fs::read_to_string(repo.join("fab/brep/SYNC.md")).unwrap(), "landed intro\nmiddle\nend\n<!-- sync -->\nregenerated\n");
    }

    #[test]
    fn a_same_pin_round_with_no_change_hands_in_without_a_second_commit() {
        let f = Fixture::new();
        let merge = f.overlap();
        f.resume_same_pin();
        let run = f.run();
        assert_eq!(run.sync_commit, merge);
        assert_eq!(run.commit_parent, git(&f.repo(), &["rev-parse", "HEAD^"]).unwrap());
        assert_eq!(run.gated_tree, git(&f.repo(), &["rev-parse", "HEAD^{tree}"]).unwrap());
    }

    #[test]
    fn a_commit_after_the_sync_commit_stops() {
        let f = Fixture::new();
        f.drive();
        git(&f.repo(), &["commit", "--allow-empty", "-qm", "extra"]).unwrap();
        let extra = git(&f.repo(), &["rev-parse", "HEAD"]).unwrap();
        f.resume();
        f.stop_line("land", &format!("the lane has commits after the sync commit: {extra}"));
    }

    #[test]
    fn a_hand_edit_in_the_merge_stops() {
        let f = Fixture::new();
        let repo = f.repo();
        let doc = "fab/brep/SYNC.md";
        f.land_file(doc, b"intro\nmiddle\nend\n");
        git(&repo, &["merge", "--ff-only", "tip"]).unwrap();
        fs::write(f.marker("render-sync"), b"generated\n").unwrap();
        f.drive();
        f.land_file(doc, b"landed intro\nmiddle\nend\n");
        git(&repo, &["merge", "--no-commit", "tip"]).unwrap();
        fs::write(repo.join(RULES), b"amended in the merge\n").unwrap();
        git(&repo, &["commit", "-qam", "merge with edit"]).unwrap();
        f.resume();
        f.stop_line("land", &format!("changed outside a merge of the tip: {RULES}"));
        assert!(f.run().same_pin_base.is_empty(), "the overlap cannot authorize the hand edit");
    }

    #[test]
    fn a_path_the_tip_deleted_is_let_through() {
        let f = Fixture::new();
        f.drive();
        let tip = f.ctx.repo.join("apps/apps");
        git(&tip, &["rm", RULES]).unwrap();
        git(&tip, &["commit", "-qm", "remove rules"]).unwrap();
        f.resume();
        assert_eq!(f.run().step, Step::Done);
        assert_eq!(f.run().landing.as_deref(), Some("7"));
        assert!(!f.repo().join(RULES).exists());
    }

    #[test]
    fn a_bot_merge_over_an_unlanded_sync_commit_has_the_tip_second() {
        use crate::sync::lanes::{Lanes, Where};

        let f = Fixture::new();
        f.drive();
        let sync = f.run().sync_commit;
        f.land_file(RULES, b"landing\n");
        let repo = f.repo();
        let tip = git(&repo, &["rev-parse", "tip"]).unwrap();
        git(&repo, &["branch", "work", &tip]).unwrap();
        let root = f.base.join("bot-lanes");
        let wt = root.join("sync");
        checked(git_at(&repo).args(["worktree", "add", "-q", "-b", "rc-sync"]).arg(&wt).arg(&sync)).unwrap();
        let bot = Lanes::new("", f.base.join("bot-home"), Arc::new(|_| {}));
        bot.merge_now(&Where { repo, root }, "rc-sync").unwrap();
        assert_eq!(crate::gitread::commit_parts(&wt, "HEAD").unwrap().1, [sync, tip]);
    }

    #[test]
    fn a_carried_sync_commit_resumes_into_a_same_pin_round() {
        let f = Fixture::new();
        let carried = f.carry(false);
        let original = f.run().sync_commit;
        fs::write(f.marker("zero-guard"), []).unwrap();
        f.resume();
        let red = f.run();
        assert_eq!(red.stop.unwrap().0, "gate");
        assert!(red.gated_tree.is_empty());
        assert_eq!(red.sync_commit, original);
        assert!(!f.marker("handed-in").exists());
        fs::remove_file(f.marker("zero-guard")).unwrap();
        f.resume_same_pin();
        let run = f.run();
        assert_eq!(run.sync_commit, carried);
        assert_eq!(run.commit_parent, git(&f.repo(), &["rev-parse", "tip"]).unwrap());
        assert_eq!(run.gated_tree, git(&f.repo(), &["rev-parse", "HEAD^{tree}"]).unwrap());
    }

    #[test]
    fn a_carried_commit_with_an_unowned_path_is_internal() {
        let f = Fixture::new();
        let carried = f.carry(true);
        f.resume();
        f.stop_line("internal", "commit includes unowned path outside");
        assert_ne!(f.run().sync_commit, carried);
    }

    #[test]
    fn a_green_run_commits_once_under_its_prefix() {
        let f = Fixture::new();
        f.drive();
        let r = f.run();
        assert_eq!(r.stop.as_ref().map(|p| p.0.as_str()), Some("handin"), "{:?}", r.stop);
        let repo = f.lane.join("apps/apps");
        assert_eq!(git(&repo, &["diff", "--name-only", "HEAD^", "HEAD"]).unwrap(), "owned/pin.toml");
        assert_eq!(git(&repo, &["rev-list", "--count", "HEAD"]).unwrap(), "2");
        f.ctx.store.update(|d| d.upstream.get_mut("source").unwrap().running.as_mut().unwrap().commit_parent.clear()).unwrap();
        f.resume();
        f.stop_line("internal", "the sync commit is not the gated tree");
        f.ctx.store.update(|d| d.upstream.get_mut("source").unwrap().running.as_mut().unwrap().commit_parent = r.commit_parent).unwrap();
        fs::write(repo.join("pending"), "edit").unwrap();
        f.resume();
        f.stop_line("land", "lane has pending edits at hand-in");
        fs::remove_file(repo.join("pending")).unwrap();
        f.resume();
        assert_eq!(f.run().step, Step::Done);
        assert_eq!(git(&repo, &["rev-list", "--count", "HEAD"]).unwrap(), "2");
    }

    #[test]
    fn a_path_outside_the_prefix_is_refused() {
        let f = Fixture::new();
        fs::write(f.marker("outside"), []).unwrap();
        f.drive();
        let (class, report) = f.run().stop.unwrap();
        assert_eq!(class, "internal");
        assert!(fs::read_to_string(report).unwrap().contains("outside owns: README.md"));
        let repo = f.lane.join("apps/apps");
        assert!(git(&repo, &["status", "--porcelain"]).unwrap().is_empty(), "no valid sibling was applied");
    }

    #[test]
    fn a_resume_takes_back_the_last_rounds_output() {
        let f = Fixture::new();
        let name = "fab/brep/SYNC.md";
        let path = f.lane.join("apps/apps").join(name);
        fs::write(f.marker("render-sync"), "round one\n").unwrap();
        fs::write(f.marker("zero-guard"), []).unwrap();
        f.drive();
        assert_eq!(f.run().stop.unwrap().0, "gate");
        assert_eq!(fs::read_to_string(&path).unwrap(), "initial\nround one\n");
        f.land_file(name, b"landed\n");
        fs::remove_file(f.marker("zero-guard")).unwrap();
        fs::write(f.marker("render-sync"), "round two\n").unwrap();
        f.ctx.store.update(|d| d.upstream.get_mut("source").unwrap().handin_auto = true).unwrap();
        f.resume();
        if let Some((class, report)) = f.run().stop {
            panic!("{class}: {}", fs::read_to_string(report).unwrap());
        }
        assert_eq!(f.run().step, Step::Done);
        assert_eq!(fs::read_to_string(path).unwrap(), "landed\nround two\n");
    }

    #[test]
    fn a_persons_edit_survives_a_resume() {
        let f = Fixture::new();
        f.park_round();
        let path = f.lane.join("apps/apps").join(RULES);
        let repair = b"first = 10\r\n# keep the trailing space ";
        fs::write(&path, repair).unwrap();
        f.land_file("fab/brep/SYNC.md", b"landing\n");
        assert_eq!(f.resume_lane(), Step::Box);
        assert_eq!(fs::read(path).unwrap(), repair);
    }

    #[test]
    fn a_persons_edit_is_merged_over_the_tip() {
        let f = Fixture::new();
        f.park_round();
        let path = f.lane.join("apps/apps").join(RULES);
        fs::write(&path, b"first = 10\nmiddle = 2\nlast = 3\n").unwrap();
        f.land_file(RULES, b"first = 1\nmiddle = 2\nlast = 30\n");
        assert_eq!(f.resume_lane(), Step::Box);
        assert_eq!(fs::read(path).unwrap(), b"first = 10\nmiddle = 2\nlast = 30\n");
    }

    #[test]
    fn a_collision_with_a_persons_edit_parks_as_merge() {
        let f = Fixture::new();
        fs::write(f.marker("render-sync"), b"generated\n").unwrap();
        f.park_round();
        let name = "fab/brep/SYNC.md";
        let repo = f.lane.join("apps/apps");
        let path = repo.join(name);
        fs::write(&path, b"repair\n").unwrap();
        fs::remove_file(repo.join(RULES)).unwrap();
        fs::write(repo.join("owned/binary"), b"repair\0").unwrap();
        let tip = f.ctx.repo.join("apps/apps");
        fs::write(tip.join(RULES), b"landed rule\n").unwrap();
        fs::write(tip.join("owned/binary"), b"landed\0").unwrap();
        git(&tip, &["add", "--", RULES, "owned/binary"]).unwrap();
        f.land_file(name, b"landing\n");
        assert_eq!(f.resume_lane(), Step::Parked);
        let (class, report) = f.run().stop.unwrap();
        assert_eq!(class, "merge");
        let kept = upstream::dir(&f.ctx.home, &f.run()).join("kept");
        let report = fs::read_to_string(report).unwrap();
        for saved in [name, "fab/brep/sync/rules.toml.deleted", "owned/binary"] {
            assert!(report.contains(kept.join(saved).to_str().unwrap()), "{report}");
        }
        assert_eq!(fs::read(kept.join(name)).unwrap(), b"repair\n");
        assert_eq!(fs::read(kept.join(format!("{name}.base"))).unwrap(), b"initial\n");
        assert_eq!(fs::read(kept.join("owned/binary")).unwrap(), b"repair\0");
        assert_eq!(fs::read(repo.join("owned/binary")).unwrap(), b"landed\0");
        assert_eq!(fs::read(repo.join(RULES)).unwrap(), b"landed rule\n");
        let marked = fs::read_to_string(&path).unwrap();
        assert!(marked.contains("<<<<<<< tip\nlanding\n") && marked.contains("repair\n>>>>>>> kept\n"), "{marked}");
        assert!(f.resume_record().unwrap_err().contains(name));
        assert_eq!(f.run().round, 2);
        fs::write(&path, b"resolved\n").unwrap();
        // The next round can reintroduce a marker after the lead has resolved the file.
        fs::remove_file(f.marker("stop")).unwrap();
        fs::write(f.marker("render-sync"), b">>>>>>> reintroduced\n").unwrap();
        f.resume();
        assert_eq!(f.run().stopped_at, Some(Step::Commit));
        assert!(fs::read_to_string(f.run().stop.unwrap().1).unwrap().contains("merge markers"));
        assert_eq!(git(&repo, &["rev-parse", "HEAD"]).unwrap(), git(&repo, &["rev-parse", "tip"]).unwrap());
        assert!(f.resume_record().unwrap_err().contains(name));
    }

    #[test]
    fn a_file_the_round_added_is_removed_on_take_back() {
        let f = Fixture::new();
        fs::write(f.marker("add-delete"), []).unwrap();
        f.park_round();
        let repo = f.lane.join("apps/apps");
        let added = repo.join("owned/new file");
        let deleted = repo.join("fab/brep/SYNC.md");
        assert_eq!(fs::read(&added).unwrap(), b"new\n");
        assert!(!deleted.exists());
        let manifest = upstream::dir(&f.ctx.home, &f.run()).join("applied.txt");
        assert_eq!(fs::read_to_string(&manifest).unwrap(), format!("{} owned/new file\n- fab/brep/SYNC.md\n", digest(b"new\n")));
        assert_eq!(f.resume_lane(), Step::Box);
        assert!(!added.exists());
        assert_eq!(fs::read(&deleted).unwrap(), b"initial\n");
        assert!(fs::read(&manifest).unwrap().is_empty());

        // Drop takes back the same pair before retire reports the remaining human file.
        f.run_with(|d| d.box_round().map(|_| ())).unwrap();
        fs::write(repo.join("owned/notes"), b"keep me").unwrap();
        f.ctx.store.update(|d| d.upstream.get_mut("source").unwrap().running.as_mut().unwrap().driver_pid = None).unwrap();
        let refusal = upstream::serve(&f.ctx, r#"upstream ["drop","source"]"#).unwrap_err();
        assert!(refusal.contains("owned/notes") && !refusal.contains("owned/new file"), "{refusal}");
        assert_eq!(fs::read(repo.join("owned/notes")).unwrap(), b"keep me");
        assert!(!added.exists());
        assert_eq!(fs::read(deleted).unwrap(), b"initial\n");
    }

    #[test]
    fn a_stop_parks_and_resume_runs_the_step_again() {
        let f = Fixture::new();
        fs::write(f.marker("stop"), []).unwrap();
        f.drive();
        assert_eq!(f.run().step, Step::Parked);
        assert_eq!(f.run().stop.unwrap().0, "patch");
        assert!(f.ctx.store.read(|d| !d.lanes[0].parked.is_empty()));
        assert_eq!(git(&f.lane.join("apps/apps"), &["rev-list", "--count", "HEAD"]).unwrap(), "1");
        assert_eq!(fs::read_to_string(f.lane.join("target/carry/work/header")).unwrap(), "seed\n");
        fs::remove_file(f.marker("stop")).unwrap();
        f.resume();
        assert_eq!(f.run().stop.unwrap().0, "handin");
        assert_eq!(f.calls().lines().filter(|l| l.contains("\trun ")).count(), 2);
        assert!(f.calls().contains("--input UPSTREAM_CARRY="));
    }

    #[test]
    fn an_unchanged_tip_starts_nothing() {
        let f = Fixture::new();
        let origin = f.base.join("origin.git");
        fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "-q", "--bare", "--template="]).unwrap();
        let nested = f.lane.join("apps/apps");
        git(&nested, &["push", "-q", origin.to_str().unwrap(), "HEAD:refs/heads/main"]).unwrap();
        let head = git(&nested, &["rev-parse", "HEAD"]).unwrap();
        let pin = f.ctx.repo.join("apps/apps/owned");
        fs::create_dir_all(&pin).unwrap();
        fs::write(pin.join("pin.toml"), format!("commit=\"{head}\"\ndate=\"2000-01-01T00:00:00Z\"")).unwrap();
        f.run_with(|d| {
            d.local_origin = Some(origin.clone());
            d.run.step = Step::Fetch;
            d.run.new.clear();
            d.drive()?;
            assert_eq!(d.run.step, Step::Done);
            assert!(!d.store().join("refs/pins").exists());
            // Manual packs also work when the two rows name the same pin.
            d.run.pack_only = true;
            assert!(d.fetch()?);
            d.pack(&d.run.old)?;
            assert!(d.dir().join("pack.tar").is_file());
            // Move the upstream tip and check the same two-pin tar that the box receives.
            git(&nested, &["-c", "commit.gpgsign=false", "commit", "--allow-empty", "-qm", "new"])?;
            git(&nested, &["push", "-q", origin.to_str().unwrap(), "HEAD:refs/heads/main"])?;
            let new = git(&nested, &["rev-parse", "HEAD"])?;
            d.run.new.clear();
            fs::write(pin.join("pin.toml"), format!("commit=\"{head}\"\ndate=\"2100-01-01T00:00:00Z\"")).map_err(io)?;
            assert_eq!(d.fetch().unwrap_err(), "upstream's main moved backwards");
            fs::write(pin.join("pin.toml"), format!("commit=\"{head}\"\ndate=\"2000-01-01T00:00:00Z\"")).map_err(io)?;
            assert!(d.fetch()?);
            d.pack(&d.run.old)?;
            let manifest = checked(Command::new("tar").arg("-xOf").arg(d.dir().join("pack.tar")).arg("pack.txt"))?;
            let tree = git(&nested, &["rev-parse", "HEAD^{tree}"])?;
            assert_eq!(manifest, format!("old {head} {tree}\nnew {new} {tree}\n"));
            Ok(())
        })
        .unwrap();
        assert!(f.calls().is_empty());
    }

    #[test]
    fn a_restart_continues_at_the_saved_step() {
        let f = Fixture::new();
        f.run_with(|d| {
            d.box_round()?;
            d.save(Step::Guards, "")
        })
        .unwrap();
        f.drive();
        assert_eq!(f.run().stop.unwrap().0, "handin");
        assert_eq!(f.calls().lines().filter(|l| l.contains("\trun ")).count(), 1);
        assert!(f.calls().contains("--needs os=linux --lib -- proof"));
    }

    #[test]
    fn a_guard_line_with_zero_tests_fails() {
        let fixture = Fixture::new();
        fs::write(fixture.marker("zero-guard"), []).unwrap();
        fixture.drive();
        let stop = fixture.run().stop.unwrap();
        assert_eq!(stop.0, "gate");
        let report = fs::read_to_string(stop.1).unwrap();
        for evidence in ["0 passed", "Native rerun exit 0", "1 passed", "changed copied function"] {
            assert!(report.contains(evidence), "{report}");
        }
        assert_eq!(fixture.calls().lines().filter(|l| l.contains("\ttest ")).count(), 2);
        assert!(!verdict(0, "test result: ok. 1 passed; 0 failed\nwarning: an unused import", true));
    }

    #[test]
    fn the_driver_runs_its_words_in_the_lane_worktree() {
        let f = Fixture::new();
        f.ctx.store.update(|d| d.upstream.get_mut("source").unwrap().handin_auto = true).unwrap();
        f.drive();
        assert_eq!(f.run().step, Step::Done);
        let calls = f.calls();
        assert!(calls.contains("\tland wait 7"), "{calls}");
        assert!(calls
            .lines()
            .all(|l| l.split_once('\t').is_some_and(|(p, _)| fs::canonicalize(p).unwrap() == fs::canonicalize(&f.lane).unwrap())));
    }

    #[test]
    fn a_step_word_with_a_space_or_dollar_reaches_the_tool_verbatim() {
        let f = Fixture::new();
        f.run_with(|d| d.box_round().map(|_| ())).unwrap();
        let args = fs::read_to_string(f.marker("tool-args")).unwrap();
        let words: Vec<_> = args.lines().collect();
        assert_eq!(&words[..3], ["a b", "$HOME", "--pack"]);
        assert_eq!(words.len(), 6);
        assert!(words[5].ends_with("/receiving/outbox"));
    }
}
