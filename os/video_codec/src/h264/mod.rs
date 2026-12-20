#![forbid(unsafe_code)]

//! H.264 parameter-set and slice-header parsers. A hardware decoder takes their output in
//! place of the bitstream's headers; there is no software H.264 decoder here.

pub mod slice;
pub mod sps_pps;
