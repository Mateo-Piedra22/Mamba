//! Motor de Audio Multi-Proceso WASAPI, FiveM Smart Group, Mezclador Lock-Free y DSP (`mamba-audio`).
//!
//! Garantías arquitectónicas (ver `docs/03-AUDIO-ENGINE-FIVEM.md` y `AGENTS.md`):
//! - **Arquitectura Hexagonal + DAG Acíclico**: depende únicamente de `mamba-common` (cero
//!   dependencias laterales hacia `mamba-capture`, `mamba-encode` o `mamba-mux`).
//! - **Seguridad `unsafe` Estratificada**: todo código `unsafe` Win32/COM/WASAPI/MMCSS/MFT vive
//!   exclusivamente dentro de [`sys`] con comentarios `// SAFETY:` y guardas RAII.
//! - **SSOT de Familias de Procesos**: reglas cargadas desde `profiles/app_families.toml` con
//!   soporte para FiveM Unificado / Pro-Split, Discord, Spotify, Modo Exclusión y familias
//!   personalizadas del usuario, siempre auto-excluyendo `mamba-daemon` y `mamba-ui`.
//! - **Hot Path Lock-Free**: cero alocaciones heap y cero `Mutex::lock()` en callbacks WASAPI,
//!   cadena DSP de micrófono (`High-Pass 80 Hz → RNNoise → Gate → Compresor → Limitador → PTT`),
//!   resampler anti-drift PI y mezclador Float32 Stereo 48 kHz de 6 pistas (`Track 1 = Master Mix`).

#![warn(missing_docs)]

pub mod audio_encoder;
pub mod clock;
pub mod dsp;
pub mod engine;
pub mod families;
pub mod mixer;
pub mod resampler;
pub mod session;
#[cfg(windows)]
pub mod sys;

#[cfg(any(test, feature = "fake-encoder"))]
pub use audio_encoder::FakeAudioEncoder;
pub use audio_encoder::{AudioTrackEncoder, duracion_frame_aac_48k_hns};
pub use clock::{AUDIO_BLOCK_HNS, AudioClock, DecisionPacing, RelojAudio, decidir_pacing};
pub use dsp::{DSP_FRAME_SIZE, MicDspChain, SamplePeakLimiter, TruePeakLimiter};
#[cfg(windows)]
pub use engine::WasapiAudioSessionEnumerator;
pub use engine::{
    AudioEngine, AudioPacketCallback, AudioSessionEnumerator, DEFAULT_TRACK_NAMES,
    FakeAudioSessionEnumerator, VuSharedSink, enumerador_por_defecto,
};
pub use families::{
    AppFamiliesFile, DEFAULT_APP_FAMILIES_TOML, FIVEM_GAME_FAMILY_ID, FIVEM_GROUP_ID,
    FIVEM_NUI_FAMILY_ID, FIVEM_UNIFIED_CHANNEL_ID, FamilyMatch, FamilyRuleConfig,
    InternalExcludeRuleConfig, ProcessFamilyResolver, ProcessSnapshot, RebindPlan,
    ResolvedCaptureTarget, deduplicar_arbol_procesos,
};
pub use mixer::{
    AtomicChannelControl, AudioMatrixMixer, DEFAULT_SPSC_RING_SAMPLES, MIXER_BLOCK_FRAMES,
    MIXER_MAX_SOURCES, MIXER_SAMPLE_RATE_HZ, MIXER_TRACK_COUNT, MixedAudioBlock, SourceId,
    VU_RATE_HZ, fnv1a_u64,
};
pub use resampler::{
    AntiDriftResampler, DEFAULT_TARGET_FILL_FRAMES, DEFAULT_TARGET_FILL_MS, MAX_SOURCE_RATE_HZ,
    MIN_SOURCE_RATE_HZ, RESAMPLER_BLOCK_FRAMES, target_fill_frames_for,
};
pub use session::{
    ActiveAudioRecording, AudioHealthRegistry, AudioSessionHandle, AudioSessionStats,
    crear_codificador_pista,
};
