//! Tipos de dominio compartidos para el motor de audio multi-proceso, DSP y 6 pistas.
//!
//! Este módulo permanece 100 % libre de `unsafe` y sin dependencias Win32/COM para preservar
//! la arquitectura hexagonal y el grafo acíclico de crates (`DAG`):
//! `mamba-audio` y `mamba-mux` dependen únicamente de `mamba-common`.

use serde::{Deserialize, Serialize};

use crate::constants::{AUDIO_SAMPLE_RATE_HZ, MAX_AUDIO_TRACK, MIN_AUDIO_TRACK};
use crate::error::MambaError;
use crate::types::{BitrateKbps, Decibels, Hns, Pid, TrackIndex};

/// Cantidad de canales de audio internos del mezclador (estéreo).
pub const AUDIO_CHANNELS_STEREO: u16 = 2;

/// Cantidad de muestras por bloque de 10 ms a 48 kHz (alineado a RNNoise y QPC).
pub const AUDIO_BLOCK_FRAMES_10MS: usize = 480;

/// Codec de compresión de audio soportado por el contenedor `fMP4` multi-pista.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AudioCodec {
    /// AAC-LC vía Media Foundation MFT (máxima compatibilidad con Discord, VLC y WMP).
    #[default]
    AacLc,
    /// Opus (alta eficiencia a bajos bitrates, compatible con ISOBMFF `Opus`/`dOps`).
    Opus,
}

impl AudioCodec {
    /// Etiqueta legible del codec de audio.
    #[must_use]
    pub const fn etiqueta(self) -> &'static str {
        match self {
            Self::AacLc => "AAC-LC",
            Self::Opus => "Opus",
        }
    }

    /// Cantidad nominal de muestras PCM por frame codificado a 48 kHz.
    #[must_use]
    pub const fn frame_samples_48k(self) -> u32 {
        match self {
            Self::AacLc => 1024,
            Self::Opus => 960,
        }
    }
}

/// Modo de captura WASAPI asociado a una familia de procesos o canal del mezclador.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AudioCaptureMode {
    /// Captura el PID objetivo y todo su árbol hijo (`PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`).
    #[default]
    IncludeTree,
    /// Resuelve primero el PID raíz de la familia (Electron/CEF) y captura su árbol hijo sin duplicar.
    IncludeTreeRoot,
    /// Captura todo el sistema excluyendo el árbol de procesos indicado (`PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE`).
    ExcludeTree,
    /// Captura clásica del endpoint de salida por defecto (fallback Windows 10 < Build 20348).
    DefaultOutputDevice,
    /// Captura directa de un micrófono / dispositivo de entrada WASAPI.
    Microphone,
}

/// Configuración declarativa de una pista de audio dentro del contenedor `fMP4`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioTrackConfig {
    /// Índice lógico de pista (`1..=6`), donde `1` es siempre Master Mix.
    pub track: TrackIndex,
    /// Nombre legible de la pista (ej. `"Master Mix"`, `"FiveM Juego"`, `"Micrófono"`).
    pub name: String,
    /// Codec de audio (`aac_lc` u `opus`).
    pub codec: AudioCodec,
    /// Bitrate objetivo en kbps (`128..=320`).
    pub bitrate_kbps: BitrateKbps,
    /// Frecuencia de muestreo en Hz (estándar `48_000`).
    pub sample_rate_hz: u32,
    /// Cantidad de canales (estándar `2` = estéreo).
    pub channels: u16,
    /// Datos privados del codec (`AudioSpecificConfig` para AAC-LC o cuerpo `dOps` para Opus).
    #[serde(default)]
    pub codec_private_data: Vec<u8>,
}

impl AudioTrackConfig {
    /// Crea la configuración estándar a 48 kHz estéreo para una pista dada.
    #[must_use]
    pub fn estandar(
        track: TrackIndex,
        name: impl Into<String>,
        codec: AudioCodec,
        bitrate_kbps: BitrateKbps,
    ) -> Self {
        let codec_private_data = match codec {
            AudioCodec::AacLc => aac_lc_48k_stereo_specific_config().to_vec(),
            AudioCodec::Opus => opus_48k_stereo_dops_config().to_vec(),
        };
        Self {
            track,
            name: name.into(),
            codec,
            bitrate_kbps,
            sample_rate_hz: AUDIO_SAMPLE_RATE_HZ,
            channels: AUDIO_CHANNELS_STEREO,
            codec_private_data,
        }
    }

