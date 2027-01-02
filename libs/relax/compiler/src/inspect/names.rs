//! The form both sides' fn names are compared and shown in (the profiler, `asm`, `versions`).

/// A fn path without generic arguments, with `<T as Trait>::f` as `T::f` and the legacy hash
/// gone: the form both sides' names are compared in.
pub fn plain_name(n: &str) -> String {
    let mut out = String::with_capacity(n.len());
    let mut depth = 0i32;
    let b = n.as_bytes();
    let mut k = 0;
    while k < b.len() {
        let c = b[k] as char;
        if c == '<' {
            // `<T as Trait>::` / rustc's `<T>::` at depth 0: keep T. After `::` it is the JIT's
            // `module::<T as Trait>::m` only with an ` as ` in it: rustc's `f::<T>` is a turbofish
            // (generic arguments, dropped)
            let qualified = k == 0 || n[..k].ends_with(' ') || (n[..k].ends_with("::") && matching_angle(n, k).is_some_and(|end| top_level_as(&n[k + 1..end])));
            if depth == 0 && qualified {
                if let Some(end) = matching_angle(n, k) {
                    let inner = &n[k + 1..end];
                    let ty = inner.split(" as ").next().unwrap_or(inner);
                    out.push_str(&plain_name(ty));
                    k = end + 1;
                    continue;
                }
            }
            depth += 1;
        } else if c == '>' {
            depth -= 1;
        } else if depth == 0 {
            out.push(c);
        }
        k += 1;
    }
    let out = out.replace("::::", "::");
    let out = out.trim_end_matches("::").to_string();
    match out.rsplit_once("::h") {
        Some((a, h)) if h.len() == 16 && h.bytes().all(|c| c.is_ascii_hexdigit()) => a.to_string(),
        _ => out,
    }
}

/// [`plain_name`] of a compiled function: a glue fn is one per type, so its type stays, and a
/// closure is named by the fn it is in (`f::{closure#1}`; `f::{closure}` where the ordinal is unknown).
pub fn hot_name(n: &str) -> String {
    if n.starts_with("glue") && n.ends_with('>') { return n.to_string(); }
    let owner = n.trim_start_matches("{closure} in ");
    let name = plain_name(owner);
    if owner.len() == n.len() { name } else { name + "::{closure}" }
}

/// `T as Trait` (an ` as ` outside nested angle brackets): a qualified path's inside, not a list
/// of generic arguments.
fn top_level_as(inner: &str) -> bool {
    let mut d = 0i32;
    let b = inner.as_bytes();
    for k in 0..b.len() {
        match b[k] {
            b'<' => d += 1,
            b'>' => d -= 1,
            b' ' if d == 0 && inner[k..].starts_with(" as ") => return true,
            _ => {}
        }
    }
    false
}

fn matching_angle(s: &str, open: usize) -> Option<usize> {
    let mut d = 0;
    for (k, c) in s[open..].char_indices() {
        match c {
            '<' => d += 1,
            '>' => {
                d -= 1;
                if d == 0 {
                    return Some(open + k);
                }
            }
            _ => {}
        }
    }
    None
}
