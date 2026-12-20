#![forbid(unsafe_code)]

use relax_front::{codedb_front::*, parser, program::{DefId, DefKind, Sym}, sha256};
use std::sync::{Arc, Barrier, atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst}};

const SOURCE: &[u8] = b"fn first() {}";
const ROOT: [u8; 32] = [1; 32];

fn revision(root: [u8; 32], instance: u32, bytes: &[u8]) -> FileRevision {
    FileRevision { root, instance, source_sha256: sha256::sha256(bytes) }
}

fn parse(scope: &LoadScope<'_>, bytes: Vec<u8>) -> Result<parser::ParsedFile, ReadError> {
    scope.check()?;
    parser::parse_owned(&Arc::new(relax_front::Session::default()), bytes, 2021)
        .map_err(|(offset, message)| ReadError::Parse { offset, message })
}

struct Reader(Arc<dyn ScopedFileHandle>);

impl FrontCodeDbReader for Reader {
    fn generation(&self) -> [u8; 32] { self.0.revision().root }

    fn definition(&self, id: DefId) -> Result<Option<FrontDefinition>, ReadError> {
        Ok((id == DefId::body_local(DefId(17), 3)).then(|| FrontDefinition {
            id, kind: DefKind::Closure, name: 7, parent: Some(DefId(17)), file: self.0.revision(),
            scope: 4, krate: 6, sub: 0, is_pub: false,
        }))
    }

    fn symbol(&self, name: Sym) -> Result<Arc<str>, ReadError> {
        if name == 7 { Ok("closure".into()) } else { Err(ReadError::InvalidMetadata) }
    }

    fn module(&self, id: u32) -> Result<Option<Arc<FrontModule>>, ReadError> {
        Ok((id == 4).then(|| Arc::new(FrontModule {
            def: DefId(2), normal: 4, lexical_parent: None, parent_mod: None,
            bindings: Box::new([Binding { namespace: Namespace::Value, name: 5, target: DefId(17),
                visibility: Some(4), import_flags: 0 }]),
            globs: Box::new([]), anon_traits: Box::new([]),
        })))
    }

    fn file(&self, instance: u32) -> Result<Arc<dyn ScopedFileHandle>, ReadError> {
        if instance == self.0.revision().instance { Ok(self.0.clone()) } else { Err(ReadError::InvalidMetadata) }
    }
}

#[test]
fn metadata_and_file_outlive_the_reader_and_eviction() {
    let rev = revision(ROOT, 8, SOURCE);
    let reader: Box<dyn FrontCodeDbReader> = Box::new(Reader(scoped_file(rev, |_| Ok(SOURCE.to_vec()), parse)));
    let cancel = AtomicBool::new(false);
    let scope = LoadScope::new(reader.generation(), &cancel);
    let def = reader.definition(DefId::body_local(DefId(17), 3)).unwrap().unwrap();
    let module = reader.module(def.scope).unwrap().unwrap();
    let name = reader.symbol(def.name).unwrap();
    let handle = reader.file(def.file.instance).unwrap();
    drop(reader);
    handle.with_view(&scope, &mut |view| {
        handle.evict();
        assert_eq!(view.revision(), rev);
        assert_eq!(&view.parsed().src[..], SOURCE);
        handle.with_view(&scope, &mut |other| {
            assert!(!std::ptr::eq(view.parsed(), other.parsed()));
            assert_eq!(view.revision(), other.revision());
            Ok(())
        })
    }).unwrap();
    assert_eq!(module.bindings[0].target, def.parent.unwrap());
    assert_eq!(&*name, "closure");
}

#[test]
fn source_edits_require_a_distinct_generation_even_for_the_same_instance() {
    let saved = b"fn second() {}";
    let old = revision(ROOT, 3, SOURCE);
    let new = revision([2; 32], 3, saved);
    let cancel = AtomicBool::new(false);
    let s = LoadScope::new(old.root, &cancel);
    let next = LoadScope::new(new.root, &cancel);
    let before = scoped_file(old, |_| Ok(SOURCE.to_vec()), parse);
    let after = scoped_file(new, move |_| Ok(saved.to_vec()), parse);
    before.with_view(&s, &mut |running| {
        after.with_view(&next, &mut |pending| {
            assert_eq!(&pending.parsed().src[..], saved);
            assert_eq!(&running.parsed().src[..], SOURCE);
            Ok(())
        })
    }).unwrap();
    assert_eq!(after.with_view(&s, &mut |_| unreachable!()), Err(ReadError::RevisionUnavailable(new)));
    assert_eq!(before.with_view(&next, &mut |_| unreachable!()), Err(ReadError::RevisionUnavailable(old)));
    let overwritten = scoped_file(old, move |_| Ok(saved.to_vec()), |_, _| unreachable!());
    assert_eq!(overwritten.with_view(&s, &mut |_| unreachable!()), Err(ReadError::RevisionUnavailable(old)));
}

