# Relax value contracts

A contract states what a function needs and what it gives back. Relax proves it when it checks
the crate. Under stock Rust the same attributes parse and add debug assertions.

```rust
#[cfg_attr(relax, relax::requires(offset + out.len() <= ring.len()))]
#[cfg_attr(relax, relax::ensures(Ok(n) => n <= out.len()))]
#[cfg_attr(relax, relax::no_panic, relax::no_alloc)]
```

- `requires` is assumed in the body and must be proved at every checked call (`E9003`).
- `ensures` must be proved on every return (`E9004`) and is assumed after a call.
- `E9005`: the predicate, or the body it is about, is outside what the prover reads.
- Unchecked callers, function pointers and FFI prove nothing. Keep the body safe without the
  contract: a false `requires` must panic, never reach undefined behaviour.

## What a predicate can say

- Conjunctions (`&&`) of comparisons, each with an optional guard: `ready => i < xs.len()`.
- Integers up to 64 bits, `bool`s, struct fields, `.len()` / `.is_empty()` of slices, arrays, `str`,
  `Vec` and `VecDeque`, named constants and const generics.
- `+`, `-`, one product of two terms, and `*`, `/`, `%`, `&`, `>>` with a constant.
- The result: `ret`, `|r| ..`, `Ok(r) => ..`, `Some(r) => ..`.
- With `&mut self`, `requires` reads the fields on entry and `ensures` reads them on return.

## What it cannot say

- `||`, quantifiers, the contents of a slice, floats, 128-bit integers, function calls.
- The value a field had on entry, in an `ensures` about the exit.
- Fields of structs with atomics or cells in them, enums or unions behind `&mut`.

## What the prover follows

- Branches, passed bounds and zero-divisor checks, and the slice, integer, `Option`, `Result` and `Vec`
  functions in `libs/relax/types/src/contracts/std_specs.rs`. A passed overflow check proves
  nothing, because a release build may not have it.
- A `&mut` struct's fields, until a call or another reference may write them. After the call only
  its `ensures` is known, and not even that while the result can still write the struct.
- Not followed: a local struct you take `&mut` of, a struct with a raw pointer made from it, and
  `Vec` lengths across `push`.

A failure names the missing fact and what is known:

```text
E9003: unproven `requires(i < xs.len())` for `get`
note: need `i < xs.len()`; known `i <= xs.len()`
```

Fix it with a guard in the caller, or an `ensures` on the function that made the value. Do not
weaken the contract to make the error go away.

## Audit

```sh
./target/host/makepad check --audit-contracts <package>
./target/host/makepad check --audit-contracts --json <package>
```

The text goes to stderr. `--json` prints one `"type":"contract"` object a function on stdout,
among the check's other lines.

- **proof**: `proved`, `FAILED` with its codes, or `not checked` with the reason. It covers the value
  contracts; effect violations (`no_panic`, `no_alloc`) are the check's own errors.
- **O3**: whether the optimiser can use the contract, or the first rule that stops it. `usable`
  is about the declaration; a caller also needs exactly one contract call and no `requires` of its own.
- **digest**: the contract's meaning. Renaming a parameter or reordering clauses keeps it. Another
  constant value, parameter position, field or type changes it.

## Reviewing

- Read the contracts before the body. They are what callers rely on.
- Look for a weaker spec: a new `requires` clause, a lost `ensures` clause, a new guard, a new
  `allow_effect`. A changed digest marks where to look.
- Ask whether the `ensures` says what the callers need, not only what was easy to prove.
- `proved` and `not usable` together is normal: the proof stands, the bounds check stays.
