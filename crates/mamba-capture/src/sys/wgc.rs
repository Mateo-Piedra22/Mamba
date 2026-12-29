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
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, WAIT_OBJECT_0};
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
            Err(e) if e.code().0 == -2_147_417_850 => {
                // RPC_E_CHANGED_MODE: el hilo ya tiene un apartamento COM/WinRT activo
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

    fn senalizar(&self) {
        // SAFETY: `self.handle` es un evento Win32 válido propiedad de `self`.
        let _ = unsafe { SetEvent(self.handle) };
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
            let _ = unsafe { CloseHandle(self.handle) };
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
    frame_event: Arc<Win32Event>,
    closed_flag: Arc<AtomicBool>,
    pixel_format: DirectXPixelFormat,
    last_content_size: SizeInt32,
    processor: GpuVideoProcessor,
    clock: QpcClock,
    nominal_duration: Hns,
}

impl WgcFrameSource {
    /// Inicializa WGC sobre la ventana o monitor configurado compartiendo el `ID3D11Device`.
    pub fn crear(gpu: D3D11GpuContext, cfg: &CaptureSessionConfig) -> Result<Self, MambaError> {
        cfg.validar()?;
        let winrt = WinRtGuard::inicializar()?;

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

        let pixel_format = if cfg.hdr_to_sdr {
            DirectXPixelFormat::B8G8R8A8UIntNormalized
        } else {
            DirectXPixelFormat::R16G16B16A16Float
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
        // Callback 100 % lock-free y sin alocaciones: solo señaliza el evento Win32
        frame_pool
            .FrameArrived(&TypedEventHandler::new(move |_, _| {
                event_cb.senalizar();
                Ok(())
            }))
            .map_err(|e| MambaError::Captura {
                detalle: format!("no se pudo suscribir a WGC FrameArrived: {e}"),
            })?;

        let closed_flag = Arc::new(AtomicBool::new(false));
        let closed_cb = Arc::clone(&closed_flag);
        let event_closed = Arc::clone(&frame_event);
        let _ = item.Closed(&TypedEventHandler::new(move |_, _| {
            closed_cb.store(true, Ordering::Release);
            event_closed.senalizar();
            Ok(())
        }));

        let processor = GpuVideoProcessor::crear(
            gpu,
            GpuProcessorConfig {
                input_width: init_w,
                input_height: init_h,
                output_width: cfg.output_width,
                output_height: cfg.output_height,
                fps: cfg.target_fps,
                stretch_4_3_to_16_9: cfg.stretch_4_3_to_16_9,
                hdr_to_sdr: cfg.hdr_to_sdr,
                pool_size: cfg.texture_pool_size,
            },
        )?;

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
            "Captura WGC iniciada en modo Zero-Copy GPU"
        );

        Ok(Self {
            _winrt: winrt,
            winrt_device,
            _item: item,
            frame_pool,
            session,
            frame_event,
            closed_flag,
            pixel_format,
            last_content_size: size,
            processor,
            clock,
            nominal_duration,
        })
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

        // Intentar leer un cuadro pendiente inmediatamente antes de dormir en el evento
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

        // Si llegaron múltiples cuadros acumulados, nos quedamos con el más reciente para baja latencia
        let mut latest_frame = frame;
        while let Ok(newer) = self.frame_pool.TryGetNextFrame() {
            let _ = latest_frame.Close();
            latest_frame = newer;
        }

        let pts = self.clock.ahora_hns();
        let content_size = latest_frame.ContentSize().unwrap_or(self.last_content_size);
        let surface = latest_frame.Surface().map_err(|e| MambaError::Captura {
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

        let result = self
            .processor
            .procesar_frame(&src_tex, None, pts, self.nominal_duration);

        let _ = latest_frame.Close();

        if content_size.Width != self.last_content_size.Width
            || content_size.Height != self.last_content_size.Height
        {
            self.last_content_size = content_size;
            if content_size.Width > 0 && content_size.Height > 0 {
                let _ = self.frame_pool.Recreate(
                    &self.winrt_device,
                    self.pixel_format,
                    2,
                    content_size,
                );
            }
        }

        result
    }
}

impl Drop for WgcFrameSource {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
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
