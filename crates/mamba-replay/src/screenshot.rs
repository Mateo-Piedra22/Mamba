//! Codificadores lossless puros Rust para capturas de pantalla instantáneas (`F11`):
//! - **PNG lossless** (RFC 2083 + zlib/DEFLATE real vía `flate2`, CRC-32 y chunk opcional `pHYs`).
//! - **WebP lossless (`VP8L`)** conforme a la especificación Google WebP Lossless Bitstream
//!   (payload literal válido; sin LZ77 ni color cache, documentado como limitación de tamaño).
//!
//! Cero `unsafe`, cero dependencias nativas pesadas y escritura atómica a disco con nombre único.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::write::ZlibEncoder;
use mamba_common::error::MambaError;
use mamba_common::ipc::ScreenshotFormat;
use tracing::{debug, warn};

use crate::gop::crc32_ieee;

/// Límite duro de píxeles para evitar OOM al codificar capturas (16384x16384 máx. y 64 Mpx).
const MAX_PIXELES: u64 = 64_000_000;
/// Lado máximo aceptado para una captura en píxeles.
const MAX_LADO_PX: u32 = 16_384;
/// Límite de caracteres del `file_stem` sanitizado.
const MAX_STEM_CHARS: usize = 100;

static CONTADOR_CAPTURAS: AtomicU64 = AtomicU64::new(0);

/// Resultado de persistir una captura de pantalla instantánea en disco.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedScreenshot {
    /// Ruta absoluta del archivo `.png` o `.webp` guardado.
    pub file_path: PathBuf,
    /// Formato codificado.
    pub format: ScreenshotFormat,
    /// Ancho en píxeles.
    pub width: u32,
    /// Alto en píxeles.
    pub height: u32,
    /// Tamaño total en bytes.
    pub bytes: u64,
}

/// Metadatos tipados de una captura de pantalla con formato, stride y DPI explícitos.
#[derive(Debug, Clone, Copy)]
pub struct CapturaPantalla<'a> {
    /// Nombre base solicitado (se sanitiza antes de usarlo en el sistema de archivos).
    pub file_stem: &'a str,
    /// Formato de salida (`Png` o `Webp`).
    pub formato: ScreenshotFormat,
    /// Ancho en píxeles.
    pub ancho: u32,
    /// Alto en píxeles.
    pub alto: u32,
    /// Cantidad de bytes por fila del buffer de entrada (`>= ancho * 4`).
    pub stride_bytes: usize,
    /// DPI opcional de la captura (se escribe en `pHYs` para PNG; WebP lo ignora).
    pub dpi: Option<u32>,
    /// Brúfer RGBA8 con al menos `stride_bytes * alto` bytes.
    pub rgba: &'a [u8],
}

/// Guarda una imagen RGBA8 en disco en formato PNG lossless o WebP lossless (`VP8L`).
pub fn guardar_captura_pantalla(
    out_dir: &Path,
    file_stem: &str,
    format: ScreenshotFormat,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<SavedScreenshot, MambaError> {
    let stride = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| MambaError::Validacion {
            campo: "screenshot.dimensiones".to_owned(),
            detalle: "dimensiones de captura fuera de rango".to_owned(),
        })?;
    guardar_captura(
        out_dir,
        &CapturaPantalla {
            file_stem,
            formato: format,
            ancho: width,
            alto: height,
            stride_bytes: stride,
            dpi: None,
            rgba,
        },
    )
}