    /// Valida invariantes de frecuencia de muestreo, canales y bitrate.
    pub fn validar(&self) -> Result<(), MambaError> {
        if self.sample_rate_hz != AUDIO_SAMPLE_RATE_HZ {
            return Err(MambaError::Validacion {
                campo: "audio.sample_rate_hz".to_owned(),
                detalle: format!(
                    "frecuencia de muestreo {} Hz no soportada; Mamba opera a {AUDIO_SAMPLE_RATE_HZ} Hz",
                    self.sample_rate_hz
                ),
            });
        }
        if self.channels == 0 || self.channels > 2 {
            return Err(MambaError::Validacion {
                campo: "audio.channels".to_owned(),
                detalle: format!("cantidad de canales inválida: {}", self.channels),
            });
        }
        if !(64..=512).contains(&self.bitrate_kbps.raw()) {
            return Err(MambaError::Validacion {
                campo: "audio.bitrate_kbps".to_owned(),
                detalle: format!(
                    "bitrate de audio {} kbps fuera de rango (64..=512)",
                    self.bitrate_kbps.raw()
                ),
            });
        }
        Ok(())
    }
}

/// Genera el `AudioSpecificConfig` ISO/IEC 14496-3 estándar para AAC-LC 48 kHz Estéreo (`0x11 0x90`).
///
/// - `audioObjectType = 2` (AAC-LC, 5 bits: `00010`)
/// - `samplingFrequencyIndex = 3` (48_000 Hz, 4 bits: `0011`)
/// - `channelConfiguration = 2` (Estéreo, 4 bits: `0010`)
/// - `GASpecificConfig = 000` (3 bits)
#[must_use]
pub const fn aac_lc_48k_stereo_specific_config() -> [u8; 2] {
    [0x11, 0x90]
}

/// Genera el cuerpo del box `dOps` (ISOBMFF Opus encapsulation, 11 bytes) para 48 kHz Estéreo.
///
/// Campos: `Version=0`, `OutputChannelCount=2`, `PreSkip=312` (BE), `InputSampleRate=48000` (BE),
/// `OutputGain=0` (BE), `ChannelMappingFamily=0`.
#[must_use]
pub const fn opus_48k_stereo_dops_config() -> [u8; 11] {
    [
        0x00, // Version = 0
        0x02, // OutputChannelCount = 2
        0x01, 0x38, // PreSkip = 312 samples (6.5 ms)
        0x00, 0x00, 0xBB, 0x80, // InputSampleRate = 48_000 Hz
        0x00, 0x00, // OutputGain = 0 dB
        0x00, // ChannelMappingFamily = 0 (mono/stereo)
    ]
}

/// Paquete de audio comprimido (AAC-LC u Opus) listo para escribir en `fMP4`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedAudioPacket {
    /// Pista lógica de destino (`1..=6`, donde `1` = Master Mix).
    pub track: TrackIndex,
    /// Marca temporal exacta de presentación en unidades [`Hns`] (`100 ns`).
    pub pts: Hns,
    /// Duración exacta del paquete en unidades [`Hns`] (`100 ns`).
    pub duration: Hns,
    /// Codec del payload comprimido.
    pub codec: AudioCodec,
    /// Bytes comprimidos crudos del frame AAC-LC (sin cabecera ADTS) o paquete Opus.
    pub data: Vec<u8>,
    /// Configuración privada actualizada del codec si el encoder la emitió.
    pub codec_private_data: Option<Vec<u8>>,
}

