//! The renderer's size guard.

/// `Renderer` may lose fields, never gain one: a new feature's state goes in the type that
/// owns it, as the split of these structs by owner does (local/plans/game-engine-aaa-web-review-opus56.md, 6.2).
#[test]
fn renderer_fields_only_fall() {
    const FIELDS: usize = 219;
    let source = include_str!("../renderer.rs");
    let body = source.split_once("\npub struct Renderer {\n").expect("the struct").1.split_once("\n}").expect("its end").0;
    let field = |line: &&str| line.strip_prefix("    ").is_some_and(|line| {
        line.starts_with(|c: char| c.is_ascii_lowercase()) && line.split_once(": ").is_some()
    });
    let fields = body.lines().filter(field).count();
    assert!(fields <= FIELDS, "Renderer grew from {FIELDS} to {fields} fields: put the new state in the type that owns it (the split by owner, section 6.2 of local/plans/game-engine-aaa-web-review-opus56.md)");
    assert!(fields == FIELDS, "Renderer fell to {fields} fields: lower FIELDS from {FIELDS} to {fields}, so they stay gone");
}
