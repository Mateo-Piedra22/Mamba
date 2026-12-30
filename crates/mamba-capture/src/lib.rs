//! Motor de captura de video **Zero-Copy GPU** para Mamba (`mamba-capture`).
//!
//! Diseño hexagonal y reglas de seguridad:
//! - Puertos públicos independientes de plataforma ([`FrameSource`], [`TargetEnumerator`])
//!   y adaptadores *Fake* deterministas ([`fake`]) para pruebas en CI sin GPU física.
//! - Todo acceso Win32/COM/D3D11/WGC/DXGI vive estrictamente encapsulado en [`sys`] con
//!   comentarios `// SAFETY:` y guardas RAII.
//! - **Cero copias staging GPU → CPU** en la ruta de grabación: todas las texturas del pool
//!   NV12/P010 se crean en VRAM con `CPUAccessFlags = 0` y sin alocaciones por cuadro.

#![warn(missing_docs)]

pub mod fake;
pub mod geometry;
#[cfg(windows)]
pub mod sys;

use mamba_common::error::MambaError;
use mamba_common::media::{
    CaptureBackendKind, CaptureTarget, DEFAULT_GPU_TEXTURE_POOL_SIZE, MAX_GPU_TEXTURE_POOL_SIZE,
    MIN_GPU_TEXTURE_POOL_SIZE, VideoPixelFormat,
};

/// Opciones de captura y procesamiento GPU para una sesión.
#[derive(Debug, Clone)]
pub struct CaptureSessionConfig {
    /// Destino elegido (monitor o ventana).
    pub target: CaptureTarget,
    /// Backend preferido (`Wgc` primario, `DxgiDesktopDuplication` fallback).
    pub backend: CaptureBackendKind,
    /// Ancho de salida objetivo en VRAM (múltiplo par).
    pub output_width: u32,
    /// Alto de salida objetivo en VRAM (múltiplo par).
    pub output_height: u32,
    /// Cuadros por segundo objetivo.
    pub target_fps: u32,
    /// Estira resoluciones 4:3 (FiveM PvP) a 16:9 sin barras negras en GPU.
    pub stretch_4_3_to_16_9: bool,
    /// La fuente monitoreada entrega HDR real (habilita pedir `RGBA16F` en WGC).
    pub source_hdr: bool,
    /// Aplica tone-mapping HDR → SDR automático en GPU cuando llega `RGBA16F`.
    pub hdr_to_sdr: bool,
    /// Captura el cursor del mouse (cuando el backend lo soporta).
    pub capture_cursor: bool,
    /// Cantidad de texturas pre-asignadas en VRAM (`4..=6`).
    pub texture_pool_size: usize,
}

impl CaptureSessionConfig {
    /// Valida invariantes de configuración de captura antes de crear recursos GPU.
    pub fn validar(&self) -> Result<(), MambaError> {
        if self.output_width < 16
            || self.output_height < 16
            || !self.output_width.is_multiple_of(2)
            || !self.output_height.is_multiple_of(2)
        {
            return Err(MambaError::Validacion {
                campo: "capture.output_size".to_owned(),
                detalle: format!(
                    "la resolución de salida debe ser par y >= 16x16 ({}x{})",
                    self.output_width, self.output_height
                ),
            });
        }
        if !(MIN_GPU_TEXTURE_POOL_SIZE..=MAX_GPU_TEXTURE_POOL_SIZE)
            .contains(&self.texture_pool_size)
        {
            return Err(MambaError::Validacion {
                campo: "capture.texture_pool_size".to_owned(),
                detalle: format!(
                    "el pool fijo de texturas VRAM debe estar entre {MIN_GPU_TEXTURE_POOL_SIZE} y {MAX_GPU_TEXTURE_POOL_SIZE} (recibido {})",
                    self.texture_pool_size
                ),
            });
        }
        if self.target_fps == 0 {
            return Err(MambaError::Validacion {
                campo: "capture.target_fps".to_owned(),
                detalle: "los FPS objetivo deben ser mayores a 0".to_owned(),
            });
        }
        Ok(())
    }

    /// Indica si el pipeline debe aplicar tone-mapping HDR→SDR en GPU.
    #[must_use]
    pub const fn tone_map_to_sdr(&self) -> bool {
        self.source_hdr && self.hdr_to_sdr
    }

    /// Devuelve el formato de salida esperado en el pool de VRAM (`Nv12` por defecto SDR o `P010` HDR).
    #[must_use]
    pub const fn output_pixel_format(&self) -> VideoPixelFormat {
        if self.source_hdr && !self.hdr_to_sdr {
            VideoPixelFormat::P010
        } else {
            VideoPixelFormat::Nv12
        }
    }

    /// Tamaño de pool por defecto recomendado (`5` texturas en VRAM).
    #[must_use]
    pub const fn default_pool_size() -> usize {
        DEFAULT_GPU_TEXTURE_POOL_SIZE
    }
}

/// Puerto hexagonal para fuentes de cuadros de video (WGC, DXGI o Fake en CI).
pub trait FrameSource {
    /// Tipo de cuadro entregado por la implementación (ej. textura VRAM o frame simulado).
    type Frame;

    /// Indica el backend activo de captura.
    fn backend_kind(&self) -> CaptureBackendKind;

    /// Obtiene el siguiente cuadro disponible esperando hasta `timeout_ms` milisegundos.
    ///
    /// Devuelve `Ok(None)` si venció el tiempo de espera sin nuevos cuadros.
    fn next_frame(&mut self, timeout_ms: u32) -> Result<Option<Self::Frame>, MambaError>;

    /// Cantidad acumulada de cuadros descartados por coalescing/rafaga cuando el backend
    /// puede contabilizarlos (WGC/DXGI); `0` por defecto en fuentes simuladas.
    fn coalesced_drops(&self) -> u64 {
        0
    }
}

/// Puerto hexagonal para enumerar monitores y ventanas capturables.
pub trait TargetEnumerator {
    /// Devuelve `(monitores, ventanas)` disponibles actualmente.
    fn listar_objetivos(&self) -> Result<(Vec<CaptureTarget>, Vec<CaptureTarget>), MambaError>;
}
