//! Backend primario: **Windows Graphics Capture (WGC)** con `CreateFreeThreaded`,
//! `IsBorderRequired(false)` en Windows 11 y toggle de cursor.
//!
//! 100 % Anti-Cheat Safe: sin DLL injection ni hooks de `Present`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mamba_common::constants::HNS_PER_SECOND;
use mamba_common::error::MambaError;
use mamba_common::media::{CaptureBackendKind, CaptureTargetKind};
use mamba_common::types::Hns;
use tracing::{debug, warn};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, RPC_E_CHANGED_MODE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::core::Interface;

use crate::CaptureSessionConfig;
use crate::FrameSource;
use crate::sys::d3d11::{CapturedGpuFrame, D3D11GpuContext, GpuProcessorConfig, GpuVideoProcessor};
use crate::sys::qpc::QpcClock;

/// Guarda RAII para inicialización WinRT MTA (`RoInitialize` / `RoUninitialize`).
struct WinRtGuard {
    debe_desinicializar: bool,
}

impl WinRtGuard {
    fn inicializar() -> Result<Self, MambaError> {
        // SAFETY: inicializar WinRT en modo multihilo (MTA) es seguro y balanceado por `Drop`.
        let res = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
        match res {
            Ok(()) => Ok(Self {
                debe_desinicializar: true,
            }),
            Err(e) if e.code() == RPC_E_CHANGED_MODE => {
                // RPC_E_CHANGED_MODE: el hilo ya tiene un apartamento COM/WinRT activo.
                Ok(Self {
                    debe_desinicializar: false,
                })
            }
            Err(e) => Err(MambaError::Captura {
                detalle: format!("no se pudo inicializar WinRT (RoInitialize): {e}"),
            }),
        }
    }
}

impl Drop for WinRtGuard {
    fn drop(&mut self) {
        if self.debe_desinicializar {
            // SAFETY: balancea exactamente una llamada exitosa previa a `RoInitialize`.
            unsafe { RoUninitialize() };
        }
    }
}

/// Guarda RAII sobre un evento Win32 (`CreateEventW` / `CloseHandle`).
struct Win32Event {
    handle: HANDLE,
}

// SAFETY: un `HANDLE` de evento Win32 es thread-safe para `SetEvent` / `WaitForSingleObject`.
unsafe impl Send for Win32Event {}
// SAFETY: un `HANDLE` de evento Win32 es sincronizado por el kernel de Windows.
unsafe impl Sync for Win32Event {}

impl Win32Event {
    fn crear_auto_reset() -> Result<Self, MambaError> {
        // SAFETY: crea un evento anónimo auto-reset no señalizado.
        let handle =
            unsafe { CreateEventW(None, false, false, None) }.map_err(|e| MambaError::Captura {
                detalle: format!("no se pudo crear evento Win32 para WGC: {e}"),
            })?;
        Ok(Self { handle })
    }

    fn senalizar(&self) -> windows::core::Result<()> {
        // SAFETY: `self.handle` es un evento Win32 válido propiedad de `self`.
        unsafe { SetEvent(self.handle) }
    }

    fn esperar(&self, timeout_ms: u32) -> bool {
        // SAFETY: espera acotada sobre un evento Win32 válido.
        let wait = unsafe { WaitForSingleObject(self.handle, timeout_ms) };
        wait == WAIT_OBJECT_0
    }
}

impl Drop for Win32Event {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            // SAFETY: `self.handle` fue creado por `CreateEventW` y no tiene otros dueños.
            if let Err(err) = unsafe { CloseHandle(self.handle) } {
                warn!(error = %err, "No se pudo cerrar evento Win32 de WGC");
            }
        }
    }
}

/// Guarda RAII que garantiza `Direct3D11CaptureFrame::Close()` aun ante errores tempranos.
struct CaptureFrameGuard {
    frame: Option<Direct3D11CaptureFrame>,
}

impl CaptureFrameGuard {
    fn nuevo(frame: Direct3D11CaptureFrame) -> Self {
        Self { frame: Some(frame) }
    }

    fn frame(&self) -> Result<&Direct3D11CaptureFrame, MambaError> {
        self.frame.as_ref().ok_or_else(|| MambaError::Captura {
            detalle: "cuadro WGC ya cerrado".to_owned(),
        })
    }

    fn tomar(&mut self) -> Option<Direct3D11CaptureFrame> {
        self.frame.take()
    }
}

