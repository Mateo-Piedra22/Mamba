//! Captura instantánea del escritorio principal a buffer RGBA8 para `capture.screenshot` (`F11`).
//!
//! Usa GDI `BitBlt` + `GetDIBits` con guardas RAII estrictas (100 % Anti-Cheat Safe, sin hooks)
//! y excluye automáticamente la cápsula HUD porque esta lleva `WDA_EXCLUDEFROMCAPTURE`.

use core::ffi::c_void;

use mamba_common::error::MambaError;
use tracing::warn;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, HBITMAP, HDC, HGDIOBJ, ReleaseDC,
    SRCCOPY, SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

/// Límite defensivo de dimensiones para evitar reservas desmedidas ante métricas corruptas.
const MAX_CAPTURA_DIMENSION: i32 = 16_384;
const MAX_CAPTURA_BYTES: usize = 256 * 1024 * 1024;

struct ScreenDcGuard(HDC);
impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` fue adquirido con `GetDC(None)`.
            let _ = unsafe { ReleaseDC(Some(HWND::default()), self.0) };
        }
    }
}

struct MemDcGuard(HDC);
impl Drop for MemDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` fue creado con `CreateCompatibleDC`.
            let _ = unsafe { DeleteDC(self.0) };
        }
    }
}

struct BitmapGuard(HBITMAP);
impl Drop for BitmapGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` fue creado con `CreateCompatibleBitmap`.
            let _ = unsafe { DeleteObject(HGDIOBJ(self.0.0)) };
        }
    }
}

/// Captura el monitor principal actual en formato RGBA8 (`width * height * 4` bytes).
pub fn capturar_pantalla_rgba() -> Result<(u32, u32, Vec<u8>), MambaError> {
    // SAFETY: Consulta dimensiones del escritorio principal sin efectos colaterales.
    let width_i32 = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let height_i32 = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    if width_i32 <= 0 || height_i32 <= 0 {
        return Err(MambaError::Replay {
            detalle: "no se detectó un escritorio gráfico activo para la captura de pantalla"
                .to_owned(),
        });
    }
    if width_i32 > MAX_CAPTURA_DIMENSION || height_i32 > MAX_CAPTURA_DIMENSION {
        return Err(MambaError::Replay {
            detalle: format!(
                "dimensiones de escritorio inesperadas ({width_i32}x{height_i32}) para la captura"
            ),
        });
    }

    let width = u32::try_from(width_i32).unwrap_or(1);
    let height = u32::try_from(height_i32).unwrap_or(1);

    let total_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .filter(|n| *n <= MAX_CAPTURA_BYTES)
        .ok_or_else(|| MambaError::Replay {
            detalle: "dimensiones de captura de pantalla fuera de rango".to_owned(),
        })?;

    // SAFETY: Adquiere el DC del escritorio principal (liberado por `ScreenDcGuard`).
    let screen_dc_raw = unsafe { GetDC(None) };
    if screen_dc_raw.is_invalid() {
        return Err(MambaError::Replay {
            detalle: "GetDC(None) falló al capturar pantalla".to_owned(),
        });
    }
    let screen_dc = ScreenDcGuard(screen_dc_raw);

    // SAFETY: Crea un DC en memoria compatible con el escritorio.
    let mem_dc_raw = unsafe { CreateCompatibleDC(Some(screen_dc.0)) };
    if mem_dc_raw.is_invalid() {
        return Err(MambaError::Replay {
            detalle: "CreateCompatibleDC falló al capturar pantalla".to_owned(),
        });
    }
    let mem_dc = MemDcGuard(mem_dc_raw);

    // SAFETY: Crea un bitmap compatible del tamaño del monitor principal.
    let bmp_raw = unsafe { CreateCompatibleBitmap(screen_dc.0, width_i32, height_i32) };
    if bmp_raw.is_invalid() {
        return Err(MambaError::Replay {
            detalle: "CreateCompatibleBitmap falló al capturar pantalla".to_owned(),
        });
    }
    let bmp = BitmapGuard(bmp_raw);

    // SAFETY: Selecciona el bitmap temporal en `mem_dc` y restaura el objeto anterior al finalizar.
    let prev_obj = unsafe { SelectObject(mem_dc.0, HGDIOBJ(bmp.0.0)) };
    let blit_res = unsafe {
        BitBlt(
            mem_dc.0,
            0,
            0,
            width_i32,
            height_i32,
            Some(screen_dc.0),
            0,
            0,
            SRCCOPY,
        )
    };
    // Restauramos SIEMPRE el bitmap antes de cualquier salida (requisito de GetDIBits).
    // SAFETY: `prev_obj` es el objeto GDI retornado por `SelectObject`.
    let _ = unsafe { SelectObject(mem_dc.0, prev_obj) };
    if let Err(err) = blit_res {
        return Err(MambaError::Replay {
            detalle: format!("BitBlt falló al capturar pantalla: {err}"),
        });
    }

    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: u32::try_from(core::mem::size_of::<BITMAPINFOHEADER>()).unwrap_or(0),
            biWidth: width_i32,
            // Altura negativa = top-down BGRA
            biHeight: -height_i32,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..BITMAPINFOHEADER::default()
        },
        ..BITMAPINFO::default()
    };

    let mut buffer = vec![0u8; total_bytes];

    // SAFETY: El bitmap NO está seleccionado en ningún DC en este punto (restaurado arriba) y
    // `buffer` tiene tamaño exacto `width * height * 4` para DIB top-down de 32 bpp.
    let lines = unsafe {
        GetDIBits(
            mem_dc.0,
            bmp.0,
            0,
            height,
            Some(buffer.as_mut_ptr().cast::<c_void>()),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };

    if lines == 0 {
        warn!("GetDIBits devolvió 0 líneas en captura de pantalla");
        return Err(MambaError::Replay {
            detalle: "GetDIBits no pudo leer los píxeles de la pantalla".to_owned(),
        });
    }

    // Conversión in-place BGRA → RGBA con alfa opaco (255)
    for px in buffer.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
        px[3] = 255;
    }

    Ok((width, height, buffer))
}
