//! The `console` namespace (Console Standard): lines go to the page's console events.
use crate::js_host::{format_value, method, host_parts, with_host};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, PropFlags, RealmId};
use std::collections::HashMap;

const DEBUG: u8 = 0;
const LOG: u8 = 1;
const WARN: u8 = 2;
const ERROR: u8 = 3;

/// The state of each window's `console`.
#[derive(Default)]
pub(crate) struct ConsoleState(HashMap<RealmId, WindowConsole>);

impl ConsoleState {
    /// The state of the `console` whose operation is running.
    fn current(&mut self, vm: &Vm) -> &mut WindowConsole { self.0.entry(vm.current_realm()).or_default() }

    pub(crate) fn forget_realm(&mut self, realm: RealmId) { self.0.remove(&realm); }
}

/// The count map, timer table and group depth of a window.
#[derive(Default)]
struct WindowConsole {
    counts: HashMap<String, u64>,
    timers: HashMap<String, f64>,
    group_depth: usize,
}

/// Puts a `console` on the current realm's global.
pub(crate) fn install(vm: &mut Vm) {
    // The namespace object's prototype is an empty object of its own (Web IDL §3.13).
    let proto = vm.alloc_ordinary(Some(vm.realm.object_proto));
    let console = vm.alloc_ordinary(Some(proto));
    vm.define_tag(console, "console");
    method(vm, console, "assert", 0, assert);
    method(vm, console, "clear", 0, clear);
    method(vm, console, "debug", 0, print::<DEBUG>);
    method(vm, console, "error", 0, print::<ERROR>);
    method(vm, console, "info", 0, print::<LOG>);
    method(vm, console, "log", 0, print::<LOG>);
    method(vm, console, "table", 0, print_value);
    method(vm, console, "trace", 0, print::<LOG>);
    method(vm, console, "warn", 0, print::<WARN>);
    method(vm, console, "dir", 0, print_value);
    method(vm, console, "dirxml", 0, print::<LOG>);
    method(vm, console, "count", 0, count);
    method(vm, console, "countReset", 0, count_reset);
    method(vm, console, "group", 0, group);
    method(vm, console, "groupCollapsed", 0, group);
    method(vm, console, "groupEnd", 0, group_end);
    method(vm, console, "time", 0, time);
    method(vm, console, "timeLog", 0, time_log);
    method(vm, console, "timeEnd", 0, time_end);
    let key = vm.atoms.intern("console");
    vm.define_value(vm.global, key, JsValue::from_obj(console), PropFlags::HIDDEN);
}

fn emit(cx: &mut JsContext, level: u8, args: usize, line: String) -> JsResult<JsValue> {
    let (vm, host) = host_parts(cx)?;
    let depth = host.console.current(vm).group_depth;
    let line = if depth == 0 { line } else { format!("{}{line}", "  ".repeat(depth)) };
    host.console_from_js(level, args, line);
    Ok(JsValue::UNDEFINED)
}

fn join(cx: &mut JsContext, values: &[JsValue]) -> JsResult<String> {
    Ok(values.iter().map(|&v| format_value(cx, v)).collect::<JsResult<Vec<_>>>()?.join(" "))
}

/// The Formatter operation: `%s`, `%d`, `%i`, `%f`, `%o`, `%O` and `%c` in a leading string
/// consume the arguments that follow it.
fn format(cx: &mut JsContext, args: &[JsValue]) -> JsResult<String> {
    let Some(first) = args.first().filter(|v| v.as_str_id().is_some()) else { return join(cx, args) };
    let text = cx.to_string(*first)?.to_string();
    let mut rest = &args[1..];
    if rest.is_empty() {
        return Ok(text);
    }
    let mut line = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let specifier = chars.peek().copied().filter(|_| c == '%');
        match specifier {
            Some('%') => line.push('%'),
            Some(s @ ('s' | 'd' | 'i' | 'f' | 'o' | 'O' | 'c')) if !rest.is_empty() => {
                let value = rest[0];
                rest = &rest[1..];
                match s {
                    'd' | 'i' | 'f' => {
                        let n = if value.as_sym().is_some() { f64::NAN } else { cx.to_number(value)? };
                        let n = if s == 'f' { n } else { n.trunc() };
                        line.push_str(&format_value(cx, JsValue::number(n))?);
                    }
                    // Styling has nothing to apply to.
                    'c' => {}
                    _ => line.push_str(&format_value(cx, value)?),
                }
            }
            _ => {
                line.push(c);
                continue;
            }
        }
        chars.next();
    }
    if !rest.is_empty() {
        line.push(' ');
        line.push_str(&join(cx, rest)?);
    }
    Ok(line)
}

