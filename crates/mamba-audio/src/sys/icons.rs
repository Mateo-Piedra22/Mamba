//! Extracción cacheada de íconos `.exe` de Windows a PNG Base64 (cero dependencias pesadas).
//!
//! Usa `SHGetFileInfoW` + `GetIconInfo` + `GetDIBits` con guardas RAII estrictas para
//! `HICON`, `HBITMAP` y `HDC`, codificando el resultado RGBA en un PNG válido y Base64
//! con caché en memoria por ruta de ejecutable.

use std::collections::HashMap;
use std::mem::size_of;

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetDC, GetDIBits, GetObjectW, HBITMAP, HDC, HGDIOBJ, ReleaseDC,
};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;
use windows::Win32::UI::Shell::{SHFILEINFOW, SHGFI_ICON, SHGFI_SMALLICON, SHGetFileInfoW};
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};
use windows::core::PCWSTR;

use crate::sys::to_wide_null;

const MAX_ICON_CACHE_ENTRIES: usize = 256;

struct IconGuard(HICON);
impl Drop for IconGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` fue devuelto por `SHGetFileInfoW` con `SHGFI_ICON`.
            let _ = unsafe { DestroyIcon(self.0) };
        }
    }
}

struct BitmapGuard(HBITMAP);
impl Drop for BitmapGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` es un `HBITMAP` propiedad de `ICONINFO` liberado una única vez.
            let _ = unsafe { DeleteObject(HGDIOBJ(self.0.0)) };
        }
    }
}

