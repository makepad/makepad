//! P2 acceptance for the storage layer: rows written by this engine are read
//! back by the `sqlite3` CLI, `PRAGMA integrity_check` says `ok`, and our own
//! checker agrees — through splits, overflow chains, deletes and freelist
//! reuse.

mod common;

use common::*;
use makepad_sqlite::btree_write::BtreeWriter;
use makepad_sqlite::value::encode_record;
use makepad_sqlite::{Database, Pager, Value};
use std::path::Path;
use std::time::Duration;

fn root_of(path: &Path, table: &str) -> u32 {
    let db = Database::open(path).expect("open");
    db.schema().table(table).expect("table").root_page
}

fn index_root(path: &Path, table: &str, index: &str) -> u32 {
    let db = Database::open(path).expect("open");
    db.schema()
        .table(table)
        .expect("table")
        .indexes
        .iter()
        .find(|i| i.name == index)
        .unwrap_or_else(|| panic!("index {index}"))
        .root_page
}

fn check_with_cli(path: &Path) {
    // Keep a copy of any file the CLI rejects, so the failure can be inspected.
    let out = std::process::Command::new("sqlite3")
        .arg(path)
        .arg("PRAGMA integrity_check;")
        .output()
        .expect("sqlite3");
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if text != "ok" {
        let keep = std::env::temp_dir().join("makepad-sqlite-failed.db");
        let _ = std::fs::copy(path, &keep);
        panic!("sqlite3 integrity_check said {text:?} {err:?}; copy at {keep:?}");
    }
}

fn check_ourselves(path: &Path) {
    let mut db = Database::open(path).expect("reopen");
    let (pager, schema) = db.parts();
    let report = makepad_sqlite::integrity::check(pager, schema, true).expect("check");
    assert!(
        report.ok(),
        "our integrity check found problems:\n{}",
        report.problems.join("\n")
    );
}

#[test]
fn insert_split_and_read_back_with_sqlite() {
    if !have_sqlite3() {
        return;
    }
    let scratch = Scratch::new("write-insert");
    for page_size in [512u32, 4096] {
        let path = build_db(
            &scratch.dir,
            &format!("w{page_size}.db"),
            &format!(
                "PRAGMA page_size={page_size};\nCREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, blob BLOB);\n"
            ),
        );
        let root = root_of(&path, "t");
        let mut pager = Pager::open_rw(&path, Duration::from_secs(5)).expect("open rw");
        pager.begin_write(true).expect("begin");
        {
            let mut w = BtreeWriter::new(&mut pager);
            for i in 1..=1000i64 {
                let big = if i % 50 == 0 { 9000 } else { (i % 30) as usize };
                let payload = encode_record(&[
                    Value::Null, // INTEGER PRIMARY KEY is the rowid
                    Value::Text(format!("name-{i}")),
                    Value::Blob(vec![(i % 251) as u8; big]),
                ]);
                w.insert_table(root, i, &payload).expect("insert");
            }
        }
        pager.commit().expect("commit");
        drop(pager);

        check_with_cli(&path);
        check_ourselves(&path);
        let count = sqlite3(&path, ".mode list\nSELECT COUNT(*) FROM t;\n");
        assert_eq!(count.trim(), "1000", "page size {page_size}");
        let sample = sqlite3(
            &path,
            ".mode list\nSELECT id, name, length(blob) FROM t WHERE id IN (1, 50, 999, 1000) ORDER BY id;\n",
        );
        assert_eq!(
            sample.trim().lines().collect::<Vec<_>>(),
            vec!["1|name-1|1", "50|name-50|9000", "999|name-999|9", "1000|name-1000|9000"],
            "page size {page_size}"
        );
        // Our own reader agrees with the CLI, row for row.
        let mut db = Database::open(&path).unwrap();
        let ours = db
            .query("SELECT id, name, length(blob) FROM t ORDER BY id", &[])
            .unwrap();
        assert_eq!(ours.rows.len(), 1000);
        assert_eq!(ours.rows[499][0].as_integer(), Some(500));
    }
}

