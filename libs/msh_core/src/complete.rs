use crate::{command, COMMANDS};

/// Completion is cache-only. The worker supplies the visible schema and directory.
#[derive(Default)]
pub struct Completer {
    pub paths: Vec<String>,
    pub blocks: Vec<u64>,
    pub fields: Vec<String>,
    pub bindings: Vec<String>,
}

impl Completer {
    pub fn complete(&self, before_cursor: &str) -> Vec<String> {
        let line = before_cursor.rsplit(['|', '&', ';', '\n']).next().unwrap_or("").trim_start();
        let mut words = line.split_whitespace();
        let head = words.next().unwrap_or("");
        let prefix = line.rsplit(char::is_whitespace).next().unwrap_or("");
        let mut choices = Vec::new();
        if prefix.starts_with('$') {
            if let Some((base, _)) = prefix.rsplit_once('.') {
                choices.extend(self.fields.iter().map(|f| format!("{base}.{f}")));
            } else {
                choices.push("$last".into());
                choices.extend(self.blocks.iter().map(|id| format!("${id}")));
                choices.extend(self.bindings.iter().map(|s| format!("${s}")));
            }
        } else if head == line {
            choices.extend(COMMANDS.iter().map(|spec| spec.name.to_string()));
        } else if let Some(spec) = command(head) {
            let args = words.filter(|w| !w.starts_with('-')).count().saturating_sub(usize::from(!prefix.is_empty()));
            if prefix.starts_with('-') {
                choices.extend(spec.flags.split_whitespace().map(str::to_string));
            } else if args == 0 && !spec.subcommands.is_empty() {
                choices.extend(spec.subcommands.split_whitespace().map(str::to_string));
            } else if spec.paths_from.is_some_and(|start| args >= start) {
                for path in self.paths.iter().filter(|s| s.starts_with(prefix)) {
                    choices.push(if path.starts_with('-') || path.chars().any(|c| !c.is_alphanumeric() && !"/._-".contains(c)) {
                        format!("'{}'", path.replace('\'', "'\\''"))
                    } else { path.clone() });
                }
                return choices;
            } else if matches!(head, "sort" | "select" | "plot" | "chart" | "spark") {
                choices.extend(self.fields.iter().map(|f| format!(".{f}")));
            } else if matches!(head, "type" | "help" | "man" | "explain") {
                choices.extend(COMMANDS.iter().map(|spec| spec.name.to_string()));
            }
        }
        choices.retain(|s| s.starts_with(prefix));
        choices
    }
}
