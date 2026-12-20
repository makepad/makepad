use crate::*;
use crate::{bind::{Bound, fs_error}, store::sensitive, MshValue as V};
use makepad_file_trash::TrashEntry;
use std::io::{Read, Write};
use std::sync::Arc;

impl Session {
    pub(crate) fn execute(&mut self, cmd: Bound, cancel: &CancelToken, b: &mut Block) -> Result<V, String> {
        let run = b.run;
        let fs = &self.fs;
        let args = &cmd.args;
        let paths = &cmd.paths;
        let name = cmd.name();
        match name {
            "value" => return Ok(args[0].clone()),
            "pwd" => return fs.path_ref(&self.cwd).map(V::Path).map_err(fs_error),
            "cd" => {
                let target = paths.first().map_or(&self.home, |p| &p.path);
                let entry = fs.stat(target).map_err(fs_error)?;
                if entry.kind != "dir" { return Err("not a directory".into()); }
                self.previous = Some(std::mem::replace(&mut self.cwd, entry.path.path.clone()));
                b.requests.push(HostRequest::Cwd(entry.path));
            }
            "preview" | "open" | "finder" | "reveal" => {
                let path = paths.first().map_or(&self.cwd, |p| &p.path);
                let p = fs.stat(path).map_err(fs_error)?.path;
                match name {
                    "preview" => return Ok(V::Artifact(Arc::new(ArtifactDesc::PreviewRequest { path: p }))),
                    "open" if p.quarantined => return Err("quarantined file".into()),
                    "open" => b.requests.push(HostRequest::Open(p)),
                    _ => b.requests.push(HostRequest::Reveal(p)),
                }
            }
            "cp" => {
                if fs.stat(&paths[0].path).map_err(fs_error)?.kind != "file" {
                    return Err("cp expects a regular file".into());
                }
                let mut input = fs.open_read(&paths[0].path).map_err(fs_error)?;
                let mut out = fs.open_write_exclusive(&paths[1].path).map_err(fs_error)?;
                self.transfer(&mut input, &mut out, cancel)?;
                out.flush().map_err(|e| e.to_string())?;
            }
            "mv" => fs.rename_noreplace(&paths[0].path, &paths[1].path).map_err(fs_error)?,
            "mkdir" | "touch" => {
                for p in paths {
                    cancel.check()?;
                    fs.validate(p, true).map_err(fs_error)?;
                    if name == "mkdir" { fs.mkdir(&p.path, cmd.flag("-p")) } else { fs.touch(&p.path) }
                        .map_err(fs_error)?;
                }
            }
            "rm" => {
                let permanent = cmd.flag("--permanent") || cmd.flag("--force-permanent");
                let recursive = cmd.flag("-r") || cmd.flag("-R") || cmd.flag("--recursive");
                if permanent && (recursive || paths.len() > 1) && !cmd.flag("--confirm") {
                    return Err("permanent batch or recursive deletion requires --confirm".into());
                }
                for p in paths {
                    cancel.check()?;
                    let entry = fs.stat(&p.path).map_err(fs_error)?;
                    if entry.kind == "dir" && !recursive { return Err("directory requires -r".into()); }
                    if !permanent && !fs.capabilities(&p.path).trash_supported {
                        return Err("VolumeTrashUnavailable".into());
                    }
                }
                for p in paths {
                    cancel.check()?;
                    fs.validate(p, true).map_err(fs_error)?;
                    if permanent {
                        fs.remove_permanent(&p.path, recursive).map_err(fs_error)?;
                    } else {
                        let receipt = fs.trash(&p.path).map_err(fs_error)?;
                        self.undo.push(receipt.entry.id.clone());
                        b.receipts.push(receipt);
                    }
                }
                return Ok(receipts(run, b.receipts.iter().map(|r| &r.entry)));
            }
            "trash" if cmd.text(0)? == "list" => {
                let entries = fs.trash_list().map_err(fs_error)?;
                return Ok(receipts(run, &entries));
            }
            "trash" if cmd.text(0)? == "empty" => {
                fs.trash_empty(&[], cancel.flag()).map_err(fs_error)?;
                self.undo.clear();
            }
            "trash" | "undo" => {
                let id = if name == "undo" { self.undo.last().ok_or("nothing to undo")?.clone() } else { cmd.text(1)? };
                let original = fs.trash_restore(&id).map_err(fs_error)?;
                self.undo.retain(|key| *key != id);
                return fs.path_ref(&original).map(V::Path).map_err(fs_error);
            }
            "diff" => {
                let mut left = Vec::new();
                let mut right = Vec::new();
                self.transfer(&mut fs.open_read(&paths[0].path).map_err(fs_error)?, &mut left, cancel)?;
                self.transfer(&mut fs.open_read(&paths[1].path).map_err(fs_error)?, &mut right, cancel)?;
                return visual::diff(&paths[0], &paths[1], left.into(), right.into());
            }
            "echo" => {
                let mut data = args.iter().map(V::scalar_text).collect::<Result<Vec<_>, _>>()?.join(" ");
                if !cmd.flag("-n") { data.push('\n'); }
                return Ok(V::Bytes(data.into_bytes().into()));
            }
            "http" => return filter::request(&cmd, &[], cancel),
            "ps" => {
                let mut table = TableBatch::new(&["pid", "name"]);
                for p in fs.list_processes().map_err(fs_error)? {
                    table.push(run, vec![V::U64(p.pid.into()), V::text(p.name)]);
                }
                return Ok(V::Table(Arc::new(table)));
            }
            "kill" => {
                let pid = cmd.text(0)?.parse::<u32>().map_err(|_| "invalid PID")?;
                let sig = if args.len() == 1 { 15 } else { cmd.text(1)?.parse().map_err(|_| "invalid signal")? };
                fs.signal_process(pid, sig).map_err(fs_error)?;
            }
            "export" => {
                let first = cmd.text(0)?;
                let (key, value) = match first.split_once('=') {
                    Some((k, v)) if args.len() == 1 => (k, V::text(v)),
                    None if args.len() == 2 => (first.as_str(), args[1].clone()),
                    _ => return Err("expected NAME=value".into()),
                };
                if !lexer::name(key) || key == "last" { return Err("invalid export name".into()); }
                self.env.vars.insert(key.into(), value);
            }
            "env" => {
                let mut t = TableBatch::new(&["name", "value"]);
                for (key, v) in &self.env.vars {
                    let value = if sensitive(key) { V::text("[redacted]") } else { v.clone() };
                    t.push(run, vec![V::text(key.as_str()), value]);
                }
                return Ok(V::Table(Arc::new(t)));
            }
            "history" => {
                let mut t = TableBatch::new(&["id", "source"]);
                for h in &self.history { t.push(run, vec![V::U64(h.id.serial), V::text(h.source.as_str())]); }
                return Ok(V::Table(Arc::new(t)));
            }
            "jobs" => {
                let mut t = TableBatch::new(&["id", "pages"]);
                for (id, job) in &self.jobs {
                    t.push(run, vec![V::U64(*id), V::U64(job.block.pages.len() as u64)]);
                }
                return Ok(V::Table(Arc::new(t)));
            }
            "cancel" => {
                let V::U64(id) = args[0] else { return Err("expected job id".into()) };
                self.jobs.get(&id).ok_or("job already finished")?.cancel.cancel();
                self.advance(id);
            }
            "clear" => b.requests.push(HostRequest::Clear),
            "type" | "help" | "man" if !args.is_empty() => {
                let spec = command(&cmd.text(0)?).ok_or("unknown command")?;
                return Ok(V::text(format!("{} (builtin, {:?} -> {:?})\n{}\n{} {}",
                    spec.name, spec.input, spec.output, spec.help, spec.flags, spec.subcommands)));
            }
            "help" | "man" => {
                let mut t = TableBatch::new(&["name", "help", "flags"]);
                for spec in COMMANDS {
                    t.push(run, vec![V::text(spec.name), V::text(spec.help), V::text(spec.flags)]);
                }
                return Ok(V::Table(Arc::new(t)));
            }
            _ => return Err(format!("expected input for {name}")),
        }
        Ok(V::Unit)
    }

    fn transfer(&self, file: &mut dyn Read, out: &mut dyn Write, cancel: &CancelToken) -> Result<(), String> {
        let mut bytes = vec![0; self.credit.bytes.get()];
        loop {
            cancel.check()?;
            let n = file.read(&mut bytes).map_err(|e| e.to_string())?;
            if n == 0 { return Ok(()); }
            cancel.check()?;
            out.write_all(&bytes[..n]).map_err(|e| e.to_string())?;
        }
    }
}

fn receipts<'a>(run: RunId, entries: impl IntoIterator<Item = &'a TrashEntry>) -> V {
    let mut batch = TableBatch::new(&["id", "name", "size"]);
    for entry in entries {
        batch.push(run, vec![V::text(entry.id.as_str()), V::text(entry.display_name.as_str()), V::U64(entry.size_bytes)]);
    }
    V::Table(Arc::new(batch))
}
