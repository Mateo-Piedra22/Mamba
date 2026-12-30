//! Backend secundario / fallback: **DXGI Desktop Duplication** (`IDXGIOutputDuplication`).
//!
//! Características críticas implementadas:
//! - Manejo explícito de `DXGI_ERROR_ACCESS_LOST` y errores de dispositivo perdido.
//! - Lectura de `dirty rects` y `move rects` sobre buffers pre-asignados (cero alocaciones).
//! - Guarda RAII `DxgiFrameGuard` garantizando `ReleaseFrame()` incluso ante errores tempranos.
//! - Crop de ventana con `DWMWA_EXTENDED_FRAME_BOUNDS`, validado contra el monitor.
//! - Rotación del monitor aplicada en el `ID3D11VideoProcessor`.
//!
//! Limitaciones conocidas: DXGI Desktop Duplication entrega BGRA8 SDR y no compone el cursor
//! del mouse en la textura; `capture_cursor` se registra pero sólo WGC lo soporta.

use mamba_common::constants::HNS_PER_SECOND;
use mamba_common::error::MambaError;
use mamba_common::media::{CaptureBackendKind, CaptureTargetKind, VideoPixelFormat};
use mamba_common::types::Hns;
use tracing::{debug, warn};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_MODE_ROTATION_ROTATE90, DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED,
    DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_SESSION_DISCONNECTED, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT, IDXGIAdapter, IDXGIDevice, IDXGIOutput1,
    IDXGIOutputDuplication,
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
        if let Err(err) = unsafe { self.duplication.ReleaseFrame() } {
            warn!(error = %err, "No se pudo liberar el frame de DXGI Desktop Duplication");
        }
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
    processor_cfg: GpuProcessorConfig,
    clock: QpcClock,
    nominal_duration: Hns,
    /// Buffers pre-asignados para metadata de dirty/move rects (cero alocaciones por cuadro).
    dirty_rects_buf: Vec<RECT>,
    move_rects_buf: Vec<DXGI_OUTDUPL_MOVE_RECT>,
    /// Cantidad de veces que se recuperó de `DXGI_ERROR_ACCESS_LOST`.
    access_lost_recoveries: u64,
    /// Cuadros acumulados descartados por llegar en ráfaga entre adquisiciones.
    coalesced_drops: u64,
    /// `capture_cursor` fue pedido pero este backend no compone cursor en la textura.
    cursor_limitado: bool,
}

impl DxgiDupFrameSource {
    /// Inicializa DXGI Desktop Duplication sobre el monitor objetivo (o el de la ventana).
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
        if cfg.source_hdr {
            warn!(
                "DXGI Desktop Duplication entrega BGRA8 SDR; la fuente HDR se captura sin HDR nativo"
            );
        }
        if cfg.capture_cursor {
            warn!(
                "DXGI Desktop Duplication no compone el cursor del mouse; usar WGC para capturarlo"
            );
        }

        let grados = rotacion_grados(dup_init.rotation);
        let processor_cfg = GpuProcessorConfig {
            input_width: dup_init.bounds.width,
            input_height: dup_init.bounds.height,
            output_width: cfg.output_width,
            output_height: cfg.output_height,
            fps: cfg.target_fps,
            stretch_4_3_to_16_9: cfg.stretch_4_3_to_16_9,
            hdr_to_sdr: false,
            output_format: VideoPixelFormat::Nv12,
            pool_size: cfg.texture_pool_size,
        };
        let mut processor = GpuVideoProcessor::crear(gpu.clone(), processor_cfg)?;
        processor.establecer_rotacion(grados)?;

        let clock = QpcClock::iniciar()?;
        let nominal_duration = Hns(HNS_PER_SECOND / i64::from(cfg.target_fps.max(1)));

