//! Extracción cacheada de íconos `.exe` de Windows a PNG Base64 (cero dependencias pesadas).
//!
//! Usa `SHGetFileInfoW` + `GetIconInfo` + `GetDIBits` con guardas RAII estrictas para
//! `HICON`, `HBITMAP` y `HDC`, codificando el resultado RGBA en un PNG real (DEFLATE vía
//! `flate2`) + Base64 con caché LRU en memoria por ruta de ejecutable.

use std::collections::HashMap;
use std::io::Write;
use std::mem::size_of;
use std::sync::Arc;
use std::time::SystemTime;

use flate2::Compression;
use flate2::write::ZlibEncoder;
use tracing::debug;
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
            if let Err(err) = unsafe { DestroyIcon(self.0) } {
                debug!(error = %err, "No se pudo destruir HICON de ícono de app");
            }
        }
    }
}

struct BitmapGuard(HBITMAP);
impl Drop for BitmapGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` es un `HBITMAP` propiedad de `ICONINFO` liberado una única vez.
            let ok = unsafe { DeleteObject(HGDIOBJ(self.0.0)) };
            if !ok.as_bool() {
                debug!("DeleteObject devolvió falso al liberar HBITMAP de ícono");
            }
        }
    }
}

struct ScreenDcGuard(HDC);
impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` fue obtenido con `GetDC(None)`.
            let release = unsafe { ReleaseDC(Some(HWND::default()), self.0) };
            if release == 0 {
                debug!("ReleaseDC devolvió 0 al liberar DC de pantalla de ícono");
            }
        }
    }
}