#[test]
fn delete_frees_pages_and_the_freelist_is_reused() {
    if !have_sqlite3() {
        return;
    }
    let scratch = Scratch::new("write-delete");
    let path = build_db(
        &scratch.dir,
        "d.db",
        "PRAGMA page_size=512;\nCREATE TABLE t(id INTEGER PRIMARY KEY, v BLOB);\n",
    );
    let root = root_of(&path, "t");

    let mut pager = Pager::open_rw(&path, Duration::from_secs(5)).unwrap();
    pager.begin_write(true).unwrap();
    {
        let mut w = BtreeWriter::new(&mut pager);
        for i in 1..=400i64 {
            let payload = encode_record(&[Value::Null, Value::Blob(vec![7u8; 300])]);
            w.insert_table(root, i, &payload).unwrap();
        }
    }
    pager.commit().unwrap();
    drop(pager);
    check_with_cli(&path);
    let pages_before = std::fs::metadata(&path).unwrap().len();

    // Delete most rows: pages go on the freelist.
    let mut pager = Pager::open_rw(&path, Duration::from_secs(5)).unwrap();
    pager.begin_write(true).unwrap();
    {
        let mut w = BtreeWriter::new(&mut pager);
        for i in 1..=350i64 {
            assert!(w.delete_table(root, i).unwrap(), "row {i} should exist");
        }
        assert!(!w.delete_table(root, 9999).unwrap());
    }
    pager.commit().unwrap();
    drop(pager);
    check_with_cli(&path);
    check_ourselves(&path);
    assert_eq!(
        sqlite3(&path, ".mode list\nSELECT COUNT(*) FROM t;\n").trim(),
        "50"
    );
    let free = sqlite3(&path, ".mode list\nPRAGMA freelist_count;\n");
    assert!(
        free.trim().parse::<i64>().unwrap_or(0) > 0,
        "deleting 350 rows freed no pages"
    );

    // Re-inserting reuses those pages instead of growing the file.
    let mut pager = Pager::open_rw(&path, Duration::from_secs(5)).unwrap();
    pager.begin_write(true).unwrap();
    {
        let mut w = BtreeWriter::new(&mut pager);
        for i in 1..=300i64 {
            let payload = encode_record(&[Value::Null, Value::Blob(vec![9u8; 300])]);
            w.insert_table(root, i, &payload).unwrap();
        }
    }
    pager.commit().unwrap();
    drop(pager);
    check_with_cli(&path);
    check_ourselves(&path);
    assert_eq!(
        sqlite3(&path, ".mode list\nSELECT COUNT(*) FROM t;\n").trim(),
        "350"
    );
    let pages_after = std::fs::metadata(&path).unwrap().len();
    assert!(
        pages_after <= pages_before + 8192,
        "file grew from {pages_before} to {pages_after} instead of reusing the freelist"
    );
}

#[test]
fn index_inserts_and_deletes_stay_ordered() {
    if !have_sqlite3() {
        return;
    }
    let scratch = Scratch::new("write-index");
    let path = build_db(
        &scratch.dir,
        "i.db",
        "PRAGMA page_size=512;\nCREATE TABLE t(id INTEGER PRIMARY KEY, k TEXT);\nCREATE INDEX t_by_k ON t(k);\n",
    );
    let root = root_of(&path, "t");
    let idx = index_root(&path, "t", "t_by_k");

    let mut pager = Pager::open_rw(&path, Duration::from_secs(5)).unwrap();
    pager.begin_write(true).unwrap();
    {
        let mut w = BtreeWriter::new(&mut pager);
        for i in 1..=500i64 {
            let key = format!("key-{:04}", (i * 7919) % 500);
            let payload = encode_record(&[Value::Null, Value::Text(key.clone())]);
            w.insert_table(root, i, &payload).unwrap();
            let entry = encode_record(&[Value::Text(key), Value::Integer(i)]);
            w.insert_index(idx, &entry, &[makepad_sqlite::Collation::Binary])
                .unwrap();
        }
    }
    pager.commit().unwrap();
    drop(pager);
    check_with_cli(&path);
    check_ourselves(&path);

    // The CLI can use the index we built.
    let via_index = sqlite3(
        &path,
        ".mode list\nSELECT COUNT(*) FROM t WHERE k = 'key-0100';\n",
    );
    assert_eq!(via_index.trim(), "1");
    let ordered = sqlite3(&path, ".mode list\nSELECT k FROM t ORDER BY k LIMIT 3;\n");
    assert_eq!(
        ordered.trim().lines().collect::<Vec<_>>(),
        vec!["key-0000", "key-0001", "key-0002"]
    );

    // Delete half of the index entries and check both engines again.
    let mut pager = Pager::open_rw(&path, Duration::from_secs(5)).unwrap();
    pager.begin_write(true).unwrap();
    {
        let mut w = BtreeWriter::new(&mut pager);
        for i in 1..=250i64 {
            let key = format!("key-{:04}", (i * 7919) % 500);
            let entry = encode_record(&[Value::Text(key), Value::Integer(i)]);
            assert!(
                w.delete_index(idx, &entry, &[makepad_sqlite::Collation::Binary])
                    .unwrap(),
                "index entry {i} should exist"
            );
            assert!(w.delete_table(root, i).unwrap());
        }
    }
    pager.commit().unwrap();
    drop(pager);
    check_with_cli(&path);
    check_ourselves(&path);
    assert_eq!(
        sqlite3(&path, ".mode list\nSELECT COUNT(*) FROM t;\n").trim(),
        "250"
    );
}

