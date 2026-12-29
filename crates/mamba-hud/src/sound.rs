//! Sintetizador de feedback sonoro sutil en PCM 48 kHz estéreo (sin archivos WAV externos).
//!
//! Todos los cues se reproducen desde el proceso `mamba-daemon.exe`, el cual está
//! auto-excluido permanentemente por `profiles/app_families.toml` (`[[internal_exclude]]`),
//! garantizando que el feedback sonoro jamás se cuele en la grabación.

use core::f32::consts::PI;
use std::sync::{Arc, Mutex};

use mamba_common::constants::AUDIO_SAMPLE_RATE_HZ;
use mamba_common::error::MambaError;

/// Señales sonoras breves y discretas reproducidas por Mamba.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HudSoundCue {
    /// Doble tono ascendente limpio al guardar Instant Replay (`F8`).
    ReplaySaved,
    /// Pulso suave ascendente al iniciar grabación (`Alt+F9`).
    RecordingStarted,
    /// Pulso suave descendente al detener grabación (`Alt+F9`).
    RecordingStopped,
    /// Clic tonal agudo breve al insertar un marcador (`F7`).
    BookmarkAdded,
    /// Destello tonal corto al guardar captura de pantalla (`F11`).
    ScreenshotTaken,
    /// Doble aviso grave suave si hablás con el micrófono muteado.
    MicMutedWarning,
}

/// Puerto hexagonal para reproducir cues de feedback sonoro con volumen propio.
pub trait SoundFeedbackPlayer: Send {
    /// Reproduce `cue` aplicando `volume_pct` (`0..=100`).
    fn play(&mut self, cue: HudSoundCue, volume_pct: u8) -> Result<(), MambaError>;
}

/// Reproductor *Fake* en memoria que registra los cues disparados para pruebas en CI.
#[derive(Debug, Default, Clone)]
pub struct FakeSoundPlayer {
    played: Arc<Mutex<Vec<(HudSoundCue, u8)>>>,
}

impl FakeSoundPlayer {
    /// Crea un reproductor simulado vacío.
    #[must_use]
    pub fn nuevo() -> Self {
        Self::default()
    }

    /// Devuelve el historial de cues reproducidos `(cue, volume_pct)`.
    #[must_use]
    pub fn historial(&self) -> Vec<(HudSoundCue, u8)> {
        self.played.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

impl SoundFeedbackPlayer for FakeSoundPlayer {
    fn play(&mut self, cue: HudSoundCue, volume_pct: u8) -> Result<(), MambaError> {
        if volume_pct == 0 {
            return Ok(());
        }
        if let Ok(mut guard) = self.played.lock() {
            guard.push((cue, volume_pct));
        }
        Ok(())
    }
}

/// Sintetiza un buffer PCM Float32 estéreo intercalado (`48_000 Hz`) para `cue` y `volume_pct`.
///
/// Aplica envolvente de ataque y decaimiento cosenoidal para eliminar clics/pops audibles.
#[must_use]
pub fn sintetizar_cue_pcm_estereo(cue: HudSoundCue, volume_pct: u8) -> Vec<f32> {
    if volume_pct == 0 {
        return Vec::new();
    }
    let gain = (f32::from(volume_pct.min(100)) / 100.0) * 0.22;
    let sr = AUDIO_SAMPLE_RATE_HZ as f32;

    // Secuencias cortas de (frecuencia_hz, duracion_ms)
    let notas: &[(f32, u32)] = match cue {
        HudSoundCue::ReplaySaved => &[(659.25, 55), (880.0, 90)],
        HudSoundCue::RecordingStarted => &[(523.25, 70), (659.25, 75)],
        HudSoundCue::RecordingStopped => &[(659.25, 65), (440.0, 95)],
        HudSoundCue::BookmarkAdded => &[(1046.5, 60)],
        HudSoundCue::ScreenshotTaken => &[(1174.66, 45), (1396.91, 45)],
        HudSoundCue::MicMutedWarning => &[(330.0, 75), (277.18, 95)],
    };

    let total_frames: usize = notas
        .iter()
        .map(|&(_, ms)| ((AUDIO_SAMPLE_RATE_HZ as usize) * (ms as usize)) / 1_000)
        .sum();
    let mut pcm = Vec::with_capacity(total_frames * 2);

    for &(freq, ms) in notas {
        let frames = ((AUDIO_SAMPLE_RATE_HZ as usize) * (ms as usize)) / 1_000;
        let fade = (frames / 6).max(1);
        for i in 0..frames {
            let env = if i < fade {
                0.5 * (1.0 - ((PI * (i as f32)) / (fade as f32)).cos())
            } else if i + fade >= frames {
                let rem = frames - 1 - i;
                0.5 * (1.0 - ((PI * (rem as f32)) / (fade as f32)).cos())
            } else {
                1.0
            };
            let t = (i as f32) / sr;
            let sample = (2.0 * PI * freq * t).sin() * gain * env;
            pcm.push(sample);
            pcm.push(sample);
        }
    }

    pcm
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sintetiza_pcm_acotado_sin_clipping_y_respeta_volumen_cero() {
        assert!(sintetizar_cue_pcm_estereo(HudSoundCue::ReplaySaved, 0).is_empty());

        for cue in [
            HudSoundCue::ReplaySaved,
            HudSoundCue::RecordingStarted,
            HudSoundCue::RecordingStopped,
            HudSoundCue::BookmarkAdded,
            HudSoundCue::ScreenshotTaken,
            HudSoundCue::MicMutedWarning,
        ] {
            let buf = sintetizar_cue_pcm_estereo(cue, 80);
            assert!(!buf.is_empty());
            assert_eq!(buf.len() % 2, 0);
            assert!(buf.iter().all(|s| s.is_finite() && s.abs() <= 0.3));
        }
    }
}
