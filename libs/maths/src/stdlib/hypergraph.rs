//! Hypergraphs that grow by rewriting: a rule replaces groups of relations that share
//! elements by others, and names new elements as it goes.

use super::Module;
use crate::error::{MathsError, Result};
use crate::expr::functions::bad;
use crate::expr::{Env, Expr, Registry};
use std::collections::{HashMap, HashSet, VecDeque};

type Outcome = Result<Option<Expr>>;
type Edge = Vec<i64>;

pub const MODULE: Module = Module { register, numeric: &[], derivatives: &[], partials: &[] };

/// Relations kept over all steps of an evolution: a rule that multiplies them ends here, with the states it reached.
const MAX_EDGES: usize = 1_000_000;

/// A rule over variables numbered from 0; those from `bound` on occur on the right side only and become new elements.
struct Rule {
    lhs: Vec<Vec<usize>>,
    rhs: Vec<Vec<usize>>,
    bound: usize,
    variables: usize,
}

impl Rule {
    fn parse(e: &Expr) -> Result<Rule> {
        let Some([lhs, rhs]) = e.args_of("Rule") else {
            return bad(format!("`{e}` is not a rule between relations, such as rule([[x, y]], [[x, y], [y, z]])"));
        };
        let mut names: HashMap<Expr, usize> = HashMap::new();
        let mut side = |e: &Expr| -> Result<Vec<Vec<usize>>> {
            let relation = |r: &Expr| match r.items() {
                Some(items) if !items.is_empty() && !items.iter().any(Expr::is_list) => Ok(items.into_owned()),
                _ => bad(format!("{r} is not a relation between elements")),
            };
            let Some(relations) = e.items() else { return bad(format!("{e} is not a list of relations")) };
            relations
                .iter()
                .map(|r| {
                    let number = |x: Expr| {
                        let next = names.len();
                        *names.entry(x).or_insert(next)
                    };
                    Ok(relation(r)?.into_iter().map(number).collect())
                })
                .collect()
        };
        let lhs = side(lhs)?;
        let bound = lhs.iter().flatten().max().map_or(0, |v| v + 1);
        let rhs = side(rhs)?;
        if lhs.is_empty() {
            return bad("the left side of the rule has no relations");
        }
        Ok(Rule { lhs, rhs, bound, variables: names.len() })
    }
}

fn edges_of(e: &Expr) -> Result<Vec<Edge>> {
    if let Expr::PackedI64(shape, data) = e {
        if let [_, arity] = shape[..] {
            return Ok(if arity == 0 { Vec::new() } else { data.chunks(arity).map(<[i64]>::to_vec).collect() });
        }
    }
    let wrong = |e: &Expr| MathsError::Argument(format!("{e} is not a relation between numbered elements"));
    let list = e.items().ok_or_else(|| wrong(e))?;
    let edge = |e: &Expr| {
        // u -> v is the relation {u, v}.
        let items = e.args_of("Rule").map(<[Expr]>::to_vec).or_else(|| e.items().map(|i| i.into_owned())).ok_or_else(|| wrong(e))?;
        items.iter().map(|x| if let Expr::Int(n) = x { n.to_i64() } else { None }).collect::<Option<Edge>>().filter(|e| !e.is_empty()).ok_or_else(|| wrong(e))
    };
    list.iter().map(edge).collect()
}

fn to_expr(edges: &[Edge]) -> Expr {
    match edges.first().map(Vec::len) {
        Some(arity) if edges.iter().all(|e| e.len() == arity) => Expr::PackedI64([edges.len(), arity].into(), edges.concat().into()),
        _ => Expr::list(edges.iter().map(|e| Expr::list(e.iter().map(|&v| Expr::int(v)).collect::<Vec<_>>())).collect::<Vec<_>>()),
    }
}

/// The relations of a state by the element at each place, to extend a partial match without looking at all of them.
struct Index<'a> {
    edges: &'a [Edge],
    at: HashMap<(usize, i64), Vec<usize>>,
}

struct Matcher<'a> {
    rule: &'a Rule,
    index: Index<'a>,
    used: Vec<bool>,
    values: Vec<Option<i64>>,
    chosen: Vec<usize>,
}