#[test]
fn rollback_undoes_everything() {
    if !have_sqlite3() {
        return;
    }
    let scratch = Scratch::new("write-rollback");
    let path = build_db(
        &scratch.dir,
        "r.db",
        "PRAGMA page_size=512;\nCREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);\nINSERT INTO t VALUES (1,'one'),(2,'two');\n",
    );
    let root = root_of(&path, "t");
    let before = std::fs::read(&path).unwrap();

    let mut pager = Pager::open_rw(&path, Duration::from_secs(5)).unwrap();
    pager.begin_write(true).unwrap();
    {
        let mut w = BtreeWriter::new(&mut pager);
        for i in 3..=200i64 {
            let payload = encode_record(&[Value::Null, Value::Text(format!("v{i}"))]);
            w.insert_table(root, i, &payload).unwrap();
        }
    }
    pager.rollback().unwrap();
    drop(pager);

    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "rollback left the file changed"
    );
    check_with_cli(&path);
    assert_eq!(
        sqlite3(&path, ".mode list\nSELECT COUNT(*) FROM t;\n").trim(),
        "2"
    );
}

#[test]
fn tiny_insert_is_well_formed() {
    if !have_sqlite3() {
        return;
    }
    let scratch = Scratch::new("write-tiny");
    let path = build_db(
        &scratch.dir,
        "tiny.db",
        "PRAGMA page_size=4096;\nCREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);\n",
    );
    let root = root_of(&path, "t");
    let mut pager = Pager::open_rw(&path, Duration::from_secs(5)).unwrap();
    pager.begin_write(true).unwrap();
    {
        let mut w = BtreeWriter::new(&mut pager);
        for i in 1..=3i64 {
            let payload = encode_record(&[Value::Null, Value::Text(format!("v{i}"))]);
            w.insert_table(root, i, &payload).unwrap();
        }
    }
    pager.commit().unwrap();
    drop(pager);
    check_ourselves(&path);
    check_with_cli(&path);
    assert_eq!(
        sqlite3(&path, ".mode list\nSELECT id, v FROM t ORDER BY id;\n")
            .trim()
            .lines()
            .collect::<Vec<_>>(),
        vec!["1|v1", "2|v2", "3|v3"]
    );
}

#[test]
fn growing_insert_stays_well_formed() {
    if !have_sqlite3() {
        return;
    }
    let scratch = Scratch::new("write-grow");
    let path = build_db(
        &scratch.dir,
        "g.db",
        "PRAGMA page_size=512;\nCREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);\n",
    );
    let root = root_of(&path, "t");
    let mut next = 1i64;
    for batch in 0..20 {
        let mut pager = Pager::open_rw(&path, Duration::from_secs(5)).unwrap();
        pager.begin_write(true).unwrap();
        {
            let mut w = BtreeWriter::new(&mut pager);
            for _ in 0..10 {
                let payload = encode_record(&[Value::Null, Value::Text(format!("value-{next}"))]);
                w.insert_table(root, next, &payload).unwrap();
                next += 1;
            }
        }
        pager.commit().unwrap();
        drop(pager);
        let mut db = Database::open(&path).unwrap();
        let (pager, schema) = db.parts();
        let report = makepad_sqlite::integrity::check(pager, schema, true).unwrap();
        assert!(
            report.ok(),
            "after batch {batch} ({} rows):\n{}",
            next - 1,
            report.problems.join("\n")
        );
        drop(db);
        let out = sqlite3(&path, "PRAGMA integrity_check;\n");
        assert_eq!(out.trim(), "ok", "sqlite3 after batch {batch}");
        let count = sqlite3(&path, ".mode list\nSELECT COUNT(*) FROM t;\n");
        assert_eq!(count.trim(), (next - 1).to_string(), "after batch {batch}");
    }
}