struct ScreenDcGuard(HDC);
impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` fue obtenido con `GetDC(None)`.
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

/// Caché en memoria de íconos PNG Base64 extraídos desde rutas de ejecutables `.exe`.
#[derive(Debug, Default)]
pub struct ExeIconCache {
    entries: HashMap<String, Option<String>>,
}

impl ExeIconCache {
    /// Crea un caché vacío de íconos `.exe`.
    #[must_use]
    pub fn nuevo() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    /// Obtiene (o extrae y cachea) el ícono PNG en Base64 para la ruta de ejecutable dada.
    pub fn obtener_o_extraer(&mut self, exe_path: &str) -> Option<String> {
        let key = exe_path.to_ascii_lowercase();
        if let Some(cached) = self.entries.get(&key) {
            return cached.clone();
        }
        if self.entries.len() >= MAX_ICON_CACHE_ENTRIES {
            self.entries.clear();
        }
        let extracted = extraer_icono_exe_png_b64(exe_path);
        self.entries.insert(key, extracted.clone());
        extracted
    }

    /// Cantidad de entradas cacheadas actualmente.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Indica si el caché está vacío.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Extrae el ícono de un `.exe` en Windows y lo codifica como PNG RGBA en Base64.
#[must_use]
pub fn extraer_icono_exe_png_b64(exe_path: &str) -> Option<String> {
    if exe_path.trim().is_empty() {
        return None;
    }
    let wide = to_wide_null(exe_path);
    let mut sfi = SHFILEINFOW::default();

    // SAFETY: `wide` es UTF-16 terminado en nulo y `sfi` es un struct válido en pila.
    let res = unsafe {
        SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            FILE_ATTRIBUTE_NORMAL,
            Some(&mut sfi),
            u32::try_from(size_of::<SHFILEINFOW>()).ok()?,
            SHGFI_ICON | SHGFI_SMALLICON,
        )
    };
    if res == 0 || sfi.hIcon.is_invalid() {
        return None;
    }
    let _icon_guard = IconGuard(sfi.hIcon);

    let mut icon_info = ICONINFO::default();
    // SAFETY: `sfi.hIcon` es válido durante la vida de `_icon_guard`.
    unsafe { GetIconInfo(sfi.hIcon, &mut icon_info) }.ok()?;
    let _bm_mask = BitmapGuard(icon_info.hbmMask);
    let _bm_color = BitmapGuard(icon_info.hbmColor);
    if icon_info.hbmColor.is_invalid() {
        return None;
    }

    let mut bmp = BITMAP::default();
    // SAFETY: consultamos dimensiones del bitmap de color válido.
    let obj_bytes = unsafe {
        GetObjectW(
            HGDIOBJ(icon_info.hbmColor.0),
            i32::try_from(size_of::<BITMAP>()).ok()?,
            Some((&mut bmp as *mut BITMAP).cast()),
        )
    };
    if obj_bytes == 0 || bmp.bmWidth <= 0 || bmp.bmHeight <= 0 {
        return None;
    }

    let width = u32::try_from(bmp.bmWidth).ok()?;
    let height = u32::try_from(bmp.bmHeight).ok()?;
    if width > 128 || height > 128 {
        return None;
    }

    // SAFETY: `GetDC(None)` obtiene DC de pantalla liberado por `ScreenDcGuard`.
    let screen_dc = unsafe { GetDC(None) };
    if screen_dc.is_invalid() {
        return None;
    }
    let _screen_guard = ScreenDcGuard(screen_dc);

    // SAFETY: `CreateCompatibleDC` crea DC temporal liberado por `MemDcGuard`.
    let mem_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
    if mem_dc.is_invalid() {
        return None;
    }
    let _mem_guard = MemDcGuard(mem_dc);

    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).ok()?,
            biWidth: bmp.bmWidth,
            biHeight: -bmp.bmHeight, // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let pixel_bytes = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    let mut bgra = vec![0u8; pixel_bytes];

    // SAFETY: `bgra` tiene exactamente `width * height * 4` bytes para 32 bpp top-down.
    let lines = unsafe {
        GetDIBits(
            mem_dc,
            icon_info.hbmColor,
            0,
            height,
            Some(bgra.as_mut_ptr().cast()),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    if lines == 0 {
        return None;
    }

    // Convertimos BGRA → RGBA
    for px in bgra.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }

    let png = codificar_png_rgba(width, height, &bgra)?;
    Some(codificar_base64(&png))
}

/// Codificador PNG RGBA minimalista 100 % Rust puro (sin dependencias externas).
/// Usa bloques DEFLATE almacenados (`BTYPE=00`) + CRC32 + Adler32 (para íconos 16x16 o 32x32 ocupa ~1–4 KB).
pub(crate) fn codificar_png_rgba(width: u32, height: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let row_bytes = (width as usize).checked_mul(4)?;
    if rgba.len() != row_bytes.checked_mul(height as usize)? {
        return None;
    }

    // Datos filtrados: 1 byte de tipo de filtro (0 = None) por cada fila
    let mut raw = Vec::with_capacity((row_bytes + 1) * (height as usize));
    for row in rgba.chunks_exact(row_bytes) {
        raw.push(0);
        raw.extend_from_slice(row);
    }

    // Stream zlib con bloques DEFLATE sin compresión (máx 65535 bytes por bloque)
    let mut zlib = Vec::with_capacity(raw.len() + 32);
    zlib.push(0x78); // CMF: deflate 32K window
    zlib.push(0x01); // FLG: no dict, check bits válidos (0x7801 % 31 == 0)

    let mut offset = 0usize;
    while offset < raw.len() {
        let remaining = raw.len() - offset;
        let chunk_len = remaining.min(65_535);
        let is_final = u8::from(offset + chunk_len >= raw.len());
        zlib.push(is_final);
        let len_u16 = u16::try_from(chunk_len).ok()?;
        let nlen_u16 = !len_u16;
        zlib.extend_from_slice(&len_u16.to_le_bytes());
        zlib.extend_from_slice(&nlen_u16.to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + chunk_len]);
        offset += chunk_len;
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]); // PNG signature

    // IHDR
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 6; // color type RGBA
    ihdr[10] = 0; // compression
    ihdr[11] = 0; // filter
    ihdr[12] = 0; // interlace
    escribir_png_chunk(&mut png, b"IHDR", &ihdr);
    escribir_png_chunk(&mut png, b"IDAT", &zlib);
    escribir_png_chunk(&mut png, b"IEND", &[]);
    Some(png)
}

fn escribir_png_chunk(dst: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    let len = u32::try_from(data.len()).unwrap_or(u32::MAX);
    dst.extend_from_slice(&len.to_be_bytes());
    dst.extend_from_slice(chunk_type);
    dst.extend_from_slice(data);
    let crc = crc32_png(chunk_type, data);
    dst.extend_from_slice(&crc.to_be_bytes());
}

fn crc32_png(chunk_type: &[u8; 4], data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in chunk_type.iter().chain(data.iter()) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    const MOD_ADLER: u32 = 65_521;
    let mut a = 1u32;
    let mut b = 0u32;
    for &byte in data {
        a = (a + u32::from(byte)) % MOD_ADLER;
        b = (b + a) % MOD_ADLER;
    }
    (b << 16) | a
}

/// Codificador Base64 RFC 4648 estándar sin dependencias externas.
pub(crate) fn codificar_base64(input: &[u8]) -> String {
    const TABLA: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(TABLA[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLA[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLA[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLA[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codificador_png_y_base64_genera_cabecera_valida() {
        let rgba = [
            255u8, 0, 128, 255, 0, 230, 118, 255, 0, 0, 0, 255, 255, 255, 255, 255,
        ];
        let png = codificar_png_rgba(2, 2, &rgba);
        assert!(png.is_some());
        if let Some(bytes) = png {
            assert_eq!(&bytes[..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
            let b64 = codificar_base64(&bytes);
            assert!(b64.starts_with("iVBORw0KGgo"));
        }
    }
}