struct MemDcGuard(HDC);
impl Drop for MemDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` fue creado con `CreateCompatibleDC`.
            let ok = unsafe { DeleteDC(self.0) };
            if !ok.as_bool() {
                debug!("DeleteDC devolvió falso al eliminar DC temporal de ícono");
            }
        }
    }
}

#[derive(Debug, Clone)]
struct IconCacheEntry {
    mtime: Option<SystemTime>,
    value: Option<Arc<str>>,
    ultimo_uso: u64,
}

/// Caché LRU en memoria de íconos PNG Base64 extraídos desde rutas de ejecutables `.exe`.
///
/// Invalida por `mtime` del `.exe` y conserva el valor como `Arc<str>` para evitar clones
/// costosos en aciertos de caché.
#[derive(Debug, Default)]
pub struct ExeIconCache {
    entries: HashMap<String, IconCacheEntry>,
    reloj: u64,
}

impl ExeIconCache {
    /// Crea un caché vacío de íconos `.exe`.
    #[must_use]
    pub fn nuevo() -> Self {
        Self::default()
    }

    /// Obtiene (o extrae y cachea) el ícono PNG en Base64 para la ruta de ejecutable dada.
    pub fn obtener_o_extraer(&mut self, exe_path: &str) -> Option<Arc<str>> {
        let key = exe_path.to_ascii_lowercase();
        let mtime = std::fs::metadata(exe_path).and_then(|m| m.modified()).ok();
        self.reloj = self.reloj.saturating_add(1);
        let tick = self.reloj;

        if let Some(entry) = self.entries.get_mut(&key)
            && entry.mtime == mtime
        {
            entry.ultimo_uso = tick;
            return entry.value.clone();
        }

        if self.entries.len() >= MAX_ICON_CACHE_ENTRIES
            && !self.entries.contains_key(&key)
            && let Some(victima) = self
                .entries
                .iter()
                .min_by_key(|(_, entrada)| entrada.ultimo_uso)
                .map(|(clave, _)| clave.clone())
        {
            self.entries.remove(&victima);
        }

        let extracted = extraer_icono_exe_png_b64(exe_path).map(Arc::<str>::from);
        self.entries.insert(
            key,
            IconCacheEntry {
                mtime,
                value: extracted.clone(),
                ultimo_uso: tick,
            },
        );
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

    let tiene_alpha = bgra.as_chunks::<4>().0.iter().any(|px| px[3] != 0);
    let necesita_mascara = !tiene_alpha || bmp.bmBitsPixel != 32;

    if necesita_mascara && !icon_info.hbmMask.is_invalid() {
        // Leemos el mask 1bpp (AND mask) convertido a 32 bpp para recuperar transparencia en
        // íconos 24bpp o 32bpp cuyo canal alfa viene vacío.
        let mut mask_bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).ok()?,
                biWidth: bmp.bmWidth,
                biHeight: -bmp.bmHeight,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut mask = vec![0u8; pixel_bytes];
        // SAFETY: `mask` tiene exactamente `width * height * 4` bytes para 32 bpp top-down.
        let mask_lines = unsafe {
            GetDIBits(
                mem_dc,
                icon_info.hbmMask,
                0,
                height,
                Some(mask.as_mut_ptr().cast()),
                &mut mask_bmi,
                DIB_RGB_COLORS,
            )
        };
        if mask_lines == i32::try_from(height).unwrap_or(-1) {
            for (px, m) in bgra
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(mask.as_chunks::<4>().0)
            {
                if px[3] == 0 || !tiene_alpha || bmp.bmBitsPixel != 32 {
                    let transparente = m[0] > 0 || m[1] > 0 || m[2] > 0;
                    px[3] = if transparente { 0 } else { 255 };
                }
            }
        } else if bmp.bmBitsPixel != 32 && !tiene_alpha {
            // Ícono 24bpp sin máscara legible: no se puede inferir transparencia.
            return None;
        }
    } else if necesita_mascara && bmp.bmBitsPixel != 32 {
        return None;
    } else if !tiene_alpha {
        // Ícono 32bpp con alfa vacío y sin máscara: lo tratamos como completamente opaco.
        for px in bgra.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }

    let png = codificar_png_rgba(width, height, &bgra)?;
    Some(codificar_base64(&png))
}

/// Codificador PNG RGBA con compresión DEFLATE real (zlib vía `flate2`) y CRC-32 IEEE rápido.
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

    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&raw).ok()?;
    let zlib = encoder.finish().ok()?;

    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]); // PNG signature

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
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(chunk_type);
    hasher.update(data);
    dst.extend_from_slice(&hasher.finalize().to_be_bytes());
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
    use std::io::Read;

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

    #[test]
    fn png_comprime_con_deflate_real_y_deshace_scanlines() {
        let width = 32u32;
        let height = 32u32;
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                rgba.extend_from_slice(&[
                    u8::try_from((x * 7) % 256).unwrap_or(0),
                    u8::try_from((y * 5) % 256).unwrap_or(0),
                    0x76,
                    0xFF,
                ]);
            }
        }
        let png_opt = codificar_png_rgba(width, height, &rgba);
        assert!(png_opt.is_some());
        let Some(png) = png_opt else {
            return;
        };
        let idat_len = u32::from_be_bytes([png[33], png[34], png[35], png[36]]) as usize;
        let idat = &png[41..41 + idat_len];
        let mut decoder = flate2::read::ZlibDecoder::new(idat);
        let mut scanlines = Vec::new();
        let lectura = decoder.read_to_end(&mut scanlines);
        assert!(lectura.is_ok(), "IDAT de ícono no es zlib válido");
        assert_eq!(
            scanlines.len(),
            (height as usize) * (1 + (width as usize) * 4)
        );
        let raw_len = scanlines.len();
        assert!(
            idat_len < raw_len,
            "PNG de ícono no comprimió con DEFLATE real"
        );
    }

    #[test]
    fn cache_iconos_reutiliza_negative_y_len() {
        let mut cache = ExeIconCache::nuevo();
        assert!(cache.is_empty());
        let inexistente = "C:\\ruta\\que\\no\\existe\\icono-test.exe";
        let _primero = cache.obtener_o_extraer(inexistente);
        assert_eq!(cache.len(), 1);
        let _segundo = cache.obtener_o_extraer(inexistente);
        assert_eq!(cache.len(), 1);
    }
}
