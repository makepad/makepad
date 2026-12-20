//! The overlay fetch against a small upload-pack server over loopback HTTP, without the resident JIT.
#![cfg(not(feature = "relax"))]
#[path = "../src/git_sync.rs"]
mod git_sync;

use git_sync::*;
use makepad_git::object::ObjectKind;
use makepad_git::oid::{hash_object, ObjectId};
use makepad_git::pack::{build_pack_and_index, PackBuildOptions, PackInputObject};
use makepad_os_core::store::{git_pack_extent_layout, GitPackExtentHeader, GIT_PACK_HEADER_LEN, STORE_EXTENT_ID_GIT_PACK};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

/// A commit of one file `name`, and its objects: commit, tree, blob.
struct Commit { oid: ObjectId, tree: ObjectId, objects: Vec<PackInputObject> }

fn commit(parent: Option<ObjectId>, name: &str, text: &str) -> Commit {
    let object = |kind: ObjectKind, data: Vec<u8>| (hash_object(kind.as_str(), &data), PackInputObject { kind, data, path_hint: None });
    let (blob_oid, blob) = object(ObjectKind::Blob, text.as_bytes().to_vec());
    let mut entry = format!("100644 {name}\0").into_bytes();
    entry.extend_from_slice(blob_oid.as_bytes());
    let (tree, tree_object) = object(ObjectKind::Tree, entry);
    let parent = parent.map_or(String::new(), |p| format!("parent {}\n", p.to_hex()));
    let who = "A <a@example.com> 0 +0000";
    let (oid, object) = object(ObjectKind::Commit, format!("tree {}\n{parent}author {who}\ncommitter {who}\n\n{text}\n", tree.to_hex()).into_bytes());
    Commit { oid, tree, objects: vec![object, tree_object, blob] }
}

/// The store in memory; an extent's id is its address too.
#[derive(Default)]
struct Store { kv: HashMap<Vec<u8>, Vec<u8>>, extents: HashMap<u64, (Vec<u8>, u64)>, reloads: usize }

impl GitSyncStore for Store {
    fn kv_get(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>, String> { Ok(self.kv.get(key).cloned()) }
    fn kv_put(&mut self, key: &[u8], value: &[u8]) -> Result<(), String> { self.kv.insert(key.into(), value.into()); Ok(()) }
    fn extent_find(&mut self, id: u64) -> Result<Option<(u64, u64, u64)>, String> { Ok(self.extents.get(&id).map(|(_, len)| (id, 0, *len))) }
    fn extent_read(&mut self, at: u64, off: u64, len: usize) -> Result<Vec<u8>, String> {
        self.extents[&at].0.get(off as usize..off as usize + len).map(<[u8]>::to_vec).ok_or("read past the extent".into())
    }
    fn extent_write_new(&mut self, id: u64, image: &[u8], len: u64) -> Result<u64, String> { self.extents.insert(id, (image.into(), len)); Ok(id) }
    fn extent_free(&mut self, id: u64) -> Result<(), String> { self.extents.remove(&id); Ok(()) }
    fn reload_mount(&mut self) -> Result<Vec<String>, String> { self.reloads += 1; Ok(vec!["main.rs".into()]) }
}

impl Store {
    fn with_base(base: &Commit) -> Store {
        let built = build_pack_and_index(&base.objects, PackBuildOptions::default()).unwrap();
        let (pack_at, idx_at, len) = git_pack_extent_layout(built.pack.len() as u64, built.idx.len() as u64).unwrap();
        let header = GitPackExtentHeader::new(*base.oid.as_bytes(), *base.tree.as_bytes(), 0, built.pack.len() as u64, built.idx.len() as u64, "refs/heads/main").unwrap();
        let mut image = vec![0; len as usize];
        header.encode(&mut image[..GIT_PACK_HEADER_LEN]).unwrap();
        image[pack_at as usize..][..built.pack.len()].copy_from_slice(&built.pack);
        image[idx_at as usize..][..built.idx.len()].copy_from_slice(&built.idx);
        let mut store = Store::default();
        store.extents.insert(STORE_EXTENT_ID_GIT_PACK, (image, len));
        store
    }

