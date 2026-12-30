//! Cápsula HUD nativa en **Direct2D + DirectComposition** (`WS_EX_LAYERED | WS_EX_TRANSPARENT |
//! WS_EX_TOPMOST | WS_EX_NOACTIVATE`) con **`SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`**.
//!
//! Cero hooks a DirectX/Vulkan del juego, < 1 MB de VRAM y 100 % invisible en la grabación.

use mamba_common::config::HudCorner;
use mamba_common::error::MambaError;
use tracing::{info, warn};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1,
    D2D1_DEBUG_LEVEL_NONE, D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_FACTORY_OPTIONS,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_ROUNDED_RECT, D2D1CreateFactory, ID2D1Bitmap1,
    ID2D1Device, ID2D1DeviceContext, ID2D1Factory1, ID2D1SolidColorBrush,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2,
    IDXGISurface, IDXGISwapChain1,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetSystemMetrics, GetWindowDisplayAffinity,
    HWND_TOPMOST, RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOWNOACTIVATE,
    SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowDisplayAffinity, SetWindowPos, ShowWindow,
    WDA_EXCLUDEFROMCAPTURE, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{Interface, PCWSTR};

use crate::model::{
    COLOR_SURFACE_OBSIDIAN, COLOR_TEXT_PRIMARY, COLOR_TEXT_SECONDARY, HudColorRgba, HudRenderPlan,
};
use crate::renderer::HudRenderer;
use crate::sys::to_wide_null;

const HUD_SURFACE_WIDTH: u32 = 520;
const HUD_SURFACE_HEIGHT: u32 = 56;

/// Guarda RAII para COM en el hilo de composición del HUD.
struct ComStaGuard(bool);

impl ComStaGuard {
    fn init() -> Self {
        // SAFETY: Inicializa COM en modo STA para la ventana DirectComposition del hilo HUD.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        Self(hr.is_ok())
    }
}

impl Drop for ComStaGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: Emparejado con `CoInitializeEx` exitoso en este mismo hilo.
            unsafe { CoUninitialize() };
        }
    }
}

/// Renderizador nativo Direct2D + DirectComposition con exclusión de captura garantizada.
pub struct DirectCompositionHudRenderer {
    _com: ComStaGuard,
    hwnd: HWND,
    exclude_from_capture: bool,
    _d3d_device: ID3D11Device,
    _d2d_factory: ID2D1Factory1,
    _d2d_device: ID2D1Device,
    d2d_context: ID2D1DeviceContext,
    _dwrite_factory: IDWriteFactory,
    text_format: IDWriteTextFormat,
    swap_chain: IDXGISwapChain1,
    _target_bitmap: ID2D1Bitmap1,
    dcomp_device: IDCompositionDevice,
    _dcomp_target: IDCompositionTarget,
    _dcomp_visual: IDCompositionVisual,
    brush_fondo: ID2D1SolidColorBrush,
    brush_borde: ID2D1SolidColorBrush,
    brush_punto: ID2D1SolidColorBrush,
    brush_texto: ID2D1SolidColorBrush,
    brush_badge: ID2D1SolidColorBrush,
}

impl DirectCompositionHudRenderer {
    /// Crea la ventana click-through, aplica `WDA_EXCLUDEFROMCAPTURE` y arma DirectComposition.
    pub fn crear() -> Result<Self, MambaError> {
        let com = ComStaGuard::init();

        // SAFETY: Obtiene el módulo del ejecutable actual para registrar la clase Win32 del HUD.
        let hmodule = unsafe { GetModuleHandleW(None) }.map_err(|e| MambaError::Hud {
            detalle: format!("error obteniendo HINSTANCE para HUD: {e}"),
        })?;
        let hinstance = HINSTANCE(hmodule.0);

        let class_name = to_wide_null("MambaHudDirectCompositionPillClass");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(hud_wnd_proc),
            hInstance: hinstance,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..WNDCLASSW::default()
        };
        // SAFETY: `wc` es válido y apunta a `hud_wnd_proc` y una cadena UTF-16 terminada en nulo.
        let _ = unsafe { RegisterClassW(&wc) };

        let title = to_wide_null("Mamba HUD");
        let ex_style =
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;