        debug!(
            width = dup_init.bounds.width,
            height = dup_init.bounds.height,
            rotation = grados,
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
            processor_cfg,
            clock,
            nominal_duration,
            dirty_rects_buf: vec![RECT::default(); 256],
            move_rects_buf: vec![DXGI_OUTDUPL_MOVE_RECT::default(); 64],
            access_lost_recoveries: 0,
            coalesced_drops: 0,
            cursor_limitado: cfg.capture_cursor,
        })
    }

    /// Cantidad de recuperaciones transparentes tras `DXGI_ERROR_ACCESS_LOST`.
    #[must_use]
    pub const fn access_lost_recoveries(&self) -> u64 {
        self.access_lost_recoveries
    }

    /// Cantidad de cuadros acumulados descartados entre adquisiciones.
    #[must_use]
    pub const fn coalesced_drops(&self) -> u64 {
        self.coalesced_drops
    }

    /// `true` si el usuario pidió cursor pero DXGI no puede componerlo.
    #[must_use]
    pub const fn cursor_limitado(&self) -> bool {
        self.cursor_limitado
    }

    fn calcular_crop_ventana(&self) -> Option<RectI32> {
        let hwnd = self.target_window?;
        let mut rect = RECT::default();
        // SAFETY: `DwmGetWindowAttribute` escribe un `RECT` en memoria válida para `hwnd`.
        let dwm_ok = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&raw mut rect).cast(),
                u32::try_from(std::mem::size_of::<RECT>()).unwrap_or(16),
            )
        }
        .is_ok();
        if !dwm_ok {
            // SAFETY: `GetWindowRect` lee las coordenadas de la ventana objetivo.
            if let Err(err) = unsafe { GetWindowRect(hwnd, &mut rect) } {
                warn!(error = %err, "No se pudo obtener el rect de la ventana objetivo DXGI");
                return None;
            }
        }

        // Si el puntero está fuera de la ventana, mantener el último crop completo.

        let mon_w = i32::try_from(self.monitor_size.0).unwrap_or(i32::MAX);
        let mon_h = i32::try_from(self.monitor_size.1).unwrap_or(i32::MAX);
        if mon_w < 2 || mon_h < 2 {
            return None;
        }
        let left = (rect.left - self.monitor_origin.0).clamp(0, mon_w - 2);
        let top = (rect.top - self.monitor_origin.1).clamp(0, mon_h - 2);
        let right = (rect.right - self.monitor_origin.0).clamp(left + 2, mon_w);
        let bottom = (rect.bottom - self.monitor_origin.1).clamp(top + 2, mon_h);
        if right - left < 2 || bottom - top < 2 {
            return None;
        }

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
        let nuevo_origin = (dup_init.bounds.origin_x, dup_init.bounds.origin_y);
        let nuevo_size = (dup_init.bounds.width, dup_init.bounds.height);
        let bounds_cambiaron =
            nuevo_origin != self.monitor_origin || nuevo_size != self.monitor_size;
        self.monitor_origin = nuevo_origin;
        self.monitor_size = nuevo_size;
        if bounds_cambiaron
            || self.processor_cfg.input_width != self.monitor_size.0
            || self.processor_cfg.input_height != self.monitor_size.1
        {
            let mut cfg = self.processor_cfg;
            cfg.input_width = self.monitor_size.0;
            cfg.input_height = self.monitor_size.1;
            let gpu = self.processor.gpu_contexto();
            self.processor =
                GpuVideoProcessor::crear(gpu, cfg).map_err(|err| MambaError::Captura {
                    detalle: format!(
                        "no se pudo reconstruir GpuVideoProcessor tras ACCESS_LOST: {err}"
                    ),
                })?;
            self.processor_cfg = cfg;
            debug!(
                width = cfg.input_width,
                height = cfg.input_height,
                "Procesador GPU DXGI reconstruido tras cambio de modo"
            );
        }
        let grados = rotacion_grados(dup_init.rotation);
        self.processor.establecer_rotacion(grados)?;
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
        if let Err(err) = unsafe {
            self.duplication.GetFrameMoveRects(
                move_bytes,
                self.move_rects_buf.as_mut_ptr(),
                &mut move_required,
            )
        } {
            warn!(
                error = %err,
                required = move_required,
                capacity = move_bytes,
                "GetFrameMoveRects falló o el buffer pre-asignado quedó chico"
            );
        }

        let dirty_bytes =
            u32::try_from(self.dirty_rects_buf.len() * std::mem::size_of::<RECT>()).unwrap_or(0);
        let mut dirty_required = 0u32;
        // SAFETY: `dirty_rects_buf` apunta a memoria pre-asignada válida (cero alocaciones en hot loop).
        if let Err(err) = unsafe {
            self.duplication.GetFrameDirtyRects(
                dirty_bytes,
                self.dirty_rects_buf.as_mut_ptr(),
                &mut dirty_required,
            )
        } {
            warn!(
                error = %err,
                required = dirty_required,
                capacity = dirty_bytes,
                "GetFrameDirtyRects falló o el buffer pre-asignado quedó chico"
            );
            return (dirty_required as usize / std::mem::size_of::<RECT>())
                .min(self.dirty_rects_buf.len());
        }

        (dirty_required as usize / std::mem::size_of::<RECT>()).min(self.dirty_rects_buf.len())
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
            Err(e) if es_dispositivo_perdido(e.code()) => {
                return Err(MambaError::Captura {
                    detalle: format!(
                        "dispositivo DXGI perdido en AcquireNextFrame (código 0x{:08X}): {e}",
                        e.code().0
                    ),
                });
            }
            Err(e) => {
                return Err(MambaError::Captura {
                    detalle: format!(
                        "error en IDXGIOutputDuplication::AcquireNextFrame (código 0x{:08X}): {e}",
                        e.code().0
                    ),
                });
            }
        }

        let _release_guard = DxgiFrameGuard {
            duplication: self.duplication.clone(),
        };

        if frame_info.AccumulatedFrames > 1 {
            self.coalesced_drops = self
                .coalesced_drops
                .saturating_add(u64::from(frame_info.AccumulatedFrames - 1));
        }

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

        let pts = self.clock.ahora_hns()?;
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
    rotation: windows::Win32::Graphics::Dxgi::Common::DXGI_MODE_ROTATION,
}