    fn shallow(&self) -> Vec<String> { String::from_utf8(self.kv[GIT_SHALLOW_KEY].clone()).unwrap().lines().map(String::from).collect() }
}

fn line(text: &str) -> Vec<u8> { format!("{:04x}{text}", text.len() + 4).into_bytes() }

/// Serves one fetch of `tip` as a server does that is asked for one commit: its boundary, then its
/// objects alone. The request's lines.
fn fetch(store: &mut Store, tip: &Commit) -> (GitSyncOutcome, Vec<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = GitSyncConfig::new(format!("http://{}/repo", listener.local_addr().unwrap()), "main");
    let caps = "shallow thin-pack ofs-delta no-progress";
    let refs = [line("# service=git-upload-pack\n"), b"0000".to_vec(), line(&format!("{} refs/heads/main\0{caps}\n", tip.oid.to_hex())), b"0000".to_vec()].concat();
    let pack = build_pack_and_index(&tip.objects, PackBuildOptions::default()).unwrap().pack;
    let answer = [line(&format!("shallow {}\n", tip.oid.to_hex())), b"0000".to_vec(), line("NAK\n"), pack].concat();
    let server = std::thread::spawn(move || {
        let mut asked = Vec::new();
        for body in [refs, answer] {
            let mut stream = listener.accept().unwrap().0;
            let (mut request, mut chunk) = (Vec::new(), [0; 4096]);
            let head = loop {
                let n = stream.read(&mut chunk).unwrap();
                assert_ne!(n, 0);
                request.extend_from_slice(&chunk[..n]);
                let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
                let len: usize = std::str::from_utf8(&request[..end]).unwrap().lines().find_map(|l| l.strip_prefix("Content-Length: ")).unwrap().parse().unwrap();
                if request.len() >= end + 4 + len { break end + 4; }
            };
            asked = request.split_off(head);
            write!(stream, "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n", body.len()).unwrap();
            stream.write_all(&body).unwrap();
            stream.write_all(b"\r\n0\r\n\r\n").unwrap();
        }
        asked
    });
    let outcome = fetch_and_apply_overlay(store, &mut PlainHttpTransport { timeout: Duration::from_secs(10) }, &cfg).unwrap();
    let (asked, mut lines) = (server.join().unwrap(), Vec::new());
    let mut rest = &asked[..];
    while rest.len() >= 4 {
        let len = usize::from_str_radix(std::str::from_utf8(&rest[..4]).unwrap(), 16).unwrap().max(4);
        lines.push(String::from_utf8(rest[4..len].to_vec()).unwrap().trim_end().to_string());
        rest = &rest[len..];
    }
    (outcome, lines)
}

/// Each update asks for the tip alone, however many commits are between, and names every commit it
/// holds without its parents: the server takes none of their history for held.
#[test]
fn an_update_fetches_one_commit_and_keeps_its_boundaries() {
    let base = commit(None, "main.rs", "base");
    let (skipped, second) = { let a = commit(Some(base.oid), "main.rs", "a"); let b = commit(Some(a.oid), "main.rs", "b"); (a, b) };
    let third = commit(Some(second.oid), "main.rs", "c");
    let mut store = Store::with_base(&base);
    let asks = |lines: &[String], word: &str| -> Vec<String> { lines.iter().filter_map(|l| l.strip_prefix(word)).map(String::from).collect() };

    let (outcome, lines) = fetch(&mut store, &second);
    assert_eq!((outcome.old_head, outcome.new_head, outcome.up_to_date, outcome.changed_paths), (base.oid, second.oid, false, vec!["main.rs".to_string()]));
    assert_eq!(asks(&lines, "deepen "), ["1"]);
    assert_eq!(asks(&lines, "shallow "), [base.oid.to_hex()]);
    assert_eq!(asks(&lines, "have "), [base.oid.to_hex()]);
    assert_eq!(store.shallow(), [base.oid.to_hex(), second.oid.to_hex()]);
    assert!(!store.shallow().contains(&skipped.oid.to_hex()));

    let (outcome, lines) = fetch(&mut store, &third);
    assert_eq!((outcome.old_head, outcome.new_head, store.reloads), (second.oid, third.oid, 2));
    assert_eq!(asks(&lines, "deepen "), ["1"]);
    assert_eq!(asks(&lines, "shallow "), [base.oid.to_hex(), second.oid.to_hex()]);
    assert_eq!(asks(&lines, "have "), [second.oid.to_hex()]);
    // (the next update names the base's and this head's: no other is offered)
    assert_eq!(store.shallow(), [base.oid, second.oid, third.oid].map(|oid| oid.to_hex()));

    // the overlays made one, and every object of both is still found
    let cfg = GitSyncConfig { gc_max_overlays: 1, ..GitSyncConfig::new("", "main") };
    assert!(compact_overlays_if_needed(&mut store, &cfg).unwrap());
    assert_eq!(store.extents.len(), 2);
}