impl Matcher<'_> {
    /// Takes relation `i` for the pattern `k`: the variables it binds, or `None` when it does not fit.
    fn take(&mut self, k: usize, i: usize) -> Option<Vec<usize>> {
        let (pattern, edge) = (&self.rule.lhs[k], &self.index.edges[i]);
        if self.used[i] || pattern.len() != edge.len() {
            return None;
        }
        let mut fresh = Vec::new();
        for (&v, &x) in pattern.iter().zip(edge) {
            match self.values[v] {
                Some(y) if y == x => {}
                Some(_) => {
                    fresh.iter().for_each(|&v: &usize| self.values[v] = None);
                    return None;
                }
                None => {
                    self.values[v] = Some(x);
                    fresh.push(v);
                }
            }
        }
        self.used[i] = true;
        self.chosen.push(i);
        Some(fresh)
    }

    /// Completes a match from pattern `k` on, by the first relations in order that fit.
    fn extend(&mut self, env: &mut Env, k: usize) -> Result<bool> {
        let Some(pattern) = self.rule.lhs.get(k) else { return Ok(true) };
        // The candidates share an element that is known already, at the place with the fewest of them.
        let places = pattern.iter().enumerate().filter_map(|(place, &v)| Some((place, self.values[v]?)));
        let lists = places.map(|key| self.index.at.get(&key).map_or(&[][..], Vec::as_slice));
        let candidates: Vec<usize> = match lists.min_by_key(|l| l.len()) {
            Some(list) => list.iter().copied().filter(|&i| !self.used[i]).collect(),
            None => (0..self.index.edges.len()).filter(|&i| !self.used[i]).collect(),
        };
        env.charge(1 + candidates.len() as u64)?;
        for i in candidates {
            if let Some(fresh) = self.take(k, i) {
                if self.extend(env, k + 1)? {
                    return Ok(true);
                }
                self.used[i] = false;
                self.chosen.pop();
                fresh.iter().for_each(|&v| self.values[v] = None);
            }
        }
        Ok(false)
    }
}

/// One generation: matches that share no relation, found in the order of the relations until none is left, all rewritten at
/// once. The untouched relations come first, then the new ones.
fn step(env: &mut Env, rule: &Rule, edges: &[Edge], next_element: &mut i64) -> Result<Vec<Edge>> {
    env.charge(4 * edges.len() as u64 + 1)?;
    let mut at: HashMap<(usize, i64), Vec<usize>> = HashMap::new();
    if rule.lhs.len() > 1 {
        for (i, e) in edges.iter().enumerate() {
            e.iter().enumerate().for_each(|(place, &x)| at.entry((place, x)).or_default().push(i));
        }
    }
    let mut m = Matcher { rule, index: Index { edges, at }, used: vec![false; edges.len()], values: vec![None; rule.variables], chosen: Vec::new() };
    let mut made = Vec::new();
    // Taking relations away creates no match, so one pass over the first relation of a match finds all.
    for i in 0..edges.len() {
        m.values.fill(None);
        m.chosen.clear();
        if m.take(0, i).is_none() {
            continue;
        }
        if !m.extend(env, 1)? {
            m.used[i] = false;
            continue;
        }
        env.charge(4 * rule.rhs.len() as u64)?;
        for v in &mut m.values[rule.bound..] {
            *next_element += 1;
            *v = Some(*next_element);
        }
        made.extend(rule.rhs.iter().map(|r| r.iter().map(|&v| m.values[v].unwrap_or_default()).collect::<Edge>()));
    }
    let kept = edges.iter().zip(&m.used).filter(|(_, used)| !**used).map(|(e, _)| e.clone());
    Ok(kept.chain(made).collect())
}

#[derive(PartialEq)]
enum Show {
    States,
    Final,
    EdgeCounts,
    VertexCounts,
}

fn vertices(edges: &[Edge]) -> HashSet<i64> {
    edges.iter().flatten().copied().collect()
}

fn evolve(env: &mut Env, args: &[Expr]) -> Outcome {
    let (rule, init, steps, show) = match args {
        [rule, init, steps] => (rule, init, steps, Show::States),
        [rule, init, steps, Expr::Str(show)] => {
            let show = match &**show {
                "FinalState" => Show::Final,
                "StatesList" => Show::States,
                "EdgeCounts" => Show::EdgeCounts,
                "VertexCounts" => Show::VertexCounts,
                other => return bad(format!("HypergraphEvolve has no \"{other}\": say \"FinalState\", \"StatesList\", \"EdgeCounts\" or \"VertexCounts\"")),
            };
            (rule, init, steps, show)
        }
        _ => return Ok(None),
    };
    let rule = Rule::parse(rule)?;
    let Some(steps) = steps.as_i64().and_then(|n| usize::try_from(n).ok()) else { return bad(format!("{steps} is not a number of steps")) };
    let mut state = edges_of(init)?;
    let mut newest = state.iter().flatten().copied().max().unwrap_or(0).max(0);
    let mut kept = state.len();
    let mut out = Vec::new();
    let mut record = |env: &mut Env, state: &[Edge]| -> Result<()> {
        out.push(match show {
            Show::States => to_expr(state),
            Show::EdgeCounts => Expr::int(state.len() as i64),
            Show::VertexCounts => {
                env.charge(state.len() as u64)?;
                Expr::int(vertices(state).len() as i64)
            }
            Show::Final => return Ok(()),
        });
        Ok(())
    };
    record(env, &state)?;
    for n in 1..=steps {
        // The most the next state can have: every relation in a match.
        let bound = state.len().saturating_add((state.len() / rule.lhs.len()).saturating_mul(rule.rhs.len()));
        if kept.saturating_add(bound) > MAX_EDGES {
            env.note(format!("stopped after {} of {steps} steps: the hypergraph has {} relations and the next step could pass {MAX_EDGES}", n - 1, state.len()));
            break;
        }
        state = step(env, &rule, &state, &mut newest)?;
        kept = if show == Show::States { kept + state.len() } else { state.len() };
        record(env, &state)?;
    }
    Ok(Some(if show == Show::Final { to_expr(&state) } else { Expr::list(out) }))
}