impl Drop for CaptureFrameGuard {
    fn drop(&mut self) {
        if let Some(frame) = self.frame.take()
            && let Err(err) = frame.Close()
        {
            warn!(error = %err, "No se pudo cerrar Direct3D11CaptureFrame de WGC");
        }
    }
}

/// Fuente de cuadros primaria usando Windows Graphics Capture (WGC).
pub struct WgcFrameSource {
    _winrt: WinRtGuard,
    winrt_device: IDirect3DDevice,
    _item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    frame_arrived_token: i64,
    closed_token: Option<i64>,
    frame_event: Arc<Win32Event>,
    closed_flag: Arc<AtomicBool>,
    pixel_format: DirectXPixelFormat,
    last_content_size: SizeInt32,
    processor: GpuVideoProcessor,
    processor_cfg: GpuProcessorConfig,
    clock: QpcClock,
    nominal_duration: Hns,
    coalesced_drops: u64,
}

impl WgcFrameSource {
    /// Inicializa WGC sobre la ventana o monitor configurado compartiendo el `ID3D11Device`.
    pub fn crear(gpu: D3D11GpuContext, cfg: &CaptureSessionConfig) -> Result<Self, MambaError> {
        cfg.validar()?;
        let winrt = WinRtGuard::inicializar()?;

        let soportado = GraphicsCaptureSession::IsSupported().map_err(|e| MambaError::Captura {
            detalle: format!("no se pudo consultar GraphicsCaptureSession::IsSupported: {e}"),
        })?;
        if !soportado {
            return Err(MambaError::Captura {
                detalle: "Windows Graphics Capture no está soportado en este sistema".to_owned(),
            });
        }

        let dxgi_device: IDXGIDevice = gpu.device().cast().map_err(|e| MambaError::Captura {
            detalle: format!("no se pudo obtener IDXGIDevice desde D3D11: {e}"),
        })?;

        // SAFETY: `CreateDirect3D11DeviceFromDXGIDevice` envuelve el `IDXGIDevice` sin copiarlo.
        let inspectable =
            unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }.map_err(|e| {
                MambaError::Captura {
                    detalle: format!("no se pudo crear IDirect3DDevice WinRT para WGC: {e}"),
                }
            })?;
        let winrt_device: IDirect3DDevice =
            inspectable.cast().map_err(|e| MambaError::Captura {
                detalle: format!("fallo al convertir IInspectable a IDirect3DDevice: {e}"),
            })?;

        let item = crear_capture_item(cfg)?;
        let size = item.Size().map_err(|e| MambaError::Captura {
            detalle: format!("no se pudo consultar tamaño de GraphicsCaptureItem: {e}"),
        })?;
        let init_w = u32::try_from(size.Width.max(16)).unwrap_or(cfg.output_width);
        let init_h = u32::try_from(size.Height.max(16)).unwrap_or(cfg.output_height);

        // Pedir RGBA16F sólo cuando la fuente es HDR real; SDR usa BGRA8 y salida NV12.
        let pixel_format = if cfg.source_hdr {
            DirectXPixelFormat::R16G16B16A16Float
        } else {
            DirectXPixelFormat::B8G8R8A8UIntNormalized
        };

        let frame_pool =
            Direct3D11CaptureFramePool::CreateFreeThreaded(&winrt_device, pixel_format, 2, size)
                .map_err(|e| MambaError::Captura {
                    detalle: format!(
                        "no se pudo crear Direct3D11CaptureFramePool::CreateFreeThreaded: {e}"
                    ),
                })?;

        let session = frame_pool
            .CreateCaptureSession(&item)
            .map_err(|e| MambaError::Captura {
                detalle: format!("no se pudo crear GraphicsCaptureSession: {e}"),
            })?;

        // Toggle de cursor (soportado desde Win10 2004+)
        if let Err(err) = session.SetIsCursorCaptureEnabled(cfg.capture_cursor) {
            warn!(error = %err, "SetIsCursorCaptureEnabled no soportado en esta compilación de Windows");
        }

        // Ocultar borde amarillo de WGC en Windows 11 (Build 22000+)
        if let Err(err) = session.SetIsBorderRequired(false) {
            warn!(
                error = %err,
                "SetIsBorderRequired(false) no disponible (Windows 10 antiguo); considerar fallback DXGI"
            );
        }

        let frame_event = Arc::new(Win32Event::crear_auto_reset()?);
        let event_cb = Arc::clone(&frame_event);
        // Callback 100 % lock-free y sin alocaciones: solo señaliza el evento Win32.
        let frame_arrived_token = frame_pool
            .FrameArrived(&TypedEventHandler::new(move |_, _| event_cb.senalizar()))
            .map_err(|e| MambaError::Captura {
                detalle: format!("no se pudo suscribir a WGC FrameArrived: {e}"),
            })?;

