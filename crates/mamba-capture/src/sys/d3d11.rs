//! Contexto D3D11 multihilo dedicado, pool fijo de texturas NV12/P010 en VRAM
//! y procesador GPU Zero-Copy (`ID3D11VideoProcessor` + shader HLSL HDR → SDR).
//!
//! Invariante absoluta: ninguna textura del pipeline de grabación usa `D3D11_USAGE_STAGING`
//! ni `D3D11_CPU_ACCESS_READ`. Se transfieren **0 bytes de video sin comprimir al CPU**.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mamba_common::error::MambaError;
use mamba_common::media::{
    CaptureTarget, CaptureTargetKind, GpuSurfaceLease, MAX_GPU_TEXTURE_POOL_SIZE,
    MIN_GPU_TEXTURE_POOL_SIZE, VideoPixelFormat,
};
use mamba_common::types::Hns;
use tracing::{debug, warn};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1, D3D_SRV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_UNORDERED_ACCESS,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV,
    D3D11_TEX2D_UAV, D3D11_TEXTURE2D_DESC, D3D11_UAV_DIMENSION_TEXTURE2D,
    D3D11_UNORDERED_ACCESS_VIEW_DESC, D3D11_UNORDERED_ACCESS_VIEW_DESC_0, D3D11_USAGE_DEFAULT,
    D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_RGBA,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_ROTATION,
    D3D11_VIDEO_PROCESSOR_ROTATION_90, D3D11_VIDEO_PROCESSOR_ROTATION_180,
    D3D11_VIDEO_PROCESSOR_ROTATION_270, D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice,
    ID3D11ComputeShader, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11UnorderedAccessView, ID3D11VideoContext,
    ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020,
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_P010,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    IDXGIFactory1,
};
use windows::Win32::Graphics::Gdi::{HMONITOR, MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::core::{Interface, PCSTR};

use crate::geometry::{RectI32, calcular_rect_destino};

/// Shader HLSL `cs_5_0` para tone-mapping HDR (`RGBA16F` scRGB lineal) → SDR (`BGRA8` sRGB)
/// usando aproximación fílmica ACES ejecutada íntegramente en VRAM.
const HLSL_HDR_TO_SDR: &str = r#"
Texture2D<float4> SrcHdr : register(t0);
RWTexture2D<unorm float4> DstSdr : register(u0);

float3 aces_filmic(float3 x) {
    const float a = 2.51;
    const float b = 0.03;
    const float c = 2.43;
    const float d = 0.59;
    const float e = 0.14;
    return saturate((x * (a * x + b)) / (x * (c * x + d) + e));
}

float3 linear_to_srgb(float3 c) {
    float3 lo = c * 12.92;
    float3 hi = 1.055 * pow(max(c, 0.0), 1.0 / 2.4) - 0.055;
    return lerp(lo, hi, step(0.0031308, c));
}

[numthreads(16, 16, 1)]
void main(uint3 tid : SV_DispatchThreadID) {
    uint w, h;
    DstSdr.GetDimensions(w, h);
    if (tid.x >= w || tid.y >= h) {
        return;
    }
    float4 hdr = SrcHdr.Load(int3(tid.xy, 0));
    // Windows scRGB: 1.0 = 80 nits SDR white; neutralizamos NaN/Inf y limitamos picos.
    float3 rgb = hdr.rgb;
    if (any(isnan(rgb)) || any(isinf(rgb))) {
        rgb = float3(0.0, 0.0, 0.0);
    }
    rgb = clamp(rgb, 0.0, 16.0);
    // Exposición SDR de referencia (blanco 80 nits) + curva fílmica ACES.
    float3 mapped = aces_filmic(rgb * 0.65);
    float3 srgb = linear_to_srgb(mapped);
    DstSdr[tid.xy] = float4(srgb, 1.0);
}
"#;

/// Traduce errores DXGI/D3D11 de dispositivo perdido o colgado a errores explícitos.
pub(crate) fn mapear_error_d3d11(contexto: &str, err: &windows::core::Error) -> MambaError {
    let code = err.code();
    if code == DXGI_ERROR_DEVICE_REMOVED
        || code == DXGI_ERROR_DEVICE_HUNG
        || code == DXGI_ERROR_DEVICE_RESET
    {
        MambaError::Captura {
            detalle: format!(
                "{contexto}: dispositivo GPU perdido ({code:?}, {err}); se requiere recrear la sesión"
            ),
        }
    } else {
        MambaError::Captura {
            detalle: format!("{contexto}: {err}"),
        }
    }
}

/// Dispositivo D3D11 multihilo dedicado para captura, procesamiento GPU y encoding zero-copy.
#[derive(Clone)]
pub struct D3D11GpuContext {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
}

impl D3D11GpuContext {
    /// Crea el dispositivo D3D11 por defecto con `VIDEO_SUPPORT | BGRA_SUPPORT` y multihilo.
    pub fn crear() -> Result<Self, MambaError> {
        Self::crear_con_adapter(None)
    }

    /// Crea el dispositivo D3D11 sobre el adaptador DXGI dueño de `monitor`.
    ///
    /// Evita capturar el monitor equivocado en sistemas híbridos/multi-GPU: si el `HMONITOR`
    /// no pertenece a ningún output enumerado devuelve error explícito (sin fallback silencioso).
    pub fn crear_para_monitor(monitor: HMONITOR) -> Result<Self, MambaError> {
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }
            .map_err(|e| mapear_error_d3d11("no se pudo crear IDXGIFactory1", &e))?;
        for adapter_idx in 0..64u32 {
            let Ok(adapter) = (unsafe { factory.EnumAdapters1(adapter_idx) }) else {
                break;
            };
            for output_idx in 0..16u32 {
                let Ok(output) = (unsafe { adapter.EnumOutputs(output_idx) }) else {
                    break;
                };
                let Ok(desc) = (unsafe { output.GetDesc() }) else {
                    continue;
                };
                if desc.Monitor == monitor {
                    let ctx = Self::crear_con_adapter(Some(&adapter))?;
                    debug!(
                        adapter_idx,
                        output_idx,
                        "ID3D11Device creado sobre adaptador dueño del monitor objetivo"
                    );
                    return Ok(ctx);
                }
            }
        }
        Err(MambaError::Captura {
            detalle: format!(
                "el monitor objetivo (HMONITOR=0x{:x}) no pertenece a ningún adaptador DXGI enumerado",
                monitor.0 as usize
            ),
        })
    }

    /// Crea el dispositivo D3D11 en el adaptador dueño del `CaptureTarget` (monitor o ventana).
    pub fn crear_para_target(target: &CaptureTarget) -> Result<Self, MambaError> {
        let monitor = match target.kind {
            CaptureTargetKind::Monitor => {
                if target.handle_raw == 0 {
                    return Err(MambaError::Captura {
                        detalle: "el monitor objetivo no tiene HMONITOR válido".to_owned(),
                    });
                }
                HMONITOR(target.handle_raw as *mut core::ffi::c_void)
            }
            CaptureTargetKind::Window => {
                if target.handle_raw == 0 {
                    return Err(MambaError::Captura {
                        detalle: "la ventana objetivo no tiene HWND válido".to_owned(),
                    });
                }
                let hwnd =
                    windows::Win32::Foundation::HWND(target.handle_raw as *mut core::ffi::c_void);
                // SAFETY: `hwnd` proviene de la enumeración de ventanas y sigue siendo válido.
                unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) }
            }
        };
        Self::crear_para_monitor(monitor)
    }

    fn crear_con_adapter(
        adapter: Option<&windows::Win32::Graphics::Dxgi::IDXGIAdapter1>,
    ) -> Result<Self, MambaError> {
        let flags = D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device = None;
        let mut context = None;
        let mut actual_level = D3D_FEATURE_LEVEL_11_0;
        let driver_type = if adapter.is_some() {
            D3D_DRIVER_TYPE_UNKNOWN
        } else {
            D3D_DRIVER_TYPE_HARDWARE
        };
        let adapter_base: Option<windows::Win32::Graphics::Dxgi::IDXGIAdapter> = match adapter {
            Some(a) => Some(a.cast().map_err(|e| MambaError::Captura {
                detalle: format!("no se pudo obtener IDXGIAdapter del adaptador objetivo: {e}"),
            })?),
            None => None,
        };
        let adapter_param = adapter_base.as_ref();

        // SAFETY: `D3D11CreateDevice` recibe parámetros válidos y devuelve interfaces COM
        // con conteo de referencia administrado por `windows::core::Interface`.
        unsafe {
            D3D11CreateDevice(
                adapter_param,
                driver_type,
                windows::Win32::Foundation::HMODULE::default(),
                flags,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                Some(&mut actual_level),
                Some(&mut context),
            )
        }
        .map_err(|e| MambaError::Captura {
            detalle: format!(
                "no se pudo crear ID3D11Device hardware con VIDEO_SUPPORT | BGRA_SUPPORT: {e}"
            ),
        })?;

        let device = device.ok_or_else(|| MambaError::Captura {
            detalle: "D3D11CreateDevice no devolvió ID3D11Device".to_owned(),
        })?;
        let context = context.ok_or_else(|| MambaError::Captura {
            detalle: "D3D11CreateDevice no devolvió ID3D11DeviceContext".to_owned(),
        })?;

        let multithread: ID3D11Multithread = device.cast().map_err(|e| MambaError::Captura {
            detalle: format!("no se pudo consultar ID3D11Multithread: {e}"),
        })?;
        // SAFETY: activar protección multihilo es obligatorio para compartir el device entre
        // captura (WGC/DXGI) y el codificador hardware (`IMFDXGIDeviceManager`).
        let protegido = unsafe { multithread.SetMultithreadProtected(true) };
        if !protegido.as_bool() {
            // El driver puede negar la protección en adaptadores virtuales/WARP; se registra
            // explícitamente y el pipeline serializa el acceso bajo su propio lock.
            warn!(
                "D3D11 no pudo activar SetMultithreadProtected; acceso serializado por el pipeline"
            );
        }

        debug!(
            ?actual_level,
            adapter = adapter.is_some(),
            "Dispositivo D3D11 multihilo Zero-Copy inicializado"
        );
        Ok(Self { device, context })
    }

    /// Referencia al `ID3D11Device` compartido con el codificador hardware (`IMFDXGIDeviceManager`).
    #[must_use]
    pub const fn device(&self) -> &ID3D11Device {
        &self.device
    }

    /// Referencia al `ID3D11DeviceContext` inmediato.
    #[must_use]
    pub const fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    /// Crea una textura `BGRA8` residente exclusivamente en VRAM (`CPUAccessFlags = 0`)
    /// para pruebas de pipeline Zero-Copy sin staging.
    pub fn crear_textura_vram_bgra8(
        &self,
        width: u32,
        height: u32,
    ) -> Result<ID3D11Texture2D, MambaError> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width.max(16),
            Height: height.max(16),
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex = None;
        // SAFETY: `desc` describe una textura `BGRA8` válida en VRAM sobre `self.device`.
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex)) }.map_err(|e| {
            MambaError::Captura {
                detalle: format!("error creando textura VRAM BGRA8 ({width}x{height}): {e}"),
            }
        })?;
        tex.ok_or_else(|| MambaError::Captura {
            detalle: "CreateTexture2D no devolvió textura VRAM BGRA8".to_owned(),
        })
    }
}

