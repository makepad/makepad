use crate::ProviderId;
use std::{path::PathBuf, sync::Arc};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlockId {
    pub session: u64,
    pub serial: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RunId {
    pub block: BlockId,
    pub gen: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RowId {
    pub origin: RunId,
    pub ordinal: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PathRef {
    pub provider: ProviderId,
    pub mount_epoch: u64,
    pub path: PathBuf,
    pub display_name: String,
    pub quarantined: bool,
    pub read_only: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub id: RowId,
    pub values: Vec<MshValue>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TableBatch {
    pub columns: Vec<String>,
    pub rows: Vec<Row>,
}

impl TableBatch {
    pub fn column(&self, name: &str) -> Result<usize, String> {
        let field = name.strip_prefix('.').unwrap_or(name);
        self.columns.iter().position(|k| k == field).ok_or_else(|| format!("unknown column {field}"))
    }

    pub fn record(&self, row: &Row) -> MshValue {
        MshValue::Record(self.columns.iter().zip(&row.values)
            .map(|(k, v)| (Arc::from(k.as_str()), v.clone())).collect())
    }

    pub(crate) fn new(fields: &[&str]) -> Self {
        Self { columns: fields.iter().map(|s| s.to_string()).collect(), rows: Vec::new() }
    }

    pub(crate) fn push(&mut self, origin: RunId, values: Vec<MshValue>) {
        let ordinal = self.rows.len() as u64;
        self.rows.push(Row { id: RowId { origin, ordinal }, values });
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum MshValue {
    Unit,
    Null,
    Bool(bool),
    I64(i64),
    U64(u64),
    F64(f64),
    Text(Arc<str>),
    Bytes(Arc<[u8]>),
    Path(PathRef),
    List(Arc<[MshValue]>),
    Record(Arc<[(Arc<str>, MshValue)]>),
    Table(Arc<TableBatch>),
    Artifact(Arc<ArtifactDesc>),
}

impl MshValue {
    pub fn text(s: impl Into<Arc<str>>) -> Self {
        Self::Text(s.into())
    }

    pub fn scalar_text(&self) -> Result<String, String> {
        Ok(match self {
            Self::Text(s) => s.to_string(),
            Self::I64(i) => i.to_string(),
            Self::U64(i) => i.to_string(),
            Self::F64(f) if f.is_finite() => f.to_string(),
            Self::Bool(b) => b.to_string(),
            Self::Path(p) => p.path.to_str().ok_or("path is not UTF-8")?.to_owned(),
            _ => return Err("expected scalar text or a path".into()),
        })
    }

    pub fn field(&self, key: &str) -> Result<Self, String> {
        match self {
            Self::Record(fields) => fields.iter().find(|(k, _)| k.as_ref() == key)
                .map(|(_, v)| v.clone()).ok_or_else(|| format!("missing field {key}")),
            Self::Table(t) if t.rows.len() == 1 => t.record(&t.rows[0]).field(key),
            _ => Err(format!("expected a single record for .{key}")),
        }
    }

    pub fn bytes(&self) -> Result<&[u8], String> {
        match self {
            Self::Text(s) => Ok(s.as_bytes()),
            Self::Bytes(b) => Ok(b),
            Self::Artifact(a) => match a.as_ref() {
                ArtifactDesc::HttpResponse { body, .. } => Ok(body),
                _ => Err("expected an HTTP response".into()),
            },
            _ => Err("expected bytes or text".into()),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ChartKind { Line, Bar, Scatter, Spark }

#[derive(Clone, Debug, PartialEq)]
pub enum DiffKind { Text, Image, Binary }

#[derive(Clone, Debug, PartialEq)]
pub struct DiffHunk {
    pub offset: usize,
    pub removed: Arc<[u8]>,
    pub added: Arc<[u8]>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ArtifactDesc {
    Image { path: Option<PathRef>, width: u32, height: u32, format: &'static str, bytes: Option<Arc<[u8]>> },
    Chart { kind: ChartKind, title: Option<String>, x_col: String, y_cols: Vec<String>, batch: Arc<TableBatch> },
    Diff { kind: DiffKind, left_label: String, right_label: String, hunks: Arc<[DiffHunk]> },
    PreviewRequest { path: PathRef },
    HttpResponse { status: u16, headers: Vec<(String, String)>, content_type: String, body: Arc<[u8]> },
    PtySession { stream_id: u32, label: String, cwd: String },
}
