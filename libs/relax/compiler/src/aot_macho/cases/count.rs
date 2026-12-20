use std::collections::HashMap;
use std::hash::{BuildHasherDefault, DefaultHasher};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let input = std::fs::read_to_string(&args[0]).unwrap();
    let mut counts = HashMap::<&str, usize, BuildHasherDefault<DefaultHasher>>::default();
    for word in input.split_whitespace() {
        *counts.entry(word).or_insert(0) += 1;
    }
    for key in &args[1..] {
        let n = counts.get(key.as_str()).copied().unwrap_or(0);
        println!("{key}={n}");
    }
}
