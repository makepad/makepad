//! A library entered only through host exports. The callback table and
//! both methods escape across calls, even if dispatch is never invoked.

struct Offset(u32);
trait Step {
    fn apply(&self, x: u32) -> u32;
    fn repeat(&self, x: u32) -> u32;
}

impl Step for Offset {
    fn apply(&self, x: u32) -> u32 { x + self.0 }
    fn repeat(&self, x: u32) -> u32 {
        if x == 0 { return 1; }
        invoke(self, x - 1) + self.0
    }
}

#[inline(never)]
fn invoke(step: &dyn Step, x: u32) -> u32 { step.repeat(x) }

#[export_name = "choose"]
pub extern "C" fn branch(take: u32, x: u32) -> u32 {
    if take == 0 { return x; }
    let step = Offset(7);
    let obj: &dyn Step = std::hint::black_box(&step);
    if take == 1 { return obj.apply(x); }
    invoke(obj, x)
}

type Kernel = extern "C" fn(u32, u32, u32, u32, u32, u32) -> u32;
extern "C" fn sum(a: u32, b: u32, c: u32, d: u32, e: u32, f: u32) -> u32 {
    a + b + c + d + e + f
}
static CALLBACK: Kernel = sum;
static INDIRECT: &Kernel = &CALLBACK;

#[no_mangle]
pub extern "C" fn dispatch(f: Kernel, x: u32) -> u32 {
    f(x, 2, 3, 4, 5, 6)
}

#[no_mangle]
pub extern "C" fn callback() -> Kernel { *std::hint::black_box(INDIRECT) }

#[no_mangle]
pub extern "C" fn text() -> *const u8 { b"preserve unused Splash statements".as_ptr() }

#[no_mangle]
pub extern "C" fn reduce(x: u32) -> u32 {
    let values = [1u32, 2, 4];
    let add = |y: u32| y + x;
    let mut total = 0;
    for n in &values[..] { total += add(*n); }
    total
}