        let closed_flag = Arc::new(AtomicBool::new(false));
        let closed_cb = Arc::clone(&closed_flag);
        let event_closed = Arc::clone(&frame_event);
        let closed_token = item
            .Closed(&TypedEventHandler::new(move |_, _| {
                closed_cb.store(true, Ordering::Release);
                event_closed.senalizar()
            }))
            .map_err(|e| MambaError::Captura {
                detalle: format!("no se pudo suscribir a WGC Item::Closed: {e}"),
            })?;

        let processor_cfg = GpuProcessorConfig {
            input_width: init_w,
            input_height: init_h,
            output_width: cfg.output_width,
            output_height: cfg.output_height,
            fps: cfg.target_fps,
            stretch_4_3_to_16_9: cfg.stretch_4_3_to_16_9,
            hdr_to_sdr: cfg.tone_map_to_sdr(),
            output_format: cfg.output_pixel_format(),
            pool_size: cfg.texture_pool_size,
        };
        let processor = GpuVideoProcessor::crear(gpu, processor_cfg)?;

        session.StartCapture().map_err(|e| MambaError::Captura {
            detalle: format!("no se pudo iniciar GraphicsCaptureSession::StartCapture: {e}"),
        })?;

        let clock = QpcClock::iniciar()?;
        let nominal_duration = Hns(HNS_PER_SECOND / i64::from(cfg.target_fps.max(1)));

        debug!(
            target = %cfg.target.id,
            width = init_w,
            height = init_h,
            out_w = cfg.output_width,
            out_h = cfg.output_height,
            source_hdr = cfg.source_hdr,
            "Captura WGC iniciada en modo Zero-Copy GPU"
        );

        Ok(Self {
            _winrt: winrt,
            winrt_device,
            _item: item,
            frame_pool,
            session,
            frame_arrived_token,
            closed_token: Some(closed_token),
            frame_event,
            closed_flag,
            pixel_format,
            last_content_size: size,
            processor,
            processor_cfg,
            clock,
            nominal_duration,
            coalesced_drops: 0,
        })
    }

    /// Cantidad de cuadros antiguos descartados por llegar acumulados en el pool WGC.
    #[must_use]
    pub const fn coalesced_drops(&self) -> u64 {
        self.coalesced_drops
    }
}

impl FrameSource for WgcFrameSource {
    type Frame = CapturedGpuFrame;

    fn backend_kind(&self) -> CaptureBackendKind {
        CaptureBackendKind::Wgc
    }

