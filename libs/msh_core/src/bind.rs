use crate::*;

pub(crate) struct Bound {
    pub stage: Stage,
    pub args: Vec<MshValue>,
    pub paths: Vec<PathRef>,
    pub redirects: Vec<(Port, RedirectMode, PathRef)>,
    pub replay: Option<Vec<MshValue>>,
}

impl Bound {
    pub fn name(&self) -> &'static str { self.stage.spec.name }
    pub fn text(&self, n: usize) -> Result<String, String> {
        self.args.get(n).ok_or("missing argument")?.scalar_text()
    }
    pub fn flag(&self, f: &str) -> bool { self.stage.flag(f) }
}

pub(crate) fn fs_error(e: FsErr) -> String {
    match e {
        FsErr::VaultRequiresShred(_) => "VaultRequiresShred".into(),
        FsErr::ReadOnlyVolume(_) => "ReadOnlyVolume".into(),
        FsErr::VolumeTrashUnavailable(_) => "VolumeTrashUnavailable".into(),
        _ => e.to_string(),
    }
}

fn select(mut value: MshValue, selectors: &[Selector]) -> Result<MshValue, String> {
    for selector in selectors {
        value = match selector {
            Selector::Field(key) => value.field(key)?,
            Selector::Index(n) => {
                let i = usize::try_from(*n).map_err(|_| "index too large")?;
                match &value {
                    MshValue::List(list) => list.get(i).cloned(),
                    MshValue::Table(t) => t.rows.get(i).map(|row| t.record(row)),
                    _ => return Err("expected list or table".into()),
                }.ok_or("index out of range")?
            }
        };
    }
    Ok(value)
}

impl Session {
    fn block_ref(&self, name: &str) -> Option<u64> {
        if name == "last" { self.last }
        else { name.parse().ok().or_else(|| self.names.get(name).copied()) }
    }

    fn reference(&self, r: &Reference, resolved: &mut Vec<BlockId>) -> Result<MshValue, String> {
        let Some(id) = self.block_ref(&r.name) else {
            let value = if r.name == "?" { MshValue::I64(self.status.into()) } else {
                self.env.vars.get(&r.name).cloned().ok_or_else(|| format!("unbound reference {}", r.name))?
            };
            return select(value, &r.selectors);
        };
        let b = self.block(id)?;
        resolved.push(b.run.block);
        if let [Selector::Field(field), rest @ ..] = &r.selectors[..] {
            match field.as_str() {
                "err" => return select(MshValue::text(b.err.as_str()), rest),
                "status" => return select(MshValue::I64(b.status.into()), rest),
                _ => {}
            }
        }
        check_replay(&b)?;
        if let [Selector::Field(field), rest @ ..] = &r.selectors[..] {
            if field == "rows" {
                if let [Selector::Index(index), tail @ ..] = rest {
                    let mut i = *index;
                    for page in &b.pages {
                        match page {
                            MshValue::Table(table) => {
                                if i < table.rows.len() as u64 {
                                    return select(table.record(&table.rows[i as usize]), tail);
                                }
                                i -= table.rows.len() as u64;
                            }
                            MshValue::Record(_) if i == 0 => return select(page.clone(), tail),
                            MshValue::Record(_) => i -= 1,
                            _ => return Err("expected table or record".into()),
                        }
                    }
                    return Err("row index out of range".into());
                }
                return Ok(match b.value()? {
                    v @ MshValue::Record(_) => MshValue::List(vec![v].into()),
                    v @ MshValue::Table(_) => v,
                    _ => return Err("expected table or record".into()),
                });
            }
        }
        select(b.value()?, &r.selectors)
    }

    fn word(&self, w: &Word, pattern: bool, cancel: &CancelToken, resolved: &mut Vec<BlockId>)
        -> Result<MshValue, String>
    {
        if let Some(value) = w.value() {
            return match value {
                PartKind::Ref(r) => self.reference(r, resolved),
                PartKind::Island(h) => self.engine()?.eval_map(h.clone(), &MshValue::Unit, &self.env, cancel.flag())
                    .map_err(|e| e.0),
                _ => unreachable!(),
            };
        }
        let mut text = String::new();
        for part in &w.parts {
            match &part.kind {
                PartKind::Ref(r) => {
                    let value = self.reference(r, resolved)?;
                    if let MshValue::Path(p) = &value {
                        self.fs.validate(p, false).map_err(fs_error)?;
                    }
                    let s = value.scalar_text()?;
                    if pattern { text.push_str(&glob::escape(&s)); } else { text.push_str(&s); }
                }
                PartKind::Literal(s) if pattern && part.quote != Quote::Bare => text.push_str(&glob::escape(s)),
                PartKind::Literal(s) => text.push_str(s),
                PartKind::Island(_) => return Err("expected standalone expression".into()),
            }
        }
        Ok(MshValue::text(text))
    }

