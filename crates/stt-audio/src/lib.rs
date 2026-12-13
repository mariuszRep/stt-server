//! Audio code shared by STT Server and the Stanzo app, so each piece exists once. Plain Rust, no dependencies.
//!
//! - `silero`: Silero VAD v5 (16 kHz), one frame at a time, with no ONNX runtime.

pub mod silero;
