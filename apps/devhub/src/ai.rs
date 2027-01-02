//! devhub as the desktop assistant sees it: the fleet at a glance, its
//! machines and the lease queue, plus the landing pause and a machine's dev
//! switch. Only the master knows the fleet; a node answers for itself.

use makepad_ai_services::wire::{Risk, ServiceCall, ServiceManifest, ToolDef, ToolResult};
use makepad_devhub::glance::Glance;
use makepad_strict_json::{self as json, Value};

/// The most leases one `queue_status` answer lists (keeps it inside the wire's data limit).
const LEASES: usize = 60;

/// A scheduler lease as `queue_status` tells it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LeaseRow {
    pub lane: String,
    pub agent: String,
    pub kind: String,
    pub node: String,
    pub waiting: bool,
    /// granted for (live) or waiting for (queued), s
    pub since_s: u64,
}

/// What the app knows when a call arrives.
pub struct Facts {
    /// None: this is a node.
    pub glance: Option<Glance>,
    /// JITs on this machine (a node's).
    pub jits: usize,
    /// (machine, takes work)
    pub nodes: Vec<(String, bool)>,
    pub leases: Vec<LeaseRow>,
}

/// What a confirmed call asks the master to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    LandingPaused(bool),
    NodeDev(String, bool),
}

pub fn manifest() -> ServiceManifest {
    let tool = |name: &str, description: &str, schema: &str, risk| ToolDef::new(name, description, schema, risk);
    ServiceManifest::new(
        "devhub",
        "devhub",
        "The development hub: fleet health, the lease queue, landing and which machines take work.",
    )
    .with_tool(tool(
        "state",
        "Role, machines up, leases running and waiting, landing and verify status, unread problems.",
        r#"{"type":"object","properties":{}}"#,
        Risk::Read,
    ))
    .with_tool(tool(
        "nodes",
        "The machines of the pool and whether each takes work.",
        r#"{"type":"object","properties":{}}"#,
        Risk::Read,
    ))
    .with_tool(tool(
        "queue_status",
        "Running and waiting leases: lane, agent, kind, machine and for how long.",
        r#"{"type":"object","properties":{}}"#,
        Risk::Read,
    ))
    .with_tool(tool(
        "set_landing_paused",
        "Pause or resume landing.",
        r#"{"type":"object","properties":{"paused":{"type":"boolean"}},"required":["paused"]}"#,
        Risk::Request,
    ))
    .with_tool(tool(
        "set_node_dev",
        "Let a machine take work from the network, or stop it.",
        r#"{"type":"object","properties":{"node":{"type":"string"},"on":{"type":"boolean"}},"required":["node","on"]}"#,
        Risk::Destructive,
    ))
}

/// The line the assistant sees beside devhub.
pub fn context_line(glance: Option<&Glance>, jits: usize) -> String {
    let Some(g) = glance else {
        return format!("devhub node: {jits} Relax apps");
    };
    format!(
        "devhub: {}/{} machines up, {} leases running, {} waiting, landing {}, {} unread problems",
        g.nodes_up,
        g.nodes,
        g.leases_running,
        g.leases_waiting,
        if g.land_paused.is_some() { "paused" } else { "open" },
        g.unseen_err,
    )
}

