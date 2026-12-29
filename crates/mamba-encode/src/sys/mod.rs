//! Adaptadores nativos Windows Media Foundation (`IMFDXGIDeviceManager` + Async MFT).
//!
//! Todo código `unsafe` del crate `mamba-encode` vive exclusivamente bajo este módulo.

pub mod detect;
pub mod guards;
pub mod mf_encoder;

pub use detect::WindowsEncoderDetector;
pub use mf_encoder::MfHardwareEncoder;