struct PoolInner {
    textures: Vec<ID3D11Texture2D>,
    output_views: Vec<ID3D11VideoProcessorOutputView>,
    in_use: Vec<AtomicBool>,
    width: u32,
    height: u32,
    format: VideoPixelFormat,
}

/// Slot reservado del pool fijo en VRAM; al soltarse (`Drop`), vuelve al pool sin alocar memoria.
pub struct PooledGpuTexture {
    pool: Arc<PoolInner>,
    slot_index: usize,
}

impl PooledGpuTexture {
    /// Textura D3D11 en VRAM lista para ingesta directa en `IMFDXGIDeviceManager`.
    #[must_use]
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.pool.textures[self.slot_index]
    }

    /// Índice del slot del pool (`0..pool_size`).
    #[must_use]
    pub const fn slot_index(&self) -> usize {
        self.slot_index
    }

    /// Ancho de la textura en píxeles.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.pool.width
    }

    /// Alto de la textura en píxeles.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.pool.height
    }

    /// Formato de píxel en VRAM (`Nv12` o `P010`).
    #[must_use]
    pub fn format(&self) -> VideoPixelFormat {
        self.pool.format
    }
}

impl Drop for PooledGpuTexture {
    fn drop(&mut self) {
        self.pool.in_use[self.slot_index].store(false, Ordering::Release);
    }
}