/// The answer to `call`, and what the app is to do for it.
pub fn answer(call: &ServiceCall, facts: &Facts) -> (ToolResult, Option<Action>) {
    let id = call.call_id.as_str();
    let refused = |why: &str| (ToolResult::refused(id, why), None);
    let Ok(args) = json::parse(call.args.as_bytes()) else {
        return refused("arguments must be a JSON object");
    };
    let data = |value: Value| {
        let text = value.to_json();
        (ToolResult::ok(id, text.clone(), "").with_data(text), None)
    };
    let tool = call.tool.as_str();
    if tool == "state" {
        let summary = context_line(facts.glance.as_ref(), facts.jits);
        let role = if facts.glance.is_some() { "master" } else { "node" };
        return data(json::obj(vec![("role", json::s(role)), ("summary", json::s(summary))]));
    }
    if !matches!(tool, "nodes" | "queue_status" | "set_landing_paused" | "set_node_dev") {
        return (ToolResult::unavailable(id, format!("devhub has no tool called {tool}")), None);
    }
    if facts.glance.is_none() {
        return (ToolResult::unavailable(id, "only the devhub master knows the fleet; this is a node"), None);
    }
    match tool {
        "nodes" => data(json::obj(vec![(
            "nodes",
            Value::Arr(facts.nodes.iter().map(|(name, dev)| json::obj(vec![("name", json::s(name.clone())), ("takes_work", Value::Bool(*dev))])).collect()),
        )])),
        "queue_status" => {
            let rows = facts
                .leases
                .iter()
                .take(LEASES)
                .map(|l| {
                    json::obj(vec![
                        ("lane", json::s(l.lane.clone())),
                        ("agent", json::s(l.agent.clone())),
                        ("kind", json::s(l.kind.clone())),
                        ("node", json::s(l.node.clone())),
                        ("waiting", Value::Bool(l.waiting)),
                        ("seconds", Value::Int(l.since_s as i64)),
                    ])
                })
                .collect();
            data(json::obj(vec![("total", Value::Int(facts.leases.len() as i64)), ("leases", Value::Arr(rows))]))
        }
        "set_landing_paused" => match args.get("paused").and_then(Value::as_bool) {
            Some(paused) => (
                ToolResult::ok(id, if paused { "landing paused" } else { "landing resumed" }, ""),
                Some(Action::LandingPaused(paused)),
            ),
            None => refused("paused must be true or false"),
        },
        _ => {
            let (Some(node), Some(on)) = (args.get("node").and_then(Value::as_str), args.get("on").and_then(Value::as_bool)) else {
                return refused("node and on are required");
            };
            if !facts.nodes.iter().any(|(name, _)| name == node) {
                return refused("there is no machine of that name");
            }
            (
                ToolResult::ok(id, format!("{node} {} work", if on { "takes" } else { "takes no" }), ""),
                Some(Action::NodeDev(node.to_string(), on)),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(tool: &str, args: &str) -> ServiceCall {
        ServiceCall { call_id: "c1".into(), tool: tool.into(), args: args.into(), caller: None, origin: makepad_ai_services::CallOrigin::Conversation }
    }

    #[test]
    fn manifest_guards_lending_a_machine() {
        let manifest = manifest();
        manifest.validate().unwrap();
        assert_eq!(manifest.tool("state").unwrap().risk, Risk::Read);
        assert_eq!(manifest.tool("set_node_dev").unwrap().risk, Risk::Destructive);
        assert_eq!(manifest.tool("set_landing_paused").unwrap().risk, Risk::Request);
    }

    #[test]
    fn a_node_answers_only_for_itself_and_the_master_checks_names() {
        let mut facts = Facts { glance: None, jits: 2, nodes: vec![("box".into(), false)], leases: Vec::new() };
        assert_eq!(answer(&call("set_node_dev", r#"{"node":"box","on":true}"#), &facts).1, None);
        facts.glance = Some(Glance::default());
        assert_eq!(answer(&call("set_node_dev", r#"{"node":"other","on":true}"#), &facts).1, None);
        assert_eq!(answer(&call("set_node_dev", r#"{"node":"box","on":true}"#), &facts).1, Some(Action::NodeDev("box".into(), true)));
        assert_eq!(answer(&call("set_landing_paused", r#"{"paused":true}"#), &facts).1, Some(Action::LandingPaused(true)));
        assert_eq!(answer(&call("queue_status", "{}"), &facts).1, None);
    }

    /// The master's queue reaches the assistant row by row, cut to [`LEASES`] with the total kept.
    #[test]
    fn queue_status_lists_each_lease_and_how_long_it_waits() {
        let row = |i: usize| LeaseRow { lane: format!("lane{i}"), agent: "agent".into(), kind: "test".into(), node: "box".into(), waiting: i % 2 == 1, since_s: 40 + i as u64 };
        let facts = Facts { glance: Some(Glance::default()), jits: 0, nodes: Vec::new(), leases: (0..LEASES + 3).map(row).collect() };
        let (result, action) = answer(&call("queue_status", "{}"), &facts);
        assert_eq!(action, None);
        let v = json::parse(result.data.as_bytes()).unwrap();
        assert_eq!(v.get("total").and_then(Value::as_u64), Some(LEASES as u64 + 3));
        let leases = v.get("leases").and_then(Value::as_arr).unwrap();
        assert_eq!(leases.len(), LEASES);
        let second = &leases[1];
        assert_eq!(second.get("lane").and_then(Value::as_str), Some("lane1"));
        assert_eq!(second.get("node").and_then(Value::as_str), Some("box"));
        assert_eq!(second.get("waiting").and_then(Value::as_bool), Some(true));
        assert_eq!(second.get("seconds").and_then(Value::as_u64), Some(41));
    }
}
