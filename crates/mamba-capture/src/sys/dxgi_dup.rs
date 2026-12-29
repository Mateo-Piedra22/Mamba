//! Backend secundario / fallback: **DXGI Desktop Duplication** (`IDXGIOutputDuplication`).
//!
//! Características críticas implementadas:
//! - Manejo transparente de `DXGI_ERROR_ACCESS_LOST` (cambio de modo pantalla completa / UAC).
//! - Lectura de `dirty rects` (`GetFrameDirtyRects`) sobre buffers pre-asignados (cero alocaciones
//!   en el loop de cuadros).
//! - Guarda RAII `DxgiFrameGuard` garantizando `ReleaseFrame()` incluso ante errores tempranos.
//! - Crop automático en GPU cuando el objetivo es una ventana específica.

use mamba_common::constants::HNS_PER_SECOND;
use mamba_common::error::MambaError;
use mamba_common::media::{CaptureBackendKind, CaptureTargetKind};
use mamba_common::types::Hns;
use tracing::{debug, warn};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTDUPL_MOVE_RECT, IDXGIAdapter, IDXGIDevice, IDXGIOutput1, IDXGIOutputDuplication,
};
use windows::Win32::Graphics::Gdi::{HMONITOR, MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
use windows::core::Interface;

use crate::geometry::RectI32;
use crate::sys::d3d11::{CapturedGpuFrame, D3D11GpuContext, GpuProcessorConfig, GpuVideoProcessor};
use crate::sys::qpc::QpcClock;
use crate::{CaptureSessionConfig, FrameSource};

/// Guarda RAII que garantiza `IDXGIOutputDuplication::ReleaseFrame()` al salir del ámbito.
struct DxgiFrameGuard {
    duplication: IDXGIOutputDuplication,
}

impl Drop for DxgiFrameGuard {
    fn drop(&mut self) {
        // SAFETY: corresponde exactamente a una llamada exitosa a `AcquireNextFrame`.
        let _ = unsafe { self.duplication.ReleaseFrame() };
    }
}

/// Fuente de cuadros secundaria basada en DXGI Desktop Duplication.
pub struct DxgiDupFrameSource {
    gpu: D3D11GpuContext,
    duplication: IDXGIOutputDuplication,
    monitor_origin: (i32, i32),
    monitor_size: (u32, u32),
    target_monitor: HMONITOR,
    target_window: Option<HWND>,
    processor: GpuVideoProcessor,
    clock: QpcClock,
    nominal_duration: Hns,
    /// Buffers pre-asignados para metadata de dirty/move rects (cero alocaciones por cuadro).
    dirty_rects_buf: Vec<RECT>,
    move_rects_buf: Vec<DXGI_OUTDUPL_MOVE_RECT>,
    /// Cantidad de veces que se recuperó de `DXGI_ERROR_ACCESS_LOST`.
    access_lost_recoveries: u64,
}

impl DxgiDupFrameSource {
    /// Inicializa DXGI Desktop Duplication sobre el monitor objetivo (o el monitor de la ventana).
    pub fn crear(gpu: D3D11GpuContext, cfg: &CaptureSessionConfig) -> Result<Self, MambaError> {
        cfg.validar()?;

        let (target_monitor, target_window) = match cfg.target.kind {
            CaptureTargetKind::Monitor => (
                HMONITOR(cfg.target.handle_raw as usize as *mut std::ffi::c_void),
                None,
            ),
            CaptureTargetKind::Window => {
                let hwnd = HWND(cfg.target.handle_raw as usize as *mut std::ffi::c_void);
                // SAFETY: `MonitorFromWindow` devuelve el monitor más cercano al HWND dado.
                let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
                (hmon, Some(hwnd))
            }
        };

        let dup_init = crear_duplicacion(&gpu, target_monitor)?;

        let processor = GpuVideoProcessor::crear(
            gpu.clone(),
            GpuProcessorConfig {
                input_width: dup_init.bounds.width,
                input_height: dup_init.bounds.height,
                output_width: cfg.output_width,
                output_height: cfg.output_height,
                fps: cfg.target_fps,
                stretch_4_3_to_16_9: cfg.stretch_4_3_to_16_9,
                hdr_to_sdr: cfg.hdr_to_sdr,
                pool_size: cfg.texture_pool_size,
            },
        )?;

        let clock = QpcClock::iniciar()?;
        let nominal_duration = Hns(HNS_PER_SECOND / i64::from(cfg.target_fps.max(1)));

        debug!(
            width = dup_init.bounds.width,
            height = dup_init.bounds.height,
            "Captura fallback DXGI Desktop Duplication inicializada"
        );

        Ok(Self {
            gpu,
            duplication: dup_init.duplication,
            monitor_origin: (dup_init.bounds.origin_x, dup_init.bounds.origin_y),
            monitor_size: (dup_init.bounds.width, dup_init.bounds.height),
            target_monitor,
            target_window,
            processor,
            clock,
            nominal_duration,
            dirty_rects_buf: vec![RECT::default(); 256],
            move_rects_buf: vec![DXGI_OUTDUPL_MOVE_RECT::default(); 64],
            access_lost_recoveries: 0,
        })
    }

    /// Cantidad de recuperaciones transparentes tras `DXGI_ERROR_ACCESS_LOST`.
    #[must_use]
    pub const fn access_lost_recoveries(&self) -> u64 {
        self.access_lost_recoveries
    }

    fn calcular_crop_ventana(&self) -> Option<RectI32> {
        let hwnd = self.target_window?;
        let mut rect = RECT::default();
        // SAFETY: `GetWindowRect` lee las coordenadas actuales de la ventana objetivo.
        unsafe { GetWindowRect(hwnd, &mut rect) }.ok()?;

        let mon_w = i32::try_from(self.monitor_size.0).unwrap_or(i32::MAX);
        let mon_h = i32::try_from(self.monitor_size.1).unwrap_or(i32::MAX);
        let left = (rect.left - self.monitor_origin.0).clamp(0, mon_w.saturating_sub(2));
        let top = (rect.top - self.monitor_origin.1).clamp(0, mon_h.saturating_sub(2));
        let right = (rect.right - self.monitor_origin.0).clamp(left + 2, mon_w);
        let bottom = (rect.bottom - self.monitor_origin.1).clamp(top + 2, mon_h);

        Some(RectI32 {
            left,
            top,
            right,
            bottom,
        })
    }

    fn recuperar_acceso_perdido(&mut self) -> Result<(), MambaError> {
        warn!("DXGI_ERROR_ACCESS_LOST detectado; recreando IDXGIOutputDuplication");
        let dup_init = crear_duplicacion(&self.gpu, self.target_monitor)?;
        self.duplication = dup_init.duplication;
        self.monitor_origin = (dup_init.bounds.origin_x, dup_init.bounds.origin_y);
        self.monitor_size = (dup_init.bounds.width, dup_init.bounds.height);
        self.access_lost_recoveries = self.access_lost_recoveries.saturating_add(1);
        Ok(())
    }

    fn leer_dirty_rects(&mut self, frame_info: &DXGI_OUTDUPL_FRAME_INFO) -> usize {
        if frame_info.TotalMetadataBufferSize == 0 {
            return 0;
        }
        let move_bytes = u32::try_from(
            self.move_rects_buf.len() * std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>(),
        )
        .unwrap_or(0);
        let mut move_required = 0u32;
        // SAFETY: `move_rects_buf` apunta a memoria pre-asignada válida.
        let _ = unsafe {
            self.duplication.GetFrameMoveRects(
                move_bytes,
                self.move_rects_buf.as_mut_ptr(),
                &mut move_required,
            )
        };

        let dirty_bytes =
            u32::try_from(self.dirty_rects_buf.len() * std::mem::size_of::<RECT>()).unwrap_or(0);
        let mut dirty_required = 0u32;
        // SAFETY: `dirty_rects_buf` apunta a memoria pre-asignada válida (cero alocaciones en hot loop).
        let ok = unsafe {
            self.duplication.GetFrameDirtyRects(
                dirty_bytes,
                self.dirty_rects_buf.as_mut_ptr(),
                &mut dirty_required,
            )
        }
        .is_ok();

        if ok {
            (dirty_required as usize) / std::mem::size_of::<RECT>()
        } else {
            0
        }
    }
}

impl FrameSource for DxgiDupFrameSource {
    type Frame = CapturedGpuFrame;

    fn backend_kind(&self) -> CaptureBackendKind {
        CaptureBackendKind::DxgiDesktopDuplication
    }

    fn next_frame(&mut self, timeout_ms: u32) -> Result<Option<Self::Frame>, MambaError> {
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;

        // SAFETY: `AcquireNextFrame` espera un cuadro DXGI sobre `self.duplication` válido.
        let acq = unsafe {
            self.duplication
                .AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource)
        };

        match acq {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                self.recuperar_acceso_perdido()?;
                return Ok(None);
            }
            Err(e) => {
                return Err(MambaError::Captura {
                    detalle: format!("error en IDXGIOutputDuplication::AcquireNextFrame: {e}"),
                });
            }
        }

        let _release_guard = DxgiFrameGuard {
            duplication: self.duplication.clone(),
        };

        let dirty_count = self.leer_dirty_rects(&frame_info);
        // Si no hubo actualización de imagen ni regiones sucias, evitamos trabajo redundante en GPU
        if frame_info.LastPresentTime == 0 && dirty_count == 0 {
            return Ok(None);
        }

        let resource = resource.ok_or_else(|| MambaError::Captura {
            detalle: "AcquireNextFrame no devolvió IDXGIResource".to_owned(),
        })?;
        let src_tex: ID3D11Texture2D = resource.cast().map_err(|e| MambaError::Captura {
            detalle: format!("no se pudo convertir IDXGIResource a ID3D11Texture2D: {e}"),
        })?;

        let pts = self.clock.ahora_hns();
        let crop = self.calcular_crop_ventana();
        self.processor
            .procesar_frame(&src_tex, crop, pts, self.nominal_duration)
    }
}

