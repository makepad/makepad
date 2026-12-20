#![forbid(unsafe_code)]
//! Cookie Store, `navigator.permissions.query`, WebAudio in frames the page cannot see, and
//! Trusted Types under a `<meta>` policy.

use makepad_web_net::{MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{AudioAutoplayPolicy, PageSession, RuntimeConfig, RuntimeEvent, WebAudioPolicy};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const ORIGIN: &str = "https://site.test/";
const WAIT: Duration = Duration::from_secs(4);

struct Site(Arc<MockTransport>);
impl NetTransport for Site {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.0.round_trip(req, limits)
    }
}

struct Tab {
    page: PageSession,
    wake: mpsc::Receiver<()>,
}

impl Tab {
    fn open(routes: &[(&str, &str)], config: RuntimeConfig, html: &str) -> Self {
        let mut mock = MockTransport::default();
        for (path, body) in routes {
            let mut res = RawHttpResponse::new(200, body.as_bytes().to_vec());
            res.headers.push(("Content-Type".into(), "text/html".into()));
            mock.insert("GET", &Url::parse_with_base(path, &Url::parse(ORIGIN).unwrap()).unwrap(), res);
        }
        let (tx, wake) = mpsc::channel();
        let config = RuntimeConfig { wake: Some(Arc::new(move || { let _ = tx.send(()); })), ..config };
        let page = PageSession::with_transport(Size::new(800., 600.), config, Site(Arc::new(mock)));
        let mut tab = Self { page, wake };
        tab.send(PageCommand::LoadHtml { base_url: ORIGIN.into(), html: html.into() });
        tab.page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
        tab
    }

    fn send(&mut self, cmd: PageCommand) -> Option<String> {
        let mut result = None;
        for e in self.page.handle_command(cmd, &mut FixedTextMeasurer) {
            if let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = e {
                assert!(ok, "eval threw {value}");
                result = Some(value);
            }
        }
        result
    }

    fn eval(&mut self, script: &str) -> String {
        self.send(PageCommand::EvalJs { id: 1, source: script.into() }).expect("EvalResult")
    }

    /// Runs turns with animation frames until `condition` holds in the page's realm.
    fn wait_js(&mut self, condition: &str) {
        let deadline = Instant::now() + WAIT;
        while self.eval(condition) != "true" {
            self.page.tick(true, &mut FixedTextMeasurer);
            if Instant::now() >= deadline {
                let got = self.eval("JSON.stringify(window.got || [])");
                panic!("timed out waiting for {condition}: got {got}");
            }
            let _ = self.wake.recv_timeout(Duration::from_millis(5));
        }
    }

    /// Runs `turns` turns, whatever the page does.
    fn spin(&mut self, turns: usize) {
        for _ in 0..turns {
            self.page.tick(true, &mut FixedTextMeasurer);
            let _ = self.wake.recv_timeout(Duration::from_millis(2));
        }
    }
}

#[test]
fn cookie_store_reads_writes_and_observes_document_cookie() {
    let html = "<!doctype html><script>
window.got = [];
cookieStore.onchange = e => got.push('ev:' + e.changed.map(c => c.name + '=' + c.value) + '/' + e.deleted.map(c => c.name));
(async () => {
  await cookieStore.set('a', '1');
  got.push('get:' + (await cookieStore.get('a')).value);
  document.cookie = 'b=2; path=/';
  got.push('all:' + (await cookieStore.getAll()).map(c => c.name).join());
  await cookieStore.delete('a');
  got.push('gone:' + await cookieStore.get('a'));
  for (const bad of [() => cookieStore.set('', ''), () => cookieStore.set('x;y', 'v'), () => cookieStore.get(), () => cookieStore.set({ name: 'n', value: 'v', domain: 'example.org' })]) {
    await bad().catch(e => got.push(e.name));
  }
  got.push('done');
})();
</script>";
    let mut tab = Tab::open(&[], RuntimeConfig::default(), html);
    tab.wait_js("got.includes('done') && got.filter(s => s.startsWith('ev:')).length === 3");
    assert_eq!(tab.eval("got.filter(s => !s.startsWith('ev:')).join('|')"), "get:1|all:a,b|gone:null|TypeError|TypeError|TypeError|TypeError|done");
    assert_eq!(tab.eval("got.filter(s => s.startsWith('ev:')).join('|')"), "ev:a=1/|ev:b=2/|ev:/a");
}