    fn paths(&self, w: &Word, expand: bool, cancel: &CancelToken, resolved: &mut Vec<BlockId>)
        -> Result<Vec<PathRef>, String>
    {
        let pattern = expand && w.has_pattern();
        let value = self.word(w, pattern, cancel, resolved)?;
        if let MshValue::Path(p) = value {
            self.fs.validate(&p, false).map_err(fs_error)?;
            return Ok(vec![p]);
        }
        let text = value.scalar_text()?;
        if text.is_empty() || text.contains('\0') { return Err("invalid pathname".into()); }
        let home = matches!(w.parts.first(), Some(Part { kind: PartKind::Literal(s), quote: Quote::Bare, .. })
            if s == "~" || s.starts_with("~/")) && (text == "~" || text.starts_with("~/"));
        let (base, tail) = if home {
            (&self.home, text.strip_prefix("~/").unwrap_or("").trim_start_matches('/'))
        } else { (&self.cwd, text.as_str()) };
        if pattern { return glob::expand(self.fs.as_ref(), base, tail, cancel.flag()); }
        let path = if tail.is_empty() { base.clone() } else { base.join(tail) };
        Ok(vec![self.fs.path_ref(&path).map_err(fs_error)?])
    }

    pub(crate) fn bind(&mut self, stage: Stage, cancel: &CancelToken, resolved: &mut Vec<BlockId>)
        -> Result<Bound, String>
    {
        let name = stage.spec.name;
        let mut args = Vec::new();
        let mut paths = Vec::new();
        let mut replay = None;
        for (i, w) in stage.args.iter().enumerate() {
            cancel.check()?;
            if matches!(name, "where" | "each") { continue; }
            if matches!(name, "prefix" | "follow" | "cancel" | "value") {
                let id = match w.value() {
                    Some(PartKind::Ref(r)) if r.selectors.is_empty() => self.block_ref(&r.name),
                    _ if name != "value" => w.bare().and_then(|s| s.parse().ok()),
                    _ => None,
                };
                if let Some(id) = id {
                    if name == "follow" {
                        while self.pending(id) { cancel.check()?; self.advance(id); }
                    }
                    let b = self.block(id)?;
                    resolved.push(b.run.block);
                    if name == "cancel" { args.push(MshValue::U64(id)); }
                    else {
                        if name != "prefix" { check_replay(&b)?; }
                        replay = Some(b.pages.clone());
                    }
                    continue;
                } else if name != "value" { return Err("expected a block ID".into()); }
            }
            if stage.spec.paths_from.is_some_and(|start| i >= start) && !(name == "find" && i == 1) {
                if name == "cd" && w.bare() == Some("-") {
                    let prev = self.previous.as_ref().ok_or("no previous directory")?;
                    paths.push(self.fs.path_ref(prev).map_err(fs_error)?);
                } else {
                    paths.extend(self.paths(w, true, cancel, resolved)?);
                }
            } else {
                let arg = self.word(w, false, cancel, resolved)?;
                if let MshValue::Path(p) = &arg { self.fs.validate(p, false).map_err(fs_error)?; }
                args.push(arg);
            }
        }
        if paths.len() > *stage.spec.arity.end() || (name == "find" && paths.len() > 1) {
            return Err("too many path matches".into());
        }
        for (i, item) in paths.iter().enumerate() {
            let write = matches!(name, "rm" | "touch" | "mkdir" | "mv") || (name == "cp" && i == 1);
            self.fs.validate(item, write).map_err(fs_error)?;
        }
        let mut redirects = Vec::new();
        for r in &stage.redirects {
            let target = self.paths(&r.target, false, cancel, resolved)?.remove(0);
            self.fs.validate(&target, r.port != Port::In).map_err(fs_error)?;
            redirects.push((r.port, r.mode, target));
        }
        Ok(Bound { stage, args, paths, redirects, replay })
    }
}

fn check_replay(block: &Block) -> Result<(), String> {
    if !block.sealed { return Err("still running, use prefix or follow".into()); }
    if block.status != 0 && !block.no_match { return Err("failed result, use prefix or .err".into()); }
    Ok(())
}
