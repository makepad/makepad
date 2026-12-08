#![forbid(unsafe_code)]

//! WPT pipe commands and the fixture protocols implemented by the local server.
use crate::http_sub::{set, Context};
use crate::runner::{parse_json, Json};
use crate::WptFsTransport;
use makepad_web_net::RawHttpResponse as Response;
use std::time::Duration;

fn wait(seconds: f64) {
    if seconds > 0.0 { std::thread::sleep(Duration::from_secs_f64(seconds.min(0.05))); }
}

// The transport is blocking, so the in-process path waits for the same final
// byte as HTTP. A trickle repeats its preceding N instructions with rN.
#[derive(Default)]
pub(crate) struct Trickle {
    parts: Vec<Part>,
    delay_budget: Duration,
}
enum Part { Bytes(usize), Delay(Duration), Repeat(usize) }

impl Trickle {
    pub(super) fn parse(&mut self, pattern: &str) {
        for step in pattern.split(':') {
            let part = if let Some(s) = step.strip_prefix('d') {
                s.parse::<f64>().ok().filter(|n| *n >= 0.0).map(|n| {
                    let cap = Duration::from_millis(if n >= 10.0 { 250 } else { 50 });
                    self.delay_budget = self.delay_budget.max(cap);
                    Part::Delay(Duration::from_secs_f64(n.min(cap.as_secs_f64())))
                })
            } else if let Some(s) = step.strip_prefix('r') {
                s.parse().ok().map(Part::Repeat)
            } else { step.parse().ok().map(Part::Bytes) };
            if let Some(part) = part { self.parts.push(part); }
        }
    }

    pub fn is_empty(&self) -> bool { self.parts.is_empty() }

    pub fn write(&self, mut body: &[u8], writer: &mut impl std::io::Write, mut sleep: impl FnMut(Duration)) -> std::io::Result<()> {
        let mut budget = self.delay_budget;
        let mut i = 0;
        while !body.is_empty() && i < self.parts.len() {
            match self.parts[i] {
                Part::Bytes(n) => {
                    let (chunk, rest) = body.split_at(n.min(body.len()));
                    writer.write_all(chunk)?;
                    body = rest;
                }
                Part::Delay(d) => {
                    let d = budget.min(d);
                    if !d.is_zero() { sleep(d); budget -= d; }
                }
                Part::Repeat(n) => {
                    let from = i.saturating_sub(n);
                    // Only repeat a group that can make forward progress.
                    if self.parts[from..i].iter().all(|p| !matches!(p, Part::Repeat(_)))
                        && self.parts[from..i].iter().any(|p| matches!(p, Part::Bytes(n) if *n > 0)) {
                        i = from;
                        continue;
                    }
                }
            }
            i += 1;
        }
        writer.write_all(body)
    }
}

// Backslash quotes a pipe delimiter, comma or parenthesis in a command argument.
fn commands(src: &str) -> Vec<Vec<String>> {
    let mut list = Vec::new();
    let mut fields = Vec::new();
    let mut field = String::new();
    let mut chars = src.chars();
    while let Some(c) = chars.next() {
        match c {
            '(' | ',' => fields.push(std::mem::take(&mut field)),
            ')' => fields.push(std::mem::take(&mut field)),
            '|' => {
                if !field.is_empty() { fields.push(std::mem::take(&mut field)); }
                list.push(std::mem::take(&mut fields));
            }
            '\\' => if let Some(c) = chars.next() { field.push(c); },
            _ => field.push(c),
        }
    }
    if !field.is_empty() { fields.push(field); }
    list.push(fields);
    list
}

pub(crate) fn apply(ctx: &Context<'_>, res: &mut Response, trickle: &mut Trickle) {
    for (_, pipe) in ctx.query.iter().filter(|(k, _)| k == "pipe") {
        for command in commands(pipe) {
            let args: Vec<&str> = command.iter().map(String::as_str).collect();
            match args.as_slice() {
                ["status", n] => if let Ok(code @ 100..=599) = n.parse() { res.status = code; },
                ["header", k, v] | ["header", k, v, "true" | "1"] => set(&mut res.headers, k, v),
                ["header", k, v, "false" | "0"] => res.headers.push(((*k).into(), (*v).into())),
                ["sub", ..] => res.body = ctx.substitute(&res.body),
                ["slice", start, rest @ ..] => {
                    let len = res.body.len() as i64;
                    let edge = |s: &str, default| s.parse::<i64>().map_or(default, |n|
                        (if n < 0 { len.saturating_add(n) } else { n }).clamp(0, len)) as usize;
                    let a = edge(start, 0);
                    let b = edge(rest.first().copied().unwrap_or(""), len).max(a);
                    res.body = res.body[a..b].to_vec();
                }
                ["delay", n] => wait(n.parse().unwrap_or(0.0)),
                ["trickle", steps] => trickle.parse(steps),
                _ => {}
            }
        }
    }
}

fn typed(ty: &str, body: impl Into<Vec<u8>>) -> Response {
    let mut r = Response::new(200, body);
    set(&mut r.headers, "Content-Type", ty);
    r
}

fn asset(fs: &WptFsTransport, path: &str) -> Response {
    fs.resolve(path).map_or_else(|| Response::new(404, []), |(bytes, ty)| typed(ty, bytes))
}

