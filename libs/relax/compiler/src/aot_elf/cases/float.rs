// Floating-point code with literals, apart from the code that takes addresses.
#[inline(never)]
fn norm(x: u32, y: u32) -> u32 {
    let (x, y) = (f64::from(x) * 1.5, f64::from(y) * 1.5);
    ((x * x + y * y) / 2.25).sqrt() as u32
}

fn main() {
    println!("{}", norm(3, 4));
}
