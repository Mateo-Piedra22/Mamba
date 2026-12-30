//! Adaptadores nativos Windows (`D3D11`, `WGC`, `DXGI Desktop Duplication`, `QPC` y enumeración).
//!
//! Todo código `unsafe` del crate `mamba-capture` vive exclusivamente bajo este módulo.

pub mod d3d11;
pub mod dxgi_dup;
pub mod qpc;
pub mod targets;
pub mod wgc;

use mamba_common::error::MambaError;
use mamba_common::media::CaptureBackendKind;
use tracing::warn;

use crate::sys::d3d11::{CapturedGpuFrame, D3D11GpuContext};
use crate::sys::dxgi_dup::DxgiDupFrameSource;
use crate::sys::wgc::WgcFrameSource;
use crate::{CaptureSessionConfig, FrameSource};

/// Estrategia unificada de captura en Windows (Strategy Pattern: WGC primario + fallback DXGI).
pub enum WindowsCaptureSource {
    /// Captura primaria vía Windows Graphics Capture.
    Wgc(WgcFrameSource),
    /// Captura secundaria / fallback vía DXGI Desktop Duplication.
    Dxgi(DxgiDupFrameSource),
}

impl WindowsCaptureSource {
    /// Abre el backend solicitado; si se pide WGC y falla al iniciar, cae automáticamente a DXGI.
    pub fn abrir(gpu: D3D11GpuContext, cfg: &CaptureSessionConfig) -> Result<Self, MambaError> {
        match cfg.backend {
            CaptureBackendKind::DxgiDesktopDuplication => {
                let dxgi = DxgiDupFrameSource::crear(gpu, cfg)?;
                Ok(Self::Dxgi(dxgi))
            }
            CaptureBackendKind::Wgc => {
                match WgcFrameSource::crear(gpu.clone(), cfg) {
                    Ok(wgc) => Ok(Self::Wgc(wgc)),
                    Err(wgc_err) => {
                        warn!(
                            error = %wgc_err,
                            "WGC no pudo inicializarse; activando fallback automático DXGI Desktop Duplication"
                        );
                        let dxgi = DxgiDupFrameSource::crear(gpu, cfg).map_err(|dxgi_err| {
                            MambaError::Captura {
                                detalle: format!(
                                    "fallaron WGC ({wgc_err}) y el fallback DXGI ({dxgi_err})"
                                ),
                            }
                        })?;
                        Ok(Self::Dxgi(dxgi))
                    }
                }
            }
            CaptureBackendKind::Fake => Err(MambaError::Captura {
                detalle: "CaptureBackendKind::Fake no está disponible en el backend nativo de Windows; usar los adaptadores Fake de prueba directamente".to_owned(),
            }),
        }
    }
}

impl FrameSource for WindowsCaptureSource {
    type Frame = CapturedGpuFrame;

    fn backend_kind(&self) -> CaptureBackendKind {
        match self {
            Self::Wgc(s) => s.backend_kind(),
            Self::Dxgi(s) => s.backend_kind(),
        }
    }

    fn next_frame(&mut self, timeout_ms: u32) -> Result<Option<Self::Frame>, MambaError> {
        match self {
            Self::Wgc(s) => s.next_frame(timeout_ms),
            Self::Dxgi(s) => s.next_frame(timeout_ms),
        }
    }

    fn coalesced_drops(&self) -> u64 {
        match self {
            Self::Wgc(s) => s.coalesced_drops(),
            Self::Dxgi(s) => s.coalesced_drops(),
        }
    }
}