/// Cuadro capturado y procesado 100 % en GPU VRAM con timestamp exacto QPC ([`Hns`]).
pub struct CapturedGpuFrame {
    /// Textura pre-asignada del pool fijo en VRAM (`NV12` o `P010`).
    pub pooled_texture: PooledGpuTexture,
    /// Marca temporal QPC exacta en unidades de `100 ns` (`Hns`).
    pub pts: Hns,
    /// Duración nominal del cuadro en unidades de `100 ns` (`Hns`).
    pub duration: Hns,
}

impl CapturedGpuFrame {
    /// Separa una referencia clonada de la textura y un lease que mantiene ocupado el slot
    /// del pool hasta que el encoder asíncrono libere la superficie.
    ///
    /// El `Arc` del pool sobrevive dentro del lease; el slot no se reutiliza mientras el MFT
    /// no haya terminado de leerlo, evitando carreras de datos en ingesta GPU zero-copy.
    #[must_use]
    pub fn dividir_para_encode(self) -> (ID3D11Texture2D, GpuSurfaceLease) {
        let textura = self.pooled_texture.texture().clone();
        let slot = self.pooled_texture;
        let lease: GpuSurfaceLease = Box::new(move || {
            drop(slot);
        });
        (textura, lease)
    }

    /// Libera explícitamente el slot del pool de forma inmediata (equivalente a `drop`).
    pub fn liberar(self) {
        drop(self.pooled_texture);
    }
}

/// Pool fijo de 4 a 6 texturas NV12/P010 pre-asignadas en VRAM (cero alocaciones por cuadro).
pub struct GpuTexturePool {
    inner: Arc<PoolInner>,
    cursor: usize,
}

impl GpuTexturePool {
    /// Pre-asigna `pool_size` (`4..=6`) texturas VRAM junto a sus `ID3D11VideoProcessorOutputView`.
    pub fn crear(
        device: &ID3D11Device,
        video_device: &ID3D11VideoDevice,
        enumerator: &ID3D11VideoProcessorEnumerator,
        width: u32,
        height: u32,
        format: VideoPixelFormat,
        pool_size: usize,
    ) -> Result<Self, MambaError> {
        if !(MIN_GPU_TEXTURE_POOL_SIZE..=MAX_GPU_TEXTURE_POOL_SIZE).contains(&pool_size) {
            return Err(MambaError::Validacion {
                campo: "texture_pool_size".to_owned(),
                detalle: format!(
                    "el pool debe tener entre {MIN_GPU_TEXTURE_POOL_SIZE} y {MAX_GPU_TEXTURE_POOL_SIZE} texturas"
                ),
            });
        }

        let dxgi_format = match format {
            VideoPixelFormat::P010 => DXGI_FORMAT_P010,
            _ => DXGI_FORMAT_NV12,
        };

        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: dxgi_format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0, // ZERO acceso CPU: garantiza ruta 100 % VRAM
            MiscFlags: 0,
        };

