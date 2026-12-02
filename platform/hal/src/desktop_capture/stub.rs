use super::*;

pub(super) fn list_sources(request: u64, _: bool, done: SourcesFn) {
    done(
        request,
        std::ptr::null(),
        0,
        false,
        error_text(UNSUPPORTED).as_bytes().into(),
    );
}

pub(super) fn start_capture(_: u32, _: u64, _: Options, ctx: usize, _: UpdateFn, discard: DiscardFn) -> u32 {
    discard(ctx);
    UNSUPPORTED
}

pub(super) fn update_region(_: u64, _: u64, _: [f64; 4]) -> u32 {
    UNSUPPORTED
}
pub(super) fn stop_capture(_: u64) {}
