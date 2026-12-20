use crate::*;
use makepad_file_trash::TrashReceipt;
use std::{collections::BTreeMap, sync::Arc};

#[derive(Clone, Debug, PartialEq)]
pub enum HostRequest {
    Cwd(PathRef),
    Open(PathRef),
    Reveal(PathRef),
    Clear,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum View {
    #[default]
    Auto,
    Long,
    Grid,
    Table,
    Tree,
}

#[derive(Clone, Debug)]
pub struct Block {
    pub run: RunId,
    pub status: i32,
    pub sealed: bool,
    /// A search with no hits is complete and replayable, despite exit status 1.
    pub no_match: bool,
    pub pages: Vec<MshValue>,
    pub err: String,
    pub receipts: Vec<TrashReceipt>,
    pub requests: Vec<HostRequest>,
    pub view: View,
    pub stats: StreamStats,
}

impl Block {
    pub(crate) fn new(run: RunId) -> Self {
        Self {
            run, status: 0, sealed: false, no_match: false, pages: Vec::new(), err: String::new(),
            receipts: Vec::new(), requests: Vec::new(), view: View::Auto, stats: StreamStats::default(),
        }
    }

    /// Materialize only for a consumer which explicitly needs the whole result.
    pub fn value(&self) -> Result<MshValue, String> {
        collect(&self.pages)
    }

    pub fn succeeded(&self) -> bool { self.sealed && self.status == 0 }
}

pub(crate) fn collect(pages: &[MshValue]) -> Result<MshValue, String> {
    use MshValue::*;
    Ok(match pages {
        [] => Unit,
        [v] => v.clone(),
        [Bytes(_), ..] => {
            let mut bytes = Vec::new();
            for page in pages { bytes.extend_from_slice(page.bytes()?); }
            Bytes(bytes.into())
        }
        [Table(first), ..] => {
            let mut table = TableBatch { columns: first.columns.clone(), rows: Vec::new() };
            for page in pages {
                let Table(t) = page else { return Err("mixed table and scalar output".into()) };
                if t.columns != table.columns { return Err("schema changed between pages".into()); }
                table.rows.extend_from_slice(&t.rows);
            }
            Table(Arc::new(table))
        }
        _ => List(pages.into()),
    })
}

#[derive(Default)]
pub struct BlockStore {
    pub(crate) blocks: BTreeMap<u64, Arc<Block>>,
}

impl BlockStore {
    pub fn get(&self, serial: u64) -> Option<&Arc<Block>> { self.blocks.get(&serial) }
    pub fn serials(&self) -> impl Iterator<Item = u64> + '_ { self.blocks.keys().copied() }

    /// A view pinning a result keeps its Arc. IDs are never reused.
    pub fn release(&mut self, serial: u64) -> Option<Arc<Block>> { self.blocks.remove(&serial) }
}

#[derive(Clone, Debug)]
pub struct HistoryEntry {
    pub id: BlockId,
    pub source: String,
    pub resolved: Vec<BlockId>,
}

pub(crate) fn sensitive(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    ["secret", "token", "authorization", "password", "passwd", "api_key", "api-key",
        "apikey", "credential", "bearer", "private_key", "vault_fs", "cookie", "access_key"]
        .iter().any(|needle| lower.contains(needle))
        || lower.split("://").skip(1).any(|s| s.split('/').next().is_some_and(|host| host.contains('@')))
}

pub(crate) fn redacted(s: &str) -> String {
    if sensitive(s) { "[redacted]".to_string() } else { s.to_owned() }
}