#[test]
fn deleting_batch_by_batch_stays_well_formed() {
    if !have_sqlite3() {
        return;
    }
    let scratch = Scratch::new("write-del-grow");
    let path = build_db(
        &scratch.dir,
        "dg.db",
        "PRAGMA page_size=512;\nCREATE TABLE t(id INTEGER PRIMARY KEY, v BLOB);\n",
    );
    let root = root_of(&path, "t");
    let mut pager = Pager::open_rw(&path, Duration::from_secs(5)).unwrap();
    pager.begin_write(true).unwrap();
    {
        let mut w = BtreeWriter::new(&mut pager);
        for i in 1..=200i64 {
            let payload = encode_record(&[Value::Null, Value::Blob(vec![3u8; 200])]);
            w.insert_table(root, i, &payload).unwrap();
        }
    }
    pager.commit().unwrap();
    drop(pager);
    check_ourselves(&path);
    check_with_cli(&path);

    for batch in 0..10 {
        let mut pager = Pager::open_rw(&path, Duration::from_secs(5)).unwrap();
        pager.begin_write(true).unwrap();
        {
            let mut w = BtreeWriter::new(&mut pager);
            for k in 0..10i64 {
                let id = batch * 10 + k + 1;
                assert!(w.delete_table(root, id).unwrap(), "row {id}");
            }
        }
        pager.commit().unwrap();
        drop(pager);
        let mut db = Database::open(&path).unwrap();
        let (p, schema) = db.parts();
        let report = makepad_sqlite::integrity::check(p, schema, true).unwrap();
        assert!(
            report.ok(),
            "after delete batch {batch}:\n{}",
            report.problems.join("\n")
        );
        drop(db);
        assert_eq!(
            sqlite3(&path, "PRAGMA integrity_check;\n").trim(),
            "ok",
            "sqlite3 after delete batch {batch}"
        );
        assert_eq!(
            sqlite3(&path, ".mode list\nSELECT COUNT(*) FROM t;\n").trim(),
            (200 - (batch + 1) * 10).to_string(),
            "after delete batch {batch}"
        );
    }
}

