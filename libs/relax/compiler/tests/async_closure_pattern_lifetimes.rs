// Async closures whose parameters destructure tuples, structs, or references
// must bind the lifetimes inside those patterns to the closure's universal
// regions during borrow checking (edition 2024 `async |...|`).

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

fn block_on<F: Future>(f: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(&waker);
    let mut f = pin!(f);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

struct Row<'a> {
    name: &'a str,
    count: usize,
}

async fn apply_pair<'a, F, Fut>(pair: (usize, &'a str), f: F) -> usize
where
    F: FnOnce((usize, &'a str)) -> Fut,
    Fut: Future<Output = usize>,
{
    f(pair).await
}

async fn apply_row<'a, F, Fut>(row: Row<'a>, f: F) -> usize
where
    F: FnOnce(Row<'a>) -> Fut,
    Fut: Future<Output = usize>,
{
    f(row).await
}

async fn apply_ref<'a, F, Fut>(pair: &'a (&'a str, usize), f: F) -> usize
where
    F: FnOnce(&'a (&'a str, usize)) -> Fut,
    Fut: Future<Output = usize>,
{
    f(pair).await
}

#[test]
fn async_closure_destructured_parameter_lifetimes() {
    let text = String::from("hello");
    let prefix = String::from("world!");
    let a = block_on(apply_pair((3, text.as_str()), async |(n, s)| {
        n + s.len() + prefix.len()
    }));
    let b = block_on(apply_pair((9, text.as_str()), async |(_, s)| s.len()));
    let c = block_on(apply_row(
        Row {
            name: text.as_str(),
            count: 4,
        },
        async |Row { name, count }| name.len() + count,
    ));
    let pair = (text.as_str(), 7usize);
    let d = block_on(apply_ref(&pair, async |(s, n)| s.len() + *n));
    assert_eq!((a, b, c, d), (14, 5, 9, 12));
}