fn referrer(ctx: &Context<'_>, fs: &WptFsTransport, dir: &str, kind: &str) -> Response {
    let expected = ctx.param("expected_referrer");
    let actual = ctx.header("referer").unwrap_or("");
    let matches = match expected {
        Some("none") => actual.is_empty(),
        Some(k @ ("url" | "origin")) => ctx.param(k) == Some(actual),
        _ => false,
    };
    let mut res = match kind {
        "font" if matches => asset(fs, "fonts/Ahem.ttf"),
        "font" => typed("text/plain", []),
        "stylesheet" => typed("text/css", format!("#test {{ color: {}; }}", if matches { "green" } else { "red" })),
        "svg-filter" => typed("image/svg+xml", if matches {
            r#"<svg xmlns="http://www.w3.org/2000/svg"><defs><filter id="MyFilter" color-interpolation-filters="sRGB"><feColorMatrix type="hueRotate" values="90"/></filter></defs></svg>"#
        } else { "" }),
        "image" => {
            let color = match expected { Some("none" | "origin" | "url") if matches => "green",
                Some("none" | "origin" | "url") => "red", _ => "navy" };
            asset(fs, &format!("{dir}/1x1-{color}.png"))
        }
        _ => return Response::new(404, []),
    };
    set(&mut res.headers, "Cache-Control", "no-cache, must-revalidate");
    if kind == "image" {
        if let Some(v) = ctx.param("acao") { set(&mut res.headers, "Access-Control-Allow-Origin", v); }
        if let Some(v) = ctx.param("corp") { set(&mut res.headers, "Cross-Origin-Resource-Policy", v); }
    } else { set(&mut res.headers, "Access-Control-Allow-Origin", "*"); }
    res
}

pub(crate) fn fixture(ctx: &Context<'_>, fs: &WptFsTransport) -> Response {
    let (dir, filename) = ctx.path.rsplit_once('/').unwrap_or(("", ctx.path));
    let name = filename.strip_suffix(".py").unwrap_or(filename);
    let status = |default| ctx.param("status").and_then(|s| s.parse::<u16>().ok())
        .filter(|s| (100..=599).contains(s)).unwrap_or(default);
    if let Some(location) = ctx.param("location") {
        if name == "slow-redirect" { wait(ctx.param("delay").and_then(|v| v.parse().ok()).unwrap_or(2.0)); }
        let mut res = Response::new(status(302), []);
        set(&mut res.headers, "Location", location);
        if let (Some(_), Some(origin)) = (ctx.param("enable-cors"), ctx.header("origin")) {
            set(&mut res.headers, "Access-Control-Allow-Origin", origin);
            set(&mut res.headers, "Access-Control-Allow-Credentials", "true");
            set(&mut res.headers, "Content-Type", "text/plain");
        }
        return res;
    }
    if let (Some(cookie), Some(expect)) = (ctx.param("cookie"), ctx.param("expect")) {
        let pair = format!("{cookie}=1");
        let present = ctx.header("cookie").unwrap_or("").split(';').any(|kv| kv.trim() == pair);
        let passes = present == (expect == "cookie");
        let mut res = match (ctx.param("kind"), passes) {
            (Some("font"), true) => asset(fs, "fonts/Ahem.ttf"),
            (Some("font"), false) => Response::new(404, []),
            (_, true) => asset(fs, "css/support/1x1-green.png"),
            (_, false) => asset(fs, "css/support/1x1-red.png"),
        };
        set(&mut res.headers, "Cache-Control", "no-store");
        if ctx.param("acao") == Some("origin") {
            set(&mut res.headers, "Access-Control-Allow-Origin", ctx.header("origin").unwrap_or(""));
            set(&mut res.headers, "Access-Control-Allow-Credentials", "true");
        } else { set(&mut res.headers, "Access-Control-Allow-Origin", "*"); }
        return res;
    }
    if let Some(kind) = name.strip_suffix("-referrer-policy") { return referrer(ctx, fs, dir, kind); }
    if let Some(file) = ctx.param("name") {
        if file.is_empty() || file.contains(['/', '\\', '?', '#']) || file == ".." { return Response::new(404, []); }
        wait(0.05);
        let mut res = asset(fs, &format!("{dir}/{file}"));
        set(&mut res.headers, "Cache-Control", "no-cache, must-revalidate");
        return res;
    }
    match name {
        "CustomCorsResponse" => {
            let body = ctx.param("content").and_then(parse_json);
            let mut res = Response::new(status(200), body.as_ref().and_then(Json::as_str).unwrap_or("/* no-op */"));
            if let Some(Json::Obj(fields)) = ctx.param("headers").and_then(parse_json) {
                for (k,v) in fields { if let Json::Str(v) = v { set(&mut res.headers, &k, &v); } }
            }
            res
        }
        "echo" => {
            let mut res = typed("text/html", ctx.param("content").unwrap_or(""));
            set(&mut res.headers, "X-XSS-Protection", "0");
            res
        }
        "slow" => {
            wait(ctx.param("delay").and_then(|s| s.parse::<f64>().ok()).unwrap_or(2000.0) / 1000.0);
            Response::new(200, [])
        }
        _ => {
            // A revalidating image fixture is backed by a sibling PNG with the same stem.
            let mut res = asset(fs, &format!("{dir}/{name}.png"));
            if res.status == 200 {
                let tag = format!("\"{name}\"");
                if ctx.header("if-none-match") == Some(tag.as_str()) {
                    wait(0.05);
                    res = Response::new(304, []);
                }
                set(&mut res.headers, "Cache-Control", "max-age=0");
                set(&mut res.headers, "ETag", &tag);
            }
            res
        }
    }
}
