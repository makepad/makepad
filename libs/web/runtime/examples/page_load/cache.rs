//! Exercise the real persistent profile and Fetch with a zero-latency transport.
use makepad_web_net::{http_cache::ProfileNetwork, ClientProfile, FetchRequest, NetError, NetLimits, NetTransport,
    RawHttpRequest, RawHttpResponse, SharedFetchClient, Url};
use std::time::Instant;

struct Asset;

impl NetTransport for Asset {
    fn round_trip(&self, _: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let mut response = RawHttpResponse::new(200, vec![7; 128 * 1024]);
        response.headers = vec![("Cache-Control".into(), "public, max-age=600".into())];
        Ok(response)
    }
}

struct CookieResponse;

impl NetTransport for CookieResponse {
    fn round_trip(&self, req: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let path = req.url.path();
        let kind = path.split('/').nth(1).unwrap();
        let value = if kind == "repeat" { "same" } else { path.rsplit('/').next().unwrap() };
        let persist = if kind == "session" { "" } else { "; Max-Age=3600" };
        let mut response = RawHttpResponse::new(200, []);
        response.headers = vec![("Set-Cookie".into(), format!("network={value}; Path=/; Secure{persist}").into())];
        Ok(response)
    }
}

fn fetch_batch(client: &SharedFetchClient<Asset>, label: &str) {
    let start = Instant::now();
    let mut times = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..4).map(|i| scope.spawn(move || {
            let mut times = Vec::new();
            for n in 0..16 {
                let mut req = FetchRequest::get(Url::parse(&format!("https://assets.test/{i}/{n}")).unwrap());
                if label == "replace" { req.headers.push(("cache-control".into(), "no-cache".into())); }
                let at = Instant::now();
                let res = client.fetch(req).unwrap();
                times.push(at.elapsed().as_micros());
                assert_eq!(res.body.len(), 128 * 1024);
            }
            times
        })).collect();
        workers.into_iter().flat_map(|w| w.join().unwrap()).collect::<Vec<_>>()
    });
    times.sort_unstable();
    println!("cache={label} wall_us={} p50_us={} p95_us={} max_us={} stats={:?}",
        start.elapsed().as_micros(), times[32], times[60], times[63], client.cache_stats());
}

pub fn measure() {
    let dir = std::env::temp_dir().join(format!("page-load-probe-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let start = Instant::now();
    let profile = ProfileNetwork::open(&dir).unwrap();
    let open = start.elapsed().as_micros();
    let site = Url::parse("https://assets.test/").unwrap();
    let policy = vec![("Strict-Transport-Security".into(), "max-age=300".into())];
    let start = Instant::now();
    profile.hsts.observe(&site, &policy, 1_800_000_000).unwrap();
    let first = start.elapsed().as_micros();
    let start = Instant::now();
    for _ in 0..64 { profile.hsts.observe(&site, &policy, 1_800_000_000).unwrap(); }
    println!("profile_open_us={open} hsts_us={first} same_hsts_64_us={}", start.elapsed().as_micros());
    let (wake, work) = std::sync::mpsc::sync_channel(1);
    profile.defer_cache_writes(wake);
    let client = SharedFetchClient::with_cookies_and_profile(Asset, NetLimits::default(), profile.cookies.clone(), ClientProfile::default());
    for label in ["write", "read", "replace"] {
        fetch_batch(&client, label);
        if label == "write" { continue; }
        work.try_recv().unwrap();
        let start = Instant::now();
        profile.flush_cache().unwrap();
        println!("cache_flush_64_us={}", start.elapsed().as_micros());
    }
    assert_eq!(client.cache_stats().hits, 64);
    drop((client, profile));
    let start = Instant::now();
    let profile = ProfileNetwork::open(&dir).unwrap();
    println!("profile_reopen_us={}", start.elapsed().as_micros());
    let client = SharedFetchClient::with_cookies_and_profile(Asset, NetLimits::default(), profile.cookies.clone(), ClientProfile::default());
    fetch_batch(&client, "disk");
    assert_eq!(client.cache_stats().hits, 64);
    let start = Instant::now();
    for i in 0..32 {
        assert!(profile.cookies.lock().unwrap().set_cookie(&site, &format!("c{i}=v; Secure; Max-Age=3600")));
        profile.cookies.flush_soon();
    }
    let queue = start.elapsed().as_micros();
    let start = Instant::now();
    for _ in 0..64 { std::hint::black_box(profile.cookies.lock().unwrap().cookie_header(&site)); }
    let read = start.elapsed().as_micros();
    let start = Instant::now();
    profile.cookies.flush_if_dirty().unwrap();
    println!("cookie_set_queue_32_us={queue} cookie_read_64_us={read} cookie_barrier_us={}", start.elapsed().as_micros());
    let http = SharedFetchClient::with_cookies_and_profile(CookieResponse, NetLimits::default(), profile.cookies.clone(), ClientProfile::default());
    for kind in ["session", "persistent", "repeat"] {
        let start = Instant::now();
        for n in 0..32 {
            let req = FetchRequest::get(Url::parse(&format!("https://assets.test/{kind}/{n}")).unwrap());
            assert_eq!(http.fetch(req).unwrap().status, 200);
        }
        let jar = profile.cookies.lock().unwrap();
        println!("cookie_http={kind} wall_32_us={} revision={}", start.elapsed().as_micros(), jar.persistent_revision());
        assert_eq!(profile.cookies.durable_revision(), jar.persistent_revision());
    }
    drop(http);
    drop((client, profile));
    std::fs::remove_dir_all(dir).unwrap();
}
