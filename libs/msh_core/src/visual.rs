//! Immutable descriptors for renderers. Pixel decoding belongs to the viewer.

use crate::{ArtifactDesc, ChartKind, DiffHunk, DiffKind, MshValue, PathRef, TableBatch};
use makepad_image_decode::{detect_image_format, image_size_by_data, Limits};
use std::path::Path;
use std::sync::Arc;

fn metadata(bytes: &[u8]) -> Result<(&'static str, u32, u32), String> {
    let format = detect_image_format(bytes).ok_or("unsupported image format")?;
    if bytes.len() > Limits::DEFAULT.max_decoded_bytes {
        return Err("encoded image exceeds the decoder byte limit".into());
    }
    let (width, height) = image_size_by_data(bytes, Path::new("")).map_err(|e| e.to_string())?;
    // The decoder checks both sides against MAX_IMAGE_DIMENSION.
    Ok((format, width as u32, height as u32))
}

/// Build an immutable preview on the session worker, including for a
/// provider whose image has no path on the client's filesystem.
pub fn image(path: Option<PathRef>, bytes: Arc<[u8]>) -> Result<MshValue, String> {
    let (format, width, height) = metadata(&bytes)?;
    Ok(MshValue::Artifact(Arc::new(ArtifactDesc::Image {
        path, width, height, format, bytes: Some(bytes),
    })))
}

/// A single series uses row order (empty x_col). Null samples are gaps.
pub(crate) fn chart(kind: ChartKind, fields: &[String], batch: Arc<TableBatch>) -> Result<MshValue, String> {
    if fields.is_empty() {
        return Err("expected at least one numeric series".into());
    }
    let mut x_col = String::new();
    let mut y_cols = Vec::new();
    for (i, field) in fields.iter().enumerate() {
        let column = batch.column(field)?;
        let is_x = i == 0 && fields.len() > 1;
        let categorical = is_x && matches!(kind, ChartKind::Bar | ChartKind::Line);
        for row in &batch.rows {
            match row.values.get(column) {
                Some(MshValue::I64(_) | MshValue::U64(_) | MshValue::Null) => {}
                Some(MshValue::F64(v)) if v.is_finite() => {}
                Some(MshValue::Text(_) | MshValue::Path(_)) if categorical => {}
                _ => return Err(format!("expected a finite number in {field} at row {}", row.id.ordinal)),
            }
        }
        let name = batch.columns[column].clone();
        if is_x { x_col = name; } else { y_cols.push(name); }
    }
    Ok(MshValue::Artifact(Arc::new(ArtifactDesc::Chart {
        kind, title: None, x_col, y_cols, batch,
    })))
}