#[test]
fn cookie_change_event_keeps_frozen_lists_and_the_interface_shape() {
    let html = "<!doctype html><script>
const e = new CookieChangeEvent('change', { changed: [{ name: 'n', value: 'v' }] });
window.got = [e.changed.length, Object.isFrozen(e.changed), e.changed === e.changed, e.deleted.length,
  Object.keys(e.changed[0]).join(), e instanceof Event, Object.getPrototypeOf(CookieStore.prototype) === EventTarget.prototype,
  cookieStore === cookieStore, cookieStore instanceof CookieStore, CookieStore.prototype.set.length];
try { new CookieStore() } catch (x) { got.push(x.name) }
</script>";
    let mut tab = Tab::open(&[], RuntimeConfig::default(), html);
    assert_eq!(tab.eval("got.join()"), "1,true,true,0,name,value,true,true,true,true,1,TypeError");
}

#[test]
fn permissions_query_names_and_state() {
    let html = "<!doctype html><script>
window.got = [];
(async () => {
  for (const name of ['geolocation', 'midi', 'notifications', 'nope']) {
    try { const s = await navigator.permissions.query({ name }); got.push(name + ':' + s.name + ':' + s.state); }
    catch (e) { got.push(name + ':' + e.name); }
  }
  let reads = 0;
  await navigator.permissions.query({ get name() { reads++; return 'midi'; } });
  got.push('reads:' + reads);
  got.push('done');
})();
</script>";
    let mut tab = Tab::open(&[], RuntimeConfig::default(), html);
    tab.wait_js("got.includes('done')");
    assert_eq!(tab.eval("got.join()"), "geolocation:geolocation:prompt,midi:midi:denied,notifications:notifications:denied,nope:TypeError,reads:2,done");
}

#[test]
fn audio_context_in_a_hidden_frame_without_playback_permission_is_interrupted() {
    let frame = "<!doctype html><script>
window.ctx = new AudioContext();
ctx.onstatechange = () => top.got.push(frameElement.id + ':' + ctx.state);
</script>";
    let html = "<!doctype html><script>window.got = []</script>
<iframe id=strict allow=\"media-playback-while-not-visible 'none'\" src=/audio.html style='display:block;width:100px;height:50px'></iframe>
<iframe id=lax src=/audio.html style='display:block;width:100px;height:50px'></iframe>";
    let config = RuntimeConfig { web_audio_policy: WebAudioPolicy::AllowAll, audio_autoplay: AudioAutoplayPolicy::Allow, ..RuntimeConfig::default() };
    let mut tab = Tab::open(&[("/audio.html", frame)], config, html);
    tab.wait_js("got.includes('strict:running') && got.includes('lax:running')");
    tab.eval("for (const f of document.querySelectorAll('iframe')) f.style.display = 'none'");
    tab.wait_js("got.includes('strict:interrupted')");
    assert_eq!(tab.eval("document.getElementById('strict').contentWindow.ctx.state"), "interrupted");
    tab.spin(20);
    assert_eq!(tab.eval("document.getElementById('lax').contentWindow.ctx.state"), "running");
    tab.eval("document.getElementById('strict').style.display = 'block'");
    tab.wait_js("got.includes('strict:running') && got.lastIndexOf('strict:running') > got.indexOf('strict:interrupted')");
    assert_eq!(tab.eval("document.getElementById('strict').contentWindow.ctx.state"), "running");
}

#[test]
fn resume_in_a_hidden_frame_rejects_and_waits_to_be_shown() {
    let frame = "<!doctype html><script>
window.ctx = new AudioContext();
ctx.onstatechange = () => top.got.push(ctx.state);
</script>";
    let html = "<!doctype html><script>window.got = []</script>
<iframe id=f allow=\"media-playback-while-not-visible 'none'\" src=/audio.html style='display:block;width:100px;height:50px'></iframe>";
    let config = RuntimeConfig { web_audio_policy: WebAudioPolicy::AllowAll, audio_autoplay: AudioAutoplayPolicy::Allow, ..RuntimeConfig::default() };
    let mut tab = Tab::open(&[("/audio.html", frame)], config, html);
    tab.wait_js("got.includes('running')");
    tab.eval("document.getElementById('f').contentWindow.ctx.suspend()");
    tab.wait_js("got[got.length - 1] === 'suspended'");
    tab.eval("document.getElementById('f').style.visibility = 'hidden'");
    tab.spin(10);
    assert_eq!(tab.eval("got[got.length - 1]"), "suspended");
    tab.eval("window.outcome = 'pending'; document.getElementById('f').contentWindow.ctx.resume().then(() => outcome = 'resolved', e => outcome = e.name)");
    tab.wait_js("outcome !== 'pending'");
    assert_eq!(tab.eval("outcome + ':' + document.getElementById('f').contentWindow.ctx.state"), "InvalidStateError:interrupted");
    tab.eval("document.getElementById('f').style.visibility = 'visible'");
    tab.wait_js("got[got.length - 1] === 'running'");
    assert_eq!(tab.eval("document.getElementById('f').contentWindow.ctx.state"), "running");
}