        let pov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };

        let mut textures = Vec::with_capacity(pool_size);
        let mut output_views = Vec::with_capacity(pool_size);
        let mut in_use = Vec::with_capacity(pool_size);

        for _ in 0..pool_size {
            let mut tex = None;
            // SAFETY: `desc` describe una textura NV12/P010 válida en VRAM sobre un device válido.
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }.map_err(|e| {
                MambaError::Captura {
                    detalle: format!(
                        "no se pudo crear textura VRAM del pool ({width}x{height} {format:?}): {e}"
                    ),
                }
            })?;
            let tex = tex.ok_or_else(|| MambaError::Captura {
                detalle: "CreateTexture2D no devolvió textura".to_owned(),
            })?;

            let mut view = None;
            // SAFETY: `tex` pertenece a `device` y es compatible con `enumerator`.
            unsafe {
                video_device.CreateVideoProcessorOutputView(
                    &tex,
                    enumerator,
                    &pov_desc,
                    Some(&mut view),
                )
            }
            .map_err(|e| MambaError::Captura {
                detalle: format!("no se pudo crear ID3D11VideoProcessorOutputView para pool: {e}"),
            })?;
            let view = view.ok_or_else(|| MambaError::Captura {
                detalle: "CreateVideoProcessorOutputView no devolvió vista".to_owned(),
            })?;

            textures.push(tex);
            output_views.push(view);
            in_use.push(AtomicBool::new(false));
        }

        Ok(Self {
            inner: Arc::new(PoolInner {
                textures,
                output_views,
                in_use,
                width,
                height,
                format,
            }),
            cursor: 0,
        })
    }

    /// Intenta reservar el siguiente slot libre sin alocar memoria ni bloquear con mutex.
    #[must_use]
    pub fn adquirir_slot(&mut self) -> Option<PooledGpuTexture> {
        let len = self.inner.in_use.len();
        for offset in 0..len {
            let idx = (self.cursor + offset) % len;
            if self.inner.in_use[idx]
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                self.cursor = (idx + 1) % len;
                return Some(PooledGpuTexture {
                    pool: Arc::clone(&self.inner),
                    slot_index: idx,
                });
            }
        }
        None
    }

    /// Obtiene la vista de salida `ID3D11VideoProcessorOutputView` pre-asignada para un slot.
    #[must_use]
    fn output_view(&self, slot_index: usize) -> &ID3D11VideoProcessorOutputView {
        &self.inner.output_views[slot_index]
    }

    /// Cantidad total de texturas fijas en el pool VRAM.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.inner.textures.len()
    }
}

/// Estado pre-compilado del compute shader HLSL para tone-mapping HDR → SDR en VRAM.
struct HdrToneMapper {
    shader: ID3D11ComputeShader,
    sdr_texture: Option<ID3D11Texture2D>,
    sdr_uav: Option<ID3D11UnorderedAccessView>,
    cached_size: (u32, u32),
    cached_srv: Option<(usize, ID3D11ShaderResourceView)>,
}

impl HdrToneMapper {
    fn compilar(device: &ID3D11Device) -> Result<Self, MambaError> {
        let mut blob = None;
        let mut err_blob = None;
        let entry = c"main";
        let target = c"cs_5_0";

        // SAFETY: `HLSL_HDR_TO_SDR` y los literales C son válidos y terminados en nulo.
        let compile_res = unsafe {
            D3DCompile(
                HLSL_HDR_TO_SDR.as_ptr().cast(),
                HLSL_HDR_TO_SDR.len(),
                PCSTR::null(),
                None,
                None,
                PCSTR(entry.as_ptr().cast()),
                PCSTR(target.as_ptr().cast()),
                0,
                0,
                &mut blob,
                Some(&mut err_blob),
            )
        };

        if let Err(err) = compile_res {
            let msg = err_blob
                .and_then(|b| {
                    // SAFETY: el blob devuelto por D3DCompile contiene un mensaje UTF-8/ASCII válido.
                    let slice = unsafe {
                        std::slice::from_raw_parts(
                            b.GetBufferPointer().cast::<u8>(),
                            b.GetBufferSize(),
                        )
                    };
                    std::str::from_utf8(slice).ok().map(str::to_owned)
                })
                .unwrap_or_else(|| err.to_string());
            return Err(MambaError::Captura {
                detalle: format!("error compilando shader HLSL HDR->SDR: {msg}"),
            });
        }

        let blob = blob.ok_or_else(|| MambaError::Captura {
            detalle: "D3DCompile no devolvió bytecode del shader HDR->SDR".to_owned(),
        })?;

        let mut shader = None;
        // SAFETY: `blob` contiene bytecode DXBC válido compilado por `D3DCompile`.
        unsafe {
            let bytecode = std::slice::from_raw_parts(
                blob.GetBufferPointer().cast::<u8>(),
                blob.GetBufferSize(),
            );
            device.CreateComputeShader(bytecode, None, Some(&mut shader))
        }
        .map_err(|e| MambaError::Captura {
            detalle: format!("no se pudo crear ID3D11ComputeShader HDR->SDR: {e}"),
        })?;

        let shader = shader.ok_or_else(|| MambaError::Captura {
            detalle: "CreateComputeShader no devolvió instancia".to_owned(),
        })?;

        Ok(Self {
            shader,
            sdr_texture: None,
            sdr_uav: None,
            cached_size: (0, 0),
            cached_srv: None,
        })
    }

