//! Escritor ZIP estándar (PKZIP 2.0 con compresión Deflate) en Rust puro (`#![forbid(unsafe_code)]`).
//!
//! Utilizado para generar el Paquete de Diagnóstico sanitizado (`.zip`) sin incorporar
//! dependencias pesadas de terceros.

use std::io::Write;

use flate2::Compression;
use flate2::write::DeflateEncoder;
use mamba_common::error::MambaError;

struct ZipEntryMeta {
    name: Vec<u8>,
    crc32: u32,
    compressed_size: u32,
    uncompressed_size: u32,
    local_header_offset: u32,
}

/// Constructor incremental en memoria de un archivo `.zip` compatible con el Explorador de Windows.
#[derive(Default)]
pub struct ZipArchiveWriter {
    buffer: Vec<u8>,
    entries: Vec<ZipEntryMeta>,
}

impl ZipArchiveWriter {
    /// Crea un escritor ZIP vacío.
    #[must_use]
    pub fn nuevo() -> Self {
        Self::default()
    }

    /// Agrega un archivo al ZIP aplicando compresión Deflate y CRC-32.
    pub fn agregar_archivo(&mut self, nombre_en_zip: &str, data: &[u8]) -> Result<(), MambaError> {
        let normalizado = nombre_en_zip.replace('\\', "/");
        if normalizado.is_empty() || normalizado.contains("..") || normalizado.starts_with('/') {
            return Err(MambaError::Validacion {
                campo: "nombre_en_zip".to_owned(),
                detalle: format!("ruta insegura dentro del ZIP: '{nombre_en_zip}'"),
            });
        }

        let name_bytes = normalizado.into_bytes();
        let name_len = u16::try_from(name_bytes.len()).map_err(|_| MambaError::Validacion {
            campo: "nombre_en_zip".to_owned(),
            detalle: "nombre de archivo demasiado largo para formato ZIP".to_owned(),
        })?;

        let crc32 = crc32fast::hash(data);
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).map_err(|source| MambaError::Io {
            contexto: "comprimir entrada ZIP".to_owned(),
            source,
        })?;
        let compressed = encoder.finish().map_err(|source| MambaError::Io {
            contexto: "finalizar compresión Deflate ZIP".to_owned(),
            source,
        })?;

        let local_header_offset =
            u32::try_from(self.buffer.len()).map_err(|_| MambaError::Validacion {
                campo: "zip".to_owned(),
                detalle: "el paquete ZIP supera el límite de 4 GiB".to_owned(),
            })?;
        let compressed_size =
            u32::try_from(compressed.len()).map_err(|_| MambaError::Validacion {
                campo: "zip".to_owned(),
                detalle: "archivo comprimido supera 4 GiB".to_owned(),
            })?;
        let uncompressed_size = u32::try_from(data.len()).map_err(|_| MambaError::Validacion {
            campo: "zip".to_owned(),
            detalle: "archivo sin comprimir supera 4 GiB".to_owned(),
        })?;

        // Local File Header (PK\x03\x04)
        self.buffer.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        self.buffer.extend_from_slice(&20u16.to_le_bytes()); // version needed: 2.0
        self.buffer.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 filename flag
        self.buffer.extend_from_slice(&8u16.to_le_bytes()); // compression method: 8 = Deflate
        self.buffer.extend_from_slice(&0u16.to_le_bytes()); // mod time
        self.buffer.extend_from_slice(&0u16.to_le_bytes()); // mod date
        self.buffer.extend_from_slice(&crc32.to_le_bytes());
        self.buffer
            .extend_from_slice(&compressed_size.to_le_bytes());
        self.buffer
            .extend_from_slice(&uncompressed_size.to_le_bytes());
        self.buffer.extend_from_slice(&name_len.to_le_bytes());
        self.buffer.extend_from_slice(&0u16.to_le_bytes()); // extra len
        self.buffer.extend_from_slice(&name_bytes);
        self.buffer.extend_from_slice(&compressed);

