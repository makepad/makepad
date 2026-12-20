//! What a page may ask for is bounded by memory and by the time of a turn, not by how often it
//! has asked: long chains of reports, modules, subresources and timers all end.

#![forbid(unsafe_code)]
use makepad_web_net::{NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant};

type Answer = fn(&Url) -> Option<(&'static str, Vec<u8>)>;

/// A server that makes its answers, and counts them and how many it made at once.
#[derive(Default)]
struct Served { total: AtomicUsize, now: AtomicUsize, peak: AtomicUsize }
struct Server { answer: Answer, served: Arc<Served> }
impl NetTransport for Server {
    fn round_trip(&self, req: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let served = &self.served;
        served.peak.fetch_max(served.now.fetch_add(1, SeqCst) + 1, SeqCst);
        let answer = (self.answer)(&req.url).ok_or(NetError::NoMockRoute).map(|(mime, body)| {
            let mut response = RawHttpResponse::new(200, body);
            response.headers = vec![("Content-Type".into(), mime.into())];
            response
        });
        served.total.fetch_add(1, SeqCst);
        served.now.fetch_sub(1, SeqCst);
        answer
    }
}

struct Tab { page: PageSession, served: Arc<Served>, console: Vec<(u8, String)> }
impl Tab {
    fn new(config: RuntimeConfig, answer: Answer, html: &str) -> Self {
        let served = Arc::new(Served::default());
        let server = Server { answer, served: served.clone() };
        let mut tab = Tab { page: PageSession::with_transport(Size::new(800., 400.), config, server), served, console: Vec::new() };
        tab.command(PageCommand::LoadHtml { base_url: "https://page.test/".into(), html: html.into() });
        tab
    }
    fn collect(&mut self, events: Vec<RuntimeEvent>) -> Option<String> {
        let mut result = None;
        for event in events {
            match event {
                RuntimeEvent::Page(PageEvent::Console { level, message }) => self.console.push((level, message)),
                RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                    assert!(ok, "eval threw {value}, console {:?}", self.console);
                    result = Some(value);
                }
                _ => {}
            }
        }
        result
    }
    fn command(&mut self, cmd: PageCommand) -> Option<String> {
        let events = self.page.handle_command(cmd, &mut FixedTextMeasurer);
        self.collect(events)
    }
    fn eval(&mut self, source: &str) -> String {
        self.command(PageCommand::EvalJs { id: 1, source: source.into() }).unwrap()
    }
    fn poll(&mut self) {
        let events = self.page.poll(&mut FixedTextMeasurer);
        self.collect(events);
    }
    fn until(&mut self, expression: &str) {
        let start = Instant::now();
        while self.eval(expression) != "true" {
            assert!(start.elapsed() < Duration::from_secs(60), "waiting for {expression}, console {:?}", self.console);
            let events = self.page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_millis(20));
            self.collect(events);
            self.poll();
        }
    }
    fn said(&self, text: &str) -> usize { self.console.iter().filter(|(_, m)| m.contains(text)).count() }
}