    fn aplicar(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src_hdr: &ID3D11Texture2D,
        width: u32,
        height: u32,
    ) -> Result<ID3D11Texture2D, MambaError> {
        if self.cached_size != (width, height) || self.sdr_texture.is_none() {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_UNORDERED_ACCESS.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex = None;
            // SAFETY: textura intermedia VRAM (`CPUAccessFlags = 0`) sobre device válido.
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }.map_err(|e| {
                MambaError::Captura {
                    detalle: format!("error creando textura intermedia SDR VRAM: {e}"),
                }
            })?;
            let tex = tex.ok_or_else(|| MambaError::Captura {
                detalle: "CreateTexture2D intermedio SDR no devolvió textura".to_owned(),
            })?;

            let uav_desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_UAV { MipSlice: 0 },
                },
            };
            let mut uav = None;
            // SAFETY: `tex` fue creada con `D3D11_BIND_UNORDERED_ACCESS`.
            unsafe { device.CreateUnorderedAccessView(&tex, Some(&uav_desc), Some(&mut uav)) }
                .map_err(|e| MambaError::Captura {
                    detalle: format!("error creando UAV SDR para tone-mapping HDR: {e}"),
                })?;

            self.sdr_texture = Some(tex);
            self.sdr_uav = uav;
            self.cached_size = (width, height);
        }

        let key = src_hdr.as_raw() as usize;
        if self.cached_srv.as_ref().is_none_or(|(k, _)| *k != key) {
            let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
                ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                    },
                },
            };
            let mut srv = None;
            // SAFETY: `src_hdr` es una textura `DXGI_FORMAT_R16G16B16A16_FLOAT` válida de WGC/DXGI.
            unsafe { device.CreateShaderResourceView(src_hdr, Some(&srv_desc), Some(&mut srv)) }
                .map_err(|e| mapear_error_d3d11("error creando SRV de entrada HDR", &e))?;
            let srv = srv.ok_or_else(|| MambaError::Captura {
                detalle: "CreateShaderResourceView no devolvió SRV de entrada HDR".to_owned(),
            })?;
            self.cached_srv = Some((key, srv));
        }

        let srv = self
            .cached_srv
            .as_ref()
            .map(|(_, srv)| srv.clone())
            .ok_or_else(|| MambaError::Captura {
                detalle: "SRV de entrada HDR no inicializado".to_owned(),
            })?;
        let uav = self.sdr_uav.clone().ok_or_else(|| MambaError::Captura {
            detalle: "UAV intermedio SDR no inicializado".to_owned(),
        })?;

        let srvs = [Some(srv)];
        let uavs = [Some(uav)];
        let groups_x = width.div_ceil(16);
        let groups_y = height.div_ceil(16);

        // SAFETY: shader, SRV y UAV pertenecen al mismo `ID3D11Device` y se desvinculan tras `Dispatch`.
        unsafe {
            context.CSSetShader(&self.shader, None);
            context.CSSetShaderResources(0, Some(&srvs));
            context.CSSetUnorderedAccessViews(0, 1, Some(uavs.as_ptr()), None);
            context.Dispatch(groups_x, groups_y, 1);

            let empty_srv: [Option<ID3D11ShaderResourceView>; 1] = [None];
            let empty_uav: [Option<ID3D11UnorderedAccessView>; 1] = [None];
            context.CSSetShaderResources(0, Some(&empty_srv));
            context.CSSetUnorderedAccessViews(0, 1, Some(empty_uav.as_ptr()), None);
        }

        self.sdr_texture.clone().ok_or_else(|| MambaError::Captura {
            detalle: "textura intermedia SDR no inicializada".to_owned(),
        })
    }
}

/// Parámetros de configuración para inicializar [`GpuVideoProcessor`].
#[derive(Debug, Clone, Copy)]
pub struct GpuProcessorConfig {
    /// Ancho inicial estimado de la fuente de entrada en píxeles.
    pub input_width: u32,
    /// Alto inicial estimado de la fuente de entrada en píxeles.
    pub input_height: u32,
    /// Ancho de salida objetivo en VRAM (múltiplo par).
    pub output_width: u32,
    /// Alto de salida objetivo en VRAM (múltiplo par).
    pub output_height: u32,
    /// Cuadros por segundo objetivo.
    pub fps: u32,
    /// Estira 4:3 → 16:9 en GPU sin barras negras (FiveM PvP).
    pub stretch_4_3_to_16_9: bool,
    /// Aplica tone-mapping HDR → SDR en GPU cuando la entrada es `RGBA16F` (shader HLSL).
    pub hdr_to_sdr: bool,
    /// Formato de píxel real del pool de salida (`NV12` SDR o `P010` HDR nativo).
    pub output_format: VideoPixelFormat,
    /// Cantidad de texturas fijas del pool en VRAM (`4..=6`).
    pub pool_size: usize,
}