/// Parámetros de la cadena DSP de micrófono en tiempo real (cero alocaciones en hot path).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioDspConfig {
    /// Habilita el filtro paso alto (DC blocker + Butterworth 2º orden).
    pub high_pass_enabled: bool,
    /// Frecuencia de corte del filtro paso alto en Hz (por defecto `80.0 Hz`).
    pub high_pass_hz: f32,
    /// Habilita supresión de ruido neuronal RNNoise (`nnnoiseless`).
    pub rnnoise_enabled: bool,
    /// Mezcla Dry/Wet de RNNoise (`0.0` = señal seca, `1.0` = 100 % procesado).
    pub rnnoise_wet: f32,
    /// Habilita Noise Gate con histéresis.
    pub gate_enabled: bool,
    /// Umbral de apertura del Noise Gate en dBFS (por defecto `-45.0 dBFS`).
    pub gate_open_db: Decibels,
    /// Umbral de cierre del Noise Gate en dBFS (histéresis, por defecto `-50.0 dBFS`).
    pub gate_close_db: Decibels,
    /// Tiempo de ataque del Noise Gate en ms (por defecto `5.0 ms`).
    pub gate_attack_ms: f32,
    /// Tiempo de retención (hold) del Noise Gate en ms (por defecto `120.0 ms`).
    pub gate_hold_ms: f32,
    /// Tiempo de liberación (release) del Noise Gate en ms (por defecto `180.0 ms`).
    pub gate_release_ms: f32,
    /// Habilita el compresor vocal suave.
    pub compressor_enabled: bool,
    /// Umbral del compresor vocal en dBFS (por defecto `-18.0 dBFS`).
    pub compressor_threshold_db: Decibels,
    /// Relación de compresión (`1.0..=20.0`, por defecto `3.0` = 3:1).
    pub compressor_ratio: f32,
    /// Tiempo de ataque del compresor en ms (por defecto `10.0 ms`).
    pub compressor_attack_ms: f32,
    /// Tiempo de liberación del compresor en ms (por defecto `100.0 ms`).
    pub compressor_release_ms: f32,
    /// Aplica ganancia de compensación (auto makeup gain) automáticamente.
    pub compressor_auto_makeup: bool,
    /// Techo del limitador True-Peak en dBFS (por defecto `-1.0 dBFS`).
    pub limiter_ceiling_db: Decibels,
    /// Habilita sincronización Push-to-Talk (captura solo con tecla presionada + cola).
    pub ptt_enabled: bool,
    /// Duración de la cola de liberación Push-to-Talk en ms (por defecto `300 ms`).
    pub ptt_release_tail_ms: u32,
    /// Etiqueta opcional de la tecla vinculada para Push-to-Talk (ej. `"N"`, `"CapsLock"`).
    pub ptt_key_label: Option<String>,
}

impl Default for AudioDspConfig {
    fn default() -> Self {
        Self {
            high_pass_enabled: true,
            high_pass_hz: 80.0,
            rnnoise_enabled: true,
            rnnoise_wet: 0.85,
            gate_enabled: true,
            gate_open_db: Decibels(-45.0),
            gate_close_db: Decibels(-50.0),
            gate_attack_ms: 5.0,
            gate_hold_ms: 120.0,
            gate_release_ms: 180.0,
            compressor_enabled: true,
            compressor_threshold_db: Decibels(-18.0),
            compressor_ratio: 3.0,
            compressor_attack_ms: 10.0,
            compressor_release_ms: 100.0,
            compressor_auto_makeup: true,
            limiter_ceiling_db: Decibels(-1.0),
            ptt_enabled: false,
            ptt_release_tail_ms: 300,
            ptt_key_label: None,
        }
    }
}

