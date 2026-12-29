//! Adaptadores nativos Windows de `mamba-hud` (`unsafe` estrictamente encapsulado):
//! - [`dcomp_window`]: Ventana click-through Direct2D + DirectComposition con `WDA_EXCLUDEFROMCAPTURE`.
//! - [`audio_cue`]: Reproductor WASAPI compartido para feedback sonoro auto-excluido de la grabación.

pub mod audio_cue;
pub mod dcomp_window;

pub use audio_cue::WasapiSoundFeedbackPlayer;
pub use dcomp_window::DirectCompositionHudRenderer;

pub(crate) fn to_wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(core::iter::once(0)).collect()
}