        self.entries.push(ZipEntryMeta {
            name: name_bytes,
            crc32,
            compressed_size,
            uncompressed_size,
            local_header_offset,
        });
        Ok(())
    }

    /// Finaliza el directorio central y EOCD devolviendo los bytes completos del `.zip`.
    pub fn finalizar(mut self) -> Result<Vec<u8>, MambaError> {
        let cd_offset = u32::try_from(self.buffer.len()).map_err(|_| MambaError::Validacion {
            campo: "zip".to_owned(),
            detalle: "desplazamiento del directorio central excede 4 GiB".to_owned(),
        })?;

        for entry in &self.entries {
            let name_len = u16::try_from(entry.name.len()).unwrap_or(0);
            // Central Directory File Header (PK\x01\x02)
            self.buffer.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            self.buffer.extend_from_slice(&20u16.to_le_bytes()); // version made by
            self.buffer.extend_from_slice(&20u16.to_le_bytes()); // version needed
            self.buffer.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 flag
            self.buffer.extend_from_slice(&8u16.to_le_bytes()); // Deflate
            self.buffer.extend_from_slice(&0u16.to_le_bytes()); // mod time
            self.buffer.extend_from_slice(&0u16.to_le_bytes()); // mod date
            self.buffer.extend_from_slice(&entry.crc32.to_le_bytes());
            self.buffer
                .extend_from_slice(&entry.compressed_size.to_le_bytes());
            self.buffer
                .extend_from_slice(&entry.uncompressed_size.to_le_bytes());
            self.buffer.extend_from_slice(&name_len.to_le_bytes());
            self.buffer.extend_from_slice(&0u16.to_le_bytes()); // extra len
            self.buffer.extend_from_slice(&0u16.to_le_bytes()); // comment len
            self.buffer.extend_from_slice(&0u16.to_le_bytes()); // disk number
            self.buffer.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
            self.buffer.extend_from_slice(&0u32.to_le_bytes()); // external attrs
            self.buffer
                .extend_from_slice(&entry.local_header_offset.to_le_bytes());
            self.buffer.extend_from_slice(&entry.name);
        }

        let cd_end = u32::try_from(self.buffer.len()).map_err(|_| MambaError::Validacion {
            campo: "zip".to_owned(),
            detalle: "tamaño del directorio central excede 4 GiB".to_owned(),
        })?;
        let cd_size = cd_end.saturating_sub(cd_offset);
        let entry_count =
            u16::try_from(self.entries.len()).map_err(|_| MambaError::Validacion {
                campo: "zip".to_owned(),
                detalle: "demasiadas entradas en archivo ZIP".to_owned(),
            })?;

        // End of Central Directory Record (PK\x05\x06)
        self.buffer.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        self.buffer.extend_from_slice(&0u16.to_le_bytes()); // disk number
        self.buffer.extend_from_slice(&0u16.to_le_bytes()); // disk with CD
        self.buffer.extend_from_slice(&entry_count.to_le_bytes());
        self.buffer.extend_from_slice(&entry_count.to_le_bytes());
        self.buffer.extend_from_slice(&cd_size.to_le_bytes());
        self.buffer.extend_from_slice(&cd_offset.to_le_bytes());
        self.buffer.extend_from_slice(&0u16.to_le_bytes()); // comment len

        Ok(self.buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn genera_zip_valido_con_firmas_pkzip() {
        let mut zip = ZipArchiveWriter::nuevo();
        assert!(
            zip.agregar_archivo("sistema.json", br#"{"os":"Windows"}"#)
                .is_ok()
        );
        assert!(
            zip.agregar_archivo("logs/mamba.log", b"INFO arranque ok\n")
                .is_ok()
        );
        let bytes = zip.finalizar();
        assert!(bytes.is_ok());
        if let Ok(raw) = bytes {
            assert!(raw.starts_with(b"PK\x03\x04"));
            assert!(raw.windows(4).any(|w| w == b"PK\x01\x02"));
            assert!(raw.windows(4).any(|w| w == b"PK\x05\x06"));
        }
    }

    #[test]
    fn rechaza_path_traversal_en_entradas_zip() {
        let mut zip = ZipArchiveWriter::nuevo();
        assert!(zip.agregar_archivo("../secreto.txt", b"no").is_err());
    }
}