/// Procesador de video 100 % GPU (`ID3D11VideoProcessor` + HLSL HDR→SDR + Pool NV12/P010).
pub struct GpuVideoProcessor {
    gpu: D3D11GpuContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    pool: GpuTexturePool,
    hdr_mapper: Option<HdrToneMapper>,
    input_view_cache: Option<(usize, ID3D11VideoProcessorInputView)>,
    output_width: u32,
    output_height: u32,
    stretch_4_3_to_16_9: bool,
    hdr_to_sdr: bool,
    output_format: VideoPixelFormat,
    pool_exhaustions: u64,
    rotation: D3D11_VIDEO_PROCESSOR_ROTATION,
}

impl GpuVideoProcessor {
    /// Inicializa el procesador GPU y pre-asigna el pool fijo de texturas NV12/P010 en VRAM.
    pub fn crear(gpu: D3D11GpuContext, cfg: GpuProcessorConfig) -> Result<Self, MambaError> {
        let GpuProcessorConfig {
            input_width,
            input_height,
            output_width,
            output_height,
            fps,
            stretch_4_3_to_16_9,
            hdr_to_sdr,
            output_format,
            pool_size,
        } = cfg;
        if !matches!(
            output_format,
            VideoPixelFormat::Nv12 | VideoPixelFormat::P010
        ) {
            return Err(MambaError::Validacion {
                campo: "capture.output_format".to_owned(),
                detalle: format!(
                    "el formato de salida GPU debe ser NV12 o P010 (recibido {output_format:?})"
                ),
            });
        }
        let video_device: ID3D11VideoDevice =
            gpu.device().cast().map_err(|e| MambaError::Captura {
                detalle: format!("la GPU no expone ID3D11VideoDevice: {e}"),
            })?;
        let video_context: ID3D11VideoContext =
            gpu.context().cast().map_err(|e| MambaError::Captura {
                detalle: format!("la GPU no expone ID3D11VideoContext: {e}"),
            })?;

        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: windows::Win32::Graphics::Dxgi::Common::DXGI_RATIONAL {
                Numerator: fps.max(1),
                Denominator: 1,
            },
            InputWidth: input_width.max(16),
            InputHeight: input_height.max(16),
            OutputFrameRate: windows::Win32::Graphics::Dxgi::Common::DXGI_RATIONAL {
                Numerator: fps.max(1),
                Denominator: 1,
            },
            OutputWidth: output_width,
            OutputHeight: output_height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };

