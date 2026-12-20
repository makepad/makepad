use crate::*;
use crate::{bind::Bound, store::collect, text::TextFilter, visual};
use std::cmp::Ordering;
use std::sync::Arc;

pub(crate) enum Filter {
    Pass,
    Head(usize),
    Text(TextFilter),
    Project(Vec<String>),
    Paths(bool),
    Expression { predicate: bool, expr: ExprHandle, env: SplashEvalCtx },
    Document { command: Bound, pages: Vec<MshValue>, run: RunId },
}

impl Filter {
    pub fn new(command: Bound, run: RunId, env: &SplashEvalCtx) -> Result<Self, String> {
        Ok(match command.name() {
            "cat" | "grid" | "table" => Self::Pass,
            "head" => Self::Head(command.stage.count.unwrap_or(10)),
            "grep" | "rg" | "wc" | "tail" | "uniq" => {
                let pattern = command.args.first().map(MshValue::scalar_text).transpose()?;
                Self::Text(TextFilter::new(&command.stage, pattern.as_deref(), run)?)
            }
            "select" => Self::Project(command.args.iter().map(MshValue::scalar_text).collect::<Result<_, _>>()?),
            "paths" => Self::Paths(command.flag("--null")),
            "where" | "each" => {
                let Some(PartKind::Island(h)) = command.stage.args[0].value() else { return Err("expected expression".into()) };
                Self::Expression { predicate: command.name() == "where", expr: h.clone(), env: env.clone() }
            }
            _ => Self::Document { command, pages: Vec::new(), run },
        })
    }

    pub fn enough(&self) -> bool { matches!(self, Self::Head(0)) }
    pub fn no_match(&self) -> bool { matches!(self, Self::Text(f) if f.no_match()) }

    pub fn feed(&mut self, input: Option<MshValue>, origin: Option<&PathRef>, engine: Option<&dyn SplashFrontEnd>,
        cancel: &CancelToken) -> Result<Option<MshValue>, String>
    {
        if let Self::Text(filter) = self { return filter.feed(input, origin); }
        if let Self::Document { command, pages, run } = self {
            if let Some(page) = input {
                pages.push(page);
                return Ok(None);
            }
            let value = if pages.is_empty() { MshValue::Bytes(Arc::from([])) } else { collect(pages)? };
            pages.clear();
            return document(command, value, *run, cancel).map(Some);
        }
        let Some(v) = input else { return Ok(None) };
        if let Self::Pass = self { return Ok(Some(v)); }
        if let Self::Head(left) = self {
            return Ok(Some(match v {
                MshValue::Table(mut t) => {
                    let n = t.rows.len().min(*left);
                    if n < t.rows.len() { Arc::make_mut(&mut t).rows.truncate(n); }
                    *left -= n;
                    MshValue::Table(t)
                }
                _ => {
                    let b = v.bytes()?;
                    let mut end = b.len();
                    for (i, c) in b.iter().enumerate() {
                        if *c == b'\n' {
                            *left -= 1;
                            if *left == 0 { end = i + 1; break; }
                        }
                    }
                    if end == b.len() { v } else { MshValue::Bytes(Arc::from(&b[..end])) }
                }
            }));
        }
        let MshValue::Table(batch) = v else { return Err("expected structured rows".into()) };
        let mut result = TableBatch { columns: batch.columns.clone(), rows: Vec::new() };
        match self {
            Self::Paths(null) => {
                let col = batch.column("path")?;
                let mut out = Vec::new();
                for row in &batch.rows {
                    let MshValue::Path(p) = &row.values[col] else { return Err("missing native path".into()) };
                    out.extend_from_slice(p.path.as_os_str().as_encoded_bytes());
                    out.push(if *null { 0 } else { b'\n' });
                }
                return Ok(Some(MshValue::Bytes(out.into())));
            }
            Self::Project(fields) => {
                let indices = fields.iter().map(|name| batch.column(name)).collect::<Result<Vec<_>, _>>()?;
                result.columns = indices.iter().map(|&i| batch.columns[i].clone()).collect();
                for row in &batch.rows {
                    let values = indices.iter().map(|&i| row.values[i].clone()).collect();
                    result.rows.push(Row { id: row.id, values });
                }
            }
            Self::Expression { predicate, expr, env } => {
                let front = engine.ok_or("Splash adapter required")?;
                if !*predicate { result.columns = vec!["value".into()]; }
                for row in &batch.rows {
                    cancel.check()?;
                    let record = batch.record(row);
                    if *predicate {
                        if front.eval_predicate(expr.clone(), &record, env, cancel.flag()).map_err(|e| e.0)? {
                            result.rows.push(row.clone());
                        }
                    } else {
                        let value = front.eval_map(expr.clone(), &record, env, cancel.flag()).map_err(|e| e.0)?;
                        result.rows.push(Row { id: row.id, values: vec![value] });
                    }
                }
            }
            _ => unreachable!(),
        }
        Ok(Some(MshValue::Table(Arc::new(result))))
    }
}