fn print<const LEVEL: u8>(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let line = format(cx, args)?;
    emit(cx, LEVEL, args.len(), line)
}

/// `dir` and `table` show their first argument; the others are options.
fn print_value(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let line = join(cx, &args[..args.len().min(1)])?;
    emit(cx, LOG, args.len(), line)
}

/// Nothing while `condition` holds, else an error line, "Assertion failed" and the data.
fn assert(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    if args.first().is_some_and(|&v| cx.vm.truthy(v)) {
        return Ok(JsValue::UNDEFINED);
    }
    let data = args.get(1..).unwrap_or(&[]);
    let line = if data.is_empty() {
        "Assertion failed".to_owned()
    } else {
        format!("Assertion failed: {}", format(cx, data)?)
    };
    emit(cx, ERROR, args.len(), line)
}

fn clear(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, host) = host_parts(cx)?;
    host.console.current(vm).group_depth = 0;
    Ok(JsValue::UNDEFINED)
}

fn group(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    if !args.is_empty() {
        let line = format(cx, args)?;
        emit(cx, LOG, args.len(), line)?;
    }
    let (vm, host) = host_parts(cx)?;
    host.console.current(vm).group_depth += 1;
    Ok(JsValue::UNDEFINED)
}

fn group_end(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, host) = host_parts(cx)?;
    let console = host.console.current(vm);
    console.group_depth = console.group_depth.saturating_sub(1);
    Ok(JsValue::UNDEFINED)
}

/// The `label` argument of the counting and timing operations.
fn label(cx: &mut JsContext, args: &[JsValue]) -> JsResult<String> {
    match args.first() {
        Some(v) if !v.is_undefined() => Ok(cx.to_string(*v)?.to_string()),
        _ => Ok("default".to_owned()),
    }
}

fn count(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let label = label(cx, args)?;
    let n = with_host(cx, |vm, host| {
        let n = host.console.current(vm).counts.entry(label.clone()).or_insert(0);
        *n += 1;
        Ok(*n)
    })?;
    emit(cx, LOG, args.len(), format!("{label}: {n}"))
}

fn count_reset(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let label = label(cx, args)?;
    let known = with_host(cx, |vm, host| {
        Ok(host.console.current(vm).counts.get_mut(&label).map(|n| *n = 0).is_some())
    })?;
    if known {
        return Ok(JsValue::UNDEFINED);
    }
    emit(cx, WARN, args.len(), format!("Count for '{label}' does not exist"))
}

fn time(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let label = label(cx, args)?;
    let running = with_host(cx, |vm, host| {
        let now = host.clock.now();
        let timers = &mut host.console.current(vm).timers;
        let running = timers.contains_key(&label);
        if !running {
            timers.insert(label.clone(), now);
        }
        Ok(running)
    })?;
    if !running {
        return Ok(JsValue::UNDEFINED);
    }
    emit(cx, WARN, args.len(), format!("Timer '{label}' already exists"))
}

fn report_time(cx: &mut JsContext, args: &[JsValue], end: bool) -> JsResult<JsValue> {
    let label = label(cx, args)?;
    let elapsed = with_host(cx, |vm, host| {
        let now = host.clock.now();
        let timers = &mut host.console.current(vm).timers;
        let start = if end { timers.remove(&label) } else { timers.get(&label).copied() };
        Ok(start.map(|start| now - start))
    })?;
    let Some(elapsed) = elapsed else {
        return emit(cx, WARN, args.len(), format!("Timer '{label}' does not exist"));
    };
    let mut line = format!("{label}: {elapsed:.3} ms");
    if !end && args.len() > 1 {
        line.push(' ');
        line.push_str(&join(cx, &args[1..])?);
    }
    emit(cx, if end { LOG } else { DEBUG }, args.len(), line)
}

fn time_log(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    report_time(cx, args, false)
}

fn time_end(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    report_time(cx, args, true)
}