#[derive(Clone, Copy)]
struct MonitorBounds {
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
}

struct DuplicationInit {
    duplication: IDXGIOutputDuplication,
    bounds: MonitorBounds,
}

fn crear_duplicacion(
    gpu: &D3D11GpuContext,
    target_monitor: HMONITOR,
) -> Result<DuplicationInit, MambaError> {
    let dxgi_device: IDXGIDevice = gpu.device().cast().map_err(|e| MambaError::Captura {
        detalle: format!("no se pudo consultar IDXGIDevice para DXGI Duplication: {e}"),
    })?;
    // SAFETY: `GetAdapter` devuelve el adaptador asociado al `ID3D11Device`.
    let adapter: IDXGIAdapter =
        unsafe { dxgi_device.GetAdapter() }.map_err(|e| MambaError::Captura {
            detalle: format!("no se pudo obtener IDXGIAdapter: {e}"),
        })?;

    let mut fallback_output: Option<(IDXGIOutput1, MonitorBounds)> = None;
    let mut idx = 0u32;

    loop {
        // SAFETY: `EnumOutputs` enumera salidas del adaptador hasta `DXGI_ERROR_NOT_FOUND`.
        let Ok(output) = (unsafe { adapter.EnumOutputs(idx) }) else {
            break;
        };
        idx += 1;

        // SAFETY: `GetDesc` obtiene coordenadas y `HMONITOR` de la salida DXGI.
        let Ok(desc) = (unsafe { output.GetDesc() }) else {
            continue;
        };
        let Ok(output1) = output.cast::<IDXGIOutput1>() else {
            continue;
        };

        let rc = desc.DesktopCoordinates;
        let bounds = MonitorBounds {
            origin_x: rc.left,
            origin_y: rc.top,
            width: u32::try_from(rc.right.saturating_sub(rc.left)).unwrap_or(1920),
            height: u32::try_from(rc.bottom.saturating_sub(rc.top)).unwrap_or(1080),
        };

        if desc.Monitor == target_monitor && !target_monitor.is_invalid() {
            // SAFETY: `DuplicateOutput` crea el duplicador sobre el `ID3D11Device` compartido.
            let dup = unsafe { output1.DuplicateOutput(gpu.device()) }.map_err(|e| {
                MambaError::Captura {
                    detalle: format!(
                        "IDXGIOutput1::DuplicateOutput falló en monitor objetivo: {e}"
                    ),
                }
            })?;
            return Ok(DuplicationInit {
                duplication: dup,
                bounds,
            });
        }

        if fallback_output.is_none() {
            fallback_output = Some((output1, bounds));
        }
    }

    let (output1, bounds) = fallback_output.ok_or_else(|| MambaError::Captura {
        detalle: "no se encontró ninguna salida DXGI disponible para Desktop Duplication"
            .to_owned(),
    })?;
    // SAFETY: fallback al primer monitor físico disponible del adaptador.
    let dup =
        unsafe { output1.DuplicateOutput(gpu.device()) }.map_err(|e| MambaError::Captura {
            detalle: format!("IDXGIOutput1::DuplicateOutput falló en monitor principal: {e}"),
        })?;
    Ok(DuplicationInit {
        duplication: dup,
        bounds,
    })
}