impl AudioDspConfig {
    /// Valida rangos físicos y matemáticos de todos los parámetros DSP.
    pub fn validar(&self) -> Result<(), MambaError> {
        if !self.high_pass_hz.is_finite() || !(20.0..=300.0).contains(&self.high_pass_hz) {
            return Err(MambaError::Validacion {
                campo: "dsp.high_pass_hz".to_owned(),
                detalle: "la frecuencia del filtro paso alto debe estar entre 20 y 300 Hz"
                    .to_owned(),
            });
        }
        if !self.rnnoise_wet.is_finite() || !(0.0..=1.0).contains(&self.rnnoise_wet) {
            return Err(MambaError::Validacion {
                campo: "dsp.rnnoise_wet".to_owned(),
                detalle: "la mezcla dry/wet de RNNoise debe estar entre 0.0 y 1.0".to_owned(),
            });
        }
        if !self.gate_open_db.raw().is_finite()
            || !self.gate_close_db.raw().is_finite()
            || !(-96.0..=0.0).contains(&self.gate_open_db.raw())
            || !(-96.0..=0.0).contains(&self.gate_close_db.raw())
            || self.gate_close_db.raw() > self.gate_open_db.raw()
        {
            return Err(MambaError::Validacion {
                campo: "dsp.gate".to_owned(),
                detalle: "umbrales del Noise Gate deben estar en -96..=0 dBFS y cierre <= apertura"
                    .to_owned(),
            });
        }
        if !self.gate_attack_ms.is_finite()
            || !(0.1..=200.0).contains(&self.gate_attack_ms)
            || !self.gate_hold_ms.is_finite()
            || !(0.0..=2_000.0).contains(&self.gate_hold_ms)
            || !self.gate_release_ms.is_finite()
            || !(1.0..=5_000.0).contains(&self.gate_release_ms)
        {
            return Err(MambaError::Validacion {
                campo: "dsp.gate_tiempos".to_owned(),
                detalle: "tiempos del Noise Gate fuera de rango (attack 0.1..200, hold 0..2000, release 1..5000 ms)"
                    .to_owned(),
            });
        }
        if !self.compressor_threshold_db.raw().is_finite()
            || !(-96.0..=0.0).contains(&self.compressor_threshold_db.raw())
        {
            return Err(MambaError::Validacion {
                campo: "dsp.compressor_threshold_db".to_owned(),
                detalle: "el umbral del compresor debe estar entre -96.0 y 0.0 dBFS".to_owned(),
            });
        }
        if !self.compressor_ratio.is_finite() || !(1.0..=20.0).contains(&self.compressor_ratio) {
            return Err(MambaError::Validacion {
                campo: "dsp.compressor_ratio".to_owned(),
                detalle: "el ratio del compresor debe estar entre 1.0 y 20.0".to_owned(),
            });
        }
        if !self.compressor_attack_ms.is_finite()
            || !(0.1..=200.0).contains(&self.compressor_attack_ms)
            || !self.compressor_release_ms.is_finite()
            || !(5.0..=2_000.0).contains(&self.compressor_release_ms)
        {
            return Err(MambaError::Validacion {
                campo: "dsp.compressor_tiempos".to_owned(),
                detalle:
                    "tiempos del compresor fuera de rango (attack 0.1..200, release 5..2000 ms)"
                        .to_owned(),
            });
        }
        if !self.limiter_ceiling_db.raw().is_finite()
            || !(-12.0..=0.0).contains(&self.limiter_ceiling_db.raw())
        {
            return Err(MambaError::Validacion {
                campo: "dsp.limiter_ceiling_db".to_owned(),
                detalle: "el techo del limitador debe estar entre -12.0 y 0.0 dBFS".to_owned(),
            });
        }
        if self.ptt_release_tail_ms > 2_000 {
            return Err(MambaError::Validacion {
                campo: "dsp.ptt_release_tail_ms".to_owned(),
                detalle: "la cola de liberación Push-to-Talk no puede superar 2000 ms".to_owned(),
            });
        }
        if let Some(label) = &self.ptt_key_label
            && (label.trim().is_empty() || label.chars().count() > 64)
        {
            return Err(MambaError::Validacion {
                campo: "dsp.ptt_key_label".to_owned(),
                detalle: "la etiqueta de tecla PTT debe ser no vacía y de hasta 64 caracteres"
                    .to_owned(),
            });
        }
        Ok(())
    }
}

/// Información de una sesión de audio activa enumerada mediante WASAPI (`IAudioSessionManager2`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioSessionInfo {
    /// PID del proceso dueño de la sesión de audio.
    pub pid: Pid,
    /// PID del proceso padre (usado para deduplicación de árbol padre-hijo).
    pub parent_pid: Option<Pid>,
    /// Nombre del ejecutable (ej. `FiveM_b3095_GTAProcess.exe`).
    pub exe_name: String,
    /// Ruta absoluta del binario si fue accesible mediante `QueryFullProcessImageNameW`.
    pub exe_path: Option<String>,
    /// Nombre legible para mostrar en el mezclador.
    pub display_name: String,
    /// Ícono PNG del ejecutable codificado en Base64 (extraído y cacheado).
    pub icon_b64: Option<String>,
    /// Indica si la sesión está emitiendo audio en este instante (`peak > -60 dBFS`).
    pub is_emitting_audio: bool,
    /// Nivel pico lineal actual medido por `IAudioMeterInformation` (`0.0..=1.0`).
    pub peak_level: f32,
    /// Identificador de familia de `profiles/app_families.toml` si coincidió (ej. `"fivem-game"`).
    pub matched_family: Option<String>,
    /// Grupo lógico de la familia si coincidió (ej. `"fivem"`, `"comms"`, `"music"`).
    pub matched_group: Option<String>,
    /// Marca si corresponde a una auto-exclusión interna de Mamba (`mamba-daemon` / `mamba-ui`).
    pub is_internal_excluded: bool,
}

