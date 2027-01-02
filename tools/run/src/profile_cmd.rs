//! `makepad profile`: a run of a package that reports the functions and modules its time went to
//! which no `#[relax(hot)]` covers (relax-inspect's hotlist.rs).

use makepad_remote::discovery::{self, App};
use relax_inspect::hotlist::Hot;
use relax_runner::HelpLine::{Blank, Text, Usage};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

pub const COMMAND: relax_runner::HostCommand = relax_runner::HostCommand {
    name: "profile",
    row: ("profile <package>", "List a program's hot functions without #[relax(hot)]"),
    title: "list the functions a program spends its time in",
    page: &[
        Blank,
        Usage("makepad profile <package> [--for <seconds>] [run options] [-- args]"),
        Blank,
        Text("Starts the package with `run --ahead` and samples it until it ends, or for"),
        Text("--for seconds of its own time. Use the program as its users do meanwhile."),
        Text("Then it lists the hottest functions and modules the ahead-of-time build"),
        Text("bounds: it inlines in full only in loops and in code marked hot. Mark pure"),
        Text("computation with #[relax(hot)] on the fn or module, or #![relax(hot)] in it."),
        Blank,
        Text("For a program that is already running: makepad inspect <pid> prof hot=1"),
        Text("For what its check costs and which items' edits check the most again:"),
        Text("makepad check --remarks <package>"),
    ],
    main,
};

/// One request's seconds: what a program that ends during it loses.
const CHUNK: u64 = 2;

#[derive(Debug, PartialEq)]
struct Request {
    seconds: Option<u64>,
    run: Vec<String>,
}

fn parse(args: &[String]) -> Result<Request, String> {
    let (mut seconds, mut run) = (None, Vec::new());
    let mut words = args.iter();
    while let Some(word) = words.next() {
        if word == "--" {
            run.push(word.clone());
            run.extend(words.by_ref().cloned());
            break;
        }
        let (name, value) = word.split_once('=').map_or((word.as_str(), None), |(n, v)| (n, Some(v.to_string())));
        if name != "--for" {
            run.push(word.clone());
            continue;
        }
        let value = value.or_else(|| words.next().cloned()).filter(|v| !v.is_empty()).ok_or_else(|| format!("{name} wants a value"))?;
        seconds = Some(value.parse().ok().filter(|s| *s > 0).ok_or_else(|| format!("--for {value}: wants a number of seconds"))?);
    }
    if run.first().is_none_or(|w| w == "--") { return Err("which package?".into()); }
    Ok(Request { seconds, run })
}

fn main(args: &[String]) -> i32 {
    let request = match parse(args) {
        Ok(request) => request,
        Err(why) => {
            eprintln!("makepad profile: {why}\nusage: makepad profile <package> [--for <seconds>] [run options] [-- args]");
            return 2;
        }
    };
    match profile(&request) {
        Ok(code) => code,
        Err(why) => {
            eprintln!("makepad profile: {why}");
            1
        }
    }
}

fn profile(request: &Request) -> Result<i32, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut child = Command::new(exe).args(["run", "--ahead"]).args(&request.run).spawn().map_err(|e| e.to_string())?;
    let mut hot = Hot::default();
    let sampled = sample(&mut child, request, &mut hot);
    let ended = child.try_wait().map_err(|e| e.to_string())?;
    if ended.is_none() {
        stop(&mut child).map_err(|e| e.to_string())?;
    }
    sampled?;
    if hot.samples() == 0 {
        return Err(match ended {
            Some(status) if !status.success() => format!("nothing to list: the run failed ({status})"),
            _ => "no sample was in the program's compiled code: did it run long enough?".into(),
        });
    }
    print!("{}", hot.report());
    // what was seen is told either way; a program that failed says so with its own code
    Ok(ended.and_then(|status| status.code()).unwrap_or(0))
}

/// Asks the program to end (the run commits its cache and passes the signal to a restarted child)
/// and kills what is left of it after ten seconds.
fn stop(child: &mut Child) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        const SIGTERM: i32 = 15;
        // SAFETY: a signal to our own child, which was not waited for: the pid is still its own
        unsafe { kill(child.id() as i32, SIGTERM) };
        let asked = Instant::now();
        while asked.elapsed() < Duration::from_secs(10) {
            if child.try_wait()?.is_some() { return Ok(()); }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    makepad_remote::procs::kill_tree(child.id())?;
    child.wait().map(|_| ())
}

/// Samples until the program ends or was sampled for the time asked for.
fn sample(child: &mut Child, request: &Request, hot: &mut Hot) -> Result<(), String> {
    let mut began: Option<Instant> = None;
    let mut app: Option<App> = None;
    let options = [format!("s={CHUNK}"), "hz=500".to_string()];
    loop {
        if child.try_wait().map_err(|e| e.to_string())?.is_some() { return Ok(()); }
        if let (Some(t), Some(limit)) = (began, request.seconds) {
            if t.elapsed() >= Duration::from_secs(limit) { return Ok(()); }
        }
        if app.is_none() { app = discovery::by_pid(child.id()); }
        let answered = app.as_ref().is_some_and(|app| hot.sample(app, &options).unwrap_or(false));
        if !answered {
            // it is still being compiled, or it has just ended
            app = None;
            std::thread::sleep(Duration::from_millis(200));
        } else if hot.samples() > 0 {
            began.get_or_insert_with(|| Instant::now() - Duration::from_secs(CHUNK));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_commands_own_words_stay_out_of_the_run() {
        let of = |s: &str| parse(&s.split_whitespace().map(str::to_string).collect::<Vec<_>>());
        let r = of("app --for=20 --features x -- --for theirs").unwrap();
        assert_eq!(r.seconds, Some(20));
        assert_eq!(r.run, ["app", "--features", "x", "--", "--for", "theirs"]);
        for bad in ["", "--for 2", "app --for", "app --for=", "app --for 0", "-- app"] { assert!(of(bad).is_err(), "{bad}"); }
    }
}