/// Persiste una captura de pantalla con validación estricta de stride, dimensiones y DPI,
/// nombre sanitizado único y escritura atómica (`tmp` + `sync_all` + rename sin sobrescribir).
pub fn guardar_captura(
    out_dir: &Path,
    captura: &CapturaPantalla<'_>,
) -> Result<SavedScreenshot, MambaError> {
    validar_stride(captura)?;
    let compacto;
    let rgba_compacto = if captura.stride_bytes == (captura.ancho as usize) * 4 {
        captura.rgba
    } else {
        let mut out = Vec::with_capacity((captura.ancho as usize) * (captura.alto as usize) * 4);
        let row_bytes = (captura.ancho as usize) * 4;
        for fila in 0..(captura.alto as usize) {
            let start = fila * captura.stride_bytes;
            out.extend_from_slice(&captura.rgba[start..start + row_bytes]);
        }
        compacto = out;
        &compacto
    };

    let encoded = match captura.formato {
        ScreenshotFormat::Png => {
            encode_png_lossless_dpi(captura.ancho, captura.alto, rgba_compacto, captura.dpi)?
        }
        ScreenshotFormat::Webp => {
            if captura.dpi.is_some() {
                debug!("WebP VP8L no incluye metadatos DPI; se ignora el DPI solicitado");
            }
            encode_webp_lossless(captura.ancho, captura.alto, rgba_compacto)?
        }
    };

    std::fs::create_dir_all(out_dir).map_err(|source| MambaError::Io {
        contexto: format!("crear carpeta de capturas {}", out_dir.display()),
        source,
    })?;

    let stem = sanitizar_file_stem(captura.file_stem);
    let extension = captura.formato.extension();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);

    for _ in 0..128usize {
        let contador = CONTADOR_CAPTURAS.fetch_add(1, Ordering::Relaxed);
        let file_name = format!("{stem}_{stamp}_{contador}.{extension}");
        let file_path = out_dir.join(&file_name);
        if file_path.exists() {
            continue;
        }
        let tmp_path = out_dir.join(format!(".{file_name}.{}.tmp", std::process::id()));
        if let Err(err) = escribir_archivo_atomico(&tmp_path, &file_path, &encoded) {
            if tmp_path.exists()
                && let Err(clean_err) = std::fs::remove_file(&tmp_path)
            {
                debug!(
                    ruta = %tmp_path.display(),
                    error = %clean_err,
                    "No se pudo limpiar captura temporal tras fallo"
                );
            }
            return Err(err);
        }
        return Ok(SavedScreenshot {
            file_path,
            format: captura.formato,
            width: captura.ancho,
            height: captura.alto,
            bytes: encoded.len() as u64,
        });
    }
    Err(MambaError::Replay {
        detalle: format!(
            "no se pudo generar un nombre único para la captura en {}",
            out_dir.display()
        ),
    })
}

fn validar_stride(captura: &CapturaPantalla<'_>) -> Result<(), MambaError> {
    let compacto = vec_rgba_referencia(captura)?;
    validar_dimensiones_rgba(captura.ancho, captura.alto, compacto)?;
    let min_stride =
        (captura.ancho as usize)
            .checked_mul(4)
            .ok_or_else(|| MambaError::Validacion {
                campo: "screenshot.dimensiones".to_owned(),
                detalle: "dimensiones de captura fuera de rango".to_owned(),
            })?;
    if captura.stride_bytes < min_stride {
        return Err(MambaError::Validacion {
            campo: "screenshot.stride".to_owned(),
            detalle: format!(
                "stride {} menor al mínimo requerido de {} bytes por fila",
                captura.stride_bytes, min_stride
            ),
        });
    }
    let minimo = captura
        .stride_bytes
        .checked_mul(captura.alto as usize)
        .ok_or_else(|| MambaError::Validacion {
            campo: "screenshot.stride".to_owned(),
            detalle: "stride x alto desborda el rango de direcciones".to_owned(),
        })?;
    if captura.rgba.len() < minimo {
        return Err(MambaError::Validacion {
            campo: "screenshot.rgba".to_owned(),
            detalle: format!(
                "buffer RGBA de {} bytes menor al mínimo de {minimo} bytes para stride {}",
                captura.rgba.len(),
                captura.stride_bytes
            ),
        });
    }
    if let Some(dpi) = captura.dpi
        && !(72..=1200).contains(&dpi)
    {
        return Err(MambaError::Validacion {
            campo: "screenshot.dpi".to_owned(),
            detalle: "el DPI de la captura debe estar entre 72 y 1200".to_owned(),
        });
    }
    Ok(())
}