/// Hunk offsets always refer to the unmodified left input. A complete image
/// pair stays encoded so the viewer can compare the oriented pixels.
pub(crate) fn diff(left: &PathRef, right: &PathRef, a: Arc<[u8]>, b: Arc<[u8]>) -> Result<MshValue, String> {
    let text = |bytes: &[u8]| !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok();
    let kind = if metadata(&a).is_ok() && metadata(&b).is_ok() {
        DiffKind::Image
    } else if text(&a) && text(&b) {
        DiffKind::Text
    } else {
        DiffKind::Binary
    };
    let mut hunks = Vec::new();
    if a != b {
        match kind {
            DiffKind::Image => hunks.push(DiffHunk { offset: 0, removed: a, added: b }),
            DiffKind::Binary => {
                let offset = a.iter().zip(b.iter()).take_while(|(l, r)| l == r).count();
                let suffix = a.iter().skip(offset).rev().zip(b.iter().skip(offset).rev())
                    .take_while(|(l, r)| l == r).count();
                hunks.push(DiffHunk {
                    offset,
                    removed: Arc::from(a.get(offset..a.len() - suffix).ok_or("invalid binary range")?),
                    added: Arc::from(b.get(offset..b.len() - suffix).ok_or("invalid binary range")?),
                });
            }
            DiffKind::Text => {
                // Align the shared suffix around insertions and deletions. Split
                // the remaining region on equal lines, preserving CRLF and EOF.
                let newline = |b: &u8| *b == b'\n';
                let suffix: usize = a.split_inclusive(newline).rev().zip(b.split_inclusive(newline).rev())
                    .take_while(|(l, r)| l == r).map(|(line, _)| line.len()).sum();
                let a = a.get(..a.len() - suffix).ok_or("invalid left diff range")?;
                let b = b.get(..b.len() - suffix).ok_or("invalid right diff range")?;
                let mut emit = |(start_a, start_b): (usize, usize), end_a, end_b| -> Result<(), String> {
                    if start_a != end_a || start_b != end_b {
                        hunks.push(DiffHunk {
                            offset: start_a,
                            removed: Arc::from(a.get(start_a..end_a).ok_or("invalid left diff range")?),
                            added: Arc::from(b.get(start_b..end_b).ok_or("invalid right diff range")?),
                        });
                    }
                    Ok(())
                };
                let mut start = (0, 0);
                let (mut pos_a, mut pos_b) = (0, 0);
                for (l, r) in a.split_inclusive(newline).zip(b.split_inclusive(newline)) {
                    if l == r {
                        emit(start, pos_a, pos_b)?;
                        start = (pos_a + l.len(), pos_b + r.len());
                    }
                    pos_a += l.len();
                    pos_b += r.len();
                }
                emit(start, a.len(), b.len())?;
            }
        }
    }
    Ok(MshValue::Artifact(Arc::new(ArtifactDesc::Diff {
        kind, left_label: left.display_name.clone(), right_label: right.display_name.clone(),
        hunks: hunks.into(),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BlockId, FsProvider, MockFsProvider, RunId};

    const PIXEL: &[u8] = b"qoif\0\0\0\x01\0\0\0\x01\x03\0\xfe\xff\0\0\0\0\0\0\0\0\0\x01";

    #[test]
    fn image_metadata_retains_provider_and_encoded_snapshot() {
        let path = MockFsProvider::new().path_ref(Path::new("/sample")).unwrap();
        let data = Arc::from(PIXEL);
        let MshValue::Artifact(art) = image(Some(path.clone()), Arc::clone(&data)).unwrap() else { panic!() };
        let ArtifactDesc::Image { path: origin, width, height, format, bytes } = art.as_ref() else { panic!() };
        assert_eq!(origin.as_ref(), Some(&path));
        assert_eq!((*width, *height, *format), (1, 1, "qoi"));
        assert!(Arc::ptr_eq(bytes.as_ref().unwrap(), &data));
        assert!(image(None, b"not an image".as_slice().into()).is_err());
        assert!(image(None, b"qoif\xff\xff\xff\xff\0\0\0\x01\x03\0".as_slice().into()).is_err());
    }

    #[test]
    fn chart_checks_columns_and_shares_rows() {
        let mut table = TableBatch::new(&["name", "size"]);
        let run = RunId { block: BlockId { session: 1, serial: 2 }, gen: 1 };
        table.push(run, vec![MshValue::text("a"), MshValue::U64(7)]);
        table.push(run, vec![MshValue::text("b"), MshValue::Null]);
        let table = Arc::new(table);
        let fields = [".name".into(), ".size".into()];
        let MshValue::Artifact(art) = chart(ChartKind::Bar, &fields, table.clone()).unwrap() else { panic!() };
        let ArtifactDesc::Chart { x_col, y_cols, batch, .. } = art.as_ref() else { panic!() };
        assert_eq!(x_col, "name");
        assert_eq!(y_cols.as_slice(), ["size"]);
        assert!(Arc::ptr_eq(batch, &table));
        let MshValue::Artifact(art) = chart(ChartKind::Spark, &fields[1..], table.clone()).unwrap() else { panic!() };
        assert!(matches!(art.as_ref(), ArtifactDesc::Chart { x_col, .. } if x_col.is_empty()));
        assert!(chart(ChartKind::Scatter, &fields, table.clone()).is_err());
        assert!(chart(ChartKind::Line, &fields[..1], table.clone()).is_err());
        assert!(chart(ChartKind::Line, &[".missing".into()], table).is_err());
    }

    #[test]
    fn diff_offsets_reconstruct_right_bytes_after_multiple_edits() {
        let fs = MockFsProvider::new();
        let left = fs.path_ref(Path::new("/left")).unwrap();
        let right = fs.path_ref(Path::new("/right")).unwrap();
        let mut other = PIXEL.to_vec();
        other[15] = 0;
        for (before, after, expected, count) in [
            (b"a\r\nold\nkeep\nold\nend".as_slice(), b"a\r\nlonger\nkeep\nz\nend".as_slice(), DiffKind::Text, 2),
            (b"a\nb", b"a\nx\nb", DiffKind::Text, 1),
            (b"a\n", b"a", DiffKind::Text, 1),
            (b"\x00\x01\xff", b"\x00\x02\x03\xff", DiffKind::Binary, 1),
            (PIXEL, PIXEL, DiffKind::Image, 0),
            (PIXEL, other.as_slice(), DiffKind::Image, 1),
        ] {
            let MshValue::Artifact(art) = diff(&left, &right, before.into(), after.into()).unwrap() else { panic!() };
            let ArtifactDesc::Diff { kind, hunks, .. } = art.as_ref() else { panic!() };
            assert_eq!(kind, &expected);
            assert_eq!(hunks.len(), count);
            let mut rebuilt = before.to_vec();
            for hunk in hunks.iter().rev() {
                let range = hunk.offset..hunk.offset + hunk.removed.len();
                assert_eq!(&rebuilt[range.clone()], hunk.removed.as_ref());
                rebuilt.splice(range, hunk.added.iter().copied());
            }
            assert_eq!(rebuilt, after);
        }
    }
}
