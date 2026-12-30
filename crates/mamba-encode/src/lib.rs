//! Motor de codificación de video por hardware **Zero-Copy GPU** de Mamba (`mamba-encode`).
//!
//! Diseño hexagonal y reglas de seguridad:
//! - Puertos públicos ([`VideoEncoder`], [`EncoderDetector`]) y adaptador *Fake* determinista
//!   ([`fake`]) para pruebas en CI sin hardware dedicado.
//! - Todo código `unsafe` Win32/COM/Media Foundation vive exclusivamente bajo [`sys`] con
//!   comentarios `// SAFETY:` y guardas RAII (`ComGuard`, `MfGuard`, `MfBufferLockGuard`).
//! - Ingesta directa de `ID3D11Texture2D` (NV12/P010 en VRAM) vía `IMFDXGIDeviceManager` +
//!   Media Foundation Async MFT provisto por el driver (NVIDIA/AMD/Intel); sin SDKs directos.

#![warn(missing_docs)]

pub mod fake;
#[cfg(windows)]
pub mod sys;

#[cfg(windows)]
pub use sys::audio_mft::{MfAacDecoder, MfAacEncoder};

use mamba_common::error::MambaError;
use mamba_common::media::{EncodedVideoPacket, EncoderInfo, GpuSurfaceLease, GpuVendor};
use mamba_common::types::Hns;

/// Puerto hexagonal para codificadores de video (HW Media Foundation o Fake en CI).
pub trait VideoEncoder {
    /// Tipo de superficie de entrada aceptada (en Windows: `ID3D11Texture2D` en VRAM).
    type Surface;

    /// Información del codificador hardware o simulado activo.
    fn info(&self) -> &EncoderInfo;

    /// Codifica un cuadro de video y devuelve los paquetes comprimidos disponibles (`0..N`).
    fn encode(
        &mut self,
        surface: &Self::Surface,
        pts: Hns,
        duration: Hns,
    ) -> Result<Vec<EncodedVideoPacket>, MambaError>;

    /// Codifica un cuadro reteniendo el lease de la superficie GPU hasta que el MFT terminó
    /// de leerla. Los adaptadores síncronos pueden usar la implementación por defecto.
    fn encode_con_lease(
        &mut self,
        surface: &Self::Surface,
        lease: GpuSurfaceLease,
        pts: Hns,
        duration: Hns,
    ) -> Result<Vec<EncodedVideoPacket>, MambaError> {
        drop(lease);
        self.encode(surface, pts, duration)
    }

    /// Solicita un keyframe forzado en el siguiente cuadro (si el backend lo soporta).
    fn force_keyframe(&mut self) -> Result<(), MambaError> {
        Ok(())
    }

    /// Drena todos los cuadros remanentes en la cola interna del codificador al cerrar la sesión.
    fn drain(&mut self) -> Result<Vec<EncodedVideoPacket>, MambaError>;
}

/// Puerto hexagonal para detectar los codificadores hardware disponibles en el sistema.
pub trait EncoderDetector {
    /// Lista todos los codificadores hardware disponibles expuestos por Media Foundation
    /// (NVENC/AMF/QSV como MFTs del driver) por codec.
    fn detectar_encoders_hardware(&self) -> Result<Vec<EncoderInfo>, MambaError>;
}

/// Clasifica el fabricante de GPU a partir del nombre amigable o identificador de hardware del MFT.
#[must_use]
pub fn clasificar_fabricante_mft(nombre: &str) -> GpuVendor {
    let lower = nombre.to_ascii_lowercase();
    if lower.contains("nvidia") || lower.contains("nvenc") {
        GpuVendor::NvidiaNvenc
    } else if lower.contains("amd") || lower.contains("amf") || lower.contains("radeon") {
        GpuVendor::AmdAmf
    } else if lower.contains("intel") || lower.contains("quick sync") || lower.contains("qsv") {
        GpuVendor::IntelQsv
    } else {
        GpuVendor::HardwareGenerico
    }
}

/// Convierte un nivel `CQP` (`14..=32`, menor = mejor calidad) a escala de calidad Media Foundation
/// (`1..=100`, mayor = mejor calidad).
#[must_use]
pub const fn cqp_a_calidad_mf(cqp_level: u8) -> u32 {
    let clamped = if cqp_level < 14 {
        14
    } else if cqp_level > 32 {
        32
    } else {
        cqp_level
    };
    // CQP 14 => 95, CQP 20 => 77, CQP 26 => 59, CQP 32 => 41
    95u32.saturating_sub((clamped as u32 - 14) * 3)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clasifica_fabricantes_hw_correctamente() {
        assert_eq!(
            clasificar_fabricante_mft("NVIDIA H.264 Encoder MFT"),
            GpuVendor::NvidiaNvenc
        );
        assert_eq!(
            clasificar_fabricante_mft("AMD H264 Hardware MFT Encoder"),
            GpuVendor::AmdAmf
        );
        assert_eq!(
            clasificar_fabricante_mft("Intel® Quick Sync Video H.264 Encoder MFT"),
            GpuVendor::IntelQsv
        );
    }

    #[test]
    fn mapea_cqp_a_calidad_mf_de_forma_monotonica() {
        assert!(cqp_a_calidad_mf(14) > cqp_a_calidad_mf(20));
        assert!(cqp_a_calidad_mf(20) > cqp_a_calidad_mf(32));
        assert_eq!(cqp_a_calidad_mf(20), 77);
    }
}