fn vec_rgba_referencia<'a>(captura: &CapturaPantalla<'a>) -> Result<&'a [u8], MambaError> {
    // Validamos sólo dimensiones y cantidad de píxeles en `validar_dimensiones_rgba`; aquí
    // pasamos un slice de longitud exacta `ancho*alto*4` sin copiar (stride puede ser mayor).
    let expected = (captura.ancho as usize)
        .checked_mul(captura.alto as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| MambaError::Validacion {
            campo: "screenshot.dimensiones".to_owned(),
            detalle: "dimensiones de captura fuera de rango".to_owned(),
        })?;
    if expected > captura.rgba.len() {
        return Err(MambaError::Validacion {
            campo: "screenshot.rgba".to_owned(),
            detalle: format!(
                "buffer RGBA de {} bytes insuficiente para {}x{}",
                captura.rgba.len(),
                captura.ancho,
                captura.alto
            ),
        });
    }
    if captura.ancho == 0 || captura.alto == 0 {
        return Err(MambaError::Validacion {
            campo: "screenshot.dimensiones".to_owned(),
            detalle: "el ancho y alto de la captura deben ser mayores a cero".to_owned(),
        });
    }
    if captura.ancho > MAX_LADO_PX || captura.alto > MAX_LADO_PX {
        return Err(MambaError::Validacion {
            campo: "screenshot.dimensiones".to_owned(),
            detalle: format!("las capturas admiten como máximo {MAX_LADO_PX}px por lado"),
        });
    }
    let pixeles = u64::from(captura.ancho) * u64::from(captura.alto);
    if pixeles > MAX_PIXELES {
        return Err(MambaError::Validacion {
            campo: "screenshot.dimensiones".to_owned(),
            detalle: format!("la captura excede el límite de {MAX_PIXELES} píxeles"),
        });
    }
    Ok(&captura.rgba[..expected])
}