        // SAFETY: `content_desc` contiene dimensiones válidas sobre un `ID3D11VideoDevice` activo.
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content_desc) }
            .map_err(|e| MambaError::Captura {
                detalle: format!("no se pudo crear ID3D11VideoProcessorEnumerator: {e}"),
            })?;

        // SAFETY: índice de tasa 0 siempre está disponible en el enumerador recién creado.
        let processor =
            unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }.map_err(|e| {
                MambaError::Captura {
                    detalle: format!("no se pudo crear ID3D11VideoProcessor: {e}"),
                }
            })?;

        // Espacios de color por formato de salida; `ID3D11VideoContext1` es preferido y
        // `VideoProcessorSetStreamColorSpace` legacy cubre GPUs antiguas.
        let input_space = if hdr_to_sdr {
            DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
        } else if output_format == VideoPixelFormat::P010 {
            DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709
        } else {
            DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
        };
        let output_space = if output_format == VideoPixelFormat::P010 {
            DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020
        } else {
            DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709
        };
        if let Ok(vc1) = video_context.cast::<ID3D11VideoContext1>() {
            // SAFETY: `processor` pertenece a `video_device` y el stream 0 es el flujo principal.
            unsafe {
                vc1.VideoProcessorSetStreamColorSpace1(&processor, 0, input_space);
                vc1.VideoProcessorSetOutputColorSpace1(&processor, output_space);
            }
        } else {
            // Legacy: YCbCr BT.709 rango limitado (Nominal_Range=1) en stream y salida.
            let legacy = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0x14 };
            // SAFETY: `processor` es válido y `legacy` apunta a una estructura inicializada.
            unsafe {
                video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &legacy);
                video_context.VideoProcessorSetOutputColorSpace(&processor, &legacy);
            }
        }

        let pool = GpuTexturePool::crear(
            gpu.device(),
            &video_device,
            &enumerator,
            output_width,
            output_height,
            output_format,
            pool_size,
        )?;

        let hdr_mapper = if hdr_to_sdr || output_format == VideoPixelFormat::Nv12 {
            // El shader debe existir para cualquier ruta que reciba RGBA16F: no hay
            // degradación silenciosa a color incorrecto (BUG-A6-019).
            Some(HdrToneMapper::compilar(gpu.device())?)
        } else {
            None
        };

        Ok(Self {
            gpu,
            video_device,
            video_context,
            enumerator,
            processor,
            pool,
            hdr_mapper,
            input_view_cache: None,
            output_width,
            output_height,
            stretch_4_3_to_16_9,
            hdr_to_sdr,
            output_format,
            pool_exhaustions: 0,
            rotation: D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY,
        })
    }

    /// Configura la rotación de pantalla (DXGI) en el `VideoProcessor` antes del `Blt`.
    pub fn establecer_rotacion(&mut self, grados: u32) -> Result<(), MambaError> {
        self.rotation = match grados {
            0 => D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY,
            90 => D3D11_VIDEO_PROCESSOR_ROTATION_90,
            180 => D3D11_VIDEO_PROCESSOR_ROTATION_180,
            270 => D3D11_VIDEO_PROCESSOR_ROTATION_270,
            otro => {
                return Err(MambaError::Captura {
                    detalle: format!("rotación DXGI no soportada: {otro}°"),
                });
            }
        };
        Ok(())
    }

    /// Devuelve el formato real del pool de salida (`NV12`/`P010`).
    #[must_use]
    pub const fn output_format(&self) -> VideoPixelFormat {
        self.output_format
    }

    /// Cantidad de cuadros descartados por pool agotado (backpressure del encoder).
    #[must_use]
    pub const fn pool_exhaustions(&self) -> u64 {
        self.pool_exhaustions
    }

    /// Contexto GPU clonable para recrear el procesador tras un resize de la fuente.
    #[must_use]
    pub fn gpu_contexto(&self) -> D3D11GpuContext {
        self.gpu.clone()
    }

    /// Convierte, escala y (opcionalmente) estira 4:3→16:9 / aplica HDR→SDR sobre `src_texture`
    /// volcando el resultado en el siguiente slot libre del pool NV12/P010 en VRAM.
    ///
    /// Devuelve `Ok(None)` si todos los slots del pool están ocupados por el encoder (backpressure).
    pub fn procesar_frame(
        &mut self,
        src_texture: &ID3D11Texture2D,
        src_crop: Option<RectI32>,
        pts: Hns,
        duration: Hns,
    ) -> Result<Option<CapturedGpuFrame>, MambaError> {
        let Some(slot) = self.pool.adquirir_slot() else {
            self.pool_exhaustions = self.pool_exhaustions.saturating_add(1);
            return Ok(None);
        };

        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `src_texture` es una textura D3D11 válida en VRAM.
        unsafe { src_texture.GetDesc(&mut src_desc) };

        let effective_src = if src_desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT && self.hdr_to_sdr
        {
            let mapper = self
                .hdr_mapper
                .as_mut()
                .ok_or_else(|| MambaError::Captura {
                    detalle: "llegó un cuadro HDR RGBA16F sin tone-mapper HLSL disponible"
                        .to_owned(),
                })?;
            mapper.aplicar(
                self.gpu.device(),
                self.gpu.context(),
                src_texture,
                src_desc.Width,
                src_desc.Height,
            )?
        } else {
            src_texture.clone()
        };
        let effective_key = effective_src.as_raw() as usize;

        let src_rect =
            src_crop.unwrap_or_else(|| RectI32::desde_tamano(src_desc.Width, src_desc.Height));
        let src_w = u32::try_from(src_rect.width().max(1)).unwrap_or(src_desc.Width);
        let src_h = u32::try_from(src_rect.height().max(1)).unwrap_or(src_desc.Height);

        let dst_rect = calcular_rect_destino(
            src_w,
            src_h,
            self.output_width,
            self.output_height,
            self.stretch_4_3_to_16_9,
        );

        if self
            .input_view_cache
            .as_ref()
            .is_none_or(|(key, _)| *key != effective_key)
        {
            let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };

            let mut in_view = None;
            // SAFETY: `effective_src` pertenece al mismo `ID3D11Device` y es compatible con `enumerator`.
            unsafe {
                self.video_device.CreateVideoProcessorInputView(
                    &effective_src,
                    &self.enumerator,
                    &in_view_desc,
                    Some(&mut in_view),
                )
            }
            .map_err(|e| {
                mapear_error_d3d11(
                    &format!(
                        "no se pudo crear ID3D11VideoProcessorInputView (fmt={:?})",
                        src_desc.Format
                    ),
                    &e,
                )
            })?;
            let in_view = in_view.ok_or_else(|| MambaError::Captura {
                detalle: "CreateVideoProcessorInputView no devolvió vista".to_owned(),
            })?;
            self.input_view_cache = Some((effective_key, in_view));
        }
        let in_view = self
            .input_view_cache
            .as_ref()
            .map(|(_, view)| view.clone())
            .ok_or_else(|| MambaError::Captura {
                detalle: "caché de input views sin vista inicializada".to_owned(),
            })?;

        let win_src = RECT {
            left: src_rect.left,
            top: src_rect.top,
            right: src_rect.right,
            bottom: src_rect.bottom,
        };
        let win_dst = RECT {
            left: dst_rect.left,
            top: dst_rect.top,
            right: dst_rect.right,
            bottom: dst_rect.bottom,
        };
        let win_target = RECT {
            left: 0,
            top: 0,
            right: i32::try_from(self.output_width).unwrap_or(i32::MAX),
            bottom: i32::try_from(self.output_height).unwrap_or(i32::MAX),
        };
        let fondo_negro = D3D11_VIDEO_COLOR {
            Anonymous: D3D11_VIDEO_COLOR_0 {
                RGBA: D3D11_VIDEO_COLOR_RGBA {
                    R: 0.0,
                    G: 0.0,
                    B: 0.0,
                    A: 1.0,
                },
            },
        };

        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: std::mem::ManuallyDrop::new(Some(in_view)),
            ..Default::default()
        };
        let streams = [stream];
        let out_view = self.pool.output_view(slot.slot_index());

        // SAFETY: todas las vistas pertenecen al mismo `ID3D11VideoDevice`; liberamos
        // explícitamente el `ManuallyDrop` de `pInputSurface` inmediatamente después del Blt.
        let blt_res = unsafe {
            self.video_context.VideoProcessorSetOutputBackgroundColor(
                &self.processor,
                false,
                &fondo_negro,
            );
            self.video_context.VideoProcessorSetStreamRotation(
                &self.processor,
                0,
                self.rotation != D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY,
                self.rotation,
            );
            self.video_context.VideoProcessorSetStreamSourceRect(
                &self.processor,
                0,
                true,
                Some(&win_src),
            );
            self.video_context.VideoProcessorSetStreamDestRect(
                &self.processor,
                0,
                true,
                Some(&win_dst),
            );
            self.video_context.VideoProcessorSetOutputTargetRect(
                &self.processor,
                true,
                Some(&win_target),
            );
            let res = self
                .video_context
                .VideoProcessorBlt(&self.processor, out_view, 0, &streams);
            let [mut s] = streams;
            std::mem::ManuallyDrop::drop(&mut s.pInputSurface);
            res
        };

        blt_res.map_err(|e| mapear_error_d3d11("error en VideoProcessorBlt GPU", &e))?;

        Ok(Some(CapturedGpuFrame {
            pooled_texture: slot,
            pts,
            duration,
        }))
    }

    /// Devuelve la capacidad fija del pool de texturas en VRAM.
    #[must_use]
    pub fn pool_capacity(&self) -> usize {
        self.pool.capacity()
    }
}