fn nothing(_: &Url) -> Option<(&'static str, Vec<u8>)> { None }

#[test]
fn chained_rejection_reports_all_run_and_endless_ones_yield() {
    let mut tab = Tab::new(RuntimeConfig::default(), nothing, r#"<script>
        var waves = 0, jobs = 0, timers = 0, limit = 200;
        addEventListener('unhandledrejection', e => {
            e.preventDefault();
            Promise.resolve().then(() => Promise.resolve()).then(() => { jobs++; if (++waves < limit) Promise.reject(waves); });
        });
        Promise.reject(0);
    </script>"#);
    for _ in 0..200 {
        if tab.page.next_wakeup() != Some(Duration::ZERO) { break; }
        tab.poll();
    }
    assert_eq!(tab.eval("waves + ',' + jobs"), "200,200");

    // Without an end, every turn still comes back, and timers and commands get theirs.
    tab.eval("limit = Infinity; var interval = setInterval(() => timers++, 0); Promise.reject(0); 0");
    for _ in 0..8 {
        assert_eq!(tab.page.next_wakeup(), Some(Duration::ZERO), "the rest of the reports are due");
        tab.poll();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(tab.eval("waves > 208 && timers >= 2"), "true");
    tab.eval("limit = 0; clearInterval(interval)");
    tab.poll();
    assert_eq!(tab.eval("waves = 0"), "0");
    tab.poll();
    assert_eq!(tab.eval("waves"), "0");
    assert_eq!(tab.console, []);
}

#[test]
fn a_checkpoint_shares_one_time_budget() {
    let config = RuntimeConfig { turn_time_budget: Some(Duration::from_millis(250)), ..Default::default() };
    let mut tab = Tab::new(config, nothing, "<p id=p></p>");
    // Jobs that queue jobs, and mutation records that lead to more of them.
    for source in [
        "var n = 0; (function again() { n++; Promise.resolve().then(again); })()",
        "var n = 0; new MutationObserver(() => { n++; p.setAttribute('n', n); }).observe(p, { attributes: true }); p.setAttribute('n', 0)",
    ] {
        tab.console.clear();
        let start = Instant::now();
        tab.eval(&format!("{source}; 0"));
        assert!(start.elapsed() < Duration::from_secs(5), "{source}");
        assert_eq!(tab.eval("n > 50"), "true", "{source}");
        assert_eq!(tab.said("ran 0.25 s without returning to the event loop"), 1, "{source}: {:?}", tab.console);
        tab.console.clear();
        let n = tab.eval("n");
        tab.poll();
        assert_eq!((tab.eval("n"), tab.console.len()), (n, 0), "the aborted chain is gone");
    }
}

/// `/flat/N` and `/chain/N` modules; the chain goes 300 deep, and `/endless/N` has no end.
fn modules(url: &Url) -> Option<(&'static str, Vec<u8>)> {
    let (kind, n) = url.path().strip_prefix('/')?.split_once('/')?;
    let n: usize = n.parse().ok()?;
    let source = match kind {
        "flat" => format!("import {{ add }} from '/hub/0'; add({n}); export default {n};"),
        "hub" => "export let sum = 0; export function add(n) { sum += n; }".into(),
        "chain" if n < 300 => format!("import {{ depth as d }} from '/chain/{}'; import '/flat/{}'; export const depth = d + 1;", n + 1, n % 7),
        "chain" => "export const depth = 0;".into(),
        "endless" => format!("import '/endless/{}'; export function f() {{ /* {} */ }}", n + 1, "x".repeat(32 << 10)),
        _ => return None,
    };
    Some(("text/javascript", source.into_bytes()))
}

#[test]
fn a_document_loads_any_number_of_modules() {
    let imports: String = (0..700).map(|n| format!("import '/flat/{n}';")).collect();
    let mut tab = Tab::new(RuntimeConfig::default(), modules, &format!("<script>var late = 0, failed = 0</script>
        <script type=module>{imports} import {{ sum }} from '/hub/0'; window.sum = sum;</script>
        <script type=module onerror='failed++'>import {{ depth }} from '/chain/0'; window.depth = depth;
            for (const n of [0, 5, 700, 701]) late += (await import('/flat/' + n)).default;</script>"));
    tab.until("late === 1406");
    assert_eq!(tab.eval("[sum, depth, failed, document.readyState].join()"), "244650,300,0,complete");
    // Each module once, whatever leads to it: 702 flat, the hub, 301 of the chain.
    assert_eq!(tab.served.total.load(SeqCst), 1004);
    assert_eq!(tab.page.subresources_requested(), 1004);
    assert_eq!(tab.console, []);
}

#[test]
fn a_module_graph_without_end_runs_out_of_memory() {
    let config = RuntimeConfig { max_js_heap_bytes: 24 << 20, ..Default::default() };
    let mut tab = Tab::new(config, modules, "<script>var failed = 0</script><script type=module src=/endless/0 onerror='failed++'></script>");
    tab.until("failed === 1");
    assert_eq!(tab.said("Out of memory: the modules exceed the JavaScript heap limit"), 1, "{:?}", tab.console);
    let served = tab.served.total.load(SeqCst);
    assert!(served > 100, "only {served} modules fit");
    tab.poll();
    assert_eq!(tab.served.total.load(SeqCst), served, "the graph asks for no more");
    assert_eq!(tab.eval("Array.from({ length: 1000 }, (_, i) => ({ i })).length"), "1000", "the page still runs");
}

#[test]
fn a_page_loads_any_number_of_subresources() {
    fn picture(url: &Url) -> Option<(&'static str, Vec<u8>)> {
        let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='1' height='1'/>";
        url.path().starts_with("/pixel").then(|| ("image/svg+xml", svg.into()))
    }
    let mut tab = Tab::new(RuntimeConfig::default(), picture, "<script>
        var loaded = 0, failed = 0, asked = 0;
        function next() {
            if (asked === 5200) return;
            const img = new Image();
            img.onload = () => { loaded++; next(); };
            img.onerror = () => { failed++; next(); };
            img.src = '/pixel?' + asked++;
        }
        for (let i = 0; i < 100; i++) next();
    </script>");
    tab.until("loaded + failed === 5200");
    assert_eq!(tab.eval("failed"), "0", "{:?}", tab.console.first());
    assert_eq!((tab.served.total.load(SeqCst), tab.page.subresources_requested()), (5200, 5200));
    let (peak, limit) = (tab.served.peak.load(SeqCst), RuntimeConfig::default().max_inflight_fetches);
    assert!((1..=limit).contains(&peak), "{peak} at once, {limit} allowed");
    assert_eq!(tab.console, []);
}

#[test]
fn host_queues_are_bounded_by_memory() {
    let queues = "
        const none = () => {};
        const until = (f, max) => { let n = 0; try { while (n < max) { f(); n++; } } catch (e) { return [n, e.name]; } return [n, '']; };
        const entries = performance.getEntriesByType('mark').length;
        const small = new Blob(['x']), keep = [];";
    // Thousands of each are nothing special.
    let mut tab = Tab::new(RuntimeConfig::default(), nothing, "<p></p>");
    tab.eval(&format!("{queues} 0"));
    for queue in [
        "setTimeout(none, 1e6)", "requestIdleCallback(none)", "AbortSignal.timeout(1e6)", "URL.createObjectURL(small)",
        "performance.mark('m')",
    ] {
        assert_eq!(tab.eval(&format!("until(() => {queue}, 5000).join()")), "5000,", "{queue}");
    }
    assert_eq!(tab.eval("performance.getEntriesByType('mark').length"), "5000");
    assert_eq!(tab.console, []);

    // Memory is what ends them, and what is given back can be used again.
    let config = RuntimeConfig { max_js_heap_bytes: 32 << 20, ..Default::default() };
    let mut tab = Tab::new(config, nothing, "<p></p>");
    tab.eval(&format!("{queues} const big = new Blob([new Uint8Array(7 << 20)]), name = 'n'.repeat(1 << 20), args = Array(1 << 15).fill(0); 0"));
    assert_eq!(tab.eval("var ids = []; until(() => ids.push(setTimeout(none, 1e6, ...args)), 1000).join()"), "15,RangeError");
    assert_eq!(tab.eval("clearTimeout(ids[0]); until(() => setTimeout(none, 1e6, ...args), 1000).join()"), "1,RangeError");
    assert_eq!(tab.eval("var urls = []; until(() => urls.push(URL.createObjectURL(big)), 1000).join()"), "4,QuotaExceededError");
    assert_eq!(tab.eval("URL.revokeObjectURL(urls[0]); until(() => URL.createObjectURL(big), 1000).join()"), "1,QuotaExceededError");
    assert_eq!(tab.eval("until(() => performance.mark(name), 10) + '|' + performance.getEntriesByType('mark').length"), "10,|3");
    let full = format!("Performance timeline is full ({} entries)", tab.eval("performance.getEntries().length"));
    assert_eq!(tab.said(&full), 1, "{:?}", tab.console);
    assert_eq!(tab.eval("performance.clearMarks(); performance.mark(name); performance.getEntriesByType('mark').length"), "1");
}

#[test]
fn inserted_scripts_and_written_markup_have_no_low_limits() {
    let mut tab = Tab::new(RuntimeConfig::default(), nothing, "<script>
        var ran = 0;
        const insert = code => { const s = document.createElement('script'); s.textContent = code; document.head.append(s); };
        for (let i = 0; i < 300; i++) insert('ran++');
        document.write('<p hidden>' + 'long '.repeat(300000) + '</p><i id=after></i><script>ran++<\\/script>');
    </script>");
    assert_eq!(tab.eval("[ran, document.querySelector('p').textContent.length, after.localName].join()"), "301,1500000,i");
    assert_eq!(tab.console, []);
    // One that inserts itself runs into the end of the stack.
    tab.eval("var depth = 0, caught = ''; const again = 'depth++; try { insert(again) } catch (e) { caught ||= e.name }'; insert(again); 0");
    assert_eq!(tab.eval("depth > 10"), "true");
    assert!(tab.eval("caught") == "RangeError" || tab.console.len() == 1, "{:?}", tab.console);
    assert_eq!(tab.eval("insert('ran++'); ran"), "302", "the page still runs");
}
