include!("common.rs");

fn entry(x: u64) -> u64 {
    heavy(x) & 1
}
