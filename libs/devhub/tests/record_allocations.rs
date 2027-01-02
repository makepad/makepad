//! Heap allocations of the records the master decodes, clones and writes on every transaction.
#[path = "../../../platform/src/test_alloc.rs"]
mod test_alloc;

use makepad_devhub::{lease::{sched::Req, Caps}, state::{job_from, job_value, live_from, live_value, Doc}};
use makepad_strict_json::{parse, Value};
use std::hint::black_box;
use test_alloc::measured;

const JOB: &str = r#"{"id":"J41822","batch":"B1204","lane":"compact-strings","src":"work","cost":"small","class":"test:web-net","priority":"land","loader":"L12","agent":"main","kind":"test","needs":"os=linux","node_pref":"node-a","series":"net","rev":"af1847c4f7","snap":"S991","source":"cli","state":"running","lease":"L77120","node":"node-a","idle_told":"L77120"}"#;
const LIVE: &str = r#"{"id":"W312","app":"makepad-app-browser","lane":"compact-strings","src":"work","cost":"medium","class":"live","priority":"live","loader":"L12","agent":"main","tree":"af1847c4f7","rev":"af1847c4f7","needs":"gpu","pin":"node-a","series":"live","lease":"L77121","node":"node-a","ask":"18a-7-1","state":"running","last_act":"grab"}"#;
const LANE: &str = r#"{"name":"compact-strings","path":"/work/worktrees/compact-strings","branch":"rc-compact-strings","cbranch":"rc-compact-strings","state":"live"}"#;
const CAPS: &str = r#"{"node":"node-a","arch":"x86_64","os":"linux","cpu":"desktop 16-core","cpu_target":"x86-64-v4","tree":"af1847c4f7","deploy":"af1847c4f7","hub_rev":"af1847c4f7","clocksource":"tsc","rustc":"1.100.0-nightly","role":"pool","cores":16}"#;
const REQ: &str = r#"{"lane":"compact-strings","kind":"test","class":"test:web-net","agent":"main","job":"J41822","jit":"J1","loader":"L12","cpu_target":"x86-64-v4"}"#;

/// Every member `text` has, `out` writes back unchanged.
fn keeps(text: &str, out: &Value) {
    let Value::Obj(members) = parse(text.as_bytes()).unwrap() else { panic!("an object") };
    for (name, value) in &members {
        assert_eq!(out.get(name.as_str()), Some(value), "{name}");
    }
}

#[test]
fn short_record_texts_take_no_allocation() {
    let job = parse(JOB.as_bytes()).unwrap();
    keeps(JOB, &job_value(&job_from(&job)));
    let live = parse(LIVE.as_bytes()).unwrap();
    keeps(LIVE, &live_value(&live_from(&live)));

    let (j, l) = (job_from(&job), live_from(&live));
    let (caps, req) = (Caps::parse(CAPS).unwrap(), Req::parse(REQ).unwrap());
    assert_eq!(Caps::parse(&caps.to_json()), Some(caps.clone()));
    assert_eq!(Req::parse(&req.to_json()).unwrap().to_json(), req.to_json());
    let json = |text: &str| measured(|| drop(black_box(parse(text.as_bytes()))));
    let counts = [
        ("job decode", measured(|| drop(black_box(job_from(&job))))),
        ("job clone", measured(|| drop(black_box(j.clone())))),
        ("live decode", measured(|| drop(black_box(live_from(&live))))),
        ("live clone", measured(|| drop(black_box(l.clone())))),
        ("caps decode", measured(|| drop(black_box(Caps::parse(CAPS)))) - json(CAPS)),
        ("caps clone", measured(|| drop(black_box(caps.clone())))),
        ("request clone", measured(|| drop(black_box(req.clone())))),
    ];
    assert!(counts.iter().all(|(_, n)| *n == 0), "{counts:?}");
    // a request's lane name is normalised as a `String`
    assert!(measured(|| drop(black_box(Req::parse(REQ)))) - json(REQ) <= 2);
}

/// A transaction clones the whole document: its cost is its lists, not its records' texts.
#[test]
fn a_document_clone_does_not_scale_with_its_records() {
    let doc = |n: usize| {
        let list = |record: &str| vec![record; n].join(",");
        Doc::parse(&format!(r#"{{"jobs":[{}],"lives":[{}],"lanes":[{}]}}"#, list(JOB), list(LIVE), list(LANE))).unwrap()
    };
    let (few, many) = (doc(1), doc(100));
    assert_eq!((many.jobs.len(), many.lives.len(), many.lanes.len()), (100, 100, 100));
    assert_eq!((&*many.lanes[0].path, &*many.lanes[0].branch), ("/work/worktrees/compact-strings", "rc-compact-strings"));
    let written = many.to_value();
    let Some(Value::Arr(lanes)) = written.get("lanes") else { panic!("a list") };
    keeps(LANE, &lanes[0]);
    assert_eq!(Doc::parse(&many.to_value().to_json()).as_ref(), Some(&many));
    let count = |d: &Doc| measured(|| drop(black_box(d.clone())));
    assert_eq!(count(&many), count(&few));
}
