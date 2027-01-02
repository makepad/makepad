// Sorts structs by key, then drops the equal neighbours.
#[derive(Clone, Copy)]
struct Item {
    key: u32,
    id: u32,
    weight: f32,
}

fn sort(v: &mut Vec<Item>, from: usize, to: usize) {
    let mut lo = from;
    let mut hi = to;
    while hi - lo > 12 {
        let pivot = v[lo + (hi - lo) / 2].key;
        let mut i = lo;
        let mut j = hi - 1;
        loop {
            while v[i].key < pivot {
                i += 1;
            }
            while v[j].key > pivot {
                j -= 1;
            }
            if i >= j {
                break;
            }
            let t = v[i];
            v[i] = v[j];
            v[j] = t;
            i += 1;
            j -= 1;
        }
        // the smaller side by a call, the larger one here
        if i - lo < hi - i {
            sort(v, lo, i);
            lo = i;
        } else {
            sort(v, i, hi);
            hi = i;
        }
    }
    for a in lo + 1..hi {
        let x = v[a];
        let mut b = a;
        while b > lo && v[b - 1].key > x.key {
            v[b] = v[b - 1];
            b -= 1;
        }
        v[b] = x;
    }
}

fn dedup(v: &mut Vec<Item>) {
    let mut n = 1;
    for i in 1..v.len() {
        if v[i].key != v[n - 1].key {
            v[n] = v[i];
            n += 1;
        }
    }
    v.truncate(n);
}

pub fn run() -> String {
    let mut seed: u32 = 99;
    let mut sum: u64 = 0;
    for _ in 0..5 {
        let mut v: Vec<Item> = Vec::new();
        for i in 0..30000 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            v.push(Item { key: (seed >> 8) % 50000, id: i, weight: i as f32 });
        }
        let n = v.len();
        sort(&mut v, 0, n);
        dedup(&mut v);
        for x in v.iter() {
            sum += x.key as u64;
        }
        sum += v.len() as u64 + (v[100].weight * 0.0) as u64 + (v[7].id & 0) as u64;
    }
    format!("{}", sum)
}
