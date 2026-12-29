//! Codificadores lossless puros Rust para capturas de pantalla instantáneas (`F11`):
//! - **PNG lossless** (RFC 2083 + zlib/DEFLATE RFC 1950/1951 con CRC-32 y Adler-32).
//! - **WebP lossless (`VP8L`)** conforme a la especificación Google WebP Lossless Bitstream.
//!
//! Cero `unsafe`, cero dependencias nativas pesadas y escritura atómica a disco.

use std::path::{Path, PathBuf};

use mamba_common::error::MambaError;
use mamba_common::ipc::ScreenshotFormat;

use crate::gop::crc32_ieee;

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

/// Guarda una imagen RGBA8 en disco en formato PNG lossless o WebP lossless (`VP8L`).
pub fn guardar_captura_pantalla(
    out_dir: &Path,
    file_stem: &str,
    format: ScreenshotFormat,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<SavedScreenshot, MambaError> {
    let encoded = match format {
        ScreenshotFormat::Png => encode_png_lossless(width, height, rgba)?,
        ScreenshotFormat::Webp => encode_webp_lossless(width, height, rgba)?,
    };

    std::fs::create_dir_all(out_dir).map_err(|source| MambaError::Io {
        contexto: format!("crear carpeta de capturas {}", out_dir.display()),
        source,
    })?;

    let file_path = out_dir.join(format!("{file_stem}.{}", format.extension()));
    let tmp_path = out_dir.join(format!("{file_stem}.{}.tmp", format.extension()));

    std::fs::write(&tmp_path, &encoded).map_err(|source| MambaError::Io {
        contexto: format!("escribir captura temporal {}", tmp_path.display()),
        source,
    })?;
    if file_path.exists() {
        let _ = std::fs::remove_file(&file_path);
    }
    std::fs::rename(&tmp_path, &file_path).map_err(|source| {
        let _ = std::fs::remove_file(&tmp_path);
        MambaError::Io {
            contexto: format!("guardar captura final {}", file_path.display()),
            source,
        }
    })?;

    Ok(SavedScreenshot {
        file_path,
        format,
        width,
        height,
        bytes: encoded.len() as u64,
    })
}

/// Codifica un buffer RGBA8 (`width * height * 4` bytes) en un **PNG lossless** válido.
pub fn encode_png_lossless(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, MambaError> {
    validar_dimensiones_rgba(width, height, rgba)?;

    let row_bytes = (width as usize) * 4;
    let raw_scanlines_len = (height as usize) * (1 + row_bytes);
    let mut scanlines = Vec::with_capacity(raw_scanlines_len);
    for y in 0..(height as usize) {
        scanlines.push(0u8); // Filter type 0 (None)
        let start = y * row_bytes;
        scanlines.extend_from_slice(&rgba[start..start + row_bytes]);
    }

    let zlib_data = zlib_stored(&scanlines);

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
    escribir_png_chunk(&mut out, b"IDAT", &zlib_data)?;
    escribir_png_chunk(&mut out, b"IEND", &[])?;

    Ok(out)
}

/// Codifica un buffer RGBA8 (`width * height * 4` bytes) en un **WebP lossless (`VP8L`)** válido.
///
/// Usa el formato oficial RIFF/WEBP con chunk `VP8L` (sin transformaciones, sin color cache,
/// códigos Huffman triviales de 8 bits por canal) legible por Chrome, Windows Photos, FFmpeg y VLC.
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

    // 5 tablas de prefijo Huffman del grupo único:
    // 0: Green (256 literales + 24 length + 0 color_cache = 280 símbolos; 0..255 tienen longitud 8)
    // 1: Red (256 símbolos de longitud 8)
    // 2: Blue (256 símbolos de longitud 8)
    // 3: Alpha (256 símbolos de longitud 8)
    // 4: Distance (1 símbolo simple = 0)
    escribir_huffman_identidad_8bits(&mut bw, 280);
    escribir_huffman_identidad_8bits(&mut bw, 256);
    escribir_huffman_identidad_8bits(&mut bw, 256);
    escribir_huffman_identidad_8bits(&mut bw, 256);
    escribir_huffman_unico_simbolo(&mut bw, 0);

    // En códigos canónicos de longitud 8 para 0..=255, el código del símbolo `v` es `v` bit-invertido (8 bits)
    // Orden de canales en VP8L: Green, Red, Blue, Alpha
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

fn zlib_stored(data: &[u8]) -> Vec<u8> {
    const MAX_BLOCK: usize = 65_535;
    let blocks = data.len().div_ceil(MAX_BLOCK).max(1);
    let mut out = Vec::with_capacity(2 + data.len() + blocks * 5 + 4);
    out.push(0x78); // CMF: Deflate, 32K window
    out.push(0x01); // FLG: sin diccionario, check válido (0x7801 % 31 == 0)

    if data.is_empty() {
        out.push(0x01);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(!0u16).to_le_bytes());
    } else {
        let mut offset = 0usize;
        while offset < data.len() {
            let remaining = data.len() - offset;
            let chunk_len = remaining.min(MAX_BLOCK);
            let is_final = offset + chunk_len >= data.len();
            out.push(u8::from(is_final));
            let len_u16 = u16::try_from(chunk_len).unwrap_or(u16::MAX);
            out.extend_from_slice(&len_u16.to_le_bytes());
            out.extend_from_slice(&(!len_u16).to_le_bytes());
            out.extend_from_slice(&data[offset..offset + chunk_len]);
            offset += chunk_len;
        }
    }

    let adler = adler32(data);
    out.extend_from_slice(&adler.to_be_bytes());
    out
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
    // Normal code (is_simple = 0)
    bw.write_bits(0, 1);

    // Orden oficial kCodeLengthCodeOrder en VP8L:
    // [17, 18, 0, 1, 2, 3, 4, 5, 16, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
    // Necesitamos solo 2 símbolos del código de longitudes:
    // - símbolo `8` (en índice 11) → código de 1 bit `0`
    // - símbolo `16` (repetir anterior 3..6 veces, en índice 8) → código de 1 bit `1`
    // Si además necesitamos ceros al final (`alphabet_size > 256`, ej. 280), usamos `max_symbol` = 256
    // para que los símbolos `256..alphabet_size` queden implícitamente en longitud 0!
    // Así solo emitimos `8` y `16` (índices 8 y 11 → necesitamos 12 entradas: num_code_lengths = 12 → 12 - 4 = 8).
    let num_code_lengths: u32 = 12;
    bw.write_bits(num_code_lengths - 4, 4);

    // Escribimos 12 longitudes de 3 bits cada una:
    // idx 0..7 = 0, idx 8 (sym 16) = 1, idx 9..10 = 0, idx 11 (sym 8) = 1
    for i in 0..12 {
        let len = if i == 8 || i == 11 { 1 } else { 0 };
        bw.write_bits(len, 3);
    }

    // Asignación canónica sobre los símbolos usados {8, 16}:
    // símbolo 8 (menor valor, len 1) -> código `0` (1 bit)
    // símbolo 16 (mayor valor, len 1) -> código `1` (1 bit)
    if alphabet_size > 256 {
        // Indicamos use_max_symbol = 1, max_symbol = 256 (= 2 + 254 -> length_nbits = 8 bits -> valor 254)
        // length_nbits = 2 + 2 * bits(3); para 8 bits → bits = 3
        bw.write_bits(1, 1); // use_max_symbol = true
        bw.write_bits(3, 3); // length_nbits = 2 + 2*3 = 8 bits
        bw.write_bits(254, 8); // max_symbol = 2 + 254 = 256
    } else {
        bw.write_bits(0, 1); // use_max_symbol = false (lee exactamente 256 símbolos)
    }

    // Emitimos 256 símbolos con longitud 8:
    // 1 literal `8` (código `0`), seguido de repeticiones con `16` (código `1` + 2 bits = count-3):
    // 255 restantes = 42 * 6 + 3 → 42 veces (sym 16, extra=3 => 6) + 1 vez (sym 16, extra=0 => 3)
    bw.write_bits(0, 1); // símbolo 0 -> longitud 8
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

    #[test]
    fn codifica_png_y_webp_lossless_con_firmas_validas() -> Result<(), MambaError> {
        let width = 8u32;
        let height = 4u32;
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                rgba.extend_from_slice(&[
                    u8::try_from(x * 30).unwrap_or(0),
                    u8::try_from(y * 60).unwrap_or(0),
                    0x76,
                    0xFF,
                ]);
            }
        }

        let png = encode_png_lossless(width, height, &rgba)?;
        assert_eq!(&png[0..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
        assert_eq!(&png[12..16], b"IHDR");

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

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