        // SAFETY: Crea una ventana click-through sin foco ni bordes para composición DirectComposition.
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_POPUP,
                0,
                0,
                HUD_SURFACE_WIDTH as i32,
                HUD_SURFACE_HEIGHT as i32,
                None,
                None,
                Some(hinstance),
                None,
            )
        }
        .map_err(|e| MambaError::Hud {
            detalle: format!("no se pudo crear ventana HUD DirectComposition: {e}"),
        })?;

        // CRÍTICO: Excluir 100 % de WGC / DXGI capture mediante WDA_EXCLUDEFROMCAPTURE
        // SAFETY: `hwnd` pertenece a este proceso y a este hilo.
        if let Err(err) = unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) } {
            // SAFETY: Limpiamos la ventana inmediatamente si falla el requisito de seguridad.
            let _ = unsafe { DestroyWindow(hwnd) };
            return Err(MambaError::Hud {
                detalle: format!(
                    "SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) falló; HUD deshabilitado por seguridad: {err}"
                ),
            });
        }

        let mut affinity: u32 = 0;
        // SAFETY: Verificamos explícitamente que Windows confirmó `WDA_EXCLUDEFROMCAPTURE`.
        let confirmed = unsafe { GetWindowDisplayAffinity(hwnd, &mut affinity) }.is_ok()
            && affinity == WDA_EXCLUDEFROMCAPTURE.0;
        if !confirmed {
            // SAFETY: Destruimos la ventana si el sistema no confirmó la afinidad de exclusión.
            let _ = unsafe { DestroyWindow(hwnd) };
            return Err(MambaError::Hud {
                detalle: "el sistema no confirmó WDA_EXCLUDEFROMCAPTURE en la ventana HUD"
                    .to_owned(),
            });
        }

        // Creamos D3D11 Device (Hardware con fallback WARP si el runner es headless sin GPU)
        let d3d_device = crear_d3d11_para_hud()?;
        let dxgi_device: IDXGIDevice = d3d_device.cast().map_err(|e| MambaError::Hud {
            detalle: format!("error obteniendo IDXGIDevice para HUD: {e}"),
        })?;

        // SAFETY: Crea fábrica DXGI 2 para `CreateSwapChainForComposition`.
        let dxgi_factory: IDXGIFactory2 = unsafe {
            CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))
        }
        .map_err(|e| MambaError::Hud {
            detalle: format!("error creando IDXGIFactory2 para HUD: {e}"),
        })?;

        let swap_desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: HUD_SURFACE_WIDTH,
            Height: HUD_SURFACE_HEIGHT,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
            Flags: 0,
        };

        // SAFETY: Crea swap chain premultiplicado para composición transparente con DirectComposition.
        let swap_chain =
            unsafe { dxgi_factory.CreateSwapChainForComposition(&d3d_device, &swap_desc, None) }
                .map_err(|e| MambaError::Hud {
                    detalle: format!("error en CreateSwapChainForComposition: {e}"),
                })?;

        // Direct2D 1.1 sobre el mismo dispositivo DXGI
        let d2d_options = D2D1_FACTORY_OPTIONS {
            debugLevel: D2D1_DEBUG_LEVEL_NONE,
        };
        // SAFETY: Crea fábrica Direct2D single-threaded para este hilo dedicado del HUD.
        let d2d_factory: ID2D1Factory1 =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, Some(&d2d_options)) }
                .map_err(|e| MambaError::Hud {
                    detalle: format!("error creando ID2D1Factory1: {e}"),
                })?;

        // SAFETY: Enlaza Direct2D con `dxgi_device`.
        let d2d_device =
            unsafe { d2d_factory.CreateDevice(&dxgi_device) }.map_err(|e| MambaError::Hud {
                detalle: format!("error creando ID2D1Device: {e}"),
            })?;
        // SAFETY: Crea contexto Direct2D para dibujar cápsula y texto.
        let d2d_context =
            unsafe { d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE) }.map_err(
                |e| MambaError::Hud {
                    detalle: format!("error creando ID2D1DeviceContext: {e}"),
                },
            )?;

        // Cacheamos los brushes por color base; se actualizan con `SetColor` en cada dibujo
        // (cero recreación de recursos D2D por frame, PRB-A7-030).
        let color_base = D2D1_COLOR_F {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        };
        // SAFETY: El contexto y el color base son válidos para crear brushes persistentes.
        let brush_fondo =
            unsafe { d2d_context.CreateSolidColorBrush(&color_base, None) }.map_err(|e| {
                MambaError::Hud {
                    detalle: format!("error creando brush de fondo HUD: {e}"),
                }
            })?;
        // SAFETY: Ídem brush persistente de borde.
        let brush_borde =
            unsafe { d2d_context.CreateSolidColorBrush(&color_base, None) }.map_err(|e| {
                MambaError::Hud {
                    detalle: format!("error creando brush de borde HUD: {e}"),
                }
            })?;
        // SAFETY: Ídem brush persistente de punto indicador.
        let brush_punto =
            unsafe { d2d_context.CreateSolidColorBrush(&color_base, None) }.map_err(|e| {
                MambaError::Hud {
                    detalle: format!("error creando brush de punto HUD: {e}"),
                }
            })?;
        // SAFETY: Ídem brush persistente de texto principal.
        let brush_texto =
            unsafe { d2d_context.CreateSolidColorBrush(&color_base, None) }.map_err(|e| {
                MambaError::Hud {
                    detalle: format!("error creando brush de texto HUD: {e}"),
                }
            })?;
        // SAFETY: Ídem brush persistente de badge secundario.
        let brush_badge =
            unsafe { d2d_context.CreateSolidColorBrush(&color_base, None) }.map_err(|e| {
                MambaError::Hud {
                    detalle: format!("error creando brush de badge HUD: {e}"),
                }
            })?;

        // SAFETY: Obtiene el backbuffer DXGI como `IDXGISurface` para enlazarlo al contexto D2D.
        let backbuffer: IDXGISurface =
            unsafe { swap_chain.GetBuffer(0) }.map_err(|e| MambaError::Hud {
                detalle: format!("error obteniendo backbuffer del HUD: {e}"),
            })?;

        let bmp_props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
            ..D2D1_BITMAP_PROPERTIES1::default()
        };
        // SAFETY: Crea bitmap Direct2D respaldado por el backbuffer DXGI del swap chain.
        let target_bitmap =
            unsafe { d2d_context.CreateBitmapFromDxgiSurface(&backbuffer, Some(&bmp_props)) }
                .map_err(|e| MambaError::Hud {
                    detalle: format!("error en CreateBitmapFromDxgiSurface: {e}"),
                })?;
        // SAFETY: Asigna `target_bitmap` como render target del contexto Direct2D.
        unsafe {
            d2d_context.SetTarget(&target_bitmap);
        }

        // DirectWrite para texto nítido con tipografía de interfaz
        // SAFETY: Crea fábrica DirectWrite compartida.
        let dwrite_factory: IDWriteFactory = unsafe {
            DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
        }
        .map_err(|e| MambaError::Hud {
            detalle: format!("error creando IDWriteFactory: {e}"),
        })?;
        let font_family = to_wide_null("Segoe UI");
        let locale = to_wide_null("es-AR");
        // SAFETY: Crea formato de texto DirectWrite válido.
        let text_format = unsafe {
            dwrite_factory.CreateTextFormat(
                PCWSTR(font_family.as_ptr()),
                None,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                14.0,
                PCWSTR(locale.as_ptr()),
            )
        }
        .map_err(|e| MambaError::Hud {
            detalle: format!("error creando IDWriteTextFormat: {e}"),
        })?;
        // SAFETY: Configura alineación centrada verticalmente y alineada al inicio horizontalmente.
        unsafe {
            let _ = text_format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            let _ = text_format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
        }

        // DirectComposition: enlaza el visual con el SwapChain sobre el HWND
        // SAFETY: Crea `IDCompositionDevice` sobre el `dxgi_device`.
        let dcomp_device: IDCompositionDevice = unsafe { DCompositionCreateDevice(&dxgi_device) }
            .map_err(|e| MambaError::Hud {
            detalle: format!("error creando IDCompositionDevice: {e}"),
        })?;
        // SAFETY: Crea target de composición para `hwnd` en modo topmost.
        let dcomp_target =
            unsafe { dcomp_device.CreateTargetForHwnd(hwnd, true) }.map_err(|e| {
                MambaError::Hud {
                    detalle: format!("error en CreateTargetForHwnd: {e}"),
                }
            })?;
        // SAFETY: Crea visual raíz y le asigna el swap chain premultiplicado.
        let dcomp_visual = unsafe { dcomp_device.CreateVisual() }.map_err(|e| MambaError::Hud {
            detalle: format!("error en CreateVisual: {e}"),
        })?;
        // SAFETY: Enlaza contenido, raíz y confirma la transacción DirectComposition.
        unsafe {
            dcomp_visual
                .SetContent(&swap_chain)
                .map_err(|e| MambaError::Hud {
                    detalle: format!("error en SetContent de DirectComposition: {e}"),
                })?;
            dcomp_target
                .SetRoot(&dcomp_visual)
                .map_err(|e| MambaError::Hud {
                    detalle: format!("error en SetRoot de DirectComposition: {e}"),
                })?;
            dcomp_device.Commit().map_err(|e| MambaError::Hud {
                detalle: format!("error en Commit de DirectComposition: {e}"),
            })?;
        }

        info!("Cápsula HUD Direct2D + DirectComposition inicializada con WDA_EXCLUDEFROMCAPTURE");

        Ok(Self {
            _com: com,
            hwnd,
            exclude_from_capture: true,
            _d3d_device: d3d_device,
            _d2d_factory: d2d_factory,
            _d2d_device: d2d_device,
            d2d_context,
            _dwrite_factory: dwrite_factory,
            text_format,
            swap_chain,
            _target_bitmap: target_bitmap,
            dcomp_device,
            _dcomp_target: dcomp_target,
            _dcomp_visual: dcomp_visual,
            brush_fondo,
            brush_borde,
            brush_punto,
            brush_texto,
            brush_badge,
        })
    }

    fn posicionar_ventana(&self, plan: &HudRenderPlan) {
        // SAFETY: `GetSystemMetrics` consulta dimensiones del monitor principal.
        let screen_w = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(640);
        let screen_h = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(480);

        let w = plan.width_px.clamp(160, HUD_SURFACE_WIDTH as i32);
        let h = plan.height_px.clamp(32, HUD_SURFACE_HEIGHT as i32);

        let (x, y) = match plan.corner {
            HudCorner::TopLeft => (plan.offset_x, plan.offset_y),
            HudCorner::TopRight => (screen_w - w - plan.offset_x, plan.offset_y),
            HudCorner::BottomLeft => (plan.offset_x, screen_h - h - plan.offset_y),
            HudCorner::BottomRight => (screen_w - w - plan.offset_x, screen_h - h - plan.offset_y),
        };

        // SAFETY: Mueve y muestra la ventana sin robar el foco del juego (`SWP_NOACTIVATE`).
        if let Err(err) = unsafe {
            SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )
        } {
            warn!(error = %err, "Error posicionando cápsula HUD");
        }
    }

    fn dibujar_capsula(&self, plan: &HudRenderPlan) -> Result<(), MambaError> {
        let w = (plan.width_px.clamp(160, HUD_SURFACE_WIDTH as i32)) as f32;
        let h = (plan.height_px.clamp(32, HUD_SURFACE_HEIGHT as i32)) as f32;
        let alpha = plan.opacity.clamp(0.2, 1.0);

        let bg_color = d2d_color(COLOR_SURFACE_OBSIDIAN, alpha);
        let border_color = d2d_color(plan.border_color, alpha);
        let dot_color = d2d_color(plan.dot_color, alpha);
        let text_color = d2d_color(COLOR_TEXT_PRIMARY, alpha);
        let badge_color = d2d_color(COLOR_TEXT_SECONDARY, alpha);

        // SAFETY: Todos los recursos D2D1 pertenecen a este hilo y `BeginDraw`/`EndDraw` están pareados.
        unsafe {
            self.d2d_context.BeginDraw();
            self.d2d_context.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));

            // Reutilizamos los brushes persistentes actualizando sólo su color (cero allocs).
            self.brush_fondo.SetColor(&bg_color);
            self.brush_borde.SetColor(&border_color);
            self.brush_punto.SetColor(&dot_color);
            self.brush_texto.SetColor(&text_color);
            self.brush_badge.SetColor(&badge_color);

            let pill = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: 1.0,
                    top: 1.0,
                    right: w - 1.0,
                    bottom: h - 1.0,
                },
                radiusX: h * 0.45,
                radiusY: h * 0.45,
            };
            self.d2d_context
                .FillRoundedRectangle(&pill, &self.brush_fondo);
            self.d2d_context
                .DrawRoundedRectangle(&pill, &self.brush_borde, 1.25, None);

            // Indicador circular luminoso (Venom / REC / Warn) como círculo redondeado exacto
            let r = 5.0_f32;
            let cx = 18.0_f32;
            let cy = h * 0.5;
            let dot = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: cx - r,
                    top: cy - r,
                    right: cx + r,
                    bottom: cy + r,
                },
                radiusX: r,
                radiusY: r,
            };
            self.d2d_context
                .FillRoundedRectangle(&dot, &self.brush_punto);

            // Texto principal
            let mut label = plan.primary_text.clone();
            if let Some(badge) = &plan.secondary_badge {
                label.push_str("  ·  ");
                label.push_str(badge);
            }
            let wide: Vec<u16> = label.encode_utf16().collect();
            let layout_rect = D2D_RECT_F {
                left: 32.0,
                top: 0.0,
                right: w - 14.0,
                bottom: h,
            };
            let brush_to_use = if plan.secondary_badge.is_some() && plan.primary_text.is_empty() {
                &self.brush_badge
            } else {
                &self.brush_texto
            };
            self.d2d_context.DrawText(
                &wide,
                &self.text_format,
                &layout_rect,
                brush_to_use,
                Default::default(),
                Default::default(),
            );

            self.d2d_context
                .EndDraw(None, None)
                .map_err(|e| MambaError::Hud {
                    detalle: format!("error en EndDraw Direct2D del HUD: {e}"),
                })?;

            self.swap_chain
                .Present(1, Default::default())
                .ok()
                .map_err(|e| MambaError::Hud {
                    detalle: format!("error en Present del swap chain HUD: {e}"),
                })?;

            self.dcomp_device.Commit().map_err(|e| MambaError::Hud {
                detalle: format!("error en Commit DirectComposition del HUD: {e}"),
            })?;
        }

        Ok(())
    }
}

