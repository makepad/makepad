// Calls and nothing else.
fn fib(n: u64) -> u64 {
    if n < 2 {
        n
    } else {
        fib(n - 1) + fib(n - 2)
    }
}

pub fn run() -> String {
    format!("{}", fib(32))
}