/// Each relation as arrows between two elements: from each of its elements to every later one, and a loop for a single one.
fn binary_edges(env: &mut Env, state: &Expr) -> Outcome {
    let edges = edges_of(state)?;
    let mut out = Vec::new();
    for e in &edges {
        env.charge(16 * (e.len() * e.len()) as u64)?;
        let arrow = |u: i64, v: i64| Expr::rule(Expr::int(u), Expr::int(v));
        if let [v] = e[..] {
            out.push(arrow(v, v));
        }
        for (i, &u) in e.iter().enumerate() {
            out.extend(e[i + 1..].iter().map(|&v| arrow(u, v)));
        }
    }
    Ok(Some(Expr::list(out)))
}

/// Balls are grown around at most this many elements, evenly spread over the graph.
const CENTERS: usize = 256;

/// The dimension in which balls grow as they do here: `log2(|B(2r)| / |B(r)|)`, averaged over the elements.
fn dimension(env: &mut Env, state: &Expr, radius: usize) -> Result<f64> {
    let edges = edges_of(state)?;
    env.charge(4 * edges.len() as u64)?;
    let mut number: HashMap<i64, usize> = HashMap::new();
    let mut near: Vec<Vec<usize>> = Vec::new();
    for e in &edges {
        let ids: Vec<usize> = e
            .iter()
            .map(|&v| {
                *number.entry(v).or_insert_with(|| {
                    near.push(Vec::new());
                    near.len() - 1
                })
            })
            .collect();
        env.charge((ids.len() * ids.len()) as u64)?;
        for &u in &ids {
            near[u].extend(ids.iter().copied().filter(|&v| v != u));
        }
    }
    if near.is_empty() {
        return bad("a hypergraph without elements has no dimension");
    }
    let every = near.len().div_ceil(CENTERS);
    let (mut sum, mut centers) = (0.0, 0);
    let mut seen = vec![usize::MAX; near.len()];
    for center in (0..near.len()).step_by(every) {
        let mut queue = VecDeque::from([(center, 0)]);
        seen[center] = center;
        let (mut inner, mut outer) = (0u32, 0u32);
        while let Some((v, distance)) = queue.pop_front() {
            env.charge(1 + near[v].len() as u64)?;
            outer += 1;
            inner += u32::from(distance <= radius);
            if distance < 2 * radius {
                for &w in &near[v] {
                    if seen[w] != center {
                        seen[w] = center;
                        queue.push_back((w, distance + 1));
                    }
                }
            }
        }
        sum += (f64::from(outer) / f64::from(inner)).log2();
        centers += 1;
    }
    Ok(sum / f64::from(centers))
}

fn register(r: &mut Registry) {
    r.function(
        "HypergraphEvolve",
        "hypergraph_evolve(rule([[x, y], [x, z]], [[x, z], [x, w], [y, w], [z, w]]), relations, t): every state up to step t; a fourth argument \"final_state\", \"edge_counts\" or \"vertex_counts\" gives less",
        evolve,
    );
    r.function("HypergraphStep", "hypergraph_step(rule, relations): the state one step on", |env, args| match args {
        [rule, state] => evolve(env, &[rule.clone(), state.clone(), Expr::one(), Expr::string("FinalState")]),
        _ => Ok(None),
    });
    r.function("HypergraphEdges", "hypergraph_edges(relations): arrows [u, v] between the elements of each relation, for `graph_plot`", |env, args| match args {
        [state] => binary_edges(env, state),
        _ => Ok(None),
    });
    r.function("HypergraphDimension", "hypergraph_dimension(relations, r): the dimension by which balls grow from radius r to 2 r", |env, args| match args {
        [state, r] => match r.as_i64().and_then(|r| usize::try_from(r).ok()).filter(|r| *r > 0 && *r < 1 << 30) {
            Some(r) => dimension(env, state, r).map(|d| Some(Expr::Real(d))),
            None => bad(format!("{r} is not a radius")),
        },
        _ => Ok(None),
    });
}