fn rotacion_grados(rotation: windows::Win32::Graphics::Dxgi::Common::DXGI_MODE_ROTATION) -> u32 {
    if rotation == DXGI_MODE_ROTATION_ROTATE90 {
        90
    } else if rotation == DXGI_MODE_ROTATION_ROTATE180 {
        180
    } else if rotation == DXGI_MODE_ROTATION_ROTATE270 {
        270
    } else {
        0
    }
}

fn es_dispositivo_perdido(code: windows::core::HRESULT) -> bool {
    code == DXGI_ERROR_DEVICE_REMOVED
        || code == DXGI_ERROR_DEVICE_HUNG
        || code == DXGI_ERROR_DEVICE_RESET
        || code == DXGI_ERROR_SESSION_DISCONNECTED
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

    let mut idx = 0u32;

    loop {
        // SAFETY: `EnumOutputs` enumera salidas del adaptador hasta `DXGI_ERROR_NOT_FOUND`.
        let Ok(output) = (unsafe { adapter.EnumOutputs(idx) }) else {
            break;
        };
        idx = idx.saturating_add(1);

        // SAFETY: `GetDesc` obtiene coordenadas y `HMONITOR` de la salida DXGI.
        let Ok(desc) = (unsafe { output.GetDesc() }) else {
            continue;
        };
        let Ok(output1) = output.cast::<IDXGIOutput1>() else {
            continue;
        };

        if desc.Monitor != target_monitor || target_monitor.is_invalid() {
            continue;
        }

        let rc = desc.DesktopCoordinates;
        let width = u32::try_from(rc.right.saturating_sub(rc.left)).unwrap_or(0);
        let height = u32::try_from(rc.bottom.saturating_sub(rc.top)).unwrap_or(0);
        if width < 2 || height < 2 {
            return Err(MambaError::Captura {
                detalle: format!(
                    "el monitor objetivo DXGI reportó dimensiones inválidas: {width}x{height}"
                ),
            });
        }

        // SAFETY: `DuplicateOutput` crea el duplicador sobre el `ID3D11Device` compartido.
        let dup = unsafe { output1.DuplicateOutput(gpu.device()) }.map_err(|e| {
            MambaError::Captura {
                detalle: format!(
                    "IDXGIOutput1::DuplicateOutput falló en monitor objetivo (código 0x{:08X}): {e}",
                    e.code().0
                ),
            }
        })?;
        // SAFETY: `dup` es un duplicador válido recién creado.
        let desc_dup = unsafe { dup.GetDesc() };
        return Ok(DuplicationInit {
            duplication: dup,
            bounds: MonitorBounds {
                origin_x: rc.left,
                origin_y: rc.top,
                width,
                height,
            },
            rotation: desc_dup.Rotation,
        });
    }

    Err(MambaError::Captura {
        detalle: format!(
            "el monitor objetivo (handle 0x{:X}) no pertenece al adaptador gráfico de captura; no se hace fallback silencioso a otro monitor",
            target_monitor.0 as usize
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotacion_dxgi_se_convierte_a_grados() {
        assert_eq!(
            rotacion_grados(windows::Win32::Graphics::Dxgi::Common::DXGI_MODE_ROTATION_IDENTITY),
            0
        );
        assert_eq!(rotacion_grados(DXGI_MODE_ROTATION_ROTATE90), 90);
        assert_eq!(rotacion_grados(DXGI_MODE_ROTATION_ROTATE180), 180);
        assert_eq!(rotacion_grados(DXGI_MODE_ROTATION_ROTATE270), 270);
    }

    #[test]
    fn errores_de_dispositivo_perdido_se_detectan() {
        assert!(es_dispositivo_perdido(DXGI_ERROR_DEVICE_REMOVED));
        assert!(es_dispositivo_perdido(DXGI_ERROR_DEVICE_HUNG));
        assert!(es_dispositivo_perdido(DXGI_ERROR_DEVICE_RESET));
        assert!(es_dispositivo_perdido(DXGI_ERROR_SESSION_DISCONNECTED));
        assert!(!es_dispositivo_perdido(DXGI_ERROR_WAIT_TIMEOUT));
    }
}
