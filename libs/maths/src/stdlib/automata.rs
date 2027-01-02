//! Simple programs: cellular automata, substitution systems and Turing machines, with rules numbered by the
//! digits of their outputs.

use super::special::small_int;
use super::Module;
use crate::error::{MathsError, Result};
use crate::expr::functions::{bad, rules_of};
use crate::expr::{Env, Expr, Registry};
use crate::num::BigInt;
use std::collections::HashMap;

type Outcome = Result<Option<Expr>>;

pub const MODULE: Module = Module { register, numeric: &[], derivatives: &[], partials: &[] };

fn count(e: &Expr) -> Result<usize> {
    e.as_i64().and_then(|n| usize::try_from(n).ok()).map_or_else(|| bad(format!("{e} is not a number of steps")), Ok)
}

// ---------------------------------------------------------------------------------------------------------------------
// Cellular automata

/// What a cell becomes.
enum Next {
    /// The entry at the weighted sum over the neighbourhood.
    Table(Vec<u16>),
    /// Brian's Brain: 1 fires and then rests as 2; a cell at 0 fires beside exactly two that fire.
    Brain,
}

struct Rule {
    next: Next,
    colors: u64,
    /// Row, column and weight of each neighbour.
    neighbors: Vec<(i64, i64, usize)>,
    planar: bool,
}

/// Rules with more cases than this are refused: their table would not fit in memory.
const MAX_CASES: u64 = 1 << 22;

impl Rule {
    /// The digits of `number` to base `colors`, one for each sum.
    fn numbered(env: &mut Env, number: &BigInt, colors: u64, neighbors: Vec<(i64, i64, usize)>, planar: bool) -> Result<Rule> {
        if !(2..=1 << 16).contains(&colors) {
            return bad("a cellular automaton has 2 to 65536 colors");
        }
        let cases = neighbors.iter().fold(1u64, |n, w| n.saturating_add((w.2 as u64).saturating_mul(colors - 1)));
        if cases > MAX_CASES {
            return bad(format!("a rule with {colors} colors and {} neighbors has too many cases", neighbors.len()));
        }
        if number.is_negative() {
            return bad("the number of a rule is not negative");
        }
        env.charge(cases + (number.bit_len() as u64 / 32).pow(2))?;
        let base = BigInt::from_u64(colors);
        let mut rest = number.clone();
        let mut table = vec![0; cases as usize];
        for entry in &mut table {
            if rest.is_zero() {
                break;
            }
            let (q, r) = rest.div_rem(&base);
            *entry = r.to_u64().unwrap_or(0) as u16;
            rest = q;
        }
        if !rest.is_zero() {
            return bad(format!("there is no rule {number} with {colors} colors and {} neighbors", neighbors.len()));
        }
        Ok(Rule { next: Next::Table(table), colors, neighbors, planar })
    }