fn document(c: &Bound, v: MshValue, run: RunId, cancel: &CancelToken) -> Result<MshValue, String> {
    match c.name() {
        "from" => formats::from(&c.text(0)?, v.bytes()?, run),
        "to" => Ok(MshValue::Bytes(formats::to(&c.text(0)?, &v)?.into())),
        "img" => {
            let bytes = match v {
                MshValue::Bytes(b) => b,
                _ => Arc::from(v.bytes()?),
            };
            visual::image(c.paths.first().cloned(), bytes)
        }
        "plot" | "chart" | "spark" => {
            let MshValue::Table(batch) = v else { return Err("expected numeric table".into()) };
            let kind = if c.name() == "spark" { ChartKind::Spark }
                else if c.flag("--bar") { ChartKind::Bar }
                else if c.flag("--scatter") { ChartKind::Scatter }
                else { ChartKind::Line };
            let fields = c.args.iter().map(MshValue::scalar_text).collect::<Result<Vec<_>, _>>()?;
            visual::chart(kind, &fields, batch)
        }
        "sort" => sort(c, v),
        "http" => request(c, v.bytes()?, cancel),
        name => Err(format!("unsupported pipeline command {name}")),
    }
}

pub(crate) fn request(c: &Bound, body: &[u8], cancel: &CancelToken) -> Result<MshValue, String> {
    let (method, url) = if c.args.len() == 2 { (c.text(0)?, c.text(1)?) } else { ("GET".into(), c.text(0)?) };
    http::request(&method.to_ascii_uppercase(), &url, body, cancel.flag())
}

fn compare(a: &MshValue, b: &MshValue) -> Ordering {
    use MshValue::*;
    // Keep comparisons transitive for heterogeneous JSON columns. Converting
    // large integers to f64 for a mixed pair can collapse adjacent keys.
    fn rank(v: &MshValue) -> u8 {
        match v {
            Bool(_) => 0,
            I64(_) | U64(_) | F64(_) => 1,
            Text(_) => 2,
            Path(_) => 3,
            Bytes(_) => 4,
            Null => 6,
            _ => 5,
        }
    }
    fn float_integer(f: f64, i: i128) -> Ordering {
        if f.is_nan() { return Ordering::Greater; }
        (f as i128).cmp(&i).then_with(|| f.fract().partial_cmp(&0.0).unwrap_or(Ordering::Equal))
    }
    match (a, b) {
        (I64(a), I64(b)) => a.cmp(b),
        (U64(a), U64(b)) => a.cmp(b),
        (U64(a), I64(b)) => i128::from(*a).cmp(&i128::from(*b)),
        (I64(a), U64(b)) => i128::from(*a).cmp(&i128::from(*b)),
        (F64(a), F64(b)) => a.partial_cmp(b).unwrap_or_else(|| a.is_nan().cmp(&b.is_nan())),
        (F64(a), I64(b)) => float_integer(*a, (*b).into()),
        (F64(a), U64(b)) => float_integer(*a, (*b).into()),
        (I64(a), F64(b)) => float_integer(*b, (*a).into()).reverse(),
        (U64(a), F64(b)) => float_integer(*b, (*a).into()).reverse(),
        (Text(a), Text(b)) => a.cmp(b),
        (Bytes(a), Bytes(b)) => a.cmp(b),
        (Path(a), Path(b)) => a.path.cmp(&b.path),
        (Bool(a), Bool(b)) => a.cmp(b),
        _ => rank(a).cmp(&rank(b)),
    }
}

fn sort(c: &Bound, v: MshValue) -> Result<MshValue, String> {
    let reverse = c.flag("-r") || c.args.get(1).is_some_and(|s| s.scalar_text().as_deref() == Ok("desc"));
    let direction = |order: Ordering| if reverse { order.reverse() } else { order };
    if let MshValue::Table(mut t) = v {
        let field = c.args.first().map(MshValue::scalar_text).transpose()?;
        let i = if let Some(f) = field { t.column(&f)? } else { 0 };
        if t.columns.is_empty() { return Err("no sortable fields".into()); }
        Arc::make_mut(&mut t).rows.sort_by(|a, b| direction(compare(&a.values[i], &b.values[i])));
        Ok(MshValue::Table(t))
    } else {
        if !c.args.is_empty() { return Err("column sort requires rows".into()); }
        let bytes = v.bytes()?;
        let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
        let mut lines: Vec<_> = body.split(|&b| b == b'\n').collect();
        lines.sort_by(|a, b| direction(a.cmp(b)));
        let mut sorted = lines.join(&b'\n');
        if body.len() < bytes.len() { sorted.push(b'\n'); }
        Ok(MshValue::Bytes(sorted.into()))
    }
}