impl HudRenderer for DirectCompositionHudRenderer {
    fn apply_plan(&mut self, plan: &HudRenderPlan) -> Result<(), MambaError> {
        if !plan.visible {
            // SAFETY: Oculta la ventana sin alterar el foco del usuario.
            let _ = unsafe { ShowWindow(self.hwnd, SW_HIDE) };
            return Ok(());
        }

        self.posicionar_ventana(plan);
        self.dibujar_capsula(plan)?;
        // SAFETY: Muestra la cápsula sin activarla (`SW_SHOWNOACTIVATE`).
        let _ = unsafe { ShowWindow(self.hwnd, SW_SHOWNOACTIVATE) };
        Ok(())
    }

    fn exclude_from_capture_applied(&self) -> bool {
        self.exclude_from_capture
    }

    fn close(&mut self) {
        if !self.hwnd.0.is_null() {
            // SAFETY: Destruye la ventana HUD en el hilo que la creó.
            if let Err(err) = unsafe { DestroyWindow(self.hwnd) } {
                warn!(error = %err, "Error destruyendo ventana HUD DirectComposition");
            }
            self.hwnd = HWND::default();
        }
    }
}

impl Drop for DirectCompositionHudRenderer {
    fn drop(&mut self) {
        self.close();
    }
}

fn crear_d3d11_para_hud() -> Result<ID3D11Device, MambaError> {
    let feature_levels = [D3D_FEATURE_LEVEL_11_0];
    for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        let mut device: Option<ID3D11Device> = None;
        // SAFETY: Crea un dispositivo D3D11 ligero con soporte BGRA para Direct2D/DirectComposition.
        let res = unsafe {
            D3D11CreateDevice(
                None,
                driver,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
        };
        if res.is_ok()
            && let Some(dev) = device
        {
            return Ok(dev);
        }
    }
    Err(MambaError::Hud {
        detalle: "no se pudo crear dispositivo D3D11 (Hardware ni WARP) para el HUD".to_owned(),
    })
}

fn d2d_color(color: HudColorRgba, opacity_mul: f32) -> D2D1_COLOR_F {
    let a = (color.a * opacity_mul).clamp(0.0, 1.0);
    D2D1_COLOR_F {
        r: color.r,
        g: color.g,
        b: color.b,
        a,
    }
}

unsafe extern "system" fn hud_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Delegación estándar sin efectos colaterales para la ventana click-through del HUD.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}