    /// `n`, `[n, k]`, `[n, k, r]`, `[n, [k, 1], r]`, `[n, [k, weights], [1, 1]]` or a name.
    fn parse(env: &mut Env, e: &Expr) -> Result<Rule> {
        if let Expr::Str(name) = e {
            let numbered = |env: &mut Env, n| Rule::parse(env, &Expr::int(n));
            return match &**name {
                "Life" | "GameOfLife" => {
                    let weights = |r, c| if (r, c) == (0, 0) { 1 } else { 2 };
                    Rule::numbered(env, &BigInt::from_i64(224), 2, square(1, 1, weights), true)
                }
                "BriansBrain" => Ok(Rule { next: Next::Brain, colors: 3, neighbors: square(1, 1, |_, _| 1), planar: true }),
                other => match other.strip_prefix("Rule").and_then(|n| n.trim().parse().ok()) {
                    Some(n) => numbered(env, n),
                    None => bad(format!("\"{other}\" is not a cellular automaton: say \"Life\", \"BriansBrain\", \"Rule30\" or a rule number")),
                },
            };
        }
        let whole = |e: &Expr| if let Expr::Int(n) = e { Some(n.clone()) } else { None };
        let unknown = || MathsError::Argument(format!("{e} is not a rule of a cellular automaton"));
        let items = e.items();
        let (number, kind, range) = match items.as_deref() {
            None => (whole(e), None, None),
            Some([n]) => (whole(n), None, None),
            Some([n, k]) => (whole(n), Some(k.clone()), None),
            Some([n, k, r]) => (whole(n), Some(k.clone()), Some(r.clone())),
            _ => return Err(unknown()),
        };
        let number = number.ok_or_else(unknown)?;
        // How far a neighbourhood reaches: to both sides, or as rows and columns.
        let half = Expr::ratio(1, 2);
        let (rows, left, right, planar) = match &range {
            None => (0, 1, 1, false),
            Some(r) if *r == half => (0, 1, 0, false),
            Some(r) => match r.items().as_deref() {
                None => {
                    let r = r.as_i64().filter(|r| (0..=64).contains(r)).ok_or_else(unknown)?;
                    (0, r, r, false)
                }
                Some([a, b]) => {
                    let reach = |e: &Expr| e.as_i64().filter(|r| (0..=64).contains(r)).ok_or_else(unknown);
                    (reach(a)?, reach(b)?, reach(b)?, true)
                }
                _ => return Err(unknown()),
            },
        };
        let cells: Vec<(i64, i64)> = (-rows..=rows).flat_map(|r| (-left..=right).map(move |c| (r, c))).collect();
        let colors = |e: &Expr| e.as_i64().and_then(|k| u64::try_from(k).ok()).ok_or_else(unknown);
        let kind = kind.unwrap_or_else(|| Expr::int(2));
        if let Some([k, weights]) = kind.items().as_deref() {
            let k = colors(k)?;
            let weight = |e: &Expr| e.as_i64().and_then(|w| usize::try_from(w).ok()).filter(|w| *w < 1 << 24).ok_or_else(unknown);
            let Some(list) = weights.items() else {
                let w = weight(weights)?;
                return Rule::numbered(env, &number, k, cells.into_iter().map(|(r, c)| (r, c, w)).collect(), planar);
            };
            // Weights of their own say how large the neighbourhood is.
            let table: Vec<Vec<Expr>> = if list.iter().all(Expr::is_list) { list.iter().map(|r| r.items().unwrap_or_default().into_owned()).collect() } else { vec![list.to_vec()] };
            let planar = planar || table.len() > 1;
            let (h, w) = (table.len(), table[0].len());
            if h % 2 == 0 || w % 2 == 0 || table.iter().any(|r| r.len() != w) {
                return bad("the weights of a neighborhood are a rectangle with odd sides");
            }
            let mut neighbors = Vec::new();
            for (r, row) in table.iter().enumerate() {
                for (c, w0) in row.iter().enumerate() {
                    neighbors.push((r as i64 - h as i64 / 2, c as i64 - w as i64 / 2, weight(w0)?));
                }
            }
            return Rule::numbered(env, &number, k, neighbors, planar);
        }
        // Every pattern of colors its own case, the last cell the lowest digit.
        let k = colors(&kind)?;
        let mut weight = 1usize;
        let mut neighbors = Vec::with_capacity(cells.len());
        for (r, c) in cells.into_iter().rev() {
            neighbors.push((r, c, weight));
            weight = weight.saturating_mul(k as usize);
        }
        Rule::numbered(env, &number, k, neighbors, planar)
    }

    /// The color of a cell in a field of one color.
    fn of_uniform(&self, color: u16) -> u16 {
        self.apply(color, self.neighbors.iter().map(|n| (color, n.2)))
    }

    #[inline]
    fn apply(&self, own: u16, neighbors: impl Iterator<Item = (u16, usize)>) -> u16 {
        match &self.next {
            Next::Table(t) => t[neighbors.map(|(s, w)| s as usize * w).sum::<usize>()],
            // The cell itself is among the neighbors, but it is at 0 where the count decides.
            Next::Brain => match own {
                0 => u16::from(neighbors.filter(|n| n.0 == 1).count() == 2),
                1 => 2,
                _ => 0,
            },
        }
    }
}

