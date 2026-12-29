//! Calculadora SSOT de impacto de almacenamiento, tamaño de Replay Buffer RAM
//! y bitrate objetivo para compresión 1-Click de Discord.
//!
//! Todas las fórmulas aquí definidas deben coincidir bit a bit (dentro de `1e-6`)
//! con el espejo TypeScript `apps/mamba-ui/src/lib/costos.ts`, validado mediante
//! `fixtures/vectores_paridad.json`.

use serde::{Deserialize, Serialize};

use crate::constants::{DISCORD_CONTAINER_OVERHEAD_RATIO, DISCORD_MIN_VIDEO_BITRATE_KBPS};
use crate::error::MambaError;
use crate::types::BitrateKbps;

/// Resumen consolidado del impacto estimado para la configuración actual.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EstimacionImpacto {
    /// Consumo estimado en gigabytes decimales por hora (`1 GB = 10^9 bytes`).
    pub gb_por_hora: f64,
    /// Tamaño estimado del Replay Buffer en RAM en megabytes decimales (`1 MB = 10^6 bytes`).
    pub ram_buffer_mb: f64,
    /// Horas aproximadas de grabación que entran en la cuota configurada.
    pub horas_en_cuota: f64,
}

/// Redondea a 2 decimales de manera consistente con JavaScript `Math.round(x * 100) / 100`.
#[must_use]
fn redondear_2_decimales(valor: f64) -> f64 {
    (valor * 100.0).round() / 100.0
}

/// Calcula el consumo estimado de disco en **GB/hora** (gigabytes decimales, `1 GB = 10^9 bytes`).
///
/// Fórmula: `((video_kbps + audio_kbps) * 3600) / 8_000_000`, redondeado a 2 decimales.
#[must_use]
pub fn calcular_gb_por_hora(video_bitrate: BitrateKbps, audio_total_bitrate: BitrateKbps) -> f64 {
    let total_kbps = f64::from(video_bitrate.raw()) + f64::from(audio_total_bitrate.raw());
    let gb_h = (total_kbps * 3_600.0) / 8_000_000.0;
    redondear_2_decimales(gb_h)
}

/// Calcula el tamaño estimado en **MB** (megabytes decimales, `1 MB = 10^6 bytes`)
/// que ocupa el GOP Replay Ring Buffer en memoria RAM.
///
/// Fórmula: `((video_kbps + audio_kbps) * duracion_seg) / 8_000`, redondeado a 2 decimales.
#[must_use]
pub fn calcular_ram_buffer_mb(
    video_bitrate: BitrateKbps,
    audio_total_bitrate: BitrateKbps,
    duracion_seg: u32,
) -> f64 {
    let total_kbps = f64::from(video_bitrate.raw()) + f64::from(audio_total_bitrate.raw());
    let mb = (total_kbps * f64::from(duracion_seg)) / 8_000.0;
    redondear_2_decimales(mb)
}

/// Calcula el bitrate máximo de video (en `kbps`) para que un clip de `duracion_seg`
/// entre con seguridad dentro de `objetivo_mb` para Discord (ej. 8, 10, 25 o 50 MB).
///
/// Reserva un 2 % de margen para cabeceras del contenedor MP4 (`DISCORD_CONTAINER_OVERHEAD_RATIO`)
/// y resta el bitrate total de audio. Falla con [`MambaError::Validacion`] si el resultado
/// queda por debajo del piso mínimo visible (`150 kbps`) o si los parámetros son inválidos.
pub fn calcular_bitrate_discord(
    objetivo_mb: f64,
    duracion_seg: u32,
    audio_bitrate: BitrateKbps,
) -> Result<BitrateKbps, MambaError> {
    if !objetivo_mb.is_finite() || objetivo_mb <= 0.0 {
        return Err(MambaError::Validacion {
            campo: "objetivo_mb".to_owned(),
            detalle: "el tamaño objetivo en MB debe ser mayor a 0".to_owned(),
        });
    }
    if duracion_seg == 0 {
        return Err(MambaError::Validacion {
            campo: "duracion_seg".to_owned(),
            detalle: "la duración del clip debe ser mayor a 0 segundos".to_owned(),
        });
    }

    let mb_utiles = objetivo_mb * (1.0 - DISCORD_CONTAINER_OVERHEAD_RATIO);
    let total_kbps = (mb_utiles * 8_000.0) / f64::from(duracion_seg);
    let video_kbps_f64 = (total_kbps - f64::from(audio_bitrate.raw())).floor();

    if !video_kbps_f64.is_finite() || video_kbps_f64 < f64::from(DISCORD_MIN_VIDEO_BITRATE_KBPS) {
        return Err(MambaError::Validacion {
            campo: "duracion_seg".to_owned(),
            detalle: format!(
                "el clip de {duracion_seg} s es demasiado largo para comprimirse a {objetivo_mb:.1} MB manteniendo calidad mínima ({DISCORD_MIN_VIDEO_BITRATE_KBPS} kbps)"
            ),
        });
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let video_kbps = video_kbps_f64 as u32;
    Ok(BitrateKbps(video_kbps))
}

/// Calcula el resumen integral de impacto para mostrar en Ajustes.
#[must_use]
pub fn estimar_impacto(
    video_bitrate: BitrateKbps,
    audio_total_bitrate: BitrateKbps,
    duracion_replay_seg: u32,
    cuota_gb: u32,
) -> EstimacionImpacto {
    let gb_por_hora = calcular_gb_por_hora(video_bitrate, audio_total_bitrate);
    let ram_buffer_mb =
        calcular_ram_buffer_mb(video_bitrate, audio_total_bitrate, duracion_replay_seg);
    let horas_en_cuota = if gb_por_hora > 0.0 {
        redondear_2_decimales(f64::from(cuota_gb) / gb_por_hora)
    } else {
        0.0
    };

    EstimacionImpacto {
        gb_por_hora,
        ram_buffer_mb,
        horas_en_cuota,
    }
}