#[test]
fn mail_rows_and_secondary_keys_survive_splits_and_updates() {
    use makepad_sqlite::btree::{BtreePage, IndexCursor, PageType};
    use makepad_sqlite::{Connection, TextMode};

    let scratch = Scratch::new("write-mail");
    let path = scratch.path("messages.db");
    let mut db = Connection::open(&path, Duration::from_secs(5)).unwrap();
    // A real schema record in the 100-byte window between the two leaf capacities.
    db.execute(&format!("CREATE TABLE settings(v TEXT DEFAULT '{}')", "x".repeat(3950)), &[]).unwrap();
    let schema = BtreePage::load(db.pager(), 1).unwrap();
    assert_eq!(schema.page_type, PageType::TableInterior);
    assert_eq!(schema.n_cells, 0);
    db.execute_batch("CREATE TABLE mail(id INTEGER PRIMARY KEY, subject TEXT, body BLOB);
        CREATE INDEX by_subject ON mail(subject); BEGIN IMMEDIATE;").unwrap();
    const ROWS: usize = 521;
    let message = |id: usize, pass: usize| {
        let n = id + pass * 193;
        let size = match n % 17 {
            0 => 65536,
            1 => 100,
            2 => 4050,
            3 => 1900,
            4 => 2200,
            _ => 1800 + n * 79 % 2251,
        };
        let subject = format!("{pass}-{id:04}-{}", "s".repeat(match n % 7 {
            0 => 4900,
            1 | 2 => 0,
            _ => 650 + n % 250,
        }));
        vec![Value::Integer(id as i64), Value::Text(subject), Value::Blob(vec![n as u8; size])]
    };
    for pass in 0..=1 {
        let sql = if pass == 0 {
            "INSERT INTO mail VALUES (?1, ?2, ?3)"
        } else {
            "UPDATE mail SET subject=?2, body=?3 WHERE id=?1"
        };
        for i in 0..ROWS {
            let id = (i * 197) % ROWS + 1;
            assert_eq!(db.execute(sql, &message(id, pass)).unwrap(), 1);
        }
    }
    db.execute("COMMIT", &[]).unwrap();
    drop(db);
    check_ourselves(&path);
    let mut db = Database::open(&path).unwrap();
    let rows = db.query("SELECT id, subject, body FROM mail ORDER BY id", &[]).unwrap().rows;
    assert_eq!(rows.len(), ROWS);
    let mut cursor = IndexCursor::new(db.schema().table("mail").unwrap().indexes[0].root_page);
    let (pager, _) = db.parts();
    for (i, row) in rows.iter().enumerate() {
        assert_eq!(*row, message(i + 1, 1));
        let key = cursor.next(pager).unwrap().unwrap().values(pager, TextMode::Strict).unwrap();
        assert_eq!(key, [row[1].clone(), row[0].clone()]);
    }
    assert!(cursor.next(pager).unwrap().is_none());
    if have_sqlite3() {
        check_with_cli(&path);
        let ids = sqlite3(&path, "SELECT id FROM mail INDEXED BY by_subject ORDER BY subject;");
        assert_eq!(ids.lines().map(|s| s.parse::<usize>().unwrap()).collect::<Vec<_>>(),
            (1..=ROWS).collect::<Vec<_>>());
        eprintln!("sqlite3 verified the schema, all {ROWS} index entries and integrity_check");
    }
}

#[test]
fn failed_multirow_statement_undoes_splits_only_for_that_statement() {
    for mode in ["delete", "wal"] {
        let mut db = makepad_sqlite::Connection::open_memory().unwrap();
        db.execute_batch(&format!("PRAGMA journal_mode={mode};
            CREATE TABLE m(id INTEGER PRIMARY KEY, body BLOB);
            CREATE INDEX by_body ON m(body); BEGIN IMMEDIATE;")).unwrap();
        db.execute("INSERT INTO m VALUES (1, ?1), (3, ?1)", &[Value::Blob(vec![1; 1900])]).unwrap();
        let pages = db.pager().size_pages();
        assert!(db.execute("INSERT INTO m VALUES (2, ?1), (4, ?2), (1, ?1)",
            &[Value::Blob(vec![2; 2200]), Value::Blob(vec![3; 65536])]).is_err());
        assert_eq!(db.pager().size_pages(), pages);
        db.execute("COMMIT", &[]).unwrap();
        let rows = db.query("SELECT id, length(body) FROM m ORDER BY id", &[]).unwrap().rows;
        assert_eq!(rows, vec![vec![Value::Integer(1), Value::Integer(1900)],
            vec![Value::Integer(3), Value::Integer(1900)]]);
        assert_eq!(db.query("PRAGMA integrity_check", &[]).unwrap().rows[0][0].as_text(), Some("ok"));
    }
}

#[test]
fn three_way_split_grows_a_full_parent_and_deletes_preserve_depth() {
    use makepad_sqlite::btree::{table_interior_cell, BtreePage, PageType};
    let scratch = Scratch::new("write-depth");
    let path = scratch.path("depth.db");
    let mut db = makepad_sqlite::Connection::open(&path, Duration::from_secs(5)).unwrap();
    db.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY, body BLOB); BEGIN IMMEDIATE;").unwrap();
    let root = db.schema().table("t").unwrap().root_page;
    let pager = db.pager();
    let mut w = BtreeWriter::new(pager);
    let payload = encode_record(&[Value::Null, Value::Blob(vec![1; 2200])]);
    // Fill the parent with 125 one-byte and 401 two-byte rowids:
    // 125 * 7 + 401 * 8 = 4083 of 4084 bytes. Only the first leaf has a pair.
    let small = encode_record(&[Value::Null, Value::Blob(vec![1; 1900])]);
    w.insert_table(root, 1, &small).unwrap();
    w.insert_table(root, 3, &small).unwrap();
    for i in 4..=529 {
        w.insert_table(root, i, &payload).unwrap();
    }
    assert_eq!(BtreePage::load(w.pager, root).unwrap().n_cells, 526);
    w.insert_table(root, 2, &payload).unwrap();
    let top = BtreePage::load(w.pager, root).unwrap();
    let (left, high) = table_interior_cell(&top, 0).unwrap();
    assert_eq!(BtreePage::load(w.pager, left).unwrap().page_type, PageType::TableInterior);
    let mut cursor = makepad_sqlite::btree::TableCursor::new(root);
    for i in 1..=529 {
        assert_eq!(cursor.next(w.pager).unwrap().unwrap().rowid, i);
    }
    assert!(cursor.next(w.pager).unwrap().is_none());
    for i in 1..high {
        assert!(w.delete_table(root, i).unwrap());
    }
    db.execute("COMMIT", &[]).unwrap();
    drop(db);
    check_ourselves(&path);
    if have_sqlite3() {
        check_with_cli(&path);
    }
    let mut db = Database::open(&path).unwrap();
    let (pager, _) = db.parts();
    let top = BtreePage::load(pager, root).unwrap();
    let first = table_interior_cell(&top, 0).unwrap().0;
    assert_eq!(BtreePage::load(pager, first).unwrap().page_type,
        BtreePage::load(pager, top.right_child.unwrap()).unwrap().page_type);
}