fn square(rows: i64, columns: i64, weight: impl Fn(i64, i64) -> usize) -> Vec<(i64, i64, usize)> {
    (-rows..=rows).flat_map(|r| (-columns..=columns).map(move |c| (r, c))).map(|(r, c)| (r, c, weight(r, c))).collect()
}

struct Grid {
    rows: usize,
    columns: usize,
    cells: Vec<u16>,
}

/// Rows of cells, of one length.
fn grid(e: &Expr, planar: bool, colors: u64) -> Result<Grid> {
    let color = |e: &Expr| match e.as_i64() {
        Some(n) if n >= 0 && (n as u64) < colors => Ok(n as u16),
        _ => bad(format!("{e} is not one of the {colors} colors, 0 to {}", colors - 1)),
    };
    let not_a_grid = || MathsError::Argument(if planar { "the cells of this rule are a matrix" } else { "the cells of this rule are a list" }.into());
    let list = e.items().ok_or_else(not_a_grid)?;
    let rows: Vec<Vec<Expr>> = if planar {
        list.iter().map(|r| r.items().map(|r| r.into_owned()).ok_or_else(not_a_grid)).collect::<Result<_>>()?
    } else {
        vec![list.into_owned()]
    };
    let columns = rows.first().map_or(0, Vec::len);
    if columns == 0 || rows.iter().any(|r| r.len() != columns) {
        return Err(not_a_grid());
    }
    Ok(Grid { rows: rows.len(), columns, cells: rows.iter().flatten().map(color).collect::<Result<_>>()? })
}

fn cellular_automaton(env: &mut Env, args: &[Expr]) -> Outcome {
    let (rule, init, spec) = match args {
        [rule, init] => (rule, init, &Expr::list([Expr::list([Expr::one()])])),
        [rule, init, spec] => (rule, init, spec),
        _ => return Ok(None),
    };
    let rule = Rule::parse(env, rule)?;
    // `t` and `[t]` are the history of a row; of a grid `t` is the last state and `[t]` the history; `[[t]]` is the last.
    let (steps, whole_history) = match spec.items().as_deref() {
        None => (count(spec)?, !rule.planar),
        Some([inner]) => match inner.items().as_deref() {
            None => (count(inner)?, true),
            Some([t]) => (count(t)?, false),
            _ => return bad(format!("{spec} is not a number of steps")),
        },
        _ => return bad(format!("{spec} is not a number of steps")),
    };
    // `[cells, background]` is an unbounded field; plain cells close on themselves.
    let (cells, background) = match init.items().as_deref() {
        Some([cells, background]) if cells.is_list() && !background.is_list() => (cells.clone(), Some(background.clone())),
        _ => (init.clone(), None),
    };
    let start = grid(&cells, rule.planar, rule.colors)?;
    let reach = |f: fn(&(i64, i64, usize)) -> i64| rule.neighbors.iter().map(f).max().unwrap_or(0).max(0) as usize;
    let (up, down, left, right) = (reach(|n| -n.0), reach(|n| n.0), reach(|n| -n.1), reach(|n| n.1));
    let grown = |size: usize, reach: usize| reach.checked_mul(steps).and_then(|g| g.checked_add(size)).ok_or(MathsError::OutOfFuel);
    let (rows, columns) = match background {
        Some(_) => (grown(start.rows, up + down)?, grown(start.columns, left + right)?),
        None => (start.rows, start.columns),
    };
    let area = (rows as u64).saturating_mul(columns as u64);
    // The states kept and the field at work.
    env.charge(area.saturating_mul(if whole_history { steps as u64 + 1 } else { 1 }).saturating_mul(8))?;
    let mut outside = match &background {
        Some(b) => grid(&Expr::list([b.clone()]), false, rule.colors)?.cells[0],
        None => 0,
    };
    // A border as wide as the neighbourhood holds the background or the far side.
    let wide = columns + left + right;
    let mut field = vec![outside; wide * (rows + up + down)];
    let (first_row, first_column) = if background.is_some() { (up + down * steps, left + right * steps) } else { (up, left) };
    for (r, row) in start.cells.chunks(start.columns).enumerate() {
        let at = (first_row + r) * wide + first_column;
        field[at..at + start.columns].copy_from_slice(row);
    }
    let offsets: Vec<(isize, usize)> = rule.neighbors.iter().map(|n| (n.0 as isize * wide as isize + n.1 as isize, n.2)).collect();
    let inside = |r: usize| (r + up) * wide + left..(r + up) * wide + left + columns;
    let mut history: Vec<i64> = Vec::new();
    let mut keep = |field: &[u16]| (0..rows).for_each(|r| history.extend(field[inside(r)].iter().map(|&c| i64::from(c))));
    if whole_history || steps == 0 {
        keep(&field);
    }
    let mut next = field.clone();
    for step in 1..=steps {
        env.charge(area.saturating_mul(offsets.len() as u64) / 8 + 1)?;
        if background.is_none() {
            wrap(&mut field, wide, [rows, columns], [up, down, left, right]);
        }
        for r in 0..rows {
            for at in inside(r) {
                next[at] = rule.apply(field[at], offsets.iter().map(|(o, w)| (field[at.wrapping_add_signed(*o)], *w)));
            }
        }
        if background.is_some() {
            outside = rule.of_uniform(outside);
            for r in 0..rows + up + down {
                let row = &mut next[r * wide..(r + 1) * wide];
                if (up..up + rows).contains(&r) {
                    row[..left].fill(outside);
                    row[left + columns..].fill(outside);
                } else {
                    row.fill(outside);
                }
            }
        }
        std::mem::swap(&mut field, &mut next);
        if whole_history || step == steps {
            keep(&field);
        }
    }
    let mut shape = Vec::new();
    if whole_history {
        shape.push(steps + 1);
    }
    if rule.planar {
        shape.push(rows);
    }
    shape.push(columns);
    Ok(Some(Expr::PackedI64(shape.into(), history.into())))
}

