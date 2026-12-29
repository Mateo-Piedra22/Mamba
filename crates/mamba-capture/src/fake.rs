//! Adaptadores *Fake* deterministas para probar `mamba-capture` en CI sin GPU física.

use mamba_common::constants::HNS_PER_SECOND;
use mamba_common::error::MambaError;
use mamba_common::media::{CaptureBackendKind, CaptureTarget, CaptureTargetKind, VideoPixelFormat};
use mamba_common::types::Hns;

use crate::{FrameSource, TargetEnumerator};

/// Cuadro sintético entregado por [`FakeFrameSource`] simulando un slot de textura VRAM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeGpuFrame {
    /// Índice del slot del pool circular (`0..pool_size`).
    pub pool_slot: usize,
    /// Marca temporal monotónica exacta en [`Hns`].
    pub pts: Hns,
    /// Duración nominal del cuadro en [`Hns`].
    pub duration: Hns,
    /// Ancho de salida en píxeles.
    pub width: u32,
    /// Alto de salida en píxeles.
    pub height: u32,
    /// Formato simulado en VRAM (`Nv12` o `P010`).
    pub format: VideoPixelFormat,
    /// Número secuencial del cuadro generado.
    pub sequence: u64,
}

/// Fuente determinista de cuadros sintéticos para pruebas unitarias y de integración.
pub struct FakeFrameSource {
    width: u32,
    height: u32,
    fps: u32,
    pool_size: usize,
    total_frames: u64,
    emitted: u64,
    format: VideoPixelFormat,
}

impl FakeFrameSource {
    /// Crea una fuente *Fake* que produce `total_frames` cuadros con pool circular fijo.
    #[must_use]
    pub const fn nuevo(
        width: u32,
        height: u32,
        fps: u32,
        pool_size: usize,
        total_frames: u64,
        format: VideoPixelFormat,
    ) -> Self {
        Self {
            width,
            height,
            fps,
            pool_size,
            total_frames,
            emitted: 0,
            format,
        }
    }
}

impl FrameSource for FakeFrameSource {
    type Frame = FakeGpuFrame;

    fn backend_kind(&self) -> CaptureBackendKind {
        CaptureBackendKind::Fake
    }

    fn next_frame(&mut self, _timeout_ms: u32) -> Result<Option<Self::Frame>, MambaError> {
        if self.emitted >= self.total_frames {
            return Ok(None);
        }
        let fps_i64 = i64::from(self.fps.max(1));
        let duration = Hns(HNS_PER_SECOND / fps_i64);
        let pts = Hns(i64::try_from(self.emitted)
            .unwrap_or(0)
            .saturating_mul(HNS_PER_SECOND)
            / fps_i64);
        let pool_slot = usize::try_from(self.emitted).unwrap_or(0) % self.pool_size.max(1);
        let frame = FakeGpuFrame {
            pool_slot,
            pts,
            duration,
            width: self.width,
            height: self.height,
            format: self.format,
            sequence: self.emitted,
        };
        self.emitted = self.emitted.saturating_add(1);
        Ok(Some(frame))
    }
}

/// Enumerador *Fake* de monitores y ventanas (simula entorno con FiveM abierto).
#[derive(Debug, Default)]
pub struct FakeTargetEnumerator;

impl TargetEnumerator for FakeTargetEnumerator {
    fn listar_objetivos(&self) -> Result<(Vec<CaptureTarget>, Vec<CaptureTarget>), MambaError> {
        let monitors = vec![CaptureTarget {
            id: "monitor:0".to_owned(),
            kind: CaptureTargetKind::Monitor,
            title: "Monitor 1 (Principal 1920x1080)".to_owned(),
            exe_name: None,
            width: 1920,
            height: 1080,
            is_primary: true,
            handle_raw: 1,
        }];
        let windows = vec![CaptureTarget {
            id: "window:00000000000000f5".to_owned(),
            kind: CaptureTargetKind::Window,
            title: "FiveM® by Cfx.re".to_owned(),
            exe_name: Some("FiveM_b3095_GTAProcess.exe".to_owned()),
            width: 1440,
            height: 1080,
            is_primary: false,
            handle_raw: 0xF5,
        }];
        Ok((monitors, windows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fake_source_respeta_pool_fijo_y_timestamps_monotonicos() -> Result<(), MambaError> {
        let mut src = FakeFrameSource::nuevo(1920, 1080, 60, 5, 120, VideoPixelFormat::Nv12);
        let mut prev_pts = Hns(-1);
        let mut count = 0u64;

        while let Some(frame) = src.next_frame(16)? {
            assert!(frame.pool_slot < 5);
            assert!(frame.pts > prev_pts);
            prev_pts = frame.pts;
            count += 1;
        }
        assert_eq!(count, 120);
        Ok(())
    }
}