/// Sanitiza un `file_stem` para que nunca escape del directorio destino ni use nombres
/// reservados de Windows. Devuelve un nombre seguro no vacío.
#[must_use]
pub fn sanitizar_file_stem(stem: &str) -> String {
    let mut limpio = String::with_capacity(stem.len().min(MAX_STEM_CHARS));
    for ch in stem.chars() {
        if ch.is_alphanumeric() || ch == '_' || ch == '-' || ch == ' ' {
            limpio.push(ch);
        } else {
            limpio.push('_');
        }
        if limpio.chars().count() >= MAX_STEM_CHARS {
            break;
        }
    }
    let limpio = limpio.trim().trim_end_matches(['.', ' ']).trim().to_owned();
    if limpio.is_empty() || limpio == "." || limpio == ".." {
        return "captura".to_owned();
    }
    let mayus = limpio.to_ascii_uppercase();
    let reservado = matches!(
        mayus.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if reservado {
        format!("_{limpio}")
    } else {
        limpio
    }
}

fn escribir_archivo_atomico(
    tmp_path: &Path,
    file_path: &Path,
    encoded: &[u8],
) -> Result<(), MambaError> {
    let mut archivo = File::create(tmp_path).map_err(|source| MambaError::Io {
        contexto: format!("crear captura temporal {}", tmp_path.display()),
        source,
    })?;
    archivo
        .write_all(encoded)
        .map_err(|source| MambaError::Io {
            contexto: format!("escribir captura temporal {}", tmp_path.display()),
            source,
        })?;
    archivo.sync_all().map_err(|source| MambaError::Io {
        contexto: format!("sincronizar captura temporal {}", tmp_path.display()),
        source,
    })?;
    drop(archivo);
    std::fs::rename(tmp_path, file_path).map_err(|source| {
        warn!(
            ruta = %file_path.display(),
            error = %source,
            "No se pudo renombrar captura temporal a destino final"
        );
        MambaError::Io {
            contexto: format!("guardar captura final {}", file_path.display()),
            source,
        }
    })
}

/// Codifica un buffer RGBA8 (`width * height * 4` bytes) en un **PNG lossless** válido.
pub fn encode_png_lossless(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, MambaError> {
    encode_png_lossless_dpi(width, height, rgba, None)
}

fn encode_png_lossless_dpi(
    width: u32,
    height: u32,
    rgba: &[u8],
    dpi: Option<u32>,
) -> Result<Vec<u8>, MambaError> {
    validar_dimensiones_rgba(width, height, rgba)?;

    let row_bytes = (width as usize) * 4;
    let raw_scanlines_len = (height as usize) * (1 + row_bytes);
    let mut scanlines = Vec::with_capacity(raw_scanlines_len);
    for y in 0..(height as usize) {
        scanlines.push(0u8); // Filter type 0 (None)
        let start = y * row_bytes;
        scanlines.extend_from_slice(&rgba[start..start + row_bytes]);
    }

    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(&scanlines)
        .map_err(|source| MambaError::Io {
            contexto: "comprimir scanlines PNG con zlib".to_owned(),
            source,
        })?;
    let zlib_data = encoder.finish().map_err(|source| MambaError::Io {
        contexto: "finalizar stream zlib de PNG".to_owned(),
        source,
    })?;

    let mut out = Vec::with_capacity(64 + zlib_data.len());
    out.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]); // PNG signature

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // 8 bits por canal
    ihdr[9] = 6; // RGBA
    ihdr[10] = 0; // Deflate
    ihdr[11] = 0; // Adaptive filter
    ihdr[12] = 0; // Sin entrelazado
    escribir_png_chunk(&mut out, b"IHDR", &ihdr)?;

    if let Some(dpi) = dpi {
        // 1 pulgada = 0.0254 m => pixels per meter = dpi * 10000 / 254.
        let ppm = u32::try_from(u64::from(dpi).saturating_mul(10_000) / 254).unwrap_or(u32::MAX);
        let mut phys = [0u8; 9];
        phys[0..4].copy_from_slice(&ppm.to_be_bytes());
        phys[4..8].copy_from_slice(&ppm.to_be_bytes());
        phys[8] = 1; // unidad = metro
        escribir_png_chunk(&mut out, b"pHYs", &phys)?;
    }

    escribir_png_chunk(&mut out, b"IDAT", &zlib_data)?;
    escribir_png_chunk(&mut out, b"IEND", &[])?;

    Ok(out)
}

