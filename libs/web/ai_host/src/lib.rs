#![forbid(unsafe_code)]
//! Host implementations of the browser's local inference and speech contracts.

#[cfg(test)]
mod tests {
    use makepad_ai_accel::{StorageEncoding, TensorSpec};
    use makepad_web_types::ai::{WebNnDtype, WebNnTensorDesc};

    #[test]
    fn dense_tensor_budget_matches_the_host_layout() {
        use StorageEncoding::*;
        use WebNnDtype::*;
        for (dtype, encoding) in [(Float32, F32), (Float16, F16), (Int32, I32),
            (Uint32, U32), (Int8, I8), (Uint8, U8)]
        {
            let desc = WebNnTensorDesc { dtype, shape: vec![3, 5, 7], readable: true, writable: true };
            let layout = TensorSpec::dense([3, 5, 7], encoding).unwrap();
            assert_eq!(desc.byte_len().unwrap(), layout.required_bytes().unwrap() as u64);
        }
    }
}

mod budget;
pub mod captions;
pub mod speech;
pub mod vlm_tap;
pub mod webnn;
mod webnn_lower;
pub mod whisper_tap;
pub mod window_ai;

pub use speech::HostSpeechBackend;
pub use webnn::HostWebNnBackend;
pub use window_ai::{HostWindowAiBackend, StubWindowAiBackend};
