//! Motor de contenedor **Fragmented MP4 (`fMP4`) 100 % crash-safe** de Mamba (`mamba-mux`).
//!
//! Garantías arquitectónicas:
//! - `#![forbid(unsafe_code)]`: lógica ISO-BMFF 100 % segura sin dependencias nativas.
//! - Grafo acíclico: depende únicamente de `mamba-common` y `tracing`.
//! - Escritura por fragmentos (`ftyp` + `moov` inicial, seguido de `moof` + `mdat` cada `<= 2 s`
//!   alineado a Keyframes IDR) con `flush()` por fragmento.
//! - Hilo de I/O desacoplado detrás de un canal acotado (`sync_channel`) para que un disco
//!   lento jamás frene al codificador GPU.
//! - Aritmética temporal exacta desde [`mamba_common::types::Hns`] a escala de tiempo `90_000 Hz`
//!   (divisor exacto de 30, 60, 90, 120, 144 y 240 FPS, cero drift).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod boxes;
pub mod inspect;
pub mod nal;
pub mod studio;
pub mod writer;

pub use inspect::{
    Fmp4Inspection, FragmentSummary, TrackSummary, TrafSummary, inspeccionar_fmp4,
    truncar_y_validar_fmp4,
};
pub use studio::{
    BackendAudioPcm, LectorFmp4Streaming, PcmDecoder, PcmEncoder, PistaAudioPcm, StudioEditResult,
    ValidacionPrefijoStreaming, exportar_fmp4_frame_exact_y_remix,
    exportar_fmp4_frame_exact_y_remix_pcm, exportar_fmp4_frame_exact_y_remix_pcm_streaming,
    extraer_waveforms_y_pistas, extraer_waveforms_y_pistas_pcm,
    extraer_waveforms_y_pistas_pcm_streaming, recortar_fmp4_lossless, unir_clips_fmp4,
};
pub use writer::{AsyncAudioPacketSender, AsyncFmp4Muxer, Fmp4Muxer, Fmp4MuxerConfig, MuxStats};