/// Convierte un [`DXGI_FORMAT`] de entrada a [`VideoPixelFormat`].
#[must_use]
pub fn dxgi_format_a_pixel_format(fmt: DXGI_FORMAT) -> VideoPixelFormat {
    match fmt {
        DXGI_FORMAT_R16G16B16A16_FLOAT => VideoPixelFormat::Rgba16Float,
        DXGI_FORMAT_P010 => VideoPixelFormat::P010,
        DXGI_FORMAT_NV12 => VideoPixelFormat::Nv12,
        _ => VideoPixelFormat::Bgra8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crea_contexto_d3d11_y_procesa_bgra_y_hdr_en_vram_sin_copias_cpu() -> Result<(), MambaError> {
        let gpu = D3D11GpuContext::crear()?;
        let mut proc = match GpuVideoProcessor::crear(
            gpu.clone(),
            GpuProcessorConfig {
                input_width: 1440,
                input_height: 1080,
                output_width: 1920,
                output_height: 1080,
                fps: 60,
                stretch_4_3_to_16_9: true,
                hdr_to_sdr: true,
                output_format: VideoPixelFormat::Nv12,
                pool_size: 5,
            },
        ) {
            Ok(p) => p,
            Err(err) if err.to_string().contains("ID3D11VideoDevice") => {
                // Los runners virtualizados (ej. GitHub Actions WARP) no exponen ID3D11VideoDevice.
                eprintln!(
                    "Aviso: omitiendo validación de ID3D11VideoProcessor en adaptador sin GPU de video: {err}"
                );
                return Ok(());
            }
            Err(err) => return Err(err),
        };
        assert_eq!(proc.pool_capacity(), 5);

        // Creamos textura BGRA8 1440x1080 en VRAM (4:3 FiveM PvP) y verificamos Blt -> NV12 1920x1080
        let bgra_desc = D3D11_TEXTURE2D_DESC {
            Width: 1440,
            Height: 1080,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut src_bgra = None;
        // SAFETY: textura de prueba válida en VRAM.
        unsafe {
            gpu.device()
                .CreateTexture2D(&bgra_desc, None, Some(&mut src_bgra))
        }
        .map_err(|e| MambaError::Captura {
            detalle: format!("error creando textura BGRA de prueba: {e}"),
        })?;
        let src_bgra = src_bgra.ok_or_else(|| MambaError::Captura {
            detalle: "sin textura BGRA de prueba".to_owned(),
        })?;

        let frame1 = proc.procesar_frame(&src_bgra, None, Hns(0), Hns(166_667))?;
        assert!(frame1.is_some());
        if let Some(f) = &frame1 {
            assert_eq!(f.pooled_texture.width(), 1920);
            assert_eq!(f.pooled_texture.height(), 1080);
            assert_eq!(f.pooled_texture.format(), VideoPixelFormat::Nv12);
        }

        // También probamos entrada HDR RGBA16F -> compute shader HLSL -> NV12 SDR en VRAM
        let hdr_desc = D3D11_TEXTURE2D_DESC {
            Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
            ..bgra_desc
        };
        let mut src_hdr = None;
        // SAFETY: textura HDR de prueba válida en VRAM.
        unsafe {
            gpu.device()
                .CreateTexture2D(&hdr_desc, None, Some(&mut src_hdr))
        }
        .map_err(|e| MambaError::Captura {
            detalle: format!("error creando textura HDR de prueba: {e}"),
        })?;
        let src_hdr = src_hdr.ok_or_else(|| MambaError::Captura {
            detalle: "sin textura HDR de prueba".to_owned(),
        })?;

        let frame2 = proc.procesar_frame(&src_hdr, None, Hns(166_667), Hns(166_667))?;
        assert!(frame2.is_some());

        Ok(())
    }
}
