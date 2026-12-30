//! Motor de **Instant Replay, Prepend Buffer, Bookmarks y Capturas de Pantalla** (`mamba-replay`).
//!
//! Garantías arquitectónicas:
//! - `#![forbid(unsafe_code)]`: 100 % Rust seguro sin acceso nativo ni FFI.
//! - Grafo acíclico (DAG): depende exclusivamente de `mamba-common`, `serde` y `tracing`.
//! - **Strategy Pattern** (`ReplayRingStorage`): alterna limpiamente entre `RamRingStorage`
//!   (cero escrituras a SSD, volcado `< 100 ms`) y `DiskRingStorage` (segmentos rotativos `.mgop`
//!   en `%LOCALAPPDATA%\Mamba\cache\replay\`, consumo RAM daemon `<= 30 MB`).
//! - **Aritmética temporal exacta** con [`mamba_common::types::Hns`] (`100 ns`, cero drift).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod gop;
pub mod prepend;
pub mod ring;
pub mod screenshot;
pub mod spsc;
pub mod storage;

pub use gop::{GopSegment, GopSegmentMeta, ReplayBookmark};
pub use prepend::{PrependClockMode, PrependPacket, PrependPlan, PrependStreamRebaser};
pub use ring::{
    DEFAULT_MAX_DISK_BYTES, DEFAULT_MAX_DUMP_BYTES, DEFAULT_MAX_RAM_BYTES, DumpPlan, DumpResumen,
    ReplayBufferConfig, ReplayRingBuffer, ReplaySnapshot, ReplayStats,
};
pub use screenshot::{
    CapturaPantalla, SavedScreenshot, encode_png_lossless, encode_webp_lossless, guardar_captura,
    guardar_captura_pantalla, sanitizar_file_stem,
};
pub use spsc::{ReplayIngesta, ReplayWorker};
pub use storage::{
    ContadoresLecturaGop, DiskRingStorage, EsperaEscritura, FuenteGop, IncidenteEscritura,
    RamRingStorage, ReplayRingStorage, SaludAlmacenamiento, validar_session_prefix,
};
