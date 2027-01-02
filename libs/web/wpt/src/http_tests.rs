#![forbid(unsafe_code)]

use super::*;
use crate::runner::{parse_json, Json};
use makepad_web_net::{Headers, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};

type FileMap = HashMap<String, (Vec<u8>, &'static str)>;

fn files(entries: &[(&str, &[u8])]) -> FileMap {
    entries.iter().map(|(p, b)| ((*p).into(), (b.to_vec(), "text/html"))).collect()
}

fn request(server: &WptLoopbackServer, method: &str, url: &str, headers: Headers) -> Result<RawHttpResponse, NetError> {
    let req = RawHttpRequest { method: method.into(), url: Url::parse(url).unwrap(), headers, body: vec![] };
    server.transport().round_trip(&req, &NetLimits::default())
}

fn header<'a>(res: &'a RawHttpResponse, name: &str) -> Option<&'a str> {
    res.headers.iter().find(|(k,_)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

#[test]
fn loopback_server_serves_headers_sidecar_charset_and_content_language() {
    let files = files(&[
        ("__dir__.headers", b"Content-Language: en"),
        ("i18n/__dir__.headers", b"Content-Language: fr"),
        ("i18n/page.xht", b"\xef\xbb\xbf<html><p>caf\xe9</p><div/></html>"),
        ("i18n/page.xht.headers", b"Content-Type: application/xhtml+xml; charset=iso-8859-1"),
        ("i18n/style.css", b".\x82\xa0{}"),
        ("i18n/style.css.headers", b"Content-Type: text/css; charset=Shift_JIS"),
    ]);
    let s = WptLoopbackServer::start(None, Arc::new(files), true, false);
    let get = |file| request(&s, "GET", &format!("{}/i18n/{file}", s.origin()), vec![]).unwrap();
    let page = get("page.xht");
    assert_eq!(page.body, b"<!DOCTYPE html><html><p>caf\xe9</p><div></div></html>");
    assert_eq!(header(&page, "content-language"), Some("fr"));
    assert_eq!(header(&page, "content-type"), Some("application/xhtml+xml; charset=iso-8859-1"));
    assert_eq!(page.headers.iter().filter(|(k,_)| k.eq_ignore_ascii_case("content-type")).count(), 1);
    let css = get("style.css");
    assert_eq!(header(&css, "content-type"), Some("text/css; charset=Shift_JIS"));
    assert_eq!(css.body, b".\x82\xa0{}");
}

#[test]
fn loopback_server_sub_template_and_cross_origin_ports_with_cors_preflight() {
    let files = files(&[
        ("a.sub.txt", b"{{hosts[][www]}} {{hosts[alt][]}} {{ports[http][1]}} {{location[server]}}{{location[path]}} {{GET[q]}}"),
        ("handlers/probe.py", b""),
        ("css/support/1x1-green.png", b"green"),
        ("css/support/1x1-red.png", b"red"),
        ("handlers/image-referrer-policy.py", b""),
        ("handlers/1x1-green.png", b"green"),
        ("a.sub.txt.headers", b"Access-Control-Allow-Origin: {{headers[Origin]}}\nAccess-Control-Allow-Credentials: true"),
    ]);
    let s = WptLoopbackServer::start(None, Arc::new(files), true, false);
    let other = format!("https://not-wpt.test:{}", s.ports().alt_1);
    let url = format!("{other}/a.sub.txt?q=a%20b&pipe=header(Access-Control-Allow-Headers,X-Probe)|header(Access-Control-Allow-Methods,GET)");
    let origin = s.origin();
    let req = |method| request(&s, method, &url, vec![("Origin".into(), origin.as_str().into())]).unwrap();
    let preflight = req("OPTIONS");
    assert_eq!(preflight.status, 204);
    assert!(preflight.body.is_empty());
    assert_eq!(header(&preflight, "access-control-allow-origin"), Some(origin.as_str()));
    assert_eq!(header(&preflight, "access-control-allow-methods"), Some("GET"));
    assert_eq!(header(&preflight, "access-control-allow-headers"), Some("X-Probe"));
    assert_eq!(header(&preflight, "access-control-allow-credentials"), Some("true"));
    let fixture = |name, query, fields| request(&s, "GET", &format!("{other}/handlers/{name}.py?{query}"), fields).unwrap();
    let redir = fixture("probe", "status=307&location=%2Fdest", vec![]);
    assert_eq!((redir.status, header(&redir, "location")), (307, Some("/dest")));
    let mut credentials = vec![("Origin".into(), origin.as_str().into()), ("Cookie".into(), "flag=1".into())];
    let green = fixture("probe", "acao=origin&cookie=flag&expect=cookie", credentials.clone());
    assert_eq!(header(&green, "Access-Control-Allow-Origin"), Some(origin.as_str()));
    assert_eq!(green.body, b"green");
    credentials.pop();
    assert_eq!(fixture("probe", "acao=origin&cookie=flag&expect=cookie", credentials).body, b"red");
    assert_eq!(fixture("image-referrer-policy", "expected_referrer=none", vec![]).body, b"green");
    for host in ["wpt.test", "www1.not-wpt.test", "www2.not-wpt.test"] {
        let url = format!("https://{host}:443/a.sub.txt");
        let res = request(&s, "GET", &url, vec![]).unwrap();
        assert_eq!(res.status, 200);
        assert!(String::from_utf8(res.body).unwrap().contains(&format!("https://{host}/a.sub.txt")));
    }
    let get = req("GET");
    assert_eq!(String::from_utf8(get.body).unwrap(), format!("www.wpt.test not-wpt.test {} {other}/a.sub.txt a b", s.ports().http_1));
}

#[test]
fn header_echo_records_each_redirected_request_until_it_is_read() {
    let files = files(&[("css/echo-headers.py", b""), ("css/echo-css.py", b""), ("a.css", b"a"), ("b.css", b"b")]);
    let s = WptLoopbackServer::start(None, Arc::new(files), true, false);
    let get = |path: &str, fields| request(&s, "GET", &format!("{}/css/{path}", s.origin()), fields).unwrap();
    for (location, mode) in [("/a.css", "no-cors"), ("/b.css", "cors")] {
        let res = get(&format!("echo-headers.py?token=t&location={location}"), vec![("Sec-Fetch-Mode".into(), mode.into())]);
        assert_eq!((res.status, header(&res, "location")), (302, Some(location)));
    }
    let Some(Json::Obj(seen)) = parse_json(std::str::from_utf8(&get("echo-headers.py?token=t&location=echo", vec![]).body).unwrap()) else { panic!("an object") };
    let modes: Vec<_> = seen.iter().map(|(location, fields)| (location.as_str(), fields.get("sec-fetch-mode").and_then(Json::as_str))).collect();
    assert_eq!(modes, [("/a.css", Some("no-cors")), ("/b.css", Some("cors"))]);
    assert_eq!(get("echo-headers.py?token=t&location=echo", vec![]).body, b"{}", "reading takes the record");
    let css = get("echo-css.py?content=p%7Bcolor%3Ared%7D", vec![]);
    assert_eq!((header(&css, "content-type"), css.body.as_slice()), (Some("text/css"), b"p{color:red}".as_slice()));
}

#[test]
fn loopback_secure_origins_use_the_https_template_ports() {
    let files = files(&[
        ("page.sub.https.html", b"{{location[server]}} https://{{host}}:{{ports[https][0]}} https://{{domains[www2.www1]}}:{{ports[https][1]}}"),
        ("page.sub.https.html.sub.headers", b"Origin-Agent-Cluster: {{GET[cluster]}}"),
    ]);
    let s = WptLoopbackServer::start(None, Arc::new(files), true, false);
    let secure = s.secure_origin();
    let other = format!("https://www2.www1.wpt.test:{}", s.ports().alt_1);
    let get = |origin: &str| request(&s, "GET", &format!("{origin}/page.sub.https.html?cluster=%3F1"), vec![]);
    for origin in [&secure, &other] {
        let res = get(origin).unwrap();
        assert_eq!(header(&res, "Origin-Agent-Cluster"), Some("?1"));
        assert_eq!(String::from_utf8(res.body).unwrap(), format!("{origin} {secure} {other}"));
    }
    for bad in [format!("https://wpt.test:{}", s.ports().http_0), format!("http://wpt.test:{}", s.ports().alt_0),
        format!("https://nonexistent.wpt.test:{}", s.ports().alt_1)] {
        assert!(matches!(get(&bad), Err(NetError::NoMockRoute)));
    }
}

#[test]
fn loopback_server_pipe_status_header_slice_and_bounded_trickle() {
    for (steps, expected_ms) in [("d0.01", 10), ("d9.99:d9.99", 50), ("d10", 250), ("d9:1:d1000:r2", 250)] {
        let mut trickle = crate::http_pipes::Trickle::default();
        trickle.parse(steps);
        let mut delay = Duration::ZERO;
        trickle.write(b"abc", &mut std::io::sink(), |step| delay += step).unwrap();
        assert_eq!(delay, Duration::from_millis(expected_ms), "trickle({steps})");
    }
    let files = files(&[("bytes", b"01234"), ("empty", b""), ("folder/etag.py", b""), ("folder/etag.png", b"\x89PNG")]);
    let s = WptLoopbackServer::start(None, Arc::new(files), true, false);
    let start = std::time::Instant::now();
    let req = |path, fields| request(&s, "GET", &format!("{}/{path}",s.origin()), fields).unwrap();
    let res = req("bytes?pipe=status(203)|header(X-Result,yes)|slice(1,-1)|trickle(d1000)", vec![]);
    assert_eq!(res.status, 203);
    assert_eq!(header(&res, "X-Result"), Some("yes"));
    assert_eq!(res.body, b"123");
    assert!(start.elapsed() < Duration::from_secs(3), "unbounded fixture delay");
    let start = std::time::Instant::now();
    assert!(req("empty?pipe=trickle(d0.01)", vec![]).body.is_empty());
    assert!(start.elapsed() >= Duration::from_millis(10), "a zero-byte response completes only after its delay");
    let file = req("folder/etag.py", vec![]);
    let tag = header(&file, "etag").unwrap().to_owned();
    assert_eq!(file.body, b"\x89PNG");
    let cached = req("folder/etag.py", vec![("If-None-Match".into(), tag.into())]);
    assert_eq!(cached.status, 304);
    assert!(cached.body.is_empty());
    let mut client = makepad_web_net::FetchClient::new(s.transport());
    let url = Url::parse(&format!("{}/folder/etag.py", s.origin())).unwrap();
    for _ in 0..2 {
        let res = client.fetch(makepad_web_net::FetchRequest::get(url.clone())).unwrap();
        assert_eq!((res.status, res.body.as_slice()), (200, b"\x89PNG".as_slice()));
    }
}

#[test]
fn loopback_server_rejects_external_hosts_and_path_traversal() {
    let files = files(&[("private", b"secret")]);
    let s = WptLoopbackServer::start(None, Arc::new(files), true, false);
    for url in [format!("http://example.test:{}/", s.ports().http_0), "http://wpt.test:42/private".into(),
        format!("http://127.0.0.2:{}/private", s.ports().http_0)] {
        assert!(matches!(request(&s, "GET", &url, vec![]), Err(NetError::NoMockRoute)));
    }
    for path in ["a/%2e%2e%2fprivate", "a/%5cprivate", "interfaces/missing.idl"] {
        assert_eq!(request(&s, "GET", &format!("{}/{path}",s.origin()), vec![]).unwrap().status, 404);
    }
}

fn run(page: &str, entries: &[(&str, &[u8])]) -> WptReport {
    run_as("test.html", page, entries)
}

fn run_as(name: &str, page: &str, entries: &[(&str, &[u8])]) -> WptReport {
    let mut files = files(entries);
    files.insert(name.into(), (page.as_bytes().into(), "text/html"));
    let case = case_for(name, &parse_metadata(page)).unwrap();
    run_wpt_cases(&[case], Arc::new(files), &WptRunConfig { threads: 1, per_test_timeout: Duration::from_secs(10),
        viewport: Size::new(120.0, 100.0), ..Default::default() })
}
const HARNESS: &str = "<script src=/resources/testharness.js></script><script src=/resources/testharnessreport.js></script>";

#[test]
fn testdriver_action_sequence_dispatches_real_mouse_wheel_and_key_events() {
    let page = format!("{HARNESS}{}", r#"
<style>body{margin:0}input{width:80px;height:60px}</style>
<script>window.test_driver_internal = {};</script>
<script src=/resources/testdriver-vendor.js></script>
<input id=target><script>
promise_test(async () => {
  const d = window.test_driver_internal, seen = [];
  for (const type of ['mousemove','mousedown','mouseup','wheel','keydown','keyup']) {
    target.addEventListener(type, e => seen.push(type === 'wheel' ? type+e.deltaY :
      type === 'keydown' || type === 'keyup' ? type+e.key : type));
  }
  await d.action_sequence([
    {type:'pointer',id:'mouse',actions:[{type:'pointerMove',origin:target,x:0,y:0},
      {type:'pointerDown',button:0},{type:'pointerUp',button:0}]},
    {type:'wheel',id:'wheel',actions:[{type:'pause'},{type:'pause'},{type:'scroll',origin:target,x:0,y:0,deltaX:0,deltaY:5}]}
  ]);
  await d.send_keys(target, 'x');
  assert_equals(target.value, 'x');
  assert_equals(seen.join(','), 'mousemove,mousedown,mouseup,wheel5,keydownx,keyupx');
  let trusted = false;
  target.addEventListener('click', e => { trusted = e.isTrusted; });
  await d.click(target, {x: 10, y: 10});
  assert_true(trusted);
  document.cookie = 'sample=a; Path=/';
  assert_equals(document.cookie, 'sample=a');
  await d.delete_all_cookies();
  assert_equals(document.cookie, '');
  await d.set_permission({descriptor:{name:'geolocation'}, state:'prompt'});
  const geolocation = await navigator.permissions.query({name:'geolocation'});
  const told = new Promise(resolve => geolocation.onchange = resolve);
  await d.set_permission({descriptor:{name:'geolocation'}, state:'granted'});
  await told;
  assert_equals(geolocation.state, 'granted');
  let unsupported = false;
  try { await d.set_permission({descriptor:{name:'push'}, state:'prompt'}); } catch(e) { unsupported = true; }
  assert_true(unsupported, 'the runtime never asks for it');
  let rejected = false;
  try { await d.action_sequence([{type:'key',id:'k',actions:[{type:'bogus'}]}]); } catch(e) { rejected=true; }
  assert_true(rejected);
}, 'dispatch tick order, hit target and editable input');
</script>"#);
    let report = run_as("test.https.html", &page, &[]);
    assert_eq!(report.passed, 1, "{:?}", report.results);
}

#[test]
fn harness_waits_for_interface_fetch_after_load() {
    let page = format!("{HARNESS}{}", r#"<script>
promise_test(async () => {
  await new Promise(resolve => window.addEventListener("load", resolve));
  const result = await fetch("/interfaces/example.idl?pipe=trickle(d0.02)");
  assert_equals(await result.text(), "interface Example {};");
}, "fetch after load");
</script>"#);
    let report = run(&page, &[("interfaces/example.idl", b"interface Example {};")]);
    assert_eq!(report.passed, 1, "{:?}", report.results);
}

#[test]
fn wpt_variant_meta_runs_all_query_variants_under_single_case_id() {
    let meta = r##"<meta name=variant content=""><meta name=variant content="?a"><meta name=variant content="#hash">"##;
    let page = format!("{meta}{HARNESS}<script>test(()=>assert_true(true), location.search + location.hash || 'plain')</script>");
    let report = run(&page, &[]);
    assert_eq!((report.passed, report.total), (1,1), "{:?}",report.results);
    let names: Vec<_> = report.results[0].subtests.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["test.html: plain", "test.html?a: ?a", "test.html#hash: #hash"]);
    let color = "<script>if(location.hash) document.documentElement.style.background='red'</script>";
    let reftest = format!("{meta}<link rel=match href=ref.html>{color}");
    assert_eq!(run(&reftest, &[("ref.html", color.as_bytes())]).passed, 1, "reference receives the same variant");
    let report = run(&reftest, &[("ref.html", b"<html></html>")]);
    assert_eq!(report.results[0].outcome, WptOutcome::Fail);
    assert!(report.results[0].detail.starts_with("test.html#hash:"));
}

#[test]
fn module_top_level_await_raf_finishes_load_without_hanging() {
    let page = format!("{HARNESS}<script type=module>await new Promise(r=>requestAnimationFrame(()=>requestAnimationFrame(r))); test(()=>assert_true(true),'two frames');</script>");
    let report = run(&page, &[]);
    assert_eq!(report.passed, 1, "{:?}", report.results);
}