/// Configuración viva de un canal del mezclador de audio de Mamba.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioChannelConfig {
    /// Identificador estable del canal (ej. `"fivem"`, `"fivem-game"`, `"fivem-nui"`, `"mic"`, `"discord"`).
    pub channel_id: String,
    /// Etiqueta visible del canal en español (`es-AR`).
    pub display_name: String,
    /// Ganancia del canal en decibeles (`-96.0..=+12.0 dB`).
    pub volume_db: Decibels,
    /// Silencia completamente el canal en todas sus pistas de salida.
    pub muted: bool,
    /// Pistas de salida asignadas (`1..=6`).
    pub tracks: Vec<u8>,
    /// Modo de captura WASAPI utilizado para este canal.
    pub mode: AudioCaptureMode,
    /// Configuración DSP opcional (activa en el canal de micrófono).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dsp: Option<AudioDspConfig>,
    /// Ejecutable/proceso vinculado al canal (ej. `spotify.exe`); `None` = automático por familia.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_exe: Option<String>,
    /// Identificador del endpoint WASAPI vinculado (dispositivo de salida o micrófono).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
}

impl AudioChannelConfig {
    /// Valida ganancia, rango de pistas (`1..=6`) y configuración DSP opcional.
    pub fn validar(&self) -> Result<(), MambaError> {
        if self.channel_id.trim().is_empty() {
            return Err(MambaError::Validacion {
                campo: "channel_id".to_owned(),
                detalle: "el identificador del canal de audio no puede estar vacío".to_owned(),
            });
        }
        if !self.volume_db.raw().is_finite() || !(-96.0..=12.0).contains(&self.volume_db.raw()) {
            return Err(MambaError::Validacion {
                campo: "volume_db".to_owned(),
                detalle: "el volumen del canal debe estar entre -96.0 y +12.0 dB".to_owned(),
            });
        }
        for &track in &self.tracks {
            if !(MIN_AUDIO_TRACK..=MAX_AUDIO_TRACK).contains(&track) {
                return Err(MambaError::Validacion {
                    campo: "tracks".to_owned(),
                    detalle: format!(
                        "pista de audio inválida {track}; rango permitido: {MIN_AUDIO_TRACK}..={MAX_AUDIO_TRACK}"
                    ),
                });
            }
        }
        if let Some(dsp) = &self.dsp {
            dsp.validar()?;
        }
        Ok(())
    }

    /// Convierte la lista de pistas `1..=6` en una máscara de bits (`bit 0 = Track 1`).
    #[must_use]
    pub fn track_mask(&self) -> u8 {
        let mut mask = 0u8;
        for &t in &self.tracks {
            if (MIN_AUDIO_TRACK..=MAX_AUDIO_TRACK).contains(&t) {
                mask |= 1u8 << (t - 1);
            }
        }
        mask
    }
}

/// Convierte un nivel pico lineal (`0.0..=1.0`) a decibeles con piso en `-96.0 dBFS`.
#[must_use]
pub fn linear_a_db(valor: f32) -> f32 {
    if !valor.is_finite() || valor <= 1e-5 {
        return -96.0;
    }
    (20.0 * valor.log10()).max(-96.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aac_y_opus_config_son_validas_para_48khz_estereo() -> Result<(), MambaError> {
        let aac = AudioTrackConfig::estandar(
            TrackIndex::MASTER,
            "Master Mix",
            AudioCodec::AacLc,
            BitrateKbps(192),
        );
        aac.validar()?;
        assert_eq!(aac.codec_private_data, vec![0x11, 0x90]);

        let opus = AudioTrackConfig::estandar(
            TrackIndex::new(2)?,
            "Game",
            AudioCodec::Opus,
            BitrateKbps(160),
        );
        opus.validar()?;
        assert_eq!(opus.codec_private_data.len(), 11);
        Ok(())
    }

    #[test]
    fn valida_dsp_y_mascara_de_pistas() -> Result<(), MambaError> {
        let dsp = AudioDspConfig::default();
        dsp.validar()?;

        let ch = AudioChannelConfig {
            channel_id: "fivem-game".to_owned(),
            display_name: "FiveM · Juego y Voz".to_owned(),
            volume_db: Decibels(0.0),
            muted: false,
            tracks: vec![1, 2],
            mode: AudioCaptureMode::IncludeTree,
            dsp: None,
            source_exe: None,
            device_id: None,
        };
        ch.validar()?;
        assert_eq!(ch.track_mask(), 0b0000_0011);

        let mut invalido = ch;
        invalido.tracks = vec![1, 7];
        assert!(invalido.validar().is_err());
        Ok(())
    }
}