    fn next_frame(&mut self, timeout_ms: u32) -> Result<Option<Self::Frame>, MambaError> {
        if self.closed_flag.load(Ordering::Acquire) {
            return Err(MambaError::Captura {
                detalle: "la ventana o monitor capturado por WGC se cerró".to_owned(),
            });
        }

        // Intentar leer un cuadro pendiente inmediatamente antes de dormir en el evento.
        let frame = match self.frame_pool.TryGetNextFrame() {
            Ok(f) => Some(f),
            Err(_) => {
                if !self.frame_event.esperar(timeout_ms) {
                    return Ok(None);
                }
                if self.closed_flag.load(Ordering::Acquire) {
                    return Err(MambaError::Captura {
                        detalle: "la ventana capturada se cerró durante la grabación".to_owned(),
                    });
                }
                self.frame_pool.TryGetNextFrame().ok()
            }
        };

        let Some(frame) = frame else {
            return Ok(None);
        };
        let mut latest_frame = CaptureFrameGuard::nuevo(frame);

        // Si llegaron múltiples cuadros acumulados, nos quedamos con el más reciente para baja latencia.
        while let Ok(newer) = self.frame_pool.TryGetNextFrame() {
            let anterior = latest_frame.tomar();
            drop(anterior);
            self.coalesced_drops = self.coalesced_drops.saturating_add(1);
            latest_frame = CaptureFrameGuard::nuevo(newer);
        }

        let clock = &mut self.clock;
        let pts = clock.ahora_hns()?;
        let content_size =
            latest_frame
                .frame()?
                .ContentSize()
                .map_err(|e| MambaError::Captura {
                    detalle: format!("error consultando ContentSize de cuadro WGC: {e}"),
                })?;

        if content_size.Width != self.last_content_size.Width
            || content_size.Height != self.last_content_size.Height
        {
            if content_size.Width < 16 || content_size.Height < 16 {
                return Err(MambaError::Captura {
                    detalle: format!(
                        "resize WGC inválido: {}x{}",
                        content_size.Width, content_size.Height
                    ),
                });
            }
            self.frame_pool
                .Recreate(&self.winrt_device, self.pixel_format, 2, content_size)
                .map_err(|e| MambaError::Captura {
                    detalle: format!(
                        "no se pudo recrear Direct3D11CaptureFramePool tras resize a {}x{}: {e}",
                        content_size.Width, content_size.Height
                    ),
                })?;
            self.last_content_size = content_size;
            let mut cfg = self.processor_cfg;
            cfg.input_width = u32::try_from(content_size.Width).unwrap_or(cfg.input_width);
            cfg.input_height = u32::try_from(content_size.Height).unwrap_or(cfg.input_height);
            let gpu = self.processor.gpu_contexto();
            self.processor =
                GpuVideoProcessor::crear(gpu, cfg).map_err(|e| MambaError::Captura {
                    detalle: format!(
                        "no se pudo reconstruir GpuVideoProcessor tras resize a {}x{}: {e}",
                        content_size.Width, content_size.Height
                    ),
                })?;
            self.processor_cfg = cfg;
        }

        let frame_ref = latest_frame.frame()?;
        let surface = frame_ref.Surface().map_err(|e| MambaError::Captura {
            detalle: format!("error obteniendo Surface de cuadro WGC: {e}"),
        })?;

        let access: IDirect3DDxgiInterfaceAccess =
            surface.cast().map_err(|e| MambaError::Captura {
                detalle: format!("error obteniendo IDirect3DDxgiInterfaceAccess: {e}"),
            })?;
        // SAFETY: `IDirect3DDxgiInterfaceAccess::GetInterface` extrae el `ID3D11Texture2D`
        // residente en VRAM directamente sin copiar píxeles al CPU.
        let src_tex: ID3D11Texture2D =
            unsafe { access.GetInterface() }.map_err(|e| MambaError::Captura {
                detalle: format!("error extrayendo ID3D11Texture2D desde WGC: {e}"),
            })?;

        let src_tex = src_tex.clone();
        let resultado = self
            .processor
            .procesar_frame(&src_tex, None, pts, self.nominal_duration);

        // Cierre determinista del frame antes de devolver o propagar errores.
        drop(latest_frame);

        resultado
    }
}

impl Drop for WgcFrameSource {
    fn drop(&mut self) {
        if let Err(err) = self.frame_pool.RemoveFrameArrived(self.frame_arrived_token) {
            warn!(error = %err, "No se pudo desuscribir WGC FrameArrived");
        }
        if let Some(token) = self.closed_token.take()
            && let Err(err) = self._item.RemoveClosed(token)
        {
            warn!(error = %err, "No se pudo desuscribir WGC Item::Closed");
        }
        if let Err(err) = self.session.Close() {
            warn!(error = %err, "No se pudo cerrar GraphicsCaptureSession");
        }
        if let Err(err) = self.frame_pool.Close() {
            warn!(error = %err, "No se pudo cerrar Direct3D11CaptureFramePool");
        }
    }
}

fn crear_capture_item(cfg: &CaptureSessionConfig) -> Result<GraphicsCaptureItem, MambaError> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .map_err(|e| MambaError::Captura {
            detalle: format!("no se pudo obtener factory IGraphicsCaptureItemInterop: {e}"),
        })?;

    match cfg.target.kind {
        CaptureTargetKind::Monitor => {
            let hmonitor = HMONITOR(cfg.target.handle_raw as usize as *mut std::ffi::c_void);
            // SAFETY: `hmonitor` proviene de `EnumDisplayMonitors` y se valida por WinRT.
            unsafe { interop.CreateForMonitor(hmonitor) }.map_err(|e| MambaError::Captura {
                detalle: format!("CreateForMonitor falló para '{}': {e}", cfg.target.title),
            })
        }
        CaptureTargetKind::Window => {
            let hwnd = HWND(cfg.target.handle_raw as usize as *mut std::ffi::c_void);
            // SAFETY: `hwnd` proviene de `EnumWindows` y se valida por WinRT.
            unsafe { interop.CreateForWindow(hwnd) }.map_err(|e| MambaError::Captura {
                detalle: format!("CreateForWindow falló para '{}': {e}", cfg.target.title),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guarda_de_cuadro_wgc_libera_referencia_sin_panico() {
        let mut guard = CaptureFrameGuard { frame: None };
        assert!(guard.frame().is_err());
        assert!(guard.tomar().is_none());
    }
}
