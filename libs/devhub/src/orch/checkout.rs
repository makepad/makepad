// SPDX-License-Identifier: MIT OR Apache-2.0
//! Commands whose existing CLI must inspect the registered worktree.
//! The client sends words only. The master chooses both executable and
//! directory, and all test routing and hand-in checks stay in the CLI.
#![forbid(unsafe_code)]

use super::Ctx;
use crate::{proto, state::LaneRec};
use makepad_remote::json_str;
use makepad_strict_json::{self as json, Value};
use std::path::Path;
use std::process::{Command, Stdio};

fn command(repo: &Path, lanes: &[LaneRec], line: &str) -> Result<Command, String> {
    let v = json::parse_depth(line.as_bytes(), 3)?;
    if !matches!(&v, Value::Obj(fields) if fields.len() == 2) {
        return Err("checkout expects only agent and args".into());
    }
    let agent = v.get("agent").and_then(Value::as_str).filter(|s| proto::valid_name(s)).ok_or("invalid DevHub agent")?;
    let args: Vec<&str> = v.get("args").and_then(Value::as_arr).ok_or("expected checkout arguments")?.iter()
        .map(|w| w.as_str().filter(|s| !s.contains(['\0', '\r', '\n'])).ok_or("expected single-line arguments"))
        .collect::<Result<_, _>>()?;
    let lane = match args.as_slice() {
        ["test", lane, pkg, ..] if proto::valid_package(pkg) => *lane,
        ["land", branch, rest @ ..] if rest.is_empty() || matches!(rest, [pair] if pair.strip_prefix("apps=") == Some(*branch)) => {
            branch.strip_prefix("rc-").ok_or("expected a lane branch")?
        }
        _ => return Err("checkout accepts test <lane> <pkg> or land rc-<lane> [apps=rc-<lane>]".into()),
    };
    if !super::lane::valid_name(lane) { return Err("invalid lane name".into()); }
    let name = proto::lane_name(lane);
    let mut live = lanes.iter().filter(|l| l.name == name && l.state == "live");
    let row = live.next().ok_or_else(|| format!("no active checkout for lane {name}"))?;
    if live.next().is_some() || !Path::new(row.path.as_str()).is_absolute() || row.branch != format!("rc-{name}")
        || (args[0] == "land" && row.branch != args[1]) {
        return Err(format!("expected a unique active worktree and branch for {name}"));
    }
    let program = repo.join("target/host").join(format!("makepad{}", std::env::consts::EXE_SUFFIX));
    let mut cmd = makepad_remote::group::command(program);
    cmd.arg("devhub").args(args).current_dir(row.path.as_str()).stdin(Stdio::null())
        .env("DEVHUB_AGENT", agent).env_remove(makepad_devhub_conf::MASTER_ENV);
    Ok(cmd)
}

pub(super) fn serve(ctx: &Ctx, line: &str) -> Result<String, String> {
    let mut cmd = ctx.store.read(|d| command(&ctx.repo, &d.lanes, line))?;
    let mut result = cmd.output().map_err(|e| format!("start the master's host CLI: {e}"))?;
    if !result.stdout.is_empty() && !result.stdout.ends_with(b"\n") && !result.stderr.is_empty() {
        result.stdout.push(b'\n');
    }
    result.stdout.extend(result.stderr);
    Ok(format!(r#"{{"exit":{},"output":{}}}"#, result.status.code().unwrap_or(1),
        json_str(&String::from_utf8_lossy(&result.stdout))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    fn lane() -> LaneRec {
        LaneRec { name: "test-lane".into(), branch: "rc-test-lane".into(), state: "live".into(),
            path: std::env::temp_dir().join("test lane").to_string_lossy().into(), ..Default::default() }
    }

    #[test]
    fn canonical_worktree_commands_preserve_arguments_and_use_local_control() {
        let row = lane();
        let repo = std::env::temp_dir().join("main");
        let run = |s| command(&repo, std::slice::from_ref(&row), s).unwrap();
        let cmd = run(r#"{"agent":"msh","args":["test","TEST-lane","demo","--live","--lib","--","two words"]}"#);
        assert_eq!(cmd.get_current_dir(), Some(Path::new(row.path.as_str())));
        assert_eq!(cmd.get_program(), repo.join("target/host").join(format!("makepad{}", std::env::consts::EXE_SUFFIX)));
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["devhub", "test", "TEST-lane", "demo", "--live", "--lib", "--", "two words"]);
        assert!(cmd.get_envs().any(|(k, v)| k == "DEVHUB_AGENT" && v == Some(OsStr::new("msh"))));
        assert!(cmd.get_envs().any(|(k, v)| k == makepad_devhub_conf::MASTER_ENV && v.is_none()));
        let cmd = run(r#"{"agent":"msh","args":["land","rc-test-lane","apps=rc-test-lane"]}"#);
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["devhub", "land", "rc-test-lane", "apps=rc-test-lane"]);
    }

    #[test]
    fn checkout_requires_a_unique_live_lane_and_never_takes_a_caller_path_or_program() {
        let repo = std::env::temp_dir();
        for args in [r#"["land","rule","off"]"#, r#"["land","rc-test-lane","apps=rc-other"]"#,
            r#"["land","rc-test-lane","--show","example"]"#, r#"["test","../test-lane","demo"]"#,
            r#"["test","test-lane","--flag"]"#, r#"["test","test-lane","demo","bad\narg"]"#,
            r#"["run","test-lane","demo"]"#, r#"["test","test-lane","demo",1]"#] {
            let line = format!(r#"{{"agent":"msh","args":{args}}}"#);
            assert!(command(&repo, &[lane()], &line).is_err(), "{args}");
        }
        let line = r#"{"agent":"msh","args":["test","test-lane","demo"]}"#;
        for lanes in [vec![], vec![lane(), lane()], vec![LaneRec { branch: "work".into(), ..lane() }],
            vec![LaneRec { state: "removed".into(), ..lane() }], vec![LaneRec { path: "relative".into(), ..lane() }]] {
            assert!(command(&repo, &lanes, line).is_err());
        }
        assert!(command(&repo, &[lane()], &line.replace("msh", "bad agent")).is_err());
        assert!(command(&repo, &[lane()], &line.replace("{", r#"{"path":"here","#)).is_err());
    }
}
