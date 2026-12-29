//! Cápsula **HUD Cero-Hook en Direct2D + DirectComposition** y **Feedback Sonoro** (`mamba-hud`).
//!
//! Garantías arquitectónicas:
//! - **100 % Anti-Cheat Safe**: ventana Win32 top-level `WS_EX_LAYERED | WS_EX_TRANSPARENT |
//!   WS_EX_TOPMOST | WS_EX_NOACTIVATE` sin ningún hook a DirectX/Vulkan del juego.
//! - **100 % Invisible en la Grabación**: aplica obligatoriamente
//!   `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)`.
//! - **Feedback Sonoro Auto-Excluido**: sintetizado en PCM 48 kHz desde `mamba-daemon.exe`,
//!   que figura en `[[internal_exclude]]` de `profiles/app_families.toml`.
//! - `unsafe` estrictamente encapsulado en [`sys`] con comentarios `// SAFETY:` y RAII.
//! - Grafo acíclico (DAG): depende únicamente de `mamba-common` y `tracing`.

#![warn(missing_docs)]

pub mod model;
pub mod renderer;
pub mod sound;
#[cfg(windows)]
pub mod sys;

pub use model::{
    HUD_TOAST_DURATION_MS, HudColorRgba, HudPillState, HudRenderPlan, HudToast, HudToastKind,
    HudVisualSnapshot, formatear_cronometro,
};
pub use renderer::{
    FakeHudRenderer, HUD_COMMAND_CHANNEL_CAPACITY, HudCommand, HudController, HudRenderer,
};
pub use sound::{FakeSoundPlayer, HudSoundCue, SoundFeedbackPlayer, sintetizar_cue_pcm_estereo};
