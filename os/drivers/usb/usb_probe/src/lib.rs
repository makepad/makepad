#![forbid(unsafe_code)]
use makepados_driver_api::report;

// The high byte tags this revision. The remainder is the host's read-only USB inventory word.
pub fn driver_probe(summary: u64) -> u64 {
    report((1u64 << 56) | summary)
}

pub fn driver_remove() -> u64 {
    report(1)
}