#[test]
fn a_head_meta_policy_limits_trusted_type_policies_from_then_on() {
    let html = "<!doctype html><head><script>self.early = trustedTypes.createPolicy('early', {}) ? 'made' : ''</script>\
        <meta http-equiv='Content-Security-Policy' content=\"trusted-types one 'NONE'\"></head>\
        <body><meta http-equiv='Content-Security-Policy' content=\"trusted-types 'none'\"></body>";
    let mut tab = Tab::open(&[], RuntimeConfig::default(), html);
    let made = |tab: &mut Tab, name: &str| tab.eval(&format!("try {{ trustedTypes.createPolicy('{name}', {{}}); 'made' }} catch (e) {{ e.name }}"));
    assert_eq!(tab.eval("self.early"), "made", "the policy came after the script");
    assert_eq!(made(&mut tab, "one"), "made", "a meta outside the head counts for nothing");
    assert_eq!(made(&mut tab, "two"), "TypeError");
    tab.eval("document.head.querySelector('meta').remove()");
    assert_eq!(made(&mut tab, "three"), "TypeError", "a removed meta's policy stays");
}

#[test]
fn only_event_handler_content_attributes_take_trusted_script() {
    let html = "<!doctype html><head><meta http-equiv='Content-Security-Policy' content=\"require-trusted-types-for 'script'\"></head><body><div id=d></div>";
    let mut tab = Tab::open(&[], RuntimeConfig::default(), html);
    let set = |tab: &mut Tab, target: &str, name: &str| {
        tab.eval(&format!("try {{ {target}.setAttribute('{name}', '2+2'); 'set' }} catch (e) {{ e.name }}"))
    };
    let div = "document.getElementById('d')";
    for name in ["one", "oNe", "onIcon", "ondoesnotexist", "onreadystatechange"] {
        assert_eq!(set(&mut tab, div, name), "set", "{name} names no event handler");
    }
    for name in ["onclick", "ONCLICK", "onafterprint", "onbegin", "onwaitingforkey"] {
        assert_eq!(set(&mut tab, div, name), "TypeError", "{name} on a div");
    }
    assert_eq!(set(&mut tab, "document.createElementNS('http://www.w3.org/2000/svg', 'g')", "onclick"), "TypeError", "an SVG element's handler");
    assert_eq!(set(&mut tab, "document.createElementNS('https://example.test/ns', 'foo')", "onmouseup"), "set", "an element of another namespace");
    assert_eq!(tab.eval("[trustedTypes.getAttributeType('div', 'onclick'), trustedTypes.getAttributeType('div', 'one')].join()"), "TrustedScript,");
}

#[test]
fn the_default_policy_sees_each_html_sink_by_name_and_a_write_as_one_text() {
    let html = "<!doctype html><head><meta http-equiv='Content-Security-Policy' content=\"require-trusted-types-for 'script'\">\
        <script>self.sinks = []; trustedTypes.createPolicy('default', {createHTML: (s, _, sink) => (sinks.push(sink), s.replace('defghi', 'zxcvbn'))})</script>\
        </head><body><div id=d></div><p><script>document.write('abcdef', 'ghijkl'); document.writeln('x')</script></p>";
    let mut tab = Tab::open(&[], RuntimeConfig::default(), html);
    assert_eq!(tab.eval("document.body.innerHTML.includes('abczxcvbnjkl')"), "true", "the policy saw both strings together");
    let got = tab.eval("const d = document.getElementById('d'), r = d.attachShadow({mode: 'open'}); \
        r.innerHTML = 'a'; r.setHTMLUnsafe('b'); d.innerHTML = 'c'; sinks.join()");
    assert_eq!(got, "Document write,Document writeln,ShadowRoot innerHTML,ShadowRoot setHTMLUnsafe,Element innerHTML");
}
