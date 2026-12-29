//! Adaptadores Win32 nativos encapsulados detrás de guardas RAII.
//!
//! Todo uso de `unsafe` dentro de `mamba-daemon` vive estrictamente confinado a este
//! sub-módulo `sys/` con justificaciones `// SAFETY:` explícitas y liberación determinista
//! mediante `Drop`.

pub mod clipboard;
pub mod hotkeys;
pub mod metrics;
pub mod named_pipe;
pub mod screenshot_gdi;
pub mod sid;
pub mod single_instance;
pub mod thread_prio;
pub mod tray;
pub mod vu_shm;

/// Convierte una cadena Rust a UTF-16 terminada en nulo para APIs Win32 (`PCWSTR`).
#[must_use]
pub fn to_wide_null(texto: &str) -> Vec<u16> {
    texto.encode_utf16().chain(core::iter::once(0)).collect()
}