#[test]
fn cancellation_and_parse_failures_leave_the_handle_reloadable() {
    let cancelled = Arc::new(AtomicBool::new(true));
    let scope = LoadScope::new(ROOT, &cancelled);
    let calls = Arc::new(AtomicUsize::new(0));
    let attempts = calls.clone();
    let token = cancelled.clone();
    let handle = scoped_file(revision(ROOT, 2, SOURCE), |_| Ok(SOURCE.to_vec()), move |query, bytes| {
        let attempt = attempts.fetch_add(1, SeqCst);
        if attempt == 0 { return Err(ReadError::Parse { offset: 3, message: "macro failed".into() }); }
        let file = parse(query, bytes)?;
        if attempt == 1 { token.store(true, SeqCst); }
        Ok(file)
    });
    assert_eq!(handle.with_view(&scope, &mut |_| unreachable!()), Err(ReadError::Cancelled));
    assert_eq!(calls.load(SeqCst), 0);
    cancelled.store(false, SeqCst);
    assert!(matches!(handle.with_view(&scope, &mut |_| unreachable!()), Err(ReadError::Parse { offset: 3, .. })));
    assert_eq!(handle.with_view(&scope, &mut |_| unreachable!()), Err(ReadError::Cancelled));
    cancelled.store(false, SeqCst);
    handle.with_view(&scope, &mut |_| Ok(())).unwrap();
    cancelled.store(true, SeqCst);
    assert_eq!(handle.with_view(&scope, &mut |_| unreachable!()), Err(ReadError::Cancelled));
    assert_eq!(calls.load(SeqCst), 3);
}

#[test]
fn reentrant_macros_distinguish_instances_and_detect_cycles() {
    let cancel = AtomicBool::new(false);
    let scope = LoadScope::new(ROOT, &cancel);
    let a = revision(ROOT, 1, SOURCE);
    let b = revision(ROOT, 2, SOURCE);
    let recursive = scoped_file(a, |_| unreachable!(), parse);
    let nested = scoped_file(b, |_| Ok(SOURCE.to_vec()), move |query, bytes| {
        assert_eq!(recursive.with_view(query, &mut |_| unreachable!()), Err(ReadError::RecursiveLoad(1)));
        parse(query, bytes)
    });
    let file = scoped_file(a, |_| Ok(SOURCE.to_vec()), move |query, bytes| {
        nested.with_view(query, &mut |v| { assert_eq!(v.revision(), b); Ok(()) })?;
        parse(query, bytes)
    });
    file.with_view(&scope, &mut |view| {
        file.with_view(&scope, &mut |again| {
            assert!(std::ptr::eq(view.parsed(), again.parsed()));
            Ok(())
        })
    }).unwrap();
}

#[test]
fn concurrent_misses_publish_one_parse() {
    let cancel = AtomicBool::new(false);
    let scope = LoadScope::new(ROOT, &cancel);
    let barrier = Barrier::new(2);
    let file = scoped_file(revision(ROOT, 1, SOURCE), move |_| {
        barrier.wait();
        Ok(SOURCE.to_vec())
    }, parse);
    let load = || {
        let mut address = None;
        file.with_view(&scope, &mut |view| {
            address = Some(std::ptr::from_ref(view.parsed()) as usize);
            Ok(())
        }).unwrap();
        address.unwrap()
    };
    std::thread::scope(|threads| {
        let other = threads.spawn(load);
        assert_eq!(load(), other.join().unwrap());
    });
}

#[test]
fn eviction_during_a_load_prevents_stale_publication() {
    let cancel = AtomicBool::new(false);
    let scope = LoadScope::new(ROOT, &cancel);
    let barrier = Arc::new(Barrier::new(2));
    let reads = Arc::new(AtomicUsize::new(0));
    let rendezvous = barrier.clone();
    let count = reads.clone();
    let file = scoped_file(revision(ROOT, 1, SOURCE), move |_| {
        if count.fetch_add(1, SeqCst) == 0 {
            rendezvous.wait();
            rendezvous.wait();
        }
        Ok(SOURCE.to_vec())
    }, parse);
    std::thread::scope(|threads| {
        let first = threads.spawn(|| file.with_view(&scope, &mut |_| Ok(())));
        barrier.wait();
        file.evict();
        barrier.wait();
        first.join().unwrap().unwrap();
    });
    file.with_view(&scope, &mut |_| Ok(())).unwrap();
    assert_eq!(reads.load(SeqCst), 2);
}