/// Fills the border with the cells of the opposite side.
fn wrap(field: &mut [u16], wide: usize, [rows, columns]: [usize; 2], [up, down, left, right]: [usize; 4]) {
    let within = |i: usize, before: usize, size: usize| before + (i as i64 - before as i64).rem_euclid(size as i64) as usize;
    for r in up..up + rows {
        for c in (0..left).chain(left + columns..left + columns + right) {
            field[r * wide + c] = field[r * wide + within(c, left, columns)];
        }
    }
    for r in (0..up).chain(up + rows..up + rows + down) {
        let from = within(r, up, rows) * wide;
        field.copy_within(from..from + wide, r * wide);
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Substitution systems

/// The parts of `state` that the first fitting rule replaces, from the left; the others stay.
fn substitute<T: Clone + PartialEq>(state: &[T], rules: &[(Vec<T>, Vec<T>)]) -> Vec<T> {
    let mut out = Vec::with_capacity(2 * state.len());
    let mut rest = state;
    while let Some((first, after)) = rest.split_first() {
        match rules.iter().find(|r| rest.starts_with(&r.0)) {
            Some((lhs, rhs)) => {
                out.extend_from_slice(rhs);
                rest = &rest[lhs.len()..];
            }
            None => {
                out.push(first.clone());
                rest = after;
            }
        }
    }
    out
}

/// The states from 0 to `steps`, each element of them paid for with `cost`.
fn rewrite<T: Clone + PartialEq>(env: &mut Env, rules: &[(Vec<T>, Vec<T>)], start: Vec<T>, steps: usize, cost: u64) -> Result<Vec<Vec<T>>> {
    let longest = rules.iter().map(|r| r.1.len()).max().unwrap_or(0).max(1) as u64;
    let mut all = vec![start];
    for step in 1..=steps {
        let now = &all[step - 1];
        // The next state is counted before it is built.
        env.charge((now.len() as u64).saturating_mul(rules.len() as u64 + longest * cost)).map_err(|e| match e {
            MathsError::OutOfFuel => MathsError::NoAnswer(format!("the pattern has {} elements after {} steps and outgrows the budget", now.len(), step - 1)),
            other => other,
        })?;
        all.push(substitute(now, rules));
    }
    Ok(all)
}

fn substitution_system(env: &mut Env, args: &[Expr]) -> Outcome {
    let [rules, init, steps] = args else { return Ok(None) };
    let (rules, steps) = (rules_of(rules)?, count(steps)?);
    if rules.iter().any(|r| matches!(&r.0, Expr::Str(s) if s.is_empty()) || r.0.items().is_some_and(|i| i.is_empty())) {
        return bad("a substitution replaces something: its left side is empty");
    }
    if let Expr::Str(start) = init {
        let chars = |e: &Expr| if let Expr::Str(s) = e { Ok(s.chars().collect::<Vec<_>>()) } else { bad(format!("{e} is not text, but the start is")) };
        let rules = rules.iter().map(|(a, b)| Ok((chars(a)?, chars(b)?))).collect::<Result<Vec<_>>>()?;
        let all = rewrite(env, &rules, start.chars().collect(), steps, 4)?;
        return Ok(Some(Expr::list(all.into_iter().map(|s| Expr::string(&s.into_iter().collect::<String>())).collect::<Vec<_>>())));
    }
    let list = |e: &Expr| e.items().map_or_else(|| vec![e.clone()], |i| i.into_owned());
    let rules: Vec<_> = rules.iter().map(|(a, b)| (list(a), list(b))).collect();
    let all = rewrite(env, &rules, list(init), steps, 16)?;
    Ok(Some(Expr::list(all.into_iter().map(Expr::list).collect::<Vec<_>>())))
}

// ---------------------------------------------------------------------------------------------------------------------
// Turing machines

/// What a machine does in a state on a color: the new state, the color it leaves, and where it goes.
type Moves = HashMap<(Expr, Expr), (Expr, Expr, i64)>;

/// The machine of a number: for each state from 1 and each color from the highest down, a digit to base `2 s k`.
fn numbered_machine(number: &BigInt, states: i64, colors: i64) -> Result<Moves> {
    let base = BigInt::from_i64(2 * states * colors);
    let mut rest = number.clone();
    let mut moves = Moves::new();
    for state in (1..=states).rev() {
        for color in 0..colors {
            let (q, digit) = rest.div_rem(&base);
            rest = q;
            let digit = digit.to_i64().unwrap_or(0);
            let (next, leaves, right) = (digit / (2 * colors) + 1, digit / 2 % colors, digit % 2 == 1);
            moves.insert((Expr::int(state), Expr::int(color)), (Expr::int(next), Expr::int(leaves), if right { 1 } else { -1 }));
        }
    }
    if !rest.is_zero() || number.is_negative() {
        return bad(format!("there is no machine {number} with {states} states and {colors} colors"));
    }
    Ok(moves)
}

fn machine(env: &mut Env, e: &Expr) -> Result<Moves> {
    if let Expr::Int(n) = e {
        // Without a size: 2 states, and 2 colors as far as their 4096 machines go, else 3.
        return numbered_machine(n, 2, if *n < BigInt::from_i64(4096) { 2 } else { 3 });
    }
    if let Some([Expr::Int(n), s, k]) = e.items().as_deref() {
        let (Some(s), Some(k)) = (small_int(s), small_int(k)) else { return bad(format!("{e} is not a Turing machine")) };
        if s < 1 || k < 1 || s.saturating_mul(k) > 1 << 16 {
            return bad(format!("a Turing machine does not have {s} states and {k} colors"));
        }
        env.charge(((s * k) as u64).pow(2) / 16 + 1)?;
        return numbered_machine(n, s, k);
    }
    let mut moves = Moves::new();
    for (lhs, rhs) in rules_of(e)? {
        let (lhs, rhs) = (lhs.items().unwrap_or_default().into_owned(), rhs.items().unwrap_or_default().into_owned());
        match (&lhs[..], &rhs[..]) {
            ([s, c], [t, d, go]) if go.as_i64().is_some() => {
                moves.entry((s.clone(), c.clone())).or_insert((t.clone(), d.clone(), go.as_i64().unwrap_or(0)));
            }
            _ => return bad("a rule of a Turing machine is rule([state, color], [state, color, move])"),
        }
    }
    Ok(moves)
}

fn turing_machine(env: &mut Env, args: &[Expr]) -> Outcome {
    let [rule, init, steps] = args else { return Ok(None) };
    let (moves, steps) = (machine(env, rule)?, count(steps)?);
    // The state, or {state, tape}, or {{state, position}, tape}; a tape is a ring of cells or {cells, background}.
    let (head, tape) = match init.items().as_deref() {
        Some([head, tape]) => (head.clone(), tape.clone()),
        None => (init.clone(), Expr::zero()),
        _ => return bad("a Turing machine starts from {state, tape}"),
    };
    let (mut state, start) = match head.items().as_deref() {
        Some([s, at]) if at.as_i64().is_some() => (s.clone(), at.as_i64().unwrap_or(1) - 1),
        None => (head.clone(), 0),
        _ => return bad(format!("{head} is not a state with a position")),
    };
    let (cells, background) = match tape.items().as_deref() {
        None => (Vec::new(), Some(tape.clone())),
        Some([cells, b]) if cells.is_list() => (cells.items().unwrap_or_default().into_owned(), Some(b.clone())),
        Some(cells) => (cells.to_vec(), None),
    };
    if cells.is_empty() && background.is_none() {
        return bad("the tape has no cells");
    }
    let ring = if background.is_none() { Some(cells.len() as i64) } else { None };
    let place = |at: i64| ring.map_or(at, |n| at.rem_euclid(n));
    // First the run alone, then the tape at each step over all cells it used.
    let mut written: HashMap<i64, Expr> = cells.iter().cloned().enumerate().map(|(i, c)| (i as i64, c)).collect();
    let mut at = place(start);
    let (mut lo, mut hi) = (at.min(0), at.max(cells.len() as i64 - 1));
    let mut run = vec![(state.clone(), at, None)];
    for step in 0..steps {
        env.charge(8)?;
        let blank = background.clone().unwrap_or_else(Expr::zero);
        let color = written.get(&at).cloned().unwrap_or(blank);
        let Some((next, leaves, go)) = moves.get(&(state.clone(), color.clone())).cloned() else {
            env.note(format!("the machine halts after {step} steps: it has no rule for [{state}, {color}]"));
            break;
        };
        written.insert(at, leaves.clone());
        let from = at;
        at = place(at.checked_add(go).ok_or(MathsError::OutOfFuel)?);
        state = next;
        (lo, hi) = (lo.min(at), hi.max(at));
        run.push((state.clone(), at, Some((from, leaves))));
    }
    let width = hi.abs_diff(lo).saturating_add(1);
    env.charge(width.saturating_mul(run.len() as u64).saturating_mul(16))?;
    let mut tape = vec![background.unwrap_or_else(Expr::zero); width as usize];
    for (i, c) in cells.into_iter().enumerate() {
        tape[(i as i64 - lo) as usize] = c;
    }
    let mut out = Vec::with_capacity(run.len());
    for (state, at, write) in run {
        if let Some((from, color)) = write {
            tape[(from - lo) as usize] = color;
        }
        out.push(Expr::list([state, Expr::list(tape.clone()), Expr::int(at - lo + 1)]));
    }
    Ok(Some(Expr::list(out)))
}

fn register(r: &mut Registry) {
    r.function(
        "CellularAutomaton",
        "cellular_automaton(rule, cells, t): every state of a row up to step t, or the grid after t steps ([t]: every grid); [cells, 0] lies in an endless field of 0",
        cellular_automaton,
    );
    r.function("SubstitutionSystem", "substitution_system([rule(\"A\", \"AB\"), ...], start, t): the text or list at each step, its parts replaced all at once", substitution_system);
    r.function("TuringMachine", "turing_machine(rule, [state, tape], t): [state, tape, head] at each step; a rule is a number, [n, states, colors] or [rule([s, c], [s, c, move]), ...]", turing_machine);
}