/// Codifica un buffer RGBA8 (`width * height * 4` bytes) en un **WebP lossless (`VP8L`)** válido.
///
/// Usa el formato oficial RIFF/WEBP con chunk `VP8L` (sin transformaciones, sin color cache,
/// códigos Huffman triviales de 8 bits por canal) legible por Chrome, Windows Photos, FFmpeg y VLC.
/// Limitación documentada: al no implementar LZ77/color cache el tamaño es ~4 bytes/píxel; el PNG
/// equivalente sí usa DEFLATE real vía `flate2`.
pub fn encode_webp_lossless(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, MambaError> {
    validar_dimensiones_rgba(width, height, rgba)?;
    if width > 16_384 || height > 16_384 {
        return Err(MambaError::Validacion {
            campo: "screenshot.dimensiones".to_owned(),
            detalle: "WebP VP8L soporta un máximo de 16384x16384 píxeles".to_owned(),
        });
    }

    let mut bw = BitWriterLsb::with_capacity(32 + rgba.len() + 256);

    // Firma VP8L (0x2F) + 28 bits de dimensiones (width-1, height-1) + alpha_is_used + version 0
    bw.write_bits(0x2F, 8);
    bw.write_bits(width - 1, 14);
    bw.write_bits(height - 1, 14);
    bw.write_bits(1, 1); // alpha_is_used = true
    bw.write_bits(0, 3); // version_number = 0

    // Sin transforms (0), sin color cache (0), sin meta-huffman (0)
    bw.write_bits(0, 1);
    bw.write_bits(0, 1);
    bw.write_bits(0, 1);

    escribir_huffman_identidad_8bits(&mut bw, 280);
    escribir_huffman_identidad_8bits(&mut bw, 256);
    escribir_huffman_identidad_8bits(&mut bw, 256);
    escribir_huffman_identidad_8bits(&mut bw, 256);
    escribir_huffman_unico_simbolo(&mut bw, 0);

    // Orden de canales en VP8L: Green, Red, Blue, Alpha (código = valor bit-invertido en 8 bits)
    for px in rgba.as_chunks::<4>().0 {
        let r = px[0];
        let g = px[1];
        let b = px[2];
        let a = px[3];
        bw.write_bits(u32::from(g.reverse_bits()), 8);
        bw.write_bits(u32::from(r.reverse_bits()), 8);
        bw.write_bits(u32::from(b.reverse_bits()), 8);
        bw.write_bits(u32::from(a.reverse_bits()), 8);
    }

    let vp8l_payload = bw.finish();
    let vp8l_size = u32::try_from(vp8l_payload.len()).map_err(|_| MambaError::Replay {
        detalle: "el tamaño del payload WebP VP8L excede u32".to_owned(),
    })?;
    let pad = vp8l_payload.len() & 1;
    let riff_size =
        u32::try_from(4 + 8 + vp8l_payload.len() + pad).map_err(|_| MambaError::Replay {
            detalle: "el contenedor RIFF WebP excede 4 GiB".to_owned(),
        })?;

    let mut out = Vec::with_capacity(20 + vp8l_payload.len() + pad);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WEBP");
    out.extend_from_slice(b"VP8L");
    out.extend_from_slice(&vp8l_size.to_le_bytes());
    out.extend_from_slice(&vp8l_payload);
    if pad == 1 {
        out.push(0);
    }
    Ok(out)
}

fn validar_dimensiones_rgba(width: u32, height: u32, rgba: &[u8]) -> Result<(), MambaError> {
    if width == 0 || height == 0 {
        return Err(MambaError::Validacion {
            campo: "screenshot.dimensiones".to_owned(),
            detalle: "el ancho y alto de la captura deben ser mayores a cero".to_owned(),
        });
    }
    if width > MAX_LADO_PX || height > MAX_LADO_PX {
        return Err(MambaError::Validacion {
            campo: "screenshot.dimensiones".to_owned(),
            detalle: format!("las capturas admiten como máximo {MAX_LADO_PX}px por lado"),
        });
    }
    let pixeles = u64::from(width) * u64::from(height);
    if pixeles > MAX_PIXELES {
        return Err(MambaError::Validacion {
            campo: "screenshot.dimensiones".to_owned(),
            detalle: format!("la captura excede el límite de {MAX_PIXELES} píxeles"),
        });
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| MambaError::Validacion {
            campo: "screenshot.dimensiones".to_owned(),
            detalle: "dimensiones de captura fuera de rango".to_owned(),
        })?;
    if rgba.len() != expected {
        return Err(MambaError::Validacion {
            campo: "screenshot.rgba".to_owned(),
            detalle: format!(
                "buffer RGBA de {} bytes no coincide con {}x{}x4 ({expected} bytes)",
                rgba.len(),
                width,
                height
            ),
        });
    }
    Ok(())
}

fn escribir_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) -> Result<(), MambaError> {
    let len = u32::try_from(data.len()).map_err(|_| MambaError::Replay {
        detalle: "chunk PNG excede u32".to_owned(),
    })?;
    out.extend_from_slice(&len.to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32_ieee(&out[crc_start..]);
    out.extend_from_slice(&crc.to_be_bytes());
    Ok(())
}

/// Escribe un código prefijo Huffman VP8L simple con un único símbolo (`code_length = 0`).
fn escribir_huffman_unico_simbolo(bw: &mut BitWriterLsb, symbol: u32) {
    bw.write_bits(1, 1); // simple code
    bw.write_bits(0, 1); // num_symbols - 1 = 0 (1 símbolo)
    if symbol <= 1 {
        bw.write_bits(0, 1); // is_first_8bits = 0 (1 bit)
        bw.write_bits(symbol, 1);
    } else {
        bw.write_bits(1, 1); // is_first_8bits = 1 (8 bits)
        bw.write_bits(symbol & 0xFF, 8);
    }
}

/// Escribe un código prefijo Huffman VP8L normal donde los símbolos `0..=255` tienen longitud 8
/// y los símbolos restantes (si `alphabet_size > 256`) tienen longitud 0.
fn escribir_huffman_identidad_8bits(bw: &mut BitWriterLsb, alphabet_size: usize) {
    bw.write_bits(0, 1); // Normal code (no simple)

    let num_code_lengths: u32 = 12;
    bw.write_bits(num_code_lengths - 4, 4);

    for i in 0..12 {
        let len = if i == 8 || i == 11 { 1 } else { 0 };
        bw.write_bits(len, 3);
    }

    if alphabet_size > 256 {
        bw.write_bits(1, 1); // use_max_symbol = true
        bw.write_bits(3, 3); // length_nbits = 2 + 2*3 = 8 bits
        bw.write_bits(254, 8); // max_symbol = 2 + 254 = 256
    } else {
        bw.write_bits(0, 1); // use_max_symbol = false (lee exactamente 256 símbolos)
    }

    bw.write_bits(0, 1); // símbolo 8 -> longitud 8
    for _ in 0..42 {
        bw.write_bits(1, 1); // símbolo 16
        bw.write_bits(3, 2); // repite 6 veces (6 * 42 = 252)
    }
    bw.write_bits(1, 1); // símbolo 16
    bw.write_bits(0, 2); // repite 3 veces (1 + 252 + 3 = 256)
}

struct BitWriterLsb {
    buf: Vec<u8>,
    acc: u64,
    bits: u32,
}

impl BitWriterLsb {
    fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
            acc: 0,
            bits: 0,
        }
    }

    fn write_bits(&mut self, value: u32, count: u32) {
        let mask = if count >= 32 {
            u64::from(u32::MAX)
        } else {
            (1u64 << count) - 1
        };
        self.acc |= (u64::from(value) & mask) << self.bits;
        self.bits += count;
        while self.bits >= 8 {
            self.buf.push((self.acc & 0xFF) as u8);
            self.acc >>= 8;
            self.bits -= 8;
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bits > 0 {
            self.buf.push((self.acc & 0xFF) as u8);
        }
        self.buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn imagen_gradiente() -> (u32, u32, Vec<u8>) {
        let width = 16u32;
        let height = 8u32;
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                rgba.extend_from_slice(&[
                    u8::try_from(x * 12).unwrap_or(0),
                    u8::try_from(y * 24).unwrap_or(0),
                    0x76,
                    0xFF,
                ]);
            }
        }
        (width, height, rgba)
    }

    #[test]
    fn codifica_png_y_webp_lossless_con_firmas_validas() -> Result<(), MambaError> {
        let (width, height, rgba) = imagen_gradiente();

        let png = encode_png_lossless(width, height, &rgba)?;
        assert_eq!(&png[0..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
        assert_eq!(&png[12..16], b"IHDR");

        // Validamos que el chunk IDAT tiene zlib real descomprimible a las scanlines originales.
        let idat_len = u32::from_be_bytes([png[33], png[34], png[35], png[36]]) as usize;
        let idat = &png[41..41 + idat_len];
        let mut decoder = flate2::read::ZlibDecoder::new(idat);
        let mut scanlines = Vec::new();
        decoder
            .read_to_end(&mut scanlines)
            .map_err(|source| MambaError::Io {
                contexto: "descomprimir IDAT PNG de prueba".to_owned(),
                source,
            })?;
        assert_eq!(
            scanlines.len(),
            (height as usize) * (1 + (width as usize) * 4)
        );

        let webp = encode_webp_lossless(width, height, &rgba)?;
        assert_eq!(&webp[0..4], b"RIFF");
        assert_eq!(&webp[8..12], b"WEBP");
        assert_eq!(&webp[12..16], b"VP8L");
        assert_eq!(webp[20], 0x2F);

        let dir = std::env::temp_dir().join(format!("mamba_ss_test_{}", std::process::id()));
        let saved_png = guardar_captura_pantalla(
            &dir,
            "captura_test",
            ScreenshotFormat::Png,
            width,
            height,
            &rgba,
        )?;
        assert!(saved_png.file_path.exists());
        assert_eq!(saved_png.bytes, png.len() as u64);

        let saved_webp = guardar_captura_pantalla(
            &dir,
            "captura_test",
            ScreenshotFormat::Webp,
            width,
            height,
            &rgba,
        )?;
        assert!(saved_webp.file_path.exists());
        assert_eq!(saved_webp.bytes, webp.len() as u64);

        if let Err(err) = std::fs::remove_dir_all(&dir) {
            debug!(error = %err, "No se pudo limpiar dir temporal de test de screenshot");
        }
        Ok(())
    }

    #[test]
    fn capturas_concurrentes_mismo_stem_no_se_sobrescriben() -> Result<(), MambaError> {
        let (width, height, rgba) = imagen_gradiente();
        let dir = std::env::temp_dir().join(format!("mamba_ss_conc_{}", std::process::id()));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let dir_clon = dir.clone();
            let rgba_clon = rgba.clone();
            handles.push(std::thread::spawn(move || {
                guardar_captura_pantalla(
                    &dir_clon,
                    "misma",
                    ScreenshotFormat::Png,
                    width,
                    height,
                    &rgba_clon,
                )
            }));
        }
        let mut rutas = Vec::new();
        for handle in handles {
            let join = handle.join().map_err(|_| MambaError::Replay {
                detalle: "hilo de captura falló".to_owned(),
            })?;
            let res = join?;
            rutas.push(res.file_path);
        }
        rutas.sort();
        rutas.dedup();
        assert_eq!(rutas.len(), 4);
        for ruta in &rutas {
            assert!(ruta.exists());
        }
        if let Err(err) = std::fs::remove_dir_all(&dir) {
            debug!(error = %err, "No se pudo limpiar dir temporal concurrente");
        }
        Ok(())
    }

    #[test]
    fn sanitiza_stem_y_respeta_directorio_destino() -> Result<(), MambaError> {
        assert_eq!(sanitizar_file_stem("../../evil"), "______evil");
        assert_eq!(sanitizar_file_stem("CON"), "_CON");
        assert_eq!(sanitizar_file_stem(".."), "__");
        assert_eq!(sanitizar_file_stem("..."), "___");
        let (width, height, rgba) = imagen_gradiente();
        let dir = std::env::temp_dir().join(format!("mamba_ss_san_{}", std::process::id()));
        let saved = guardar_captura_pantalla(
            &dir,
            "../../escapa",
            ScreenshotFormat::Png,
            width,
            height,
            &rgba,
        )?;
        assert_eq!(saved.file_path.parent(), Some(dir.as_path()));
        assert!(saved.file_path.exists());

        // DPI explícito con stride mayor al ancho (fila con padding) escribe pHYs en PNG.
        let stride = (width as usize) * 4 + 8;
        let mut con_pad = Vec::with_capacity(stride * height as usize);
        for fila in 0..height as usize {
            let start = fila * (width as usize) * 4;
            con_pad.extend_from_slice(&rgba[start..start + (width as usize) * 4]);
            con_pad.extend_from_slice(&[0u8; 8]);
        }
        let saved = guardar_captura(
            &dir,
            &CapturaPantalla {
                file_stem: "con_dpi",
                formato: ScreenshotFormat::Png,
                ancho: width,
                alto: height,
                stride_bytes: stride,
                dpi: Some(96),
                rgba: &con_pad,
            },
        )?;
        assert!(saved.file_path.exists());

        if let Err(err) = std::fs::remove_dir_all(&dir) {
            debug!(error = %err, "No se pudo limpiar dir temporal de sanitización");
        }
        Ok(())
    }
}
