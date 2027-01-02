// Match-ergonomics implicit by-ref bindings in a `const fn` evaluated by CTFE:
// `match self` on `&Enum` binds payload variables by reference (`pat_bind_ref`),
// not by value. Copying the payload bytes instead of a pointer caused CTFE to
// dereference an enum discriminant as an address.

#[derive(Clone, Copy)]
enum Kind {
    Unit,
    Nested(Inner),
}

#[derive(Clone, Copy)]
enum Inner {
    Alpha,
    Beta,
}

impl Kind {
    const fn label(&self) -> &'static str {
        match self {
            Kind::Unit => "unit",
            Kind::Nested(inner) => match inner {
                Inner::Alpha => "alpha",
                Inner::Beta => "beta",
            },
        }
    }
}

const A: &str = Kind::Unit.label();
const B: &str = Kind::Nested(Inner::Alpha).label();
const C: &str = Kind::Nested(Inner::Beta).label();
static S: (&str, &str, &str) = (A, B, C);

#[test]
fn match_ergonomics_by_ref_in_const_fn() {
    assert_eq!(S, ("unit", "alpha", "beta"));
}
