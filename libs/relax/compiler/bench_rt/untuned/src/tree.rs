// A search tree: inserts, then rebuilds that take the old tree and give a new one.
enum Tree {
    Leaf,
    Node(Box<Tree>, i64, Box<Tree>),
}

impl Tree {
    fn add(&mut self, v: i64) {
        match self {
            Tree::Leaf => *self = Tree::Node(Box::new(Tree::Leaf), v, Box::new(Tree::Leaf)),
            Tree::Node(l, x, r) => {
                if v < *x {
                    l.add(v)
                } else {
                    r.add(v)
                }
            }
        }
    }
    fn sum(&self) -> i64 {
        match self {
            Tree::Leaf => 0,
            Tree::Node(l, x, r) => l.sum() + *x + r.sum(),
        }
    }
}

fn changed(t: Tree) -> Tree {
    match t {
        Tree::Leaf => Tree::Leaf,
        Tree::Node(l, x, r) => Tree::Node(Box::new(changed(*l)), x + 3, Box::new(changed(*r))),
    }
}

pub fn run() -> String {
    let mut t = Tree::Leaf;
    let mut seed: u32 = 1;
    for _ in 0..10000 {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        t.add((seed >> 8) as i64);
    }
    for _ in 0..20 {
        t = changed(t);
    }
    format!("{}", t.sum())
}
